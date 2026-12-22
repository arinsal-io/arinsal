//! Atom table. Port of `erts/emulator/beam/atom.c`, `index.c`, and `hash.c`, OTP-29.1.1.
//!
//! One `IndexTable`: a chained hash (`atom_tab`) plus a segmented index of 1024
//! slots. The name is a global-literal binary (`atom_alloc`). Insertion takes the write side of
//! `atom_table_lock`. Lookups by name go through [`lookup`], which erts does not have: a managed
//! thread reads it without the lock, other threads take the frequent-read side.

use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::Term;
use crate::TermBuilder;
use crate::index_table::{
    HashEntry, HashFunctions, IndexEntry, IndexSlot, IndexTable, alloc_entry,
};
use crate::raw::rwmtx_data::{RwMtxReadGuard, RwMtxWriteGuard};
use arinsal_alloc::typed::ErtsAlcType;

mod lookup;
#[allow(unsafe_code)]
mod raw;

/// Stable atom index. Its value matches the OTP preloaded atom order at startup.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct Atom(pub u32);

/// Atom interning failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AtomError {
    /// More than 255 Unicode scalar values, or more than the UTF-8 byte ceiling.
    TooLong,
    /// Reserved for callers that still surface a table overflow as an error.
    /// `index_put_entry` itself exits the emulator instead.
    SystemLimit,
    /// UTF-8 bytes are not a legal atom encoding.
    BadEncoding,
}

/// Byte encoding accepted by `erts_atom_put` / `erts_atom_get`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AtomEncoding {
    /// 7-bit ASCII. High bytes are rejected by lookup and stored unchanged by insert.
    Ascii,
    /// One byte per character, expanded to UTF-8 before hashing.
    Latin1,
    /// UTF-8, validated on the insert miss path.
    Utf8,
}

/// `hash_get_info` result. Crash dumps print this as `=hash_table:atom_tab`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HashInfo {
    /// Table name (`atom_tab`).
    pub name: &'static str,
    /// Bucket count (`size`).
    pub size: i32,
    /// Buckets that hold at least one atom (`used`).
    pub used: i32,
    /// Atoms in the hash (`objs`).
    pub objs: i32,
    /// Longest bucket chain (`depth`).
    pub depth: i32,
}

/// `index_info` counters for the atom index.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IndexInfo {
    /// Allocated index slots, grown by pages of 1024.
    pub size: i32,
    /// Maximum number of atoms (`+t`, default 1_048_576).
    pub limit: i32,
    /// Atoms currently published.
    pub entries: i32,
}

/// Generated constants for all entries in OTP's `atom.names`; `PREDEFINED` is the
/// whole generated `erl_atom_table.c` (`atom.names`, then the `bif.tab` atoms).
pub mod atoms {
    include!(concat!(env!("OUT_DIR"), "/atoms.rs"));
}

const _: () = assert!(atoms::SYSTEM.0 == arinsal_alloc::AM_SYSTEM_ATOM_INDEX);

const ATOM_TAB: &str = "atom_tab";
const ATOM_SIZE: i32 = 3000;
const MAX_ATOM_CHARACTERS: usize = 255;
const MAX_ATOM_SZ_FROM_LATIN1: usize = 2 * MAX_ATOM_CHARACTERS;
const MAX_ATOM_SZ_LIMIT: usize = 4 * MAX_ATOM_CHARACTERS;
/// Default `ATOM_LIMIT` (`1024 * 1024`).
pub const DEFAULT_ATOM_TABLE_LIMIT: usize = 1024 * 1024;

// Port of erts/emulator/beam/atom.h (Atom), OTP-29.1.1: the index slot first, then the name
// length, the Latin-1 character count, the ordinal of the first bytes and `u.bin`, the
// global-literal binary that holds the name. The record is allocated by `atom_alloc` from
// `ERTS_ALC_T_ATOM` and never freed.
#[repr(C)]
/// `Atom` (atom.h): one atom table entry.
pub struct AtomRec {
    slot: IndexSlot,
    len: i16,
    latin1_chars: i16,
    ord0: i32,
    /// `Atom.u.bin`: the global-literal binary returned by `atom_to_binary`.
    bin: Term,
}

