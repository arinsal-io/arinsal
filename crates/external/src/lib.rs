//! The `term_to_binary` encoder: size pass, encoding pass, compression and the I/O vector.
// The erts functions the unit-tested code reaches are the VM's.
#[cfg(test)]
use arinsal_vm as _;

// Port of erts/emulator/beam/external.c (erts_encode_ext_size, encode_size_struct_int,
// enc_term_int, erts_term_to_binary_int), OTP-29.1.1.

pub mod dist;
pub mod external_dec_size;
pub mod external_dec_term;
pub mod external_dist;
mod raw;

use std::io::Write;
use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

use arinsal_alloc::typed::ErtsAlcType;
use arinsal_term::raw::{
    Cons, DEF_WSTACK_SIZE, PinnedBitstring, SavedWordStack, Tuple, WStackDefault, WordStack,
    erts_pin_bitstring, term_at_pointer, term_from_bits,
};
pub use external_dec_term::ErtsActiveExportEntryFn;
use raw::Ep;
pub use raw::erts_encode_ext_ets;
pub use raw::{
    ErtsKillDistConnectionFn, ErtsSendErrorToLoggerNoglFn, ErtsSendWarningToLoggerNoglFn,
};

use arinsal_term::erl_term::{TagValDef, tag_val_def};
use arinsal_term::{
    Atom, FunRef, HeapAlloc, Identity, RefcBinary, Term, TermBuilder, TermKind, atoms, cmp_exact,
    global_atoms,
};
use flate2::{Compress, Compression, FlushCompress, Status};
use smallvec::SmallVec;

/// Why an encode failed: `BADARG` or `SYSTEM_LIMIT`, the only reasons erts raises.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EncodeError {
    /// `BADARG`.
    BadArg,
    /// `SYSTEM_LIMIT`.
    SystemLimit,
}

static LOCAL_NODE_HASH: AtomicU32 = AtomicU32::new(0);

/// `erts_late_init_external`: the hash that identifies this node in `LOCAL_EXT`, from the host
/// name, the OS pid, the time offset and the monotonic time at boot.
// Port of erts/emulator/beam/external.c (erts_late_init_external), OTP-29.1.1.
pub fn erts_late_init_external(time_offset_nanos: i64, monotonic_raw_nanos: u32) {
    let uname = rustix::system::uname();
    let hostname = uname.nodename().to_bytes();
    let hostname = &hostname[..hostname.len().min(255)];
    let pid = std::process::id().to_string();
    let mut node_id = Vec::with_capacity(8 + hostname.len() + pid.len());
    node_id.extend_from_slice(&time_offset_nanos.to_le_bytes());
    node_id.extend_from_slice(hostname);
    node_id.extend_from_slice(pid.as_bytes());
    LOCAL_NODE_HASH.store(
        block_hash(&node_id, monotonic_raw_nanos),
        AtomicOrdering::Relaxed,
    );
}

/// `local_node_hash`: 0 until `erts_late_init_external` ran, as the C static.
fn local_node_hash() -> u32 {
    LOCAL_NODE_HASH.load(AtomicOrdering::Relaxed)
}

/// Incremental Jenkins block hash used by `LOCAL_EXT`.
// Port of erts_block_hash_init/erts_block_hash in
// erts/emulator/beam/erl_term_hashing.c:450-577, OTP-29.1.1.
pub struct BlockHashWalk {
    a: u32,
    b: u32,
    c: u32,
    length: usize,
    cursor: usize,
    hash: Option<u32>,
}

impl BlockHashWalk {
    /// `erts_block_hash_init` over `length` bytes with the hash of this node as the seed, as
    /// `LOCAL_EXT` uses it.
    pub fn local(length: usize) -> Self {
        Self::new(length, local_node_hash())
    }

    /// The hash once `step` reported the end of the data.
    pub fn hash(&self) -> Option<u32> {
        self.hash
    }

    fn new(length: usize, initial: u32) -> Self {
        Self {
            a: 0x9e37_79b9,
            b: 0x9e37_79b9,
            c: initial,
            length,
            cursor: 0,
            hash: None,
        }
    }

    /// `erts_block_hash` with `budget` bytes: whether the data is done and the bytes hashed.
    pub fn step(&mut self, bytes: &[u8], budget: usize) -> (bool, usize) {
        if self.hash.is_some() {
            return (true, 0);
        }
        debug_assert_eq!(bytes.len(), self.length);
        let remaining = self.length - self.cursor;
        let (full, yields) = if budget < remaining {
            let full = budget / 12 * 12;
            if remaining > full + 12 {
                (full + 12, true)
            } else {
                (remaining - remaining % 12, false)
            }
        } else {
            (remaining - remaining % 12, false)
        };
        let end = self.cursor + full;
        let (chunks, remaining_chunks) = bytes[self.cursor..end].as_chunks::<12>();
        debug_assert!(remaining_chunks.is_empty());
        for chunk in chunks {
            self.a = self
                .a
                .wrapping_add(u32::from_le_bytes(chunk[0..4].try_into().unwrap()));
            self.b = self
                .b
                .wrapping_add(u32::from_le_bytes(chunk[4..8].try_into().unwrap()));
            self.c = self
                .c
                .wrapping_add(u32::from_le_bytes(chunk[8..12].try_into().unwrap()));
            (self.a, self.b, self.c) = block_hash_mix(self.a, self.b, self.c);
        }
        self.cursor = end;
        if yields {
            return (false, full);
        }

        let remaining_bytes = &bytes[self.cursor..];
        self.c = self.c.wrapping_add(self.length as u32);
        for (index, byte) in remaining_bytes.iter().enumerate() {
            match index {
                0..=3 => self.a = self.a.wrapping_add((*byte as u32) << (8 * index)),
                4..=7 => self.b = self.b.wrapping_add((*byte as u32) << (8 * (index - 4))),
                _ => self.c = self.c.wrapping_add((*byte as u32) << (8 * (index - 7))),
            }
        }
        self.cursor = self.length;
        self.c = block_hash_mix(self.a, self.b, self.c).2;
        self.hash = Some(self.c);
        (true, full + remaining_bytes.len())
    }
}

/// `ErtsIovBlockHashState`: the block hash of an I/O vector, equal to [`BlockHashWalk`] over
/// the flattened bytes.
// Port of erts/emulator/beam/erl_term_hashing.c (erts_iov_block_hash_init,
// erts_iov_block_hash), OTP-29.1.1.
struct IovBlockHashWalk {
    a: u32,
    b: u32,
    c: u32,
    /// `state->iov`: the first element hashed.
    first: usize,
    tot_len: usize,
    vix: usize,
    ix: usize,
}

impl IovBlockHashWalk {
    /// `erts_iov_block_hash_init(&state, &iov[first], vlen - first, local_node_hash)`.
    fn local(first: usize) -> Self {
        Self {
            a: 0x9e37_79b9,
            b: 0x9e37_79b9,
            c: local_node_hash(),
            first,
            tot_len: 0,
            vix: 0,
            ix: 0,
        }
    }

    fn block_hash_buffer(&mut self, bytes: &[u8]) {
        let (chunks, rest) = bytes.as_chunks::<12>();
        debug_assert!(rest.is_empty());
        for chunk in chunks {
            self.a = self
                .a
                .wrapping_add(u32::from_le_bytes(chunk[0..4].try_into().unwrap()));
            self.b = self
                .b
                .wrapping_add(u32::from_le_bytes(chunk[4..8].try_into().unwrap()));
            self.c = self
                .c
                .wrapping_add(u32::from_le_bytes(chunk[8..12].try_into().unwrap()));
            (self.a, self.b, self.c) = block_hash_mix(self.a, self.b, self.c);
        }
    }

    /// `block_hash_final_bytes`.
    fn final_bytes(&mut self, bytes: &[u8]) -> u32 {
        self.c = self.c.wrapping_add(self.tot_len as u32);
        for (index, byte) in bytes.iter().enumerate() {
            match index {
                0..=3 => self.a = self.a.wrapping_add((*byte as u32) << (8 * index)),
                4..=7 => self.b = self.b.wrapping_add((*byte as u32) << (8 * (index - 4))),
                _ => self.c = self.c.wrapping_add((*byte as u32) << (8 * (index - 7))),
            }
        }
        block_hash_mix(self.a, self.b, self.c).2
    }

    /// `erts_iov_block_hash` with `*sizep = size` over `iov[first..vlen]` of `block`, whose
    /// own elements lie in `own`: the hash when done, and the bytes hashed.
    fn step(
        &mut self,
        block: &raw::T2bVecBlock,
        vlen: usize,
        own: &[u8],
        size: usize,
    ) -> (Option<u32>, usize) {
        const N: usize = 12;
        let first = self.first;
        let iov = |vix: usize| block.iov_bytes(first + vix, own);
        let vlen = vlen - first;
        let mut buf = [0u8; N];
        let mut vix = self.vix;
        let mut ix = self.ix;
        let mut cix = 0;
        let chunk_sz = (size - size % N).saturating_add(N);
        let final_len;
        'done: {
            loop {
                // We may have empty vectors...
                while ix == iov(vix).len() {
                    vix += 1;
                    if vix == vlen {
                        final_len = 0;
                        break 'done;
                    }
                    ix = 0;
                }
                let csz = chunk_sz - cix;
                let bytes = iov(vix);
                let left = bytes.len() - ix;
                if left >= N {
                    let bsz = if csz <= left { csz } else { left - left % N };
                    self.block_hash_buffer(&bytes[ix..ix + bsz]);
                    cix += bsz;
                    ix += bsz;
                } else {
                    let mut bix = 0;
                    let mut bytes = bytes;
                    let mut bsz = left;
                    loop {
                        buf[bix..bix + bsz].copy_from_slice(&bytes[ix..ix + bsz]);
                        bix += bsz;
                        cix += bsz;
                        ix += bsz;
                        if bix == N {
                            let full = buf;
                            self.block_hash_buffer(&full);
                            break;
                        }
                        vix += 1;
                        if vix == vlen {
                            // `no_final_bytes = bsz`, as erts: only the last copy's bytes
                            // are final (a buffer filled from several elements loses the
                            // earlier ones; erl's own decoder then rejects the hash).
                            final_len = bsz;
                            break 'done;
                        }
                        ix = 0;
                        bytes = iov(vix);
                        bsz = bytes.len().min(N - bix);
                    }
                }
                if cix >= chunk_sz {
                    break;
                }
            }
            // yield
            self.tot_len += cix;
            self.vix = vix;
            self.ix = ix;
            return (None, cix);
        }
        self.tot_len += cix;
        let hash = self.final_bytes(&buf[..final_len]);
        (Some(hash), cix)
    }
}

fn block_hash(bytes: &[u8], initial: u32) -> u32 {
    let mut walk = BlockHashWalk::new(bytes.len(), initial);
    let (done, _) = walk.step(bytes, usize::MAX);
    debug_assert!(done);
    walk.hash.expect("unlimited block hash completes")
}

#[inline]
fn block_hash_mix(mut a: u32, mut b: u32, mut c: u32) -> (u32, u32, u32) {
    a = a.wrapping_sub(b).wrapping_sub(c) ^ (c >> 13);
    b = b.wrapping_sub(c).wrapping_sub(a) ^ (a << 8);
    c = c.wrapping_sub(a).wrapping_sub(b) ^ (b >> 13);
    a = a.wrapping_sub(b).wrapping_sub(c) ^ (c >> 12);
    b = b.wrapping_sub(c).wrapping_sub(a) ^ (a << 16);
    c = c.wrapping_sub(a).wrapping_sub(b) ^ (b >> 5);
    a = a.wrapping_sub(b).wrapping_sub(c) ^ (c >> 3);
    b = b.wrapping_sub(c).wrapping_sub(a) ^ (a << 10);
    c = c.wrapping_sub(a).wrapping_sub(b) ^ (b >> 15);
    (a, b, c)
}

// Port of erts/emulator/beam/external.c:4046-4105, OTP-29.1.1.
pub fn local_term_hash(bytes: &[u8]) -> u32 {
    block_hash(bytes, local_node_hash())
}

// Port of erts/emulator/beam/dist.h (DFLAG_*, TERM_TO_BINARY_DFLAGS), OTP-29.1.1.
const DFLAG_NEW_FLOATS: u64 = 0x800;
const DFLAG_UTF8_ATOMS: u64 = 0x1_0000;
/// `term_to_binary(Term, [local])` (internal).
const DFLAG_LOCAL_EXT: u64 = 0x10 << 32;
/// `DFLAG_ATOM_CACHE`, reused by `term_to_binary(Term, [deterministic])`.
const DFLAG_DETERMINISTIC: u64 = 0x02;
/// The flags of `term_to_binary/1` (and the mandatory flags of a dist encode).
const TERM_TO_BINARY_DFLAGS: u64 = DFLAG_NEW_FLOATS | DFLAG_UTF8_ATOMS;
const DFLAG_ETS_COMPRESSED: u64 = 0x8000;
const ATOM_INTERNAL_REF2: u8 = b'I';
const ATOM_INTERNAL_REF3: u8 = b'K';
const BINARY_INTERNAL_REF: u8 = b'J';
const BITSTRING_INTERNAL_REF: u8 = b'L';
const MAGIC_REF_INTERNAL_REF: u8 = b'N';
const BIN_REF_BYTES: usize = 3 * size_of::<u64>();
const SUB_BITS_BYTES: usize = 5 * size_of::<u64>();
const MAGIC_REF_BYTES: usize = 3 * size_of::<u64>();

/// Count the unversioned external bytes of a live compressed ETS field.
// Port of erts/emulator/beam/external.c (erts_encode_ext_size_ets), OTP-29.1.1.
pub fn erts_encode_ext_size_ets(term: Term) -> usize {
    let flags = TERM_TO_BINARY_DFLAGS | DFLAG_ETS_COMPRESSED;
    match encode_size_struct_int(None, flags, Some(term), None, None, 0, i64::MAX) {
        Ok(size) => size.result,
        // `ASSERT(res == ERTS_EXT_SZ_OK)`: ETS stores only terms the size pass accepts.
        Err(error) => unreachable!("erts_encode_ext_size_ets: {error:?}"),
    }
}

/// The flags and the compression level of a `term_to_binary/2` option list.
// Port of erts/emulator/beam/external.c:1480-1560 (parse_t2b_opts), OTP-29.1.1.
fn parse_t2b_opts(opts: Term) -> Result<(u64, u8), EncodeError> {
    let mut flags = TERM_TO_BINARY_DFLAGS;
    let mut level = 0;
    let mut deterministic = false;
    let mut local = false;
    let mut tail = opts;
    while tail != Term::NIL {
        // SAFETY: BIF arguments remain on stable live heaps throughout this call.
        let (head, next) = unsafe { tail.cons_ref() }.ok_or(EncodeError::BadArg)?;
        tail = next;
        match head.as_atom() {
            Some(atoms::COMPRESSED) => level = 6,
            Some(atoms::DETERMINISTIC) => deterministic = true,
            Some(atoms::LOCAL) => local = true,
            _ => {
                // SAFETY: BIF arguments remain on stable live heaps throughout this call.
                let tuple = unsafe { head.tuple_ref() }.ok_or(EncodeError::BadArg)?;
                if tuple.len() != 2 {
                    return Err(EncodeError::BadArg);
                }
                let name = tuple
                    .get(0)
                    .and_then(Term::as_atom)
                    .ok_or(EncodeError::BadArg)?;
                let value = tuple
                    .get(1)
                    .unwrap()
                    .as_small()
                    .ok_or(EncodeError::BadArg)?;
                match (name, value) {
                    (atoms::COMPRESSED, 0..=9) => level = value as u8,
                    (atoms::MINOR_VERSION, 0) => {
                        flags = TERM_TO_BINARY_DFLAGS & !(DFLAG_NEW_FLOATS | DFLAG_UTF8_ATOMS);
                    }
                    (atoms::MINOR_VERSION, 1) => flags = TERM_TO_BINARY_DFLAGS & !DFLAG_UTF8_ATOMS,
                    (atoms::MINOR_VERSION, 2) => flags = TERM_TO_BINARY_DFLAGS,
                    _ => return Err(EncodeError::BadArg),
                }
            }
        }
    }
    if deterministic && local {
        return Err(EncodeError::BadArg);
    }
    if local {
        flags |= DFLAG_LOCAL_EXT;
    }
    if deterministic {
        flags |= DFLAG_DETERMINISTIC;
    }
    Ok((flags, level))
}

/// `erts_encode_ext_size_2`: size an external term with a stack work stack and no TTB context.
// Port of erts/emulator/beam/external.c:739-741 (`erts_encode_ext_size_2`), OTP-29.1.1.
#[inline(always)]
pub fn erts_encode_ext_size(args: &[Term]) -> Result<usize, EncodeError> {
    let dflags = match args.get(1) {
        None => TERM_TO_BINARY_DFLAGS,
        Some(list) => parse_t2b_opts(*list)?.0,
    };
    let pass = encode_size_struct_int(None, dflags, Some(args[0]), None, None, 1, i64::MAX)?;
    if pass.done {
        Ok(pass.result)
    } else {
        Err(EncodeError::SystemLimit)
    }
}

// Port of erts/emulator/beam/external.c (enc_term_int, BIG_DEF) and big.c (big_bytes,
// big_to_bytes), OTP-29.1.1.
fn big_to_bytes(digits: &[u64], negative: bool, mut ep: Ep) -> Ep {
    let last = digits[digits.len() - 1];
    let byte_count = (digits.len() - 1) * 8 + (64 - last.leading_zeros() as usize).div_ceil(8);
    ep = if byte_count < 256 {
        ep.put(&[110, byte_count as u8])
    } else {
        ep.put_int8(111).put_int32(byte_count as u32)
    };
    ep = ep.put_int8(u8::from(negative));
    for index in 0..byte_count {
        ep = ep.put_int8((digits[index / 8] >> ((index % 8) * 8)) as u8);
    }
    ep
}

/// `enc_atom` with the atom table already in hand, one record lookup per atom.
// Port of erts/emulator/beam/external.c:2877 (enc_atom), OTP-29.1.1.
#[inline(always)]
fn enc_atom(atoms: Atoms<'_>, atom: Atom, mut ep: Ep, dflags: u64) -> Result<Ep, EncodeError> {
    if dflags & DFLAG_ETS_COMPRESSED != 0 {
        return Ok(if atom.0 < 1 << 16 {
            ep.put_int8(ATOM_INTERNAL_REF2).put_int16(atom.0 as u16)
        } else {
            ep.put_int8(ATOM_INTERNAL_REF3)
                .put(&atom.0.to_be_bytes()[1..])
        });
    }
    // Port of external.c (enc_atom): an atom of the dist header's cache map is an
    // ATOM_CACHE_REF to its internal index.
    if let Some(acmp) = atoms.acmp
        && let Some(iix) = acmp.get_iix(atom)
    {
        return Ok(ep.put(&[82, iix]));
    }
    let entry = atoms.table.entry(atom).ok_or(EncodeError::BadArg)?;
    let name = entry.name;
    if dflags & DFLAG_UTF8_ATOMS == 0 && entry.latin1_chars >= 0 {
        let chars = entry.latin1_chars as usize;
        ep = ep.put_int8(100).put_int16(chars as u16);
        if chars == entry.len {
            ep = ep.put(name.as_bytes());
        } else {
            for character in name.chars() {
                ep = ep.put_int8(character as u8);
            }
        }
        return Ok(ep);
    }
    let bytes = name.as_bytes();
    ep = if entry.len <= 255 {
        ep.put(&[119, entry.len as u8])
    } else {
        ep.put_int8(118).put_int16(entry.len as u16)
    };
    Ok(ep.put(bytes))
}

/// The atom table and, for a dist encode, the message's atom cache map (`acmp` of erts'
/// `enc_term_int` / `encode_size_struct_int`).
#[derive(Clone, Copy)]
struct Atoms<'a> {
    table: &'a arinsal_term::AtomTable,
    acmp: Option<&'a dist::ErtsAtomCacheMap>,
}

// Port of erts/emulator/beam/external.c:encode_atom_size, OTP-29.1.1.
#[inline(always)]
fn atom_size_in(atoms: Atoms<'_>, atom: Atom, dflags: u64) -> Result<usize, EncodeError> {
    if dflags & DFLAG_ETS_COMPRESSED != 0 {
        return Ok(3 + usize::from(atom.0 >= 1 << 16));
    }
    let entry = atoms.table.entry(atom).ok_or(EncodeError::BadArg)?;
    // Port of external.c (encode_atom_size): the full size is counted and the atom is
    // entered in the cache map (insert_acache_map).
    if let Some(acmp) = atoms.acmp {
        acmp.insert(atom);
    }
    Ok(
        if dflags & DFLAG_UTF8_ATOMS == 0 && entry.latin1_chars >= 0 {
            3 + entry.latin1_chars as usize
        } else if entry.len <= 255 {
            2 + entry.len
        } else {
            3 + entry.len
        },
    )
}

/// One cons of `ENC_ONE_CONS`: returns the head and queues the tail.
// Port of erts/emulator/beam/external.c (encode_one_cons), OTP-29.1.1.
#[inline(always)]
fn encode_one_cons(stack: &mut WStack<'_>, cons: Cons<'_>) -> Result<Term, EncodeError> {
    let len_cnt = stack.pop_word();
    let (head, tail) = cons.pair();
    if is_list_term(tail) {
        stack.push3(len_cnt + 1, ENC_ONE_CONS, tail.word());
    } else {
        let list_lenp = Ep::from_word(stack.pop_word());
        list_lenp.put_int32(u32::try_from(len_cnt).map_err(|_| EncodeError::SystemLimit)?);
        push_term_task(stack, ENC_TERM, tail);
    }
    Ok(head)
}

// Port of erts/emulator/beam/external.c:encode_small_size, OTP-29.1.1.
fn small_size(value: i64) -> usize {
    if (0..256).contains(&value) {
        2
    } else if i32::try_from(value).is_ok() {
        5
    } else {
        let magnitude = value.unsigned_abs();
        big_size((64 - magnitude.leading_zeros() as usize).div_ceil(8))
    }
}

fn big_size(digits: usize) -> usize {
    1 + if digits < 256 { 1 } else { 4 } + 1 + digits
}

fn bignum_size(term: Term) -> Result<usize, EncodeError> {
    term.with_bignum_digits_mut(|digits| {
        let Some(last) = digits.last() else {
            return 0;
        };
        let significant = (64 - last.leading_zeros() as usize).div_ceil(8);
        (digits.len() - 1) * 8 + significant
    })
    .filter(|size| *size > 0)
    .map(big_size)
    .ok_or(EncodeError::BadArg)
}

// Port of erts/emulator/beam/external.c (enc_term_int, SMALL_DEF), OTP-29.1.1.
#[inline(always)]
fn enc_small(n: i64, ep: Ep) -> Ep {
    if (0..256).contains(&n) {
        ep.put(&[97, n as u8])
    } else if let Ok(word) = i32::try_from(n) {
        ep.put_int8(98).put_int32(word as u32)
    } else {
        big_to_bytes(&[n.unsigned_abs()], n < 0, ep)
    }
}

/// The nested `enc_term(acmp, make_small(n), ep, dflags, off_heap)` of funs, which has a
/// `LOCAL_EXT` header of its own.
// Port of erts/emulator/beam/external.c (enc_term_int, FUN_DEF), OTP-29.1.1.
fn enc_term_small(n: i64, ep: Ep, dflags: u64) -> Ep {
    if dflags & DFLAG_LOCAL_EXT == 0 {
        return enc_small(n, ep);
    }
    let lext_hash = ep.put_int8(121);
    let start = lext_hash.add(4);
    let end = enc_small(n, start);
    lext_hash.put_int32(local_term_hash(start.bytes(end.offset_from(start))));
    end
}

fn fun_of<'a>(term: Term) -> Result<FunRef<'a>, EncodeError> {
    // SAFETY: the live source heap retains the fun entry and its environment.
    unsafe { term.fun_ref() }.ok_or(EncodeError::BadArg)
}

fn record_of<'a>(term: Term) -> Result<arinsal_term::RecordRef<'a>, EncodeError> {
    // SAFETY: the live record retains its definition and values.
    unsafe { term.record_ref() }.ok_or(EncodeError::BadArg)
}

/// Leading byte-valued elements of a list and whether the whole list is a string.
// Port of erts/emulator/beam/external.c (is_external_string), OTP-29.1.1.
fn external_string_prefix(mut term: Term, first: Cons<'static>) -> (usize, bool) {
    let mut len = 0usize;
    let mut first = Some(first);
    loop {
        let cell = match first.take() {
            Some(cell) => cell,
            None => match Cons::try_from(term) {
                Ok(cell) => cell,
                Err(_) => return (len, term == Term::NIL),
            },
        };
        // A small integer in 0..=255: the low four tag bits are 1111 and the value is above.
        let head = cell.head().word();
        if head & 15 != 15 || head >> 4 > 255 {
            return (len, false);
        }
        len += 1;
        if len > 0xffff {
            return (len, false);
        }
        term = cell.tail();
    }
}

fn exact_key_cmp(left: Term, right: Term) -> isize {
    // Port of erts/emulator/beam/external.c:3217 (CMP_TERM), OTP-29.1.1.
    cmp_exact(left, right)
}