impl HashEntry for AtomRec {}
impl IndexEntry for AtomRec {
    #[inline(always)]
    fn slot(&self) -> &IndexSlot {
        &self.slot
    }
}

impl AtomRec {
    /// UTF-8 byte length stored in `Atom.len`.
    #[inline(always)]
    pub fn utf8_len(&self) -> usize {
        self.len as usize
    }

    /// `Atom.latin1_chars`, negative when the name cannot be encoded in Latin-1.
    #[inline(always)]
    pub fn latin1_chars(&self) -> i16 {
        self.latin1_chars
    }

    /// `Atom.u.bin`: the global-literal binary of the name.
    #[inline(always)]
    pub fn bin(&self) -> Term {
        self.bin
    }

    #[inline(always)]
    fn hvalue(&self) -> u64 {
        self.slot.hvalue()
    }
}

/// Template of `erts_atom_put_index`: a stack `Atom` with `len`, `u.name` and `latin1_chars`.
struct AtomTemplate<'a> {
    name: &'a [u8],
    latin1_chars: i16,
}

/// `HashFunctions` of the atom table (atom.c: atom_hash, atom_cmp, atom_alloc, atom_free).
struct AtomFns;

/// `atom_space`: bytes of atom text, grown by `atom_alloc` under `atom_write_lock`.
// Port of erts/emulator/beam/atom.c (`static Uint atom_space`), OTP-29.1.1.
static ATOM_SPACE: AtomicU64 = AtomicU64::new(0);

impl HashFunctions for AtomFns {
    type Entry = AtomRec;
    type Template<'a> = AtomTemplate<'a>;

    fn hash(&self, tmpl: &AtomTemplate<'_>) -> u64 {
        atom_hash(tmpl.name)
    }

    #[inline(always)]
    fn cmp(&self, tmpl: &AtomTemplate<'_>, obj: &AtomRec) -> bool {
        // Port of atom.c:119 (atom_cmp).
        tmpl.name.len() == obj.len as usize && tmpl.name == obj.name().as_bytes()
    }

    fn alloc(&self, tmpl: &AtomTemplate<'_>) -> *mut AtomRec {
        // Port of atom.c:130 (atom_alloc).
        debug_assert!(tmpl.name.len() <= MAX_ATOM_SZ_LIMIT);
        let len = i16::try_from(tmpl.name.len()).unwrap();
        let obj = alloc_entry(ErtsAlcType::ATOM, || {
            let bin = literal_atom(tmpl.name);
            AtomRec {
                slot: IndexSlot::new(),
                len,
                latin1_chars: tmpl.latin1_chars,
                ord0: ord0_of(tmpl.name),
                bin,
            }
        });
        ATOM_SPACE.fetch_add(tmpl.name.len() as u64, Ordering::Relaxed);
        obj
    }

    fn free(&self, _obj: *mut Self::Entry) {
        // Port of atom.c:170 (atom_free): empty, atom names are never freed.
    }
}

/// Global, append-only atom table.
pub struct AtomTable {
    /// `erts_atom_table`. Its hash is reached under `atom_table_lock`, which atom.c keeps
    /// beside it ([`atom_read_lock`], [`atom_write_lock`]).
    index: IndexTable<AtomFns>,
    /// The same atoms by name, for [`AtomTable::lookup`].
    lookup: lookup::AtomLookup,
}

/// `atom_read_lock()`: `erts_rwmtx_rlock(&atom_table_lock)`.
// Port of erts/emulator/beam/atom.c (atom_read_lock), OTP-29.1.1.
fn atom_read_lock() -> RwMtxReadGuard<'static, ()> {
    crate::raw::atom_table::atom_table_lock().read()
}

/// What keeps the vectors of [`lookup`] allocated during a lookup: a managed thread reports no
/// progress meanwhile, so it needs nothing; any other thread takes `atom_read_lock`.
#[inline(always)]
fn atom_lookup_lock() -> Option<RwMtxReadGuard<'static, ()>> {
    (!arinsal_thr_progress::is_managed_thread()).then(atom_read_lock)
}