/// The rare terms of `encode_size_struct_int` (maps, bignums, bitstrings, pids, ports, refs,
/// funs, records), out of line so that the common-term loop stays compact. Returns the size, the
/// extra bytes of nested `LOCAL_EXT` headers and the next object when the term has elements.
// Port of erts/emulator/beam/external.c (encode_size_struct_int), OTP-29.1.1.
#[cold]
#[inline(never)]
fn size_rare(
    kind: TagValDef,
    obj: Term,
    dflags: u64,
    stack: &mut WStack<'_>,
    table: Atoms<'_>,
) -> Result<(usize, usize, Option<Term>), EncodeError> {
    let mut added = 0usize;
    let mut local_headers = 0usize;
    let mut next = None;
    macro_rules! add {
        ($size:expr) => {{
            added = $size;
        }};
    }
    match kind {
        TagValDef::Map => {
            let checked = arinsal_maps::checked_map(obj).map_err(|_| EncodeError::BadArg)?;
            match checked.kind() {
                arinsal_maps::CheckedMapKind::Flatmap(_) => {
                    let size = checked.size();
                    add!(5);
                    if size > 0 {
                        let (kptr, vptr, n) =
                            raw::flatmap_key_value_ptrs(obj).ok_or(EncodeError::BadArg)?;
                        debug_assert_eq!(n, size);
                        // WSTACK_PUSH4(values, TERM_ARRAY_OP(size), keys, TERM_ARRAY_OP(size))
                        stack.push4(
                            vptr as u64,
                            term_array_op(n as u64),
                            kptr as u64,
                            term_array_op(n as u64),
                        );
                    }
                }
                arinsal_maps::CheckedMapKind::Hashmap(_) => {
                    let children =
                        arinsal_term::MapNodeChildren::new(obj).ok_or(EncodeError::BadArg)?;
                    if children.is_head() {
                        add!(5);
                    }
                    push_hashmap_root_tasks(stack, obj, HASHMAP_NODE_OP, None)?;
                }
            }
        }
        TagValDef::Pid | TagValDef::ExternalPid => add!(encode_pid_size(table, obj, dflags)?),
        TagValDef::Port | TagValDef::ExternalPort | TagValDef::Ref | TagValDef::ExternalRef => {
            if dflags & DFLAG_ETS_COMPRESSED != 0 && obj.is_magic_ref() {
                return Ok((1 + MAGIC_REF_BYTES, 0, None));
            }
            // Port of erts/emulator/beam/external.c:5613-5636 (REF_DEF sizing), OTP-29.1.1.
            let internal = is_internal_identity(obj);
            let local = dflags & (DFLAG_LOCAL_EXT | DFLAG_ETS_COMPRESSED) != 0;
            let identity = obj.identity().ok_or(EncodeError::BadArg)?;
            let identity = local_identity(identity, internal, local);
            let node_size = if local && internal {
                1
            } else {
                atom_size_in(
                    table,
                    match identity {
                        Identity::Pid { node, .. }
                        | Identity::Port { node, .. }
                        | Identity::Ref { node, .. } => node,
                    },
                    dflags,
                )?
            };
            let size = match identity {
                Identity::Pid { .. } => unreachable!("pids are sized by encode_pid_size"),
                Identity::Port { .. } => 1 + node_size + 12,
                Identity::Ref { ids, .. } => 1 + 2 + node_size + 4 + 4 * ids.len(),
            };
            add!(size);
        }
        TagValDef::Fun => {
            let fun = fun_of(obj)?;
            match &fun {
                FunRef::Export { entry } => {
                    add!(
                        1 + atom_size_in(table, entry.module(), dflags)?
                            + atom_size_in(table, entry.function(), dflags)?
                            + small_size(i64::from(entry.arity()))
                    );
                    // Port of external.c EXPORT_EXT: the arity is emitted by a nested enc_term.
                    if dflags & DFLAG_LOCAL_EXT != 0 {
                        local_headers += 5;
                    }
                }
                FunRef::Local { entry, .. } => {
                    add!(
                        1 + 4
                            + 1
                            + 16
                            + 4
                            + 4
                            + atom_size_in(table, entry.module, dflags)?
                            + small_size(i64::from(entry.old_index))
                            + small_size(i64::from(entry.old_uniq))
                    );
                    // Port of external.c FUN_DEF: old_index and old_uniq use nested enc_term.
                    if dflags & DFLAG_LOCAL_EXT != 0 {
                        local_headers += 10;
                    }
                    // Port of external.c FUN_DEF: `erts_init_process_id` is the creator pid.
                    added +=
                        encode_pid_size(table, arinsal_term::ptab::erts_init_process_id(), dflags)?;
                    let free = fun.num_free();
                    if free > 1 {
                        let pointer = raw::fun_env_ptr(obj, 1).ok_or(EncodeError::BadArg)?;
                        stack.push2(pointer, term_array_op((free - 1) as u64));
                    }
                    if free != 0 {
                        next = Some(term_at_pointer(
                            raw::fun_env_ptr(obj, 0).ok_or(EncodeError::BadArg)?,
                        ));
                    }
                }
            }
        }
        TagValDef::Record => {
            let record = record_of(obj)?;
            let mut size = 1
                + 4
                + 1
                + atom_size_in(table, record.module(), dflags)?
                + atom_size_in(table, record.name(), dflags)?;
            for index in 0..record.len() {
                let sorted = record.sorted_index(index).ok_or(EncodeError::BadArg)?;
                size = size
                    .checked_add(atom_size_in(
                        table,
                        record.key(sorted).ok_or(EncodeError::BadArg)?,
                        dflags,
                    )?)
                    .ok_or(EncodeError::SystemLimit)?;
            }
            add!(size);
            let values = record.len();
            if values > 1 {
                let pointer = raw::record_value_ptr(obj, 1).ok_or(EncodeError::BadArg)?;
                stack.push2(pointer, term_array_op((values - 1) as u64));
            }
            if values != 0 {
                next = Some(term_at_pointer(
                    raw::record_value_ptr(obj, 0).ok_or(EncodeError::BadArg)?,
                ));
            }
        }
        _ => return Err(EncodeError::BadArg),
    }
    Ok((added, local_headers, next))
}

/// The rare terms of `enc_term_int` (maps, pids, ports, refs, funs, records), out of line so
/// that the common-term loop stays compact.
// Port of erts/emulator/beam/external.c (enc_term_int), OTP-29.1.1.
#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn enc_rare(
    kind: TagValDef,
    term: Term,
    mut ep: Ep,
    stack: &mut WStack<'_>,
    dflags: u64,
    table: Atoms<'_>,
    cold: &mut Option<Box<EncodeCold>>,
) -> Result<Ep, EncodeError> {
    match kind {
        TagValDef::Map => {
            let checked = arinsal_maps::checked_map(term).map_err(|_| EncodeError::BadArg)?;
            match checked.kind() {
                arinsal_maps::CheckedMapKind::Flatmap(_) => {
                    let len = checked.size();
                    ep = ep.put_int8(116);
                    ep = ep.put_int32(u32::try_from(len).map_err(|_| EncodeError::SystemLimit)?);
                    if len > 0 && dflags & DFLAG_DETERMINISTIC != 0 {
                        let pairs = arinsal_maps::term_to_binary_pairs(term)
                            .map_err(|_| EncodeError::BadArg)?;
                        cold.get_or_insert_with(Default::default).map_sort =
                            Some(Box::new(MapSort::new(pairs)));
                        stack.push2(ENC_START_SORTING_MAP, Term::NON_VALUE.word());
                    } else if len > 0 {
                        let (kptr, vptr, n) =
                            raw::flatmap_key_value_ptrs(term).ok_or(EncodeError::BadArg)?;
                        debug_assert_eq!(n, len);
                        // WSTACK_PUSH4(s, kptr, vptr, ENC_MAP_PAIR, size)
                        push_flatmap_task(stack, kptr as u64, vptr as u64, n as u64);
                    }
                }
                arinsal_maps::CheckedMapKind::Hashmap(_) => {
                    let children =
                        arinsal_term::MapNodeChildren::new(term).ok_or(EncodeError::BadArg)?;
                    if children.is_head() {
                        let len = checked.size();
                        ep = ep.put_int8(116);
                        ep =
                            ep.put_int32(u32::try_from(len).map_err(|_| EncodeError::SystemLimit)?);
                        if len > 0 && dflags & DFLAG_DETERMINISTIC != 0 {
                            let pairs = arinsal_maps::term_to_binary_pairs(term)
                                .map_err(|_| EncodeError::BadArg)?;
                            cold.get_or_insert_with(Default::default).map_sort =
                                Some(Box::new(MapSort::new(pairs)));
                            stack.push2(ENC_START_SORTING_MAP, Term::NON_VALUE.word());
                        } else {
                            push_hashmap_root_tasks(stack, term, ENC_HASHMAP_NODE, Some(ENC_TERM))?;
                        }
                    } else {
                        push_hashmap_root_tasks(stack, term, ENC_HASHMAP_NODE, Some(ENC_TERM))?;
                    }
                }
            }
        }
        TagValDef::Pid | TagValDef::ExternalPid => ep = enc_pid(table, term, ep, dflags)?,
        TagValDef::Port | TagValDef::ExternalPort | TagValDef::Ref | TagValDef::ExternalRef => {
            let internal = is_internal_identity(term);
            let local = dflags & DFLAG_LOCAL_EXT != 0;
            let identity =
                local_identity(term.identity().ok_or(EncodeError::BadArg)?, internal, local);
            match identity {
                Identity::Pid { .. } => unreachable!("pids are written by enc_pid"),
                Identity::Port { node, creation, id } => {
                    ep = ep.put_int8(120);
                    ep = enc_node(table, node, ep, internal, dflags)?;
                    ep = ep.put_int64(id);
                    ep = ep.put_int32(local_creation(creation, internal, dflags));
                }
                Identity::Ref {
                    node,
                    creation,
                    ids,
                } => {
                    // Port of erts/emulator/beam/external.c (enc_term, reference
                    // case), OTP-29.1.1: the numbers leave the term.
                    term.save_magic_ref();
                    ep = ep.put_int8(90);
                    ep = ep.put_int16(ids.len() as u16);
                    ep = enc_node(table, node, ep, internal, dflags)?;
                    ep = ep.put_int32(local_creation(creation, internal, dflags));
                    for id in ids {
                        ep = ep.put_int32(id);
                    }
                }
            }
        }
        TagValDef::Fun => match fun_of(term)? {
            FunRef::Export { entry } => {
                ep = ep.put_int8(113);
                ep = enc_atom(table, entry.module(), ep, dflags)?;
                ep = enc_atom(table, entry.function(), ep, dflags)?;
                ep = enc_term_small(i64::from(entry.arity()), ep, dflags);
            }
            FunRef::Local { entry, free_vars } => {
                ep = ep.put_int8(112);
                stack.push2(ENC_PATCH_FUN_SIZE, ep.word());
                ep = ep.add(4);
                ep = ep.put_int8(entry.arity);
                ep = ep.put(&entry.uniq);
                ep = ep.put_int32(entry.index);
                ep = ep.put_int32(free_vars.len() as u32);
                ep = enc_atom(table, entry.module, ep, dflags)?;
                ep = enc_term_small(i64::from(entry.old_index), ep, dflags);
                ep = enc_term_small(i64::from(entry.old_uniq), ep, dflags);
                ep = enc_pid(
                    table,
                    arinsal_term::ptab::erts_init_process_id(),
                    ep,
                    dflags,
                )?;
                let view = fun_of(term)?;
                for i in (0..view.num_free()).rev() {
                    push_term_task(stack, ENC_TERM, view.free(i).ok_or(EncodeError::BadArg)?);
                }
            }
        },
        TagValDef::Record => {
            // Port of erts/emulator/beam/external.c:4010-4031, OTP-29.1.1.
            let record = record_of(term)?;
            ep = ep.put_int8(67);
            ep = ep.put_int32(record.len() as u32);
            ep = ep.put_int8(u8::from(record.is_exported()));
            ep = enc_atom(table, record.module(), ep, dflags)?;
            ep = enc_atom(table, record.name(), ep, dflags)?;
            for i in 0..record.len() {
                let sorted = record.sorted_index(i).ok_or(EncodeError::BadArg)?;
                ep = enc_atom(
                    table,
                    record.key(sorted).ok_or(EncodeError::BadArg)?,
                    ep,
                    dflags,
                )?;
            }
            for i in (0..record.len()).rev() {
                let sorted = record.sorted_index(i).ok_or(EncodeError::BadArg)?;
                push_term_task(
                    stack,
                    ENC_TERM,
                    record.value(sorted).ok_or(EncodeError::BadArg)?,
                );
            }
        }
        _ => return Err(EncodeError::BadArg),
    }
    Ok(ep)
}