/// `atom_write_lock()`: `erts_rwmtx_rwlock(&atom_table_lock)`.
// Port of erts/emulator/beam/atom.c (atom_write_lock), OTP-29.1.1.
fn atom_write_lock() -> RwMtxWriteGuard<'static, ()> {
    crate::raw::atom_table::atom_table_lock().write()
}

/// The encoding fields read directly from one stable `atom_tab` entry.
#[derive(Clone, Copy)]
pub struct AtomEntryRef<'a> {
    /// UTF-8 name stored by the atom entry.
    pub name: &'a str,
    /// UTF-8 byte length (`Atom.len`).
    pub len: usize,
    /// Latin-1 character count, or a negative value when the name is not Latin-1.
    pub latin1_chars: i16,
    /// Global-literal UTF-8 binary (`Atom.u.bin`).
    pub bin: Term,
}

impl AtomTable {
    /// Create a table with the given maximum, including predefined atoms.
    ///
    /// `limit` is `erts_atom_table_size` (`+t`). Values above `i32::MAX` clamp to
    /// that maximum, which is `MAX_ATOM_TABLE_SIZE` on this 64-bit build.
    // Port of atom.c:430 (init_atom_table).
    pub fn new(limit: usize) -> Self {
        let limit = i32::try_from(limit).unwrap_or(i32::MAX);
        let mut index =
            IndexTable::new(ErtsAlcType::ATOM_TABLE, ATOM_TAB, ATOM_SIZE, limit, AtomFns);
        for name in atoms::PREDEFINED {
            // `init_atom_table` puts these before the table is shared, without the lock.
            debug_assert!(name.is_ascii() && name.len() <= MAX_ATOM_CHARACTERS);
            index.put_entry(&AtomTemplate {
                name: name.as_bytes(),
                latin1_chars: i16::try_from(name.len()).unwrap(),
            });
        }
        Self {
            lookup: Self::lookup_of(&index),
            index,
        }
    }

    /// The name lookup of every atom in `index`.
    fn lookup_of(index: &IndexTable<AtomFns>) -> lookup::AtomLookup {
        let atoms = 0..index.num_entries() as usize;
        lookup::AtomLookup::new(atoms.map(|ix| index.erts_index_lookup(ix)))
    }

    /// Interns the UTF-8 names of an atom chunk in order. The names the table already has are
    /// found under one read lock; the others are put afterwards, in order. An error names the
    /// position of the atom the table refused.
    // Port of erts/emulator/beam/beam_file.c (parse_atom_chunk: erts_atom_put per entry),
    // OTP-29.1.1; the lock is taken once for the chunk instead of once per entry.
    pub fn intern_all<'a>(
        &self,
        names: impl ExactSizeIterator<Item = &'a str> + Clone,
    ) -> Result<Vec<Atom>, (usize, AtomError)> {
        const MISSING: u32 = u32::MAX;
        let mut atoms = Vec::with_capacity(names.len());
        let mut missing = false;
        {
            let _lock = atom_lookup_lock();
            for name in names.clone() {
                let found = self.find(name.as_bytes());
                missing |= found.is_none();
                atoms.push(found.unwrap_or(Atom(MISSING)));
            }
        }
        if missing {
            for (index, (atom, name)) in atoms.iter_mut().zip(names).enumerate() {
                if atom.0 == MISSING {
                    *atom = self.intern(name).map_err(|error| (index, error))?;
                }
            }
        }
        Ok(atoms)
    }

    /// Find an atom without writing to the table. `name` is UTF-8 text.
    pub fn get(&self, name: &str) -> Option<Atom> {
        self.lookup(name.as_bytes())
    }

    /// Intern UTF-8 atom text, preserving the first assigned index.
    ///
    /// Rejects more than 255 characters. Does not truncate.
    pub fn intern(&self, name: &str) -> Result<Atom, AtomError> {
        self.put(name.as_bytes(), AtomEncoding::Utf8, false)
    }

    /// Port of erts/emulator/beam/atom.c:231 (`erts_atom_put_index`), OTP-29.1.1.
    ///
    /// `trunc` keeps the first 255 characters instead of returning [`AtomError::TooLong`].
    pub fn put(&self, name: &[u8], enc: AtomEncoding, trunc: bool) -> Result<Atom, AtomError> {
        let mut bytes = name;
        let latin1_chars;
        match enc {
            AtomEncoding::Ascii => {
                if bytes.len() > MAX_ATOM_CHARACTERS {
                    if !trunc {
                        return Err(AtomError::TooLong);
                    }
                    bytes = &bytes[..MAX_ATOM_CHARACTERS];
                }
                latin1_chars = i16::try_from(bytes.len()).unwrap();
                if let Some(atom) = self.lookup(bytes) {
                    return Ok(atom);
                }
            }
            AtomEncoding::Latin1 => {
                if bytes.len() > MAX_ATOM_CHARACTERS {
                    if !trunc {
                        return Err(AtomError::TooLong);
                    }
                    bytes = &bytes[..MAX_ATOM_CHARACTERS];
                }
                latin1_chars = i16::try_from(bytes.len()).unwrap();
                let mut utf8_copy = [MaybeUninit::uninit(); MAX_ATOM_SZ_FROM_LATIN1];
                let converted = raw::latin1_to_utf8(bytes, &mut utf8_copy);
                if let Some(atom) = self.lookup(converted) {
                    return Ok(atom);
                }
                return self.insert(converted, latin1_chars);
            }
            AtomEncoding::Utf8 => {
                if bytes.len() > MAX_ATOM_SZ_LIMIT && !trunc {
                    return Err(AtomError::TooLong);
                }
                if let Some(atom) = self.lookup(bytes) {
                    return Ok(atom);
                }
                let scan = analyze_utf8(bytes, MAX_ATOM_CHARACTERS);
                match scan.status {
                    Utf8Status::Ok => latin1_chars = scan.latin1,
                    Utf8Status::MaxChars => {
                        if !trunc {
                            return Err(AtomError::TooLong);
                        }
                        bytes = &bytes[..scan.end];
                        latin1_chars = scan.latin1;
                    }
                    Utf8Status::Bad => return Err(AtomError::BadEncoding),
                }
            }
        }
        self.insert(bytes, latin1_chars)
    }

    /// Port of erts/emulator/beam/atom.c:381 (`erts_atom_get`), OTP-29.1.1.
    ///
    /// A miss, a too-long key, or a non-ASCII byte in an ASCII lookup yields `None`.
    /// UTF-8 is not validated: a malformed key simply fails to match a stored atom.
    pub fn existing(&self, name: &[u8], enc: AtomEncoding) -> Option<Atom> {
        match enc {
            AtomEncoding::Ascii => {
                if name.len() > MAX_ATOM_CHARACTERS || name.iter().any(|byte| byte & 0x80 != 0) {
                    return None;
                }
                self.lookup(name)
            }
            AtomEncoding::Latin1 => {
                if name.len() > MAX_ATOM_CHARACTERS {
                    return None;
                }
                let mut utf8_copy = [MaybeUninit::uninit(); MAX_ATOM_SZ_FROM_LATIN1];
                self.lookup(raw::latin1_to_utf8(name, &mut utf8_copy))
            }
            AtomEncoding::Utf8 => {
                if name.len() > MAX_ATOM_SZ_LIMIT {
                    return None;
                }
                self.lookup(name)
            }
        }
    }

    /// Return immutable atom text for a valid index without taking the table lock.
    // Port of erts/emulator/beam/atom.c:107 (erts_atom_get_name), OTP-29.1.1.
    pub fn text(&self, atom: Atom) -> &str {
        self.atom_tab(atom).name()
    }

    /// The global-literal UTF-8 binary (`Atom.u.bin`).
    ///
    /// `atom_to_binary` with `utf8` returns this term. It is not copied.
    pub fn utf8_literal(&self, atom: Atom) -> Term {
        self.atom_tab(atom).bin
    }

    /// Whether the stored UTF-8 bytes are already the Latin-1 encoding.
    ///
    /// `None` when a character does not fit in Latin-1. `Some(true)` means
    /// `atom_to_binary` with `latin1` returns [`Self::utf8_literal`].
    pub fn latin1_is_stored(&self, atom: Atom) -> Option<bool> {
        let rec = self.atom_tab(atom);
        if rec.latin1_chars < 0 {
            return None;
        }
        Some(rec.latin1_chars as usize == rec.len as usize)
    }

    /// Read `len`, `name`, and `latin1_chars` from the stable atom entry.
    // Port of erts/emulator/beam/external.c (enc_atom), OTP-29.1.1.
    #[inline(always)]
    pub fn entry(&self, atom: Atom) -> AtomEntryRef<'_> {
        let rec = self.atom_tab(atom);
        AtomEntryRef {
            name: rec.name(),
            len: rec.len as usize,
            latin1_chars: rec.latin1_chars,
            bin: rec.bin,
        }
    }

    /// Number of Unicode scalar values in Latin-1 for this atom, or `None` if it is not.
    ///
    /// Port of erts/emulator/beam/atom.h (`Atom.latin1_chars`), OTP-29.1.1.
    pub fn latin1_char_count(&self, atom: Atom) -> Option<usize> {
        usize::try_from(self.atom_tab(atom).latin1_chars).ok()
    }

    /// Low 32 bits of the atom's bucket hash.
    ///
    /// `make_hash2` returns `slot.bucket.hvalue` as a `Uint32`, so this is the
    /// value `phash2` uses for an atom.
    // Port of the direct atom-table slot read in erts/emulator/beam/erl_term_hashing.c:1515,
    // OTP-29.1.1.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "erts erl_term_hashing.c make_hash2_helper truncates"
    )]
    #[inline(always)]
    pub fn hash(&self, atom: Atom) -> u32 {
        self.atom_tab(atom).hvalue() as u32
    }

    /// Full bucket hash (`HashValue`, 64-bit on this build).
    ///
    /// ETS `MAKE_HASH` uses this word for atom keys.
    pub fn hvalue(&self, atom: Atom) -> u64 {
        self.atom_tab(atom).hvalue()
    }

    /// Latin-1 bytes of `atom`, or `None` when a character does not fit in Latin-1.
    ///
    /// Port of `atom_to_binary` when the encoding is `latin1`
    /// (`erts/emulator/beam/erl_unicode.c` atom_to_binary), OTP-29.1.1.
    pub fn latin1_bytes(&self, atom: Atom) -> Option<Vec<u8>> {
        let rec = self.atom_tab(atom);
        if rec.latin1_chars < 0 {
            return None;
        }
        if rec.latin1_chars as usize == rec.len as usize {
            return Some(rec.name().as_bytes().to_vec());
        }
        let mut bytes = vec![0; rec.latin1_chars as usize];
        erts_utf8_to_latin1(&mut bytes, rec.name().as_bytes());
        Some(bytes)
    }

    /// Term order of two atoms. Port of `erl_utils.h:193` (`erts_cmp_atoms`), OTP-29.1.1.
    pub fn cmp_atoms(&self, a: Atom, b: Atom) -> isize {
        cmp_recs(self.atom_tab(a), self.atom_tab(b))
    }

    /// `atom_info(to, to_arg)`: the atom table's `index_info`, under the read lock unless
    /// crash dumping.
    // Port of erts/emulator/beam/atom.c (atom_info), OTP-29.1.1.
    pub fn atom_info(&self, to: &mut impl std::io::Write) {
        let _lock = (!arinsal_thr_progress::erl_init::erts_is_crash_dumping()).then(atom_read_lock);
        self.index.index_info(to);
    }

    /// Port of erts/emulator/beam/hash.c:45 (`hash_get_info`), OTP-29.1.1.
    pub fn hash_info(&self) -> HashInfo {
        let _lock = atom_read_lock();
        let hash = self.index.hash();
        let stats = hash.stats();
        HashInfo {
            name: hash.name(),
            size: stats.size,
            used: stats.used,
            objs: stats.objs,
            depth: stats.depth,
        }
    }

    /// Port of erts/emulator/beam/index.c:32 (`index_info`) counters, OTP-29.1.1.
    pub fn index_info(&self) -> IndexInfo {
        let _lock = atom_read_lock();
        let (size, limit, entries) = self.index.info();
        IndexInfo {
            size,
            limit,
            entries,
        }
    }

    /// Size of the atom index and hash table in bytes, excluding stored atom entries and text.
    // Port of erts/emulator/beam/atom.c:368 (atom_table_sz), index.c:46 (index_table_sz),
    // and hash.c:101 (hash_table_sz), OTP-29.1.1.
    pub fn table_sz(&self) -> u64 {
        // atom_table_sz: `int lock = !ERTS_IS_CRASH_DUMPING;`.
        let _lock = (!arinsal_thr_progress::erl_init::erts_is_crash_dumping()).then(atom_read_lock);
        let hash = self.index.hash();
        let slots = self.index.info().0 as usize;
        let buckets = hash.bucket_bytes();
        let name_len = hash.name().len() + 1;
        // `sizeof(IndexTable) - sizeof(Hash) + sizeof(Hash) == sizeof(IndexTable)`.
        (std::mem::size_of_val(&self.index)
            + slots * std::mem::size_of::<usize>()
            + buckets
            + name_len) as u64
    }

    /// Reserved and used bytes of atom text (`atom_space` in `atom.c`).
    // Port of erts/emulator/beam/atom.c:436 (erts_atom_get_text_space_sizes), OTP-29.1.1.
    pub fn text_space_sizes(&self) -> (u64, u64) {
        let _lock = (!arinsal_thr_progress::erl_init::erts_is_crash_dumping()).then(atom_read_lock);
        let space = ATOM_SPACE.load(Ordering::Relaxed);
        (space, space)
    }

    /// Configured maximum, including predefined atoms.
    pub fn limit(&self) -> usize {
        self.index.info().1 as usize
    }

    /// Number of atoms currently interned. Port of atom.c:340 (atom_table_size).
    pub fn len(&self) -> usize {
        let _lock = (!arinsal_thr_progress::erl_init::erts_is_crash_dumping()).then(atom_read_lock);
        self.index.num_entries() as usize
    }

    /// `erts_is_atom_index_ok(ix)`: `ix` names a published atom; read without the table lock.
    // Port of erts/emulator/beam/atom.h (erts_is_atom_index_ok), OTP-29.1.1.
    pub fn erts_is_atom_index_ok(&self, ix: usize) -> bool {
        ix < self.index.num_entries() as usize
    }

    /// Whether the table is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Drop atoms with index `from_ix` and above.
    ///
    /// Port of erts/emulator/beam/index.c:119 (`index_erase_latest_from`), OTP-29.1.1.
    /// The atom free callback is empty, so the records stay allocated; they leave
    /// the hash and `entries` moves back. The atom table itself never calls this.
    pub fn erase_latest_from(&mut self, from_ix: usize) {
        self.index.erase_latest_from(from_ix);
        self.lookup = Self::lookup_of(&self.index);
    }

    /// `index_get(&erts_atom_table, tmpl)` between [`atom_lookup_lock`] and its release.
    #[inline(always)]
    fn find(&self, bytes: &[u8]) -> Option<Atom> {
        self.lookup.find(bytes, |atom| self.atom_tab(atom))
    }

    // Port of atom.c:231 (erts_atom_put_index): `atom_read_lock; index_get; atom_read_unlock`.
    fn lookup(&self, bytes: &[u8]) -> Option<Atom> {
        let _lock = atom_lookup_lock();
        self.find(bytes)
    }

    // Port of atom.c:231 (erts_atom_put_index): `atom_write_lock; index_put; atom_write_unlock`.
    fn insert(&self, bytes: &[u8], latin1_chars: i16) -> Result<Atom, AtomError> {
        let lock = atom_write_lock();
        let ix = self
            .index_put_locked(
                &lock,
                &AtomTemplate {
                    name: bytes,
                    latin1_chars,
                },
            )
            .slot()
            .index();
        drop(lock);
        Ok(Atom(ix as u32))
    }

    /// Look up the permanent atom record by index without taking the table lock.
    // Port of erts/emulator/beam/atom.h (atom_tab), OTP-29.1.1.
    #[inline(always)]
    pub fn atom_tab(&self, atom: Atom) -> &AtomRec {
        self.index.erts_index_lookup(atom.0 as usize)
    }
}