/// `DECLARE_WSTACK` of the encoder passes (`DEF_WSTACK_SIZE`).
type WStack<'a> = WordStack<'a, DEF_WSTACK_SIZE>;

// Port of LIST_TAIL_OP / HASHMAP_NODE_OP / TERM_ARRAY_OP(N) in
// erts/emulator/beam/external.c (encode_size_struct_int), OTP-29.1.1.
const LIST_TAIL_OP: u64 = 0;
const HASHMAP_NODE_OP: u64 = 1 << 2;
const fn term_array_op(n: u64) -> u64 {
    n << 6
}

/// `ERL_ONHEAP_BITS_LIMIT` (erl_bits.h).
const ERL_ONHEAP_BITS_LIMIT: usize = 64 * 8;
/// Bytes (bits, in `ENC_BIN_COPY`) copied per yield count.
const TERM_TO_BINARY_MEMCPY_FACTOR: i64 = 8;
/// `MAX_SYSIOVEC_IOVLEN` (erl_io_queue.h): the largest `iov_len` of one I/O vector element.
pub(crate) const MAX_SYSIOVEC_IOVLEN: usize = 1 << 31;

// Port of ENC_* in erts/emulator/beam/external.c:3200-3209, OTP-29.1.1.
const ENC_TERM: u64 = 0;
const ENC_ONE_CONS: u64 = 1;
const ENC_PATCH_FUN_SIZE: u64 = 2;
const ENC_BIN_COPY: u64 = 3;
const ENC_MAP_PAIR: u64 = 4;
const ENC_HASHMAP_NODE: u64 = 5;
const ENC_START_SORTING_MAP: u64 = 7;
const ENC_LAST_ARRAY_ELEMENT: u64 = 10;

/// `signed_val(x)` of a small.
#[inline(always)]
fn signed_val(term: Term) -> i64 {
    (term.word() as i64) >> 4
}

/// `atom_val(x)`.
#[inline(always)]
fn atom_val(term: Term) -> Atom {
    Atom((term.word() >> 6) as u32)
}

/// A budget as the `Sint` yield count of the passes.
#[inline(always)]
fn sint_reds(budget: usize) -> i64 {
    i64::try_from(budget).unwrap_or(i64::MAX)
}

/// The counts a pass used of `budget` when it left `reds`.
#[inline(always)]
fn reds_used(budget: usize, reds: i64) -> usize {
    sint_reds(budget).saturating_sub(reds) as usize
}

#[inline(always)]
fn is_list_term(term: Term) -> bool {
    term.word() & 3 == 1
}

// Port of WSTACK_PUSH2(s, ENC_TERM, obj) in erts/emulator/beam/external.c, OTP-29.1.1.
#[inline(always)]
fn push_term_task(stack: &mut WStack<'_>, command: u64, term: Term) {
    stack.push2(command, term.word());
}

// Port of WSTACK_PUSH2(s, ENC_LAST_ARRAY_ELEMENT+i-1, ptr), OTP-29.1.1.
#[inline(always)]
fn push_tuple_pointer_task(stack: &mut WStack<'_>, command: u64, pointer: u64) {
    stack.push2(command, pointer);
}

// Port of WSTACK_PUSH4(s, kptr, vptr, ENC_MAP_PAIR, size), OTP-29.1.1.
#[inline(always)]
fn push_flatmap_task(stack: &mut WStack<'_>, kptr: u64, vptr: u64, remaining: u64) {
    stack.push4(kptr, vptr, ENC_MAP_PAIR, remaining);
}

// Port of the `WSTACK_PUSH` / `WSTACK_PUSH2` calls that push a node, OTP-29.1.1.
#[inline(always)]
fn push_task(stack: &mut WStack<'_>, command: Option<u64>, term: Term) {
    match command {
        // Size-pass HASHMAP_NODE_OP is header-tagged: WSTACK_PUSH2(node, HASHMAP_NODE_OP).
        Some(HASHMAP_NODE_OP) => stack.push2(term.word(), HASHMAP_NODE_OP),
        Some(command) => stack.push2(command, term.word()),
        None => stack.push(term.word()),
    }
}

// Port of the saved integer WSTACK words in erts/emulator/beam/external.c (enc_term_int).
#[inline(always)]
fn pop_stack_small(stack: &mut WStack<'_>) -> usize {
    usize::try_from(stack.pop_word()).expect("WSTACK integer fits usize")
}

// Port of WSTACK_PUSH2(s, ptr, TERM_ARRAY_OP(remaining)), OTP-29.1.1.
#[inline(always)]
fn push_size_tuple_array(stack: &mut WStack<'_>, pointer: u64, remaining: usize) {
    stack.push2(pointer, term_array_op(remaining as u64));
}

/// Pop the next object of the size pass, resolving the operation words.
// Port of the pop section of erts/emulator/beam/external.c (encode_size_struct_int),
// OTP-29.1.1.
#[inline(always)]
fn size_pop(stack: &mut WStack<'_>) -> Result<Option<Term>, EncodeError> {
    if stack.is_empty() {
        return Ok(None);
    }
    let obj = stack.pop_word();
    if obj & 3 != 0 {
        return Ok(Some(term_from_bits(obj)));
    }
    match obj {
        LIST_TAIL_OP => {
            let tail = term_from_bits(stack.pop_word());
            if is_list_term(tail) {
                let (head, rest) = Cons::try_from(tail)
                    .map_err(|_| EncodeError::BadArg)?
                    .pair();
                stack.push2(rest.word(), LIST_TAIL_OP);
                Ok(Some(head))
            } else {
                Ok(Some(tail))
            }
        }
        HASHMAP_NODE_OP => {
            let node = term_from_bits(stack.pop_word());
            Ok(Some(push_hashmap_node_tasks(
                stack,
                node,
                Some(HASHMAP_NODE_OP),
                None,
            )?))
        }
        op if op == term_array_op(1) => Ok(Some(term_at_pointer(stack.pop_word()))),
        op => {
            let remaining = op >> 6;
            let pointer = stack.pop_word();
            stack.push2(pointer + 8, term_array_op(remaining - 1));
            Ok(Some(term_at_pointer(pointer)))
        }
    }
}

// Port of erts/emulator/beam/external.c:5812-5825 (HASHMAP_NODE_OP), OTP-29.1.1.
#[inline(always)]
fn push_hashmap_root_tasks(
    stack: &mut WStack<'_>,
    map: Term,
    node_command: u64,
    term_command: Option<u64>,
) -> Result<(), EncodeError> {
    let children = arinsal_term::MapNodeChildren::new(map).ok_or(EncodeError::BadArg)?;
    for child in children.rev() {
        let command = if matches!(child.classify(), TermKind::List | TermKind::Tuple) {
            Some(node_command)
        } else {
            term_command
        };
        push_task(stack, command, child);
    }
    Ok(())
}

// Port of erts/emulator/beam/external.c:3404-3419 (ENC_HASHMAP_NODE), OTP-29.1.1.
#[inline(always)]
fn push_hashmap_node_tasks(
    stack: &mut WStack<'_>,
    node: Term,
    node_command: Option<u64>,
    value_command: Option<u64>,
) -> Result<Term, EncodeError> {
    if node.classify() == TermKind::List {
        let (key, value) = arinsal_term::hashmap_leaf_pair(node).ok_or(EncodeError::BadArg)?;
        push_task(stack, value_command, value);
        return Ok(key);
    }
    let children = arinsal_term::MapNodeChildren::new(node).ok_or(EncodeError::BadArg)?;
    let mut children = children;
    let last = children.next().ok_or(EncodeError::BadArg)?;
    for child in children.rev() {
        push_task(stack, node_command, child);
    }
    let (key, value) = arinsal_term::hashmap_leaf_pair(last).ok_or(EncodeError::BadArg)?;
    push_task(stack, value_command, value);
    Ok(key)
}

#[inline(always)]
fn push_sorted_map_tasks(stack: &mut WStack<'_>, pairs: Vec<(Term, Term)>) {
    // Port of erts/emulator/beam/external.c:3491-3510 (ENC_PUSH_SORTED_MAP), OTP-29.1.1.
    for (key, value) in pairs.into_iter().rev() {
        push_term_task(stack, ENC_TERM, value);
        push_term_task(stack, ENC_TERM, key);
    }
}

struct MapSort {
    source: Vec<(Term, Term)>,
    destination: Vec<(Term, Term)>,
    width: usize,
    start: usize,
    left: usize,
    middle: usize,
    right: usize,
    output: usize,
}

impl MapSort {
    fn new(source: Vec<(Term, Term)>) -> Self {
        let len = source.len();
        Self {
            source,
            destination: vec![(Term::NIL, Term::NIL); len],
            width: 1,
            start: 0,
            left: 0,
            middle: 0,
            right: 0,
            output: 0,
        }
    }

    fn step(&mut self, budget: usize) -> usize {
        let len = self.source.len();
        let mut consumed = 0;
        while consumed < budget && self.width < len {
            if self.start >= len {
                std::mem::swap(&mut self.source, &mut self.destination);
                self.width = self.width.saturating_mul(2);
                self.start = 0;
                self.left = 0;
                self.middle = 0;
                self.right = 0;
                self.output = 0;
                continue;
            }
            if self.middle == self.start && self.output == self.start {
                self.middle = self.start.saturating_add(self.width).min(len);
                self.right = self
                    .start
                    .saturating_add(self.width.saturating_mul(2))
                    .min(len);
                self.left = self.start;
                self.output = self.start;
            }
            if self.output == self.right {
                self.start = self.right;
                self.middle = self.start;
                continue;
            }
            let right_index = self.middle + self.output - self.left;
            let take_left = self.left < self.middle
                && (right_index >= self.right
                    || exact_key_cmp(self.source[self.left].0, self.source[right_index].0) <= 0);
            let selected = if take_left {
                let pair = self.source[self.left];
                self.left += 1;
                pair
            } else {
                self.source[right_index]
            };
            self.destination[self.output] = selected;
            self.output += 1;
            consumed += 1;
        }
        consumed
    }

    fn is_done(&self) -> bool {
        self.width >= self.source.len()
    }

    fn finish(self) -> Vec<(Term, Term)> {
        self.source
    }
}

/// `TERM_TO_BINARY_LOOP_FACTOR`: bytes of encoding per reduction.
pub const TERM_TO_BINARY_LOOP_FACTOR: usize = 32;
const TERM_TO_BINARY_COMPRESS_CHUNK: usize = 1 << 18;
const CONTEXT_REDS: usize = 4000;

/// What one pass of `erts_term_to_binary_int` produced.
pub enum TtbStep {
    /// The result and the reductions to bump (`BUMP_REDS`).
    Done(Term, usize),
    /// The context ran out of reductions and must be exported.
    Yield,
    /// `THE_NON_VALUE` (SYSTEM_LIMIT or an encode error), with the work done.
    Failed(EncodeError, usize),
}

impl TtbContext {
    /// Releases the resources owned by a context when its stack copy finishes.
    // Port of erts/emulator/beam/external.c (ttb_context_destructor), OTP-29.1.1.
    #[inline(always)]
    fn cleanup(&mut self) {
        match self.state {
            // `TTBSize`: only `s.sc.wstack` can be saved.
            TtbState::Size => self.size.work = SavedWordStack::new(),
            // `TTBEncode`, `TTBCompress`: the result binaries.
            TtbState::Encode(_) | TtbState::Compress(_) => {
                self.release_encode();
            }
        }
        if self.cold.is_some() {
            self.cold = None;
        }
    }

    /// The `TTBEncode` and `TTBCompress` cases of `ttb_context_destructor`.
    #[inline(never)]
    fn release_encode(&mut self) {
        self.state = TtbState::Size;
        self.size.work = SavedWordStack::new();
        self.encode.work = SavedWordStack::new();
    }
}

impl Drop for TtbContext {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// Stack storage for the initial `TTBContext c_buff`; it is initialized at its final address
/// and has no drop glue for the context itself. A context moves out only when erts exports it.
pub struct TtbContextStorage {
    context: std::mem::MaybeUninit<TtbContext>,
    initialized: bool,
}

impl TtbContextStorage {
    /// Initialize the context fields in caller-owned stack storage.
    // Port of erts/emulator/beam/external.c (erts_term_to_binary_int), OTP-29.1.1.
    #[inline(always)]
    pub fn initialize(
        storage: &mut std::mem::MaybeUninit<Self>,
        term: Term,
        options_term: Option<Term>,
        iovec: bool,
    ) -> Result<&mut Self, EncodeError> {
        // The one-argument BIFs pass the constant TERM_TO_BINARY_DFLAGS.
        let (dflags, level) = match options_term {
            None => (TERM_TO_BINARY_DFLAGS, 0),
            Some(opts) => parse_t2b_opts(opts)?,
        };
        Ok(raw::initialize_ttb_storage(
            storage, term, dflags, level, iovec,
        ))
    }

    /// The active context in its original stack or exported magic-binary storage.
    #[inline(always)]
    pub fn context_mut(&mut self) -> &mut TtbContext {
        raw::ttb_context_mut(self)
    }

    /// Transfer the initialized context into its magic binary on the first yield.
    #[inline]
    pub fn take(&mut self) -> TtbContext {
        raw::take_ttb_context(self)
    }

    /// Release resources without running a Rust destructor on the stack context.
    #[inline]
    pub fn cleanup(&mut self) {
        if self.initialized {
            self.context_mut().cleanup();
            self.initialized = false;
        }
    }
}

/// The `for (;;) switch (context->state)` loop of `erts_term_to_binary_int`: runs the passes
/// of the context with `chunk` units of work until the result is built or the work runs out.
// Port of erts/emulator/beam/external.c (erts_term_to_binary_int), OTP-29.1.1.
pub fn erts_term_to_binary_int<H: HeapAlloc>(
    heap: &mut H,
    context: &mut TtbContext,
    chunk: usize,
) -> TtbStep {
    let mut work = 0usize;
    macro_rules! tri {
        ($e:expr) => {
            match $e {
                Ok(value) => value,
                Err(error) => return TtbStep::Failed(error, work),
            }
        };
    }
    let (binary, bump) = loop {
        match &mut context.state {
            TtbState::Size => {
                let (sized, size_work) = tri!(context.step_size(chunk.saturating_sub(work)));
                work += size_work;
                if !sized {
                    return TtbStep::Yield;
                }
                if context.finishes_simple() {
                    // erts_term_to_binary_simple: finish in one go, BUMP_REDS(p, 1).
                    let value = tri!(context.encode_simple_binary(heap));
                    return TtbStep::Done(value, 1);
                }
                let size = tri!(context.output_size().ok_or(EncodeError::SystemLimit));
                // erts_bin_nrml_alloc(size): the encode pass writes into orig_bytes.
                let mut result_bin = RefcBinary::new_uninit(size);
                if let Some(cold) = context.cold.as_deref_mut()
                    && let Some(iov) = cold.iov_size.take()
                {
                    // `vlen >= 0`: fragments, then the T2B_VEC block for the I/O vector.
                    let total_size = size + iov.extra_size;
                    let fragments = (total_size - 1) / usize::MAX + 1;
                    let vlen = iov.vlen as usize + 3 * fragments;
                    let sz = dist::erts_ttb_iov_size(true, vlen, fragments);
                    let data = result_bin
                        .bytes_mut_unique()
                        .expect("private result binary")
                        .as_ptr() as usize;
                    // `ctx->cptr = &result_bin->orig_bytes[0]`.
                    cold.vec = Some(Box::new(T2bVec {
                        block: raw::T2bVecBlock::alloc(sz, vlen),
                        ec: dist::TtbDistEncodeContext::new(0, true, vlen, usize::MAX, data),
                        lext_vlen: 0,
                        lext_hash: None,
                    }));
                }
                context.state = TtbState::Encode(Some(result_bin));
            }
            TtbState::Encode(result) => {
                let mut binary = result.take().expect("TTBEncode owns the result binary");
                let budget = chunk.saturating_sub(work);
                let bytes = binary.bytes_mut_unique().expect("private result binary");
                let (done, encode_work) = tri!(context.step_into(bytes, budget));
                work += encode_work;
                if !done {
                    context.state = TtbState::Encode(Some(binary));
                    return TtbStep::Yield;
                }
                let size = context.encode.written;
                let tmp = binary.bytes().as_ptr() as usize;
                binary.realloc(size);
                let realloc_offset = (binary.bytes().as_ptr() as usize).wrapping_sub(tmp);
                let level = context.level;
                if let Some(vec) = context.cold.as_deref_mut().and_then(|cold| cold.vec.take()) {
                    // return_normal with `ctx->iov`.
                    let bump = work / TERM_TO_BINARY_LOOP_FACTOR;
                    return TtbStep::Done(
                        return_normal_iov(heap, *vec, binary, realloc_offset),
                        bump,
                    );
                }
                if level == 0 || size < 6 {
                    break (binary, work / TERM_TO_BINARY_LOOP_FACTOR);
                }
                let stream = Compress::new(Compression::new(u32::from(level)), true);
                let mut destination = RefcBinary::new_uninit(size);
                destination.bytes_mut_unique().expect("private destination")[0] = 131;
                context.state = TtbState::Compress(TtbCompressContext {
                    stream,
                    source: binary,
                    destination,
                });
            }
            TtbState::Compress(compress) => {
                let encode_reds = work / TERM_TO_BINARY_LOOP_FACTOR;
                let reds_left = (chunk / TERM_TO_BINARY_LOOP_FACTOR).saturating_sub(encode_reds);
                let max = reds_left * TERM_TO_BINARY_COMPRESS_CHUNK / CONTEXT_REDS;
                let TtbCompressContext {
                    stream,
                    source,
                    destination,
                } = compress;
                let input = &source.bytes()[1..];
                let output = destination.bytes_mut_unique().expect("private destination");
                let input_at = stream.total_in() as usize;
                let output_at = 6 + stream.total_out() as usize;
                let mut count = (output.len() - output_at).min(TERM_TO_BINARY_COMPRESS_CHUNK);
                if max < count {
                    count = max + 1;
                }
                let status = stream.compress(
                    &input[input_at..],
                    &mut output[output_at..output_at + count],
                    FlushCompress::Finish,
                );
                let end = 6 + stream.total_out() as usize;
                let compressed = match status {
                    Ok(Status::StreamEnd) => {
                        output[1] = 80;
                        output[2..6].copy_from_slice(&(input.len() as u32).to_be_bytes());
                        true
                    }
                    Ok(Status::Ok) if end < output.len() => return TtbStep::Yield,
                    _ => false,
                };
                let bump =
                    encode_reds + (end - output_at) * CONTEXT_REDS / TERM_TO_BINARY_COMPRESS_CHUNK;
                let TtbState::Compress(TtbCompressContext {
                    stream,
                    source,
                    mut destination,
                }) = std::mem::replace(&mut context.state, TtbState::Size)
                else {
                    unreachable!("TTBCompress owns both binaries");
                };
                drop(stream);
                if compressed {
                    destination.realloc(end);
                    drop(source);
                    break (destination, bump);
                }
                drop(destination);
                break (source, bump);
            }
        }
    };
    let size = binary.len();
    let value = tri!(install_refc_binary(heap, binary, size));
    TtbStep::Done(value, bump)
}

/// The `T2B_VEC` state of a `term_to_iovec` encode: the I/O vector block, its encode context
/// (`s.ec.iov`, `binv`, `termv`, `fragment_eiovs`, `vlen`, `frag_ix`, `cptr`) and the
/// `LOCAL_EXT` hash over the vector (`lext_vlen`, `lext_state.iov_block`).
// Port of erts/emulator/beam/dist.h (TTBEncodeContext), external.c (erts_ttb_iov_init),
// OTP-29.1.1.
struct T2bVec {
    block: raw::T2bVecBlock,
    ec: dist::TtbDistEncodeContext,
    lext_vlen: usize,
    lext_hash: Option<IovBlockHashWalk>,
}

/// The `ctx->iov` branch of `return_normal`: a list with one bitstring per used element,
/// the referenced input bitstrings reused or shrunk, the own elements sub bitstrings of one
/// speculative BinRef to `result_bin`, which is linked only when one of them uses it.
// Port of erts/emulator/beam/external.c (erts_term_to_binary_int, return_normal), OTP-29.1.1.
fn return_normal_iov<H: HeapAlloc>(
    heap: &mut H,
    vec: T2bVec,
    result_bin: RefcBinary,
    realloc_offset: usize,
) -> Term {
    let T2bVec { block, ec, .. } = vec;
    let vlen = ec.vlen();
    let fragments = ec.fragments();
    debug_assert!(vlen >= 3 * fragments);
    let orig = result_bin.bytes().as_ptr() as usize;
    let mut builder = TermBuilder::new(heap);
    builder.iovec_list(
        result_bin,
        (2..vlen).rev().filter_map(|ix| {
            let (base, len, term) = block.slot(ix);
            // An empty slot for a header.
            (base != 0).then(|| {
                if term.is_non_value() {
                    arinsal_term::IovecSegment::Own {
                        offset: base.wrapping_add(realloc_offset) - orig,
                        len,
                    }
                } else {
                    arinsal_term::IovecSegment::Term { term, len }
                }
            })
        }),
        vlen - 2 * fragments,
    )
}

/// Build the heap term of a refc binary that holds a finished encoding of `size` bytes.
fn install_refc_binary<H: HeapAlloc>(
    heap: &mut H,
    binary: RefcBinary,
    size: usize,
) -> Result<Term, EncodeError> {
    TermBuilder::new(heap)
        .refc_binary(binary, size * 8)
        .map_err(|_| EncodeError::SystemLimit)
}

/// `TTBSizeContext`: the state of `encode_size_struct_int` across a yield.
// Port of erts/emulator/beam/external.c (TTBSizeContext), OTP-29.1.1.
struct TtbSizeContext {
    /// The saved work stack (`WSTACK_SAVE`).
    work: SavedWordStack,
    /// The object that was about to be sized when the pass yielded.
    current: Option<Term>,
    /// Size returned by `encode_size_struct_int` before the encoder's final binary resize.
    encoded: usize,
    /// Bytes emitted by `enc_term_int`, including recursively encoded local fun fields.
    output: usize,
    /// Whether the size pass has finished.
    done: bool,
}

/// `TTBEncodeContext`: the state of `enc_term_int` across a yield.
// Port of erts/emulator/beam/external.c (TTBEncodeContext), OTP-29.1.1.
struct TtbEncodeContext {
    /// The saved work stack (`WSTACK_SAVE`).
    work: SavedWordStack,
    current: Option<Term>,
    written: usize,
    direct_started: bool,
}

/// `TTBCompressContext`: the zlib stream of the `TTBCompress` state across a yield.
// Port of erts/emulator/beam/external.c (TTBCompressContext), OTP-29.1.1.
struct TtbCompressContext {
    stream: Compress,
    source: RefcBinary,
    destination: RefcBinary,
}

/// `TTBContext.state` with the members of its union.
enum TtbState {
    /// `TTBSize`: the walk is sizing the term.
    Size,
    /// `TTBEncode` into `s.ec.result_bin`, a refc binary of the sized length.
    Encode(Option<RefcBinary>),
    /// `TTBCompress`: `s.cc.result_bin` (the plain encoding) and `s.cc.destination_bin`.
    Compress(TtbCompressContext),
}

/// `TTBContext`: the state of one `term_to_binary` call, which lives on the caller's stack and
/// is copied into a magic binary only when the call yields.
// Port of erts/emulator/beam/external.c (TTBContext), OTP-29.1.1.
pub struct TtbContext {
    /// `TTBContext.state`.
    state: TtbState,
    dflags: u64,
    /// The zlib level; 0 encodes without compression.
    level: u8,
    size: TtbSizeContext,
    encode: TtbEncodeContext,
    iovec: bool,
    /// State that the plain `term_to_binary` path never touches (`s.cc`, the I/O vector, the
    /// deterministic map sort and the local hash), out of line so that the context stays small.
    cold: Option<Box<EncodeCold>>,
}

/// The rarely used parts of an [`TtbContext`]: the owned output buffer of `step`, the iovec
/// split points, the deterministic map sort, the local-hash walk and the zlib stream.
#[derive(Default)]
struct EncodeCold {
    out: Vec<u8>,
    map_sort: Option<Box<MapSort>>,
    local_hash: Option<BlockHashWalk>,
    /// `s.sc.last_result`, `extra_size`, `vlen` of a `term_to_iovec` size pass (`vlen >= 0`).
    iov_size: Option<dist::TtbIovSize>,
    /// The I/O vector of a `term_to_iovec` encode.
    vec: Option<Box<T2bVec>>,
}

impl TtbContext {
    fn cold(&mut self) -> &mut EncodeCold {
        self.cold.get_or_insert_with(Default::default)
    }

    /// Empty state used after the source term has been fully encoded.
    pub fn completed() -> Self {
        Self {
            state: TtbState::Size,
            dflags: TERM_TO_BINARY_DFLAGS,
            level: 0,
            size: TtbSizeContext {
                work: SavedWordStack::new(),
                current: None,
                encoded: 0,
                output: 0,
                done: true,
            },
            encode: TtbEncodeContext {
                work: SavedWordStack::new(),
                current: None,
                written: 0,
                direct_started: false,
            },
            iovec: false,
            cold: None,
        }
    }