fn literal_atom(bytes: &[u8]) -> Term {
    // Port of atom.c:147 (erts_global_literal_allocate / erts_hfact_new_binary_from_data
    // / erts_global_literal_register), OTP-29.1.1. Atom names are never freed
    // (`atom_free` is empty), so `Atom.u.bin` is the global literal binary.
    // Upper bound of the binary's words: BinRef header plus the on-heap payload.
    let mut build = crate::global_literal_allocate(16 + bytes.len().div_ceil(8));
    let term = TermBuilder::new(&mut build).binary(bytes);
    build.register(term)
}

fn ord0_of(name: &[u8]) -> i32 {
    // Port of atom.c:173-183. The top bit of the fourth byte is omitted so the
    // signed difference of two ordinals keeps their order.
    let mut bytes = [0_u8; 4];
    let prefix = name.len().min(4);
    bytes[..prefix].copy_from_slice(&name[..prefix]);
    ((bytes[0] as i32) << 23)
        + ((bytes[1] as i32) << 15)
        + ((bytes[2] as i32) << 7)
        + ((bytes[3] as i32) >> 1)
}

// Port of erts/emulator/beam/erl_utils.h (erts_cmp_atoms), OTP-29.1.1: the difference of the
// ordinal values, then of the first differing name byte, then of the lengths.
fn cmp_recs(left: &AtomRec, right: &AtomRec) -> isize {
    let diff = left.ord0 - right.ord0;
    if diff != 0 {
        return diff as isize;
    }
    let left_bytes = left.name().as_bytes();
    let right_bytes = right.name().as_bytes();
    let left_tail = left_bytes.get(3..).unwrap_or(&[]);
    let right_tail = right_bytes.get(3..).unwrap_or(&[]);
    if let Some((l, r)) = left_tail.iter().zip(right_tail).find(|(l, r)| l != r) {
        return *l as isize - *r as isize;
    }
    left_bytes.len() as isize - right_bytes.len() as isize
}