    /// Begin encoding a `term_to_binary/1,2` argument vector.
    #[inline]
    pub fn new(args: &[Term]) -> Result<Self, EncodeError> {
        // Port of erts/emulator/beam/external.c (term_to_binary_1, term_to_iovec_1), OTP-29.1.1:
        // the one-argument BIFs pass the constant TERM_TO_BINARY_DFLAGS; only the two-argument
        // ones run parse_t2b_opts.
        let (dflags, level) = match args.get(1) {
            None => (TERM_TO_BINARY_DFLAGS, 0),
            Some(list) => parse_t2b_opts(*list)?,
        };
        Ok(Self::start(args[0], dflags, level))
    }

    #[inline(always)]
    fn start(term: Term, dflags: u64, level: u8) -> Self {
        let mut encoded_size = 1;
        if dflags & DFLAG_LOCAL_EXT != 0 {
            // Port of erts/emulator/beam/external.c:3305 (encode LOCAL_EXT), OTP-29.1.1.
            encoded_size += 5;
        }
        let output_size = encoded_size;
        Self {
            state: TtbState::Size,
            dflags,
            level,
            size: TtbSizeContext {
                work: SavedWordStack::new(),
                current: Some(term),
                encoded: encoded_size,
                output: output_size,
                done: false,
            },
            encode: TtbEncodeContext {
                work: SavedWordStack::new(),
                current: Some(term),
                written: 0,
                direct_started: false,
            },
            iovec: false,
            cold: None,
        }
    }

    /// Size reported by `encode_size_struct_int` after its pass.
    pub fn encoded_size(&self) -> Option<usize> {
        self.size.done.then_some(self.size.encoded)
    }

    /// Number of bytes emitted by `enc_term_int` after the result binary is resized.
    pub fn output_size(&self) -> Option<usize> {
        self.size.done.then_some(self.size.output)
    }

    /// Whether `erts_term_to_binary_simple` finishes the call: an encoding that fits an
    /// on-heap binary and is not an iovec.
    // Port of erts/emulator/beam/external.c (TTBSize, simple path), OTP-29.1.1.
    pub fn finishes_simple(&self) -> bool {
        !(self.iovec && self.level == 0) && self.size.encoded <= 64
    }

    /// Advance the size pass used before result allocation.
    pub fn step_size(&mut self, budget: usize) -> Result<(bool, usize), EncodeError> {
        self.step_size_acmp(None, None, budget)
    }

    /// The size pass with the dist atom cache map, which collects the atoms of the term
    /// (`encode_size_struct_int(ctx, acmp, ...)`).
    fn step_size_acmp(
        &mut self,
        acmp: Option<&dist::ErtsAtomCacheMap>,
        iov: Option<&mut dist::TtbIovSize>,
        budget: usize,
    ) -> Result<(bool, usize), EncodeError> {
        if self.size.done {
            return Ok((true, 0));
        }
        let iov = match iov {
            None if self.iovec => {
                // `s.sc.vlen = iovec ? 0 : -1` of a term_to_iovec size pass.
                let cold = self.cold.get_or_insert_with(Default::default);
                Some(cold.iov_size.get_or_insert(dist::TtbIovSize {
                    last_result: 0,
                    extra_size: 0,
                    vlen: 0,
                }))
            }
            iov => iov,
        };
        Self::size_walk(&mut self.size, self.dflags, acmp, iov, budget)
    }

    #[inline(always)]
    fn size_walk(
        size: &mut TtbSizeContext,
        dflags: u64,
        acmp: Option<&dist::ErtsAtomCacheMap>,
        mut iov: Option<&mut dist::TtbIovSize>,
        budget: usize,
    ) -> Result<(bool, usize), EncodeError> {
        let pass = encode_size_struct_int(
            Some(&mut *size),
            dflags,
            None,
            acmp,
            iov.as_deref_mut(),
            0,
            sint_reds(budget),
        )?;
        size.done = pass.done;
        if pass.done
            && let Some(iov) = iov
        {
            // The bytes after the last referenced binary are more elements of the vector.
            // Port of erts/emulator/beam/external.c (encode_size_struct_int: `if (vlen >= 0)
            // { csz = result - ctx->last_result; if (csz) vlen += csz/MAX_SYSIOVEC_IOVLEN + 1;
            // }`), OTP-29.1.1.
            let csz = size.output - iov.last_result;
            if csz != 0 {
                iov.vlen += (csz / MAX_SYSIOVEC_IOVLEN + 1) as isize;
            }
        }
        Ok((pass.done, reds_used(budget, pass.reds)))
    }

    /// Encode at most `budget` pending terms into the owned byte buffer.
    pub fn step(&mut self, budget: usize) -> Result<(bool, usize), EncodeError> {
        let (sized, size_work) = self.step_size(budget)?;
        if !sized {
            return Ok((false, budget));
        }
        let mut output = std::mem::take(&mut self.cold().out);
        output.resize(self.size.output, 0);
        let (done, work) = self.encode_into(&mut output, budget, size_work)?;
        if done {
            output.truncate(self.encode.written);
        }
        self.cold().out = output;
        Ok((done, work))
    }

    /// `enc_term_int(&context->s.ec, NULL, Term, bytes+1, ...)` of the `TTBEncode` state, with
    /// the version magic and the `LOCAL_EXT` header in front. `output` holds the sized length
    /// and stays at one address until the pass is done.
    fn encode_into(
        &mut self,
        output: &mut [u8],
        budget: usize,
        size_work: usize,
    ) -> Result<(bool, usize), EncodeError> {
        let data = output.as_ptr() as usize..output.as_ptr() as usize + output.len();
        let base = Ep::new(output, 0);
        // `use_iov = !!ctx->iov`: the I/O vector of a term_to_iovec encode.
        let mut vec = self.cold.as_deref_mut().and_then(|cold| cold.vec.take());
        if !self.encode.direct_started {
            let ep = enc_header(base, self.dflags);
            self.encode.written = ep.offset_from(base);
            self.encode.direct_started = true;
            if self.dflags & DFLAG_LOCAL_EXT != 0
                && let Some(vec) = vec.as_deref_mut()
            {
                vec.ec
                    .store_in_vec(&mut vec.block.meta(data.clone()), self.encode.written, None);
                // The current vlen is where the hash starts.
                vec.lext_vlen = vec.ec.vlen();
            }
        }
        let ep = base.add(self.encode.written);
        let mut sink = vec.as_deref_mut().map(|vec| dist::DistIovSink {
            ctx: &mut vec.ec,
            meta: vec.block.meta(data.clone()),
        });
        let pass = enc_term_int(
            Some(&mut self.encode),
            None,
            None,
            base,
            ep,
            self.dflags,
            sink.as_mut(),
            None,
            &mut self.cold,
            sint_reds(budget) - sint_reds(size_work),
        )?;
        self.encode.written = pass.ep.offset_from(base);
        if pass.done && self.encode.written > self.size.output {
            return Err(EncodeError::SystemLimit);
        }
        if let Some(mut vec) = vec {
            if pass.done {
                vec.ec
                    .store_in_vec(&mut vec.block.meta(data), self.encode.written, None);
            }
            self.cold().vec = Some(vec);
        }
        Ok((pass.done, reds_used(budget, pass.reds)))
    }

    /// Encode into the already allocated final binary, retaining the cursor across traps.
    pub fn step_into(
        &mut self,
        output: &mut [u8],
        budget: usize,
    ) -> Result<(bool, usize), EncodeError> {
        let (sized, size_work) = self.step_size(budget)?;
        if !sized {
            return Ok((false, budget));
        }
        if output.len() != self.size.output {
            return Err(EncodeError::SystemLimit);
        }
        let (mut done, used) = self.encode_into(output, budget, size_work)?;
        if done
            && self.dflags & DFLAG_LOCAL_EXT != 0
            && let Some(vec) = self
                .cold
                .as_deref_mut()
                .and_then(|cold| cold.vec.as_deref_mut())
        {
            // Port of erts/emulator/beam/external.c (enc_term_int, use_iov:
            // erts_iov_block_hash_init over iov[lext_vlen..vlen], continue_make_lext_hash_iov),
            // OTP-29.1.1.
            let T2bVec {
                block,
                ec,
                lext_vlen,
                lext_hash,
            } = vec;
            let walk = lext_hash.get_or_insert_with(|| IovBlockHashWalk::local(*lext_vlen));
            // Do 128 bytes per reduction...
            let remaining_work = budget.saturating_sub(used);
            let hash_budget = (remaining_work / 32).saturating_mul(128);
            let (hash_done, hash_work) = walk.step(block, ec.vlen(), output, hash_budget);
            let consumed = (hash_work / 128).saturating_mul(32);
            if let Some(hash) = hash_done {
                output[2..6].copy_from_slice(&hash.to_be_bytes());
            } else {
                done = false;
            }
            return Ok((done, used.saturating_add(consumed)));
        }
        if done && self.dflags & DFLAG_LOCAL_EXT != 0 {
            let body = &output[6..self.encode.written];
            let hash_walk = self
                .cold()
                .local_hash
                .get_or_insert_with(|| BlockHashWalk::local(body.len()));
            // Do 128 bytes per reduction...
            let remaining_work = budget.saturating_sub(used);
            let hash_budget = (remaining_work / 32).saturating_mul(128);
            let (hash_done, hash_work) = hash_walk.step(body, hash_budget);
            let consumed = (hash_work / 128).saturating_mul(32);
            if hash_done {
                let hash = hash_walk.hash().ok_or(EncodeError::SystemLimit)?;
                output[2..6].copy_from_slice(&hash.to_be_bytes());
            } else {
                done = false;
            }
            return Ok((done, used.saturating_add(consumed)));
        }
        Ok((done, used))
    }

    /// Encode a simple result directly into its final binary, using erts' stack buffer only
    /// for the compression source on the compressed simple path.
    // Port of erts/emulator/beam/external.c:2250-2319 (`erts_term_to_binary_simple`), OTP-29.1.1.
    pub fn encode_simple_binary<H: HeapAlloc>(
        &mut self,
        heap: &mut H,
    ) -> Result<Term, EncodeError> {
        let size = self.output_size().ok_or(EncodeError::SystemLimit)?;
        if size > 64 || !self.finishes_simple() {
            return Err(EncodeError::BadArg);
        }
        let term = self.encode.current.take().ok_or(EncodeError::SystemLimit)?;
        let mut builder = TermBuilder::new(heap);
        if self.level > 0 {
            let level = self.level;
            let mut plain = [0; 64];
            let written = self.encode_simple_into(term, &mut plain[..size])?;
            let result = builder.binary_from_fn_with_len(size, |destination| {
                if written >= 6 {
                    let mut compressor = Compress::new(Compression::new(level as u32), true);
                    let status = compressor
                        .compress(
                            &plain[1..written],
                            &mut destination[6..],
                            FlushCompress::Finish,
                        )
                        .map_err(|_| arinsal_term::TermError::SystemLimit)?;
                    let compressed_len = usize::try_from(compressor.total_out())
                        .map_err(|_| arinsal_term::TermError::SystemLimit)?;
                    if status == Status::StreamEnd && compressed_len + 6 <= written {
                        destination[0] = 131;
                        destination[1] = 80;
                        destination[2..6].copy_from_slice(&((written - 1) as u32).to_be_bytes());
                        return Ok(compressed_len + 6);
                    }
                }
                destination[..written].copy_from_slice(&plain[..written]);
                Ok(written)
            });
            return result.map_err(|_| EncodeError::SystemLimit);
        }
        let mut encode_error = None;
        let result = builder.binary_from_fn_with_len(size, |destination| {
            self.encode_simple_into(term, destination).map_err(|error| {
                encode_error = Some(error);
                match error {
                    EncodeError::BadArg => arinsal_term::TermError::BadArg,
                    EncodeError::SystemLimit => arinsal_term::TermError::SystemLimit,
                }
            })
        });
        if let Some(error) = encode_error {
            return Err(error);
        }
        result.map_err(|_| EncodeError::SystemLimit)
    }

    fn encode_simple_into(&mut self, term: Term, output: &mut [u8]) -> Result<usize, EncodeError> {
        let base = Ep::new(output, 0);
        let pass = enc_term_int(
            None,
            None,
            Some(term),
            base,
            enc_header(base, self.dflags),
            self.dflags,
            None,
            None,
            &mut self.cold,
            i64::MAX,
        )?;
        let written = pass.ep.offset_from(base);
        if !pass.done || written > output.len() {
            return Err(EncodeError::SystemLimit);
        }
        if self.dflags & DFLAG_LOCAL_EXT != 0 {
            let hash = local_term_hash(&output[6..written]);
            output[2..6].copy_from_slice(&hash.to_be_bytes());
        }
        Ok(written)
    }

    /// Finish compression and return the serialized byte vector.
    pub fn finish_binary(self) -> Result<Vec<u8>, EncodeError> {
        self.finish_binary_buffer().map(SmallVec::into_vec)
    }

    /// Finish as an inline buffer when the ETF output is small.
    pub fn finish_binary_buffer(mut self) -> Result<SmallVec<[u8; 64]>, EncodeError> {
        self.patch_local_hash();
        if self.level > 0 {
            return encode_bytes(self.take_out(), self.level).map(SmallVec::from_vec);
        }
        Ok(SmallVec::from_vec(self.take_out()))
    }

    fn take_out(&mut self) -> Vec<u8> {
        self.cold.take().map(|cold| cold.out).unwrap_or_default()
    }

    fn patch_local_hash(&mut self) {
        if self.dflags & DFLAG_LOCAL_EXT != 0 {
            let out = &mut self.cold().out;
            let hash = local_term_hash(&out[6..]);
            out[2..6].copy_from_slice(&hash.to_be_bytes());
        }
    }
}

/// Encode one term with the default `term_to_binary/1` options without running its BIF body.
///
/// Port of erts/emulator/beam/external.c:3305 (`erts_term_to_binary`), OTP-29.1.1.
pub fn encode_term_to_binary(term: Term) -> Result<Vec<u8>, EncodeError> {
    let mut walk = TtbContext::new(&[term])?;
    walk.step(usize::MAX)?;
    walk.finish_binary()
}

// Port of erts/emulator/beam/external.c:3244 (enc_term, local pid/port/ref identity), OTP-29.1.1.
fn local_identity(identity: Identity, internal: bool, local: bool) -> Identity {
    if !internal || local {
        return identity;
    }
    // `internal_pid_node_name`: `erts_this_node` is read without any lock.
    let (local_node, local_creation) = arinsal_term::this_node();
    match identity {
        Identity::Pid {
            node,
            creation: 0,
            index,
            serial,
        } if node == atoms::NONAME => Identity::Pid {
            node: local_node,
            creation: local_creation,
            index,
            serial,
        },
        Identity::Port {
            node,
            creation: 0,
            id,
        } if node == atoms::NONAME => Identity::Port {
            node: local_node,
            creation: local_creation,
            id,
        },
        Identity::Ref {
            node,
            creation: 0,
            ids,
        } if node == atoms::NONAME => Identity::Ref {
            node: local_node,
            creation: local_creation,
            ids,
        },
        other => other,
    }
}

// Port of is_internal_pid/is_internal_port/is_internal_ref in
// erts/emulator/beam/external.c (enc_term_int), OTP-29.1.1.
fn is_internal_identity(term: Term) -> bool {
    match term.classify() {
        TermKind::Pid => term.as_pid().is_some(),
        TermKind::Port => term.as_port().is_some(),
        TermKind::Ref => term.local_ref_numbers().is_some() || term.is_magic_ref(),
        _ => false,
    }
}

/// `enc_pid`: `enc_internal_pid` / `enc_external_pid`.
// Port of erts/emulator/beam/external.c (enc_pid, enc_internal_pid, enc_external_pid), OTP-29.1.1.
fn enc_pid(table: Atoms<'_>, pid: Term, ep: Ep, dflags: u64) -> Result<Ep, EncodeError> {
    let internal = is_internal_identity(pid);
    let local = dflags & DFLAG_LOCAL_EXT != 0;
    let Identity::Pid {
        node,
        creation,
        index,
        serial,
    } = local_identity(pid.identity().ok_or(EncodeError::BadArg)?, internal, local)
    else {
        return Err(EncodeError::BadArg);
    };
    let ep = ep.put_int8(88);
    // Port of erts/emulator/beam/external.c:3651 (local pid node), OTP-29.1.1.
    let ep = enc_node(table, node, ep, internal, dflags)?;
    let ep = ep.put_int32(index);
    let ep = ep.put_int32(serial);
    Ok(ep.put_int32(local_creation(creation, internal, dflags)))
}

/// `encode_pid_size`: `encode_internal_pid_size` / `encode_external_pid_size`.
// Port of erts/emulator/beam/external.c (encode_pid_size), OTP-29.1.1.
fn encode_pid_size(table: Atoms<'_>, pid: Term, dflags: u64) -> Result<usize, EncodeError> {
    let internal = is_internal_identity(pid);
    let local = dflags & (DFLAG_LOCAL_EXT | DFLAG_ETS_COMPRESSED) != 0;
    let Identity::Pid { node, .. } =
        local_identity(pid.identity().ok_or(EncodeError::BadArg)?, internal, local)
    else {
        return Err(EncodeError::BadArg);
    };
    let node_size = if local && internal {
        1
    } else {
        atom_size_in(table, node, dflags)?
    };
    Ok(1 + node_size + 12)
}

/// `VERSION_MAGIC`, then `LOCAL_EXT` with room for its hash.
// Port of erts/emulator/beam/external.c (erts_term_to_binary_int, enc_term_int), OTP-29.1.1.
#[inline(always)]
fn enc_header(ep: Ep, dflags: u64) -> Ep {
    let ep = ep.put_int8(131);
    if dflags & DFLAG_LOCAL_EXT != 0 {
        ep.put_int8(121).add(4)
    } else {
        ep
    }
}

// Port of erts/emulator/beam/external.c:2974-3019, 3651, 3686, OTP-29.1.1.
fn enc_node(
    atoms: Atoms<'_>,
    node: arinsal_term::Atom,
    ep: Ep,
    internal: bool,
    dflags: u64,
) -> Result<Ep, EncodeError> {
    if dflags & (DFLAG_LOCAL_EXT | DFLAG_ETS_COMPRESSED) != 0 && internal {
        Ok(ep.put_int8(106))
    } else {
        enc_atom(atoms, node, ep, dflags)
    }
}

// Port of erts/emulator/beam/external.c:2978-3019, 3651, 3686, OTP-29.1.1.
fn local_creation(creation: u32, internal: bool, dflags: u64) -> u32 {
    if dflags & (DFLAG_LOCAL_EXT | DFLAG_ETS_COMPRESSED) != 0 && internal {
        0
    } else {
        creation
    }
}

fn encode_bytes(plain: Vec<u8>, level: u8) -> Result<Vec<u8>, EncodeError> {
    if level > 0 {
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), Compression::new(level as u32));
        z.write_all(&plain[1..])
            .map_err(|_| EncodeError::SystemLimit)?;
        let bytes = z.finish().map_err(|_| EncodeError::SystemLimit)?;
        // Port of erts/emulator/beam/external.c:2276-2300, OTP-29.1.1.
        if bytes.len() + 5 < plain.len() {
            let mut compressed = vec![131, 80];
            compressed.extend_from_slice(&((plain.len() - 1) as u32).to_be_bytes());
            compressed.extend_from_slice(&bytes);
            return Ok(compressed);
        }
    }
    Ok(plain)
}

/// `encode_size_struct_int`: size the term with `r` yield counts, a loop over a frame-local
/// work stack; on running out of counts only the stack, the pending object and the size so far
/// are saved into the context. Returns whether the pass finished.
// Port of erts/emulator/beam/external.c (encode_size_struct_int), OTP-29.1.1.
struct SizePass {
    done: bool,
    /// `*reds`.
    reds: i64,
    /// `*res`.
    result: usize,
}

#[inline(always)]
fn encode_size_struct_int(
    mut ctx: Option<&mut TtbSizeContext>,
    dflags: u64,
    initial_term: Option<Term>,
    acmp: Option<&dist::ErtsAtomCacheMap>,
    mut iov: Option<&mut dist::TtbIovSize>,
    mut result: usize,
    mut r: i64,
) -> Result<SizePass, EncodeError> {
    let mut default = WStackDefault::new();
    let mut stack = WStack::declare(&mut default);
    let table = Atoms {
        table: global_atoms(),
        acmp,
    };
    // The nested LOCAL_EXT headers of funs, which erts does not size.
    let mut local_headers;
    let mut obj;
    match ctx.as_deref_mut() {
        Some(context) => {
            // Port of erts/emulator/beam/external.c:5593 (encode_size_struct_int), OTP-29.1.1.
            stack.change_allocator(ErtsAlcType::SAVED_ESTACK);
            stack.restore(&mut context.work);
            result = context.encoded;
            local_headers = context.output - context.encoded;
            obj = context.current.take().unwrap_or(Term::NON_VALUE);
        }
        None => {
            if dflags & DFLAG_LOCAL_EXT != 0 {
                result += 5;
            }
            local_headers = 0;
            obj = initial_term.unwrap_or(Term::NON_VALUE);
        }
    }
    loop {
        if let Some(context) = ctx.as_deref_mut() {
            r -= 1;
            if r <= 0 {
                context.current = Some(obj);
                context.encoded = result;
                context.output = result + local_headers;
                stack.save(&mut context.work);
                return Ok(SizePass {
                    done: false,
                    reds: 0,
                    result,
                });
            }
        }
        match tag_val_def(obj) {
            TagValDef::Nil => result += 1,
            TagValDef::Atom => result += atom_size_in(table, atom_val(obj), dflags)?,
            TagValDef::Small => result += small_size(signed_val(obj)),
            TagValDef::Big => result += bignum_size(obj)?,
            TagValDef::List => {
                let Some(cons) = Cons::list_val(obj) else {
                    unreachable!("list tag")
                };
                let (len, is_string) = external_string_prefix(obj, cons);
                r -= (len / 2) as i64;
                if is_string {
                    result += len + 2 + 1;
                } else {
                    result += 5;
                    let (head, rest) = cons.pair();
                    stack.push2(rest.word(), LIST_TAIL_OP);
                    obj = head;
                    continue;
                }
            }
            TagValDef::Tuple => {
                let tuple = Tuple::try_from(obj).map_err(|_| EncodeError::BadArg)?;
                let arity = tuple.arity();
                result += if arity <= 0xff { 2 } else { 5 };
                if arity > 1 {
                    let pointer = tuple.element_pointer(1).ok_or(EncodeError::BadArg)?;
                    push_size_tuple_array(&mut stack, pointer, arity - 1);
                }
                if let Some(first) = tuple.get(0) {
                    obj = first;
                    continue;
                }
            }
            TagValDef::Float => {
                result += if dflags & DFLAG_NEW_FLOATS == 0 {
                    32
                } else {
                    9
                };
            }
            TagValDef::Bitstring => {
                // Port of erts/emulator/beam/external.c (encode_size_struct_int,
                // BITSTRING_DEF), OTP-29.1.1.
                let pinned = erts_pin_bitstring(obj);
                let PinnedBitstring { size, off_heap, .. } = pinned;
                let wire_size = size.div_ceil(8);
                if wire_size >= u32::MAX as usize {
                    return Err(EncodeError::SystemLimit);
                }
                if dflags & DFLAG_ETS_COMPRESSED != 0 && off_heap {
                    result += 1 + BIN_REF_BYTES;
                    if raw::ets_bitstring_internal_tag(obj, pinned) == BITSTRING_INTERNAL_REF {
                        result += SUB_BITS_BYTES;
                    }
                } else {
                    let tail_bits = size % 8;
                    result += if tail_bits == 0 { 1 + 4 } else { 1 + 4 + 1 };
                    // `copy_payload == 0`: a dist encode (`vlen >= 0`) references a large aligned
                    // refc payload in the I/O vector.
                    match iov.as_deref_mut() {
                        Some(iov)
                            if off_heap
                                && size > ERL_ONHEAP_BITS_LIMIT
                                && raw::refc_payload(obj).is_some() =>
                        {
                            let csz = result - iov.last_result;
                            iov.last_result = result;
                            // Trailing bits, if any.
                            result += usize::from(tail_bits != 0);
                            let size = size / 8;
                            iov.vlen += (2 + csz / MAX_SYSIOVEC_IOVLEN + size / MAX_SYSIOVEC_IOVLEN)
                                as isize;
                            iov.extra_size += size;
                        }
                        _ => result += wire_size,
                    }
                }
            }
            kind => {
                let (size, headers, next) = size_rare(kind, obj, dflags, &mut stack, table)?;
                result += size;
                local_headers += headers;
                if let Some(next) = next {
                    obj = next;
                    continue;
                }
            }
        }
        match size_pop(&mut stack)? {
            Some(next) => obj = next,
            None => break,
        }
    }
    if let Some(context) = ctx {
        context.encoded = result;
        context.output = result + local_headers;
    }
    Ok(SizePass {
        done: true,
        reds: r,
        result,
    })
}

/// What `enc_term_int` returns: whether it finished (0) or yielded (-1), `*reds` and `*res`.
// Port of erts/emulator/beam/external.c (enc_term_int), OTP-29.1.1.
struct EncodePass {
    done: bool,
    reds: i64,
    ep: Ep,
}