// Port of erts/emulator/beam/atom.c:83 (atom_hash), OTP-29.1.1.
// `HashValue` is a machine word. The Latin-1 clutch folds a `C2`/`C3` pair back
// into one byte so a UTF-8 atom hashes like the R16 Latin-1 byte.
pub(crate) fn atom_hash(bytes: &[u8]) -> u64 {
    let mut hash = 0_u64;
    let mut len = bytes.len();
    let mut pos = 0;
    while len > 0 {
        len -= 1;
        let mut value = bytes[pos];
        pos += 1;
        if len > 0 && (value & 0xfe) == 0xc2 && bytes[pos] & 0xc0 == 0x80 {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "erts atom.c atom_hash truncates"
            )]
            let latin1 = ((u16::from(value) << 6) | u16::from(bytes[pos] & 0x3f)) as u8;
            value = latin1;
            pos += 1;
            len -= 1;
        }
        hash = (hash << 4).wrapping_add(u64::from(value));
        let top = hash & 0xf000_0000;
        if top != 0 {
            hash ^= (top >> 24) ^ top;
        }
    }
    hash
}

/// Transcode a UTF-8 atom name whose characters all fit in Latin-1.
// Port of erts/emulator/beam/erl_unicode.c:2918 (erts_utf8_to_latin1), OTP-29.1.1.
#[expect(
    clippy::cast_possible_truncation,
    reason = "erts erl_unicode.c erts_utf8_to_latin1 truncates"
)]
pub fn erts_utf8_to_latin1(dest: &mut [u8], source: &[u8]) {
    let mut pos = 0;
    let mut out = 0;
    while pos < source.len() {
        if source[pos] & 0x80 == 0 {
            dest[out] = source[pos];
            pos += 1;
        } else {
            dest[out] = ((u16::from(source[pos]) << 6) | u16::from(source[pos + 1] & 0x3f)) as u8;
            pos += 2;
        }
        out += 1;
    }
    debug_assert_eq!(out, dest.len());
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Utf8Status {
    Ok,
    MaxChars,
    Bad,
}

struct Utf8Scan {
    status: Utf8Status,
    end: usize,
    latin1: i16,
}

fn analyze_utf8(source: &[u8], max_chars: usize) -> Utf8Scan {
    // Port of erl_unicode.c:1180 (analyze_utf8) via erts_analyze_utf8_x.
    let mut pos = 0;
    let mut err_pos = 0;
    let mut chars = 0_usize;
    let mut latin1_count = 0_usize;
    let mut is_latin1 = true;
    let mut status = Utf8Status::Ok;
    while pos < source.len() {
        let first = source[pos];
        if first & 0x80 == 0 {
            pos += 1;
            latin1_count += 1;
        } else if first & 0xe0 == 0xc0 {
            if source.len() - pos < 2 || source[pos + 1] & 0xc0 != 0x80 || first < 0xc2 {
                status = Utf8Status::Bad;
                break;
            }
            latin1_count += 1;
            if first & 0xfc != 0xc0 {
                is_latin1 = false;
            }
            pos += 2;
        } else if first & 0xf0 == 0xe0 {
            if source.len() - pos < 3
                || source[pos + 1] & 0xc0 != 0x80
                || source[pos + 2] & 0xc0 != 0x80
                || (first == 0xe0 && source[pos + 1] < 0xa0)
                || (first & 0x0f == 0x0d && source[pos + 1] & 0x20 != 0)
            {
                status = Utf8Status::Bad;
                break;
            }
            is_latin1 = false;
            pos += 3;
        } else if first & 0xf8 == 0xf0 {
            if source.len() - pos < 4
                || source[pos + 1] & 0xc0 != 0x80
                || source[pos + 2] & 0xc0 != 0x80
                || source[pos + 3] & 0xc0 != 0x80
                || (first == 0xf0 && source[pos + 1] < 0x90)
                || (first & 0x07 > 0x04)
                || (first & 0x07 == 0x04 && source[pos + 1] & 0x3f > 0x0f)
            {
                status = Utf8Status::Bad;
                break;
            }
            is_latin1 = false;
            pos += 4;
        } else {
            status = Utf8Status::Bad;
            break;
        }
        chars += 1;
        err_pos = pos;
        if max_chars > 0 && pos < source.len() && chars == max_chars {
            status = Utf8Status::MaxChars;
            break;
        }
    }
    Utf8Scan {
        status,
        end: err_pos,
        latin1: if is_latin1 {
            debug_assert!(latin1_count <= MAX_ATOM_CHARACTERS);
            i16::try_from(latin1_count).unwrap()
        } else {
            -1
        },
    }
}

static ATOM_TABLE_LIMIT: AtomicUsize = AtomicUsize::new(DEFAULT_ATOM_TABLE_LIMIT);

/// Set `+t` before the process-wide table is created.
///
/// Mirrors `erts_atom_table_size`, which `erl` assigns while parsing arguments
/// and which `init_atom_table` then reads. A later call does not resize a table
/// that already exists.
pub fn set_atom_table_limit(limit: usize) {
    ATOM_TABLE_LIMIT.store(limit, Ordering::Relaxed);
}

/// Initialise the process-wide atom table (`erts_atom_table`), after `init_global_literals`.
// Port of erts/emulator/beam/atom.c (init_atom_table), OTP-29.1.1.
pub fn init_atom_table() {
    crate::raw::atom_table::init(|| AtomTable::new(ATOM_TABLE_LIMIT.load(Ordering::Relaxed)));
}

/// The process-wide atom table. The default limit is 1,048,576 entries.
///
/// # Panics (debug builds)
/// Panics if [`init_atom_table`] has not been called first.
#[inline(always)]
pub fn global_atoms() -> &'static AtomTable {
    crate::raw::atom_table::get()
}

/// `ERTS_IS_ATOM_STR(LSTR, TERM)`: `term` is the atom whose UTF-8 name is exactly `text`.
// Port of erts/emulator/beam/atom.h:77 (erts_is_atom_utf8_bytes) and :150 (ERTS_IS_ATOM_STR),
// OTP-29.1.1.
#[inline]
pub fn erts_is_atom_utf8_bytes(text: &[u8], term: Term) -> bool {
    let Some(atom) = term.as_atom() else {
        return false;
    };
    global_atoms().text(atom).as_bytes() == text
}

/// Low 32 bits of the atom's bucket hash (`atom_tab(atom_val(term))->slot.bucket.hvalue`).
// Port of erts/emulator/beam/atom.h (`atom_tab`) and index.h:79 (`erts_index_lookup`), OTP-29.1.1.
#[inline(always)]
pub(crate) fn global_atom_hvalue(atom: Atom) -> u32 {
    global_atoms().hash(atom)
}