// Port of erts/emulator/beam/external.c (enc_term_int), OTP-29.1.1.
#[inline(always)]
#[expect(
    clippy::too_many_arguments,
    reason = "Keep the explicit inputs of erts enc_term_int visible."
)]
fn enc_term_int(
    mut ctx: Option<&mut TtbEncodeContext>,
    acmp: Option<&dist::ErtsAtomCacheMap>,
    initial_term: Option<Term>,
    base: Ep,
    mut ep: Ep,
    dflags: u64,
    mut iov: Option<&mut dist::DistIovSink<'_>>,
    mut off_heap: Option<&mut usize>,
    cold: &mut Option<Box<EncodeCold>>,
    mut r: i64,
) -> Result<EncodePass, EncodeError> {
    let table = Atoms {
        table: global_atoms(),
        acmp,
    };
    let use_iov = iov.is_some();
    // The stack, the object and `ep` live in locals so that the output writes cannot alias
    // them; erts keeps them in registers (`DECLARE_WSTACK`, `obj`, `ep`).
    let mut default = WStackDefault::new();
    let mut stack = WStack::declare(&mut default);
    let obj = match ctx.as_deref_mut() {
        Some(context) => {
            // Port of erts/emulator/beam/external.c:3274 (enc_term_int), OTP-29.1.1.
            stack.change_allocator(ErtsAlcType::SAVED_ESTACK);
            stack.restore(&mut context.work);
            context.current.take()
        }
        None => initial_term,
    };
    let mut term = obj.unwrap_or(Term::NON_VALUE);
    // `if (ctx && --r <= 0)`: save the object and yield.
    macro_rules! count_or_yield {
        () => {{
            if let Some(context) = ctx.as_deref_mut() {
                r -= 1;
                if r <= 0 {
                    context.current = (!term.is_non_value()).then_some(term);
                    stack.save(&mut context.work);
                    return Ok(EncodePass {
                        done: false,
                        reds: 0,
                        ep,
                    });
                }
            }
        }};
    }
    'walk: loop {
        // L_jump_start
        match tag_val_def(term) {
            TagValDef::Nil => ep = ep.put_int8(106),
            TagValDef::Atom => ep = enc_atom(table, atom_val(term), ep, dflags)?,
            TagValDef::Small => ep = enc_small(signed_val(term), ep),
            TagValDef::Big => {
                // SAFETY: a live boxed integer has initialized magnitude words.
                let big = unsafe { term.big_ref() }.ok_or(EncodeError::BadArg)?;
                ep = big_to_bytes(big.digits(), big.is_negative(), ep);
            }
            TagValDef::List => {
                let Some(cons) = Cons::list_val(term) else {
                    unreachable!("list tag")
                };
                let (len, is_string) = external_string_prefix(term, cons);
                if is_string {
                    ep = ep.put_int8(107).put_int16(len as u16);
                    let mut cursor = term;
                    while let Some(cell) = Cons::list_val(cursor) {
                        ep = ep.put_int8(signed_val(cell.head()) as u8);
                        cursor = cell.tail();
                    }
                    r -= len as i64;
                } else {
                    r -= (len / 2) as i64;
                    ep = ep.put_int8(108);
                    // Patch list length when we find end of list.
                    stack.push2(ep.word(), 1);
                    ep = ep.add(4);
                    // goto encode_one_cons
                    term = encode_one_cons(&mut stack, cons)?;
                    count_or_yield!();
                    continue;
                }
            }
            TagValDef::Tuple => {
                let tuple = Tuple::try_from(term).map_err(|_| EncodeError::BadArg)?;
                let arity = tuple.arity();
                ep = if arity <= 0xff {
                    ep.put(&[104, arity as u8])
                } else {
                    ep.put_int8(105).put_int32(arity as u32)
                };
                if let Some(pointer) = tuple.element_pointer(0) {
                    push_tuple_pointer_task(
                        &mut stack,
                        ENC_LAST_ARRAY_ELEMENT + arity as u64 - 1,
                        pointer,
                    );
                }
            }
            TagValDef::Float => {
                // SAFETY: a live boxed FLOAT has one initialized data word.
                let f = unsafe { term.float_ref() }
                    .ok_or(EncodeError::BadArg)?
                    .get();
                ep = if dflags & DFLAG_NEW_FLOATS != 0 {
                    ep.put_int8(70).put_int64(f.to_bits())
                } else {
                    let s = format!("{f:.20e}");
                    let (mantissa, exponent) = s.split_once('e').unwrap();
                    let exp: i32 = exponent.parse().unwrap();
                    let rendered = format!(
                        "{mantissa}e{}{:02}",
                        if exp < 0 { '-' } else { '+' },
                        exp.abs()
                    );
                    // Don't leave garbage after the float.
                    let mut buf = [0; 31];
                    buf[..rendered.len()].copy_from_slice(rendered.as_bytes());
                    ep.put_int8(99).put(&buf)
                };
            }
            TagValDef::Bitstring => {
                let pinned = erts_pin_bitstring(term);
                if let Some(head) = off_heap.as_deref_mut().filter(|_| pinned.off_heap) {
                    ep = raw::put_ets_bitstring(ep, term, pinned, head);
                } else {
                    let PinnedBitstring {
                        base: src,
                        offset,
                        size,
                        off_heap: _,
                    } = pinned;
                    let tail_bits = size % 8;
                    let wire_size = size.div_ceil(8);
                    let copy_payload =
                        size <= ERL_ONHEAP_BITS_LIMIT || !offset.is_multiple_of(8) || !use_iov;
                    // `br->val` of a payload the dist I/O vector references.
                    let referenced = match iov {
                        Some(_) if !copy_payload => raw::refc_payload(term),
                        _ => None,
                    };
                    let in_vec = referenced.is_some();
                    if tail_bits == 0 {
                        ep = ep.put_int8(109).put_int32(wire_size as u32);
                    } else {
                        ep = ep
                            .put_int8(77)
                            .put_int32(wire_size as u32)
                            .put_int8(tail_bits as u8);
                        if !in_vec {
                            // The unused bits at the end of the binary are cleared; the used ones
                            // are copied in later.
                            ep.add(wire_size - 1).put_int8(0);
                        }
                    }
                    if let Some((bin, bin_base)) = referenced {
                        // Reference the stored data directly; the trailing bits, which the I/O
                        // vector cannot address, are copied.
                        let sink = iov.as_deref_mut().ok_or(EncodeError::BadArg)?;
                        if tail_bits != 0 {
                            ep.put_int8(0);
                            ep.copy_binary_to_buffer(0, src, offset + size - tail_bits, tail_bits);
                        }
                        sink.store_in_vec(
                            ep.offset_from(base),
                            Some((bin, term, bin_base, size / 8)),
                        );
                        ep = ep.add(usize::from(tail_bits != 0));
                    } else {
                        let data_dst = ep;
                        ep = ep.add(wire_size);
                        if ctx.is_some()
                            && wire_size > r.wrapping_mul(TERM_TO_BINARY_MEMCPY_FACTOR) as usize
                        {
                            // WSTACK_PUSH6(s, data_dst, base, 0, offset, ENC_BIN_COPY, size)
                            stack.push(data_dst.word());
                            stack.push(src);
                            stack.push(0);
                            stack.push(offset as u64);
                            stack.push2(ENC_BIN_COPY, size as u64);
                        } else {
                            data_dst.copy_binary_to_buffer(0, src, offset, size);
                        }
                    }
                }
            }
            TagValDef::Ref if dflags & DFLAG_ETS_COMPRESSED != 0 && term.is_magic_ref() => {
                ep = raw::put_ets_magic_ref(ep, term, off_heap.as_deref_mut().expect("ETS chain"));
            }
            // `if (is_non_value(obj)) goto outer_loop;` of a resumed walk.
            TagValDef::Invalid if term.is_non_value() => {}
            kind => ep = enc_rare(kind, term, ep, &mut stack, dflags, table, cold)?,
        }
        // outer_loop
        loop {
            let Some(object_word) = stack.pop() else {
                break 'walk;
            };
            let command = stack.pop_word();
            match command {
                ENC_TERM => term = term_from_bits(object_word),
                ENC_ONE_CONS => {
                    let Some(cons) = Cons::list_val(term_from_bits(object_word)) else {
                        unreachable!("list tag")
                    };
                    term = encode_one_cons(&mut stack, cons)?;
                }
                ENC_PATCH_FUN_SIZE => {
                    let size_p = Ep::from_word(object_word);
                    let fun_sz = match iov.as_deref() {
                        Some(iov) => iov.fun_size(base, ep, size_p),
                        None => ep.offset_from(size_p),
                    };
                    size_p.put_int32(u32::try_from(fun_sz).map_err(|_| EncodeError::SystemLimit)?);
                    continue;
                }
                ENC_BIN_COPY => {
                    let size = object_word as usize;
                    let src_offset = pop_stack_small(&mut stack);
                    let dst_offset = pop_stack_small(&mut stack);
                    let src = stack.pop_word();
                    let dst = Ep::from_word(stack.pop_word());
                    let n = r.wrapping_mul(TERM_TO_BINARY_MEMCPY_FACTOR) as usize;
                    if size > n {
                        dst.copy_binary_to_buffer(dst_offset, src, src_offset, n);
                        stack.push(dst.word());
                        stack.push(src);
                        stack.push((dst_offset + n) as u64);
                        stack.push((src_offset + n) as u64);
                        stack.push2(ENC_BIN_COPY, (size - n) as u64);
                        term = Term::NON_VALUE;
                        r = 0; // yield
                    } else {
                        dst.copy_binary_to_buffer(dst_offset, src, src_offset, size);
                        r -= size as i64 / TERM_TO_BINARY_MEMCPY_FACTOR;
                        continue;
                    }
                }
                ENC_MAP_PAIR => {
                    let pairs_left = object_word - 1;
                    let vptr = stack.pop_word();
                    let kptr = stack.pop_word();
                    term = term_at_pointer(kptr);
                    let value = term_at_pointer(vptr);
                    if pairs_left > 0 {
                        push_flatmap_task(&mut stack, kptr + 8, vptr + 8, pairs_left);
                    }
                    push_term_task(&mut stack, ENC_TERM, value);
                }
                ENC_HASHMAP_NODE => {
                    let node = term_from_bits(object_word);
                    term = push_hashmap_node_tasks(
                        &mut stack,
                        node,
                        Some(ENC_HASHMAP_NODE),
                        Some(ENC_TERM),
                    )?;
                }
                ENC_START_SORTING_MAP => {
                    let mut sorting = cold
                        .get_or_insert_with(Default::default)
                        .map_sort
                        .take()
                        .ok_or(EncodeError::BadArg)?;
                    r -= sorting.step(r.max(1) as usize) as i64;
                    if sorting.is_done() {
                        push_sorted_map_tasks(&mut stack, (*sorting).finish());
                        continue;
                    }
                    cold.get_or_insert_with(Default::default).map_sort = Some(sorting);
                    stack.push2(ENC_START_SORTING_MAP, Term::NON_VALUE.word());
                    term = Term::NON_VALUE;
                    r = 0; // yield
                }
                ENC_LAST_ARRAY_ELEMENT => term = term_at_pointer(object_word),
                command => {
                    // ENC_LAST_ARRAY_ELEMENT+1 and upwards
                    debug_assert!(command > ENC_LAST_ARRAY_ELEMENT);
                    term = term_at_pointer(object_word);
                    push_tuple_pointer_task(&mut stack, command - 1, object_word + 8);
                }
            }
            break;
        }
        count_or_yield!();
    }
    Ok(EncodePass {
        done: true,
        reds: r,
        ep,
    })
}

#[cfg(test)]
mod map_sort_tests {
    #[test]
    fn reports_encode_walk_layout() {
        use super::*;
        eprintln!(
            "TtbContext={} WStack={} EncodeCold={} BlockHashWalk={} Compress={} out={} work={}",
            std::mem::size_of::<TtbContext>(),
            std::mem::size_of::<WordStack<'_>>(),
            std::mem::size_of::<EncodeCold>(),
            std::mem::size_of::<BlockHashWalk>(),
            std::mem::size_of::<Option<Compress>>(),
            std::mem::size_of::<Vec<u8>>(),
            std::mem::size_of::<Vec<Term>>(),
        );
    }

    use super::MapSort;
    use arinsal_term::Term;

    #[test]
    fn bottom_up_map_sort_runs_across_budget_boundaries() {
        let input = (0..33)
            .rev()
            .map(|key| (Term::small(key).unwrap(), Term::NIL))
            .collect();
        let mut sort = MapSort::new(input);
        while !sort.is_done() {
            sort.step(1);
        }
        let keys: Vec<_> = sort
            .finish()
            .into_iter()
            .map(|(key, _)| key.as_small().unwrap())
            .collect();
        assert_eq!(keys, (0..33).collect::<Vec<_>>());
    }
}
