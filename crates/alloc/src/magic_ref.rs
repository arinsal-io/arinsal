// Port of erts/emulator/beam/erl_bif_unique.c (magic_ref_table, erts_magic_ref_lookup_bin__,
// erts_magic_ref_save_bin__, erts_magic_ref_remove_bin, init_magic_ref_tables) and
// erl_bif_unique.h (erts_get_ref_numbers_value, erts_get_ref_numbers_thr_id, erts_set_ref_numbers,
// ErtsNSchedMagicRefTableEntry), OTP-29.1.1.
//
//! The magic reference table: reference numbers to the magic `Binary` they name. It lives next
//! to `erts_bin_free` ([`crate::raw::erts_bin_free`]) because `erts_magic_binary_free` removes
//! the entry of every freed magic binary, whoever holds the last count (a BinRef, a driver, an
//! I/O queue or a magic reference thing).
//!
//! One `hash.c` table per scheduler (`thr_id` 1..=`erts_no_schedulers`) whose entries are
//! `MREF_NSCHED_ENT` blocks keyed by the value alone, and table 0 for numbers made elsewhere
//! with `MREF_ENT` blocks keyed by `thr_id` and value, each under its own `erts_rwmtx_t`.

mod raw;

pub(crate) use raw::{NSCHED_MAGIC_REF_ENTRY_SIZE, NSCHED_PID_REF_ENTRY_SIZE};

use std::ptr::NonNull;

use crate::hash::{Hash, HashBucket, HashEntry, HashFunctions, HashValue};
use crate::typed::{ErtsAlcType, erts_free};
use raw::{ErtsMagicRefTable, ErtsMagicRefTableEntry, ErtsNSchedMagicRefTableEntry, alloc_entry};

impl HashEntry for ErtsNSchedMagicRefTableEntry {}
impl HashEntry for ErtsMagicRefTableEntry {}

/// The `tmpl` of a lookup, and for `hash_put` the entry allocated before it (`mreft_alloc`
/// returns the template itself).
struct MagicRefTmpl {
    value: u64,
    thr_id: u32,
    entry: Option<NonNull<u8>>,
}

/// `HashFunctions` of a magic reference table: `hash` and `cmp` are the pair
/// `init_magic_ref_tables` sets for the table (`non_nsched_mreft_*` for table 0,
/// `nsched_mreft_*` for the tables of the schedulers), then `mreft_alloc` and `mreft_free`.
/// Entries are reached as their common prefix, `ErtsNSchedMagicRefTableEntry`, as the C
/// functions take `void *`.
struct MreftFunctions {
    hash: fn(&MagicRefTmpl) -> HashValue,
    cmp: fn(&MagicRefTmpl, &ErtsNSchedMagicRefTableEntry) -> bool,
}

impl MreftFunctions {
    /// Table 0: `non_nsched_mreft_hash`, `non_nsched_mreft_cmp`.
    const NON_NSCHED: Self = Self {
        hash: non_nsched_mreft_hash,
        cmp: non_nsched_mreft_cmp,
    };
    /// Tables 1..=`erts_no_schedulers`: `nsched_mreft_hash`, `nsched_mreft_cmp`.
    const NSCHED: Self = Self {
        hash: nsched_mreft_hash,
        cmp: nsched_mreft_cmp,
    };
}

impl HashFunctions for MreftFunctions {
    type Entry = ErtsNSchedMagicRefTableEntry;
    type Template<'a> = MagicRefTmpl;

    fn hash(&self, tmpl: &MagicRefTmpl) -> HashValue {
        (self.hash)(tmpl)
    }

    fn cmp(&self, tmpl: &MagicRefTmpl, obj: &Self::Entry) -> bool {
        (self.cmp)(tmpl, obj)
    }

    // Port of erts/emulator/beam/erl_bif_unique.c (mreft_alloc), OTP-29.1.1.
    fn alloc(&self, tmpl: &MagicRefTmpl) -> *mut Self::Entry {
        // We allocate the element before hash_put() and pass it as template.
        tmpl.entry
            .expect("hash_put of a preallocated entry")
            .as_ptr()
            .cast()
    }

    // Port of erts/emulator/beam/erl_bif_unique.c (mreft_free), OTP-29.1.1.
    fn free(&self, _obj: *mut Self::Entry) {
        // We free the element ourselves after hash_remove().
    }
}

// Port of erts/emulator/beam/erl_bif_unique.c (nsched_mreft_hash), OTP-29.1.1.
fn nsched_mreft_hash(tmpl: &MagicRefTmpl) -> HashValue {
    tmpl.value
}

// Port of erts/emulator/beam/erl_bif_unique.c (nsched_mreft_cmp), OTP-29.1.1.
fn nsched_mreft_cmp(tmpl: &MagicRefTmpl, obj: &ErtsNSchedMagicRefTableEntry) -> bool {
    tmpl.value == obj.value
}

// Port of erts/emulator/beam/erl_bif_unique.c (non_nsched_mreft_hash), OTP-29.1.1.
fn non_nsched_mreft_hash(tmpl: &MagicRefTmpl) -> HashValue {
    let h = u64::from(tmpl.thr_id).wrapping_mul(268_440_163);
    h.wrapping_add(tmpl.value)
}

// Port of erts/emulator/beam/erl_bif_unique.c (non_nsched_mreft_cmp), OTP-29.1.1.
fn non_nsched_mreft_cmp(tmpl: &MagicRefTmpl, obj: &ErtsNSchedMagicRefTableEntry) -> bool {
    let obj = raw::magic_ref_table_entry(obj);
    tmpl.value == obj.value && tmpl.thr_id == obj.thr_id
}

/// `init_magic_ref_tables`, run once by `erts_bif_unique_init` from `erl_init`.
pub fn init_magic_ref_tables(erts_no_schedulers: usize) {
    raw::init_tables(erts_no_schedulers);
}

/// `erts_get_ref_numbers_thr_id`.
fn ref_numbers_thr_id(refn: [u32; 3]) -> u32 {
    refn[1] & ERTS_REF1_THR_ID_MASK
}

/// `erts_get_ref_numbers_value`.
fn ref_numbers_value(refn: [u32; 3]) -> u64 {
    (u64::from(refn[2]) << 32)
        | u64::from(refn[1] & ERTS_REF1_NUM_MASK)
        | u64::from(refn[0] & REF_MASK)
}

/// `ERTS_REF1_THR_ID_MASK__`, `ERTS_REF1_NUM_MASK__` and `REF_MASK` (`_REF_NUM_SIZE` is 18).
const ERTS_REF1_THR_ID_MASK: u32 = (1 << 16) - 1;
const ERTS_REF1_NUM_MASK: u32 = 0xfffc_0000;
const REF_MASK: u32 = (1 << 18) - 1;

/// `tmpl.thr_id > erts_no_schedulers ? &magic_ref_table[0] : &magic_ref_table[tmpl.thr_id]`.
#[inline]
fn magic_ref_table(thr_id: u32) -> (&'static ErtsMagicRefTable, bool) {
    let tables = raw::tables();
    if thr_id as usize >= tables.len() {
        (&tables[0], true)
    } else {
        (&tables[thr_id as usize], thr_id == 0)
    }
}

/// `hash_get(&tblp->hash, &tmpl)`: the magic binary of `tmpl`.
fn hash_get_mb(hash: &Hash<MreftFunctions>, tmpl: &MagicRefTmpl) -> Option<usize> {
    hash.get(tmpl).map(|tep| tep.mb)
}

/// `erts_magic_ref_lookup_bin__`: run `retain` on the block saved under `refn` while the read
/// lock keeps the entry (and so the block, see [`erts_magic_ref_remove_bin`]) from going away.
pub fn erts_magic_ref_lookup_bin<R>(
    refn: [u32; 3],
    retain: impl FnOnce(usize) -> Option<R>,
) -> Option<R> {
    let tmpl = MagicRefTmpl {
        value: ref_numbers_value(refn),
        thr_id: ref_numbers_thr_id(refn),
        entry: None,
    };
    let (tblp, _) = magic_ref_table(tmpl.thr_id);
    let table = tblp.read();
    hash_get_mb(table.hash, &tmpl).and_then(retain)
}

/// `erts_magic_ref_save_bin__`: make the reference numbers `refn` resolve to the magic binary
/// at `block`. An existing entry is kept.
pub fn erts_magic_ref_save_bin(refn: [u32; 3], block: usize) {
    let tmpl = MagicRefTmpl {
        value: ref_numbers_value(refn),
        thr_id: ref_numbers_thr_id(refn),
        entry: None,
    };
    let (tblp, table0) = magic_ref_table(tmpl.thr_id);
    let found = hash_get_mb(tblp.read().hash, &tmpl).is_some();
    if found {
        return;
    }
    let (ty, tep) = if table0 {
        (
            ErtsAlcType::MREF_ENT,
            alloc_entry(
                ErtsAlcType::MREF_ENT,
                ErtsMagicRefTableEntry {
                    hash: HashBucket::new(),
                    mb: block,
                    value: tmpl.value,
                    thr_id: tmpl.thr_id,
                },
            ),
        )
    } else {
        (
            ErtsAlcType::MREF_NSCHED_ENT,
            alloc_entry(
                ErtsAlcType::MREF_NSCHED_ENT,
                ErtsNSchedMagicRefTableEntry {
                    hash: HashBucket::new(),
                    mb: block,
                    value: tmpl.value,
                },
            ),
        )
    };
    let tmpl = MagicRefTmpl {
        entry: Some(tep),
        ..tmpl
    };
    let used_tep = {
        let table = tblp.write();
        table.hash.put(&tmpl).cast::<u8>()
    };
    if used_tep != tep.as_ptr().cast::<u8>() {
        erts_free(ty, tep);
    }
}

/// `erts_magic_ref_remove_bin`: a read-locked lookup first, the write lock only for a saved
/// entry. Runs before the block is freed.
pub fn erts_magic_ref_remove_bin(refn: [u32; 3]) {
    let tmpl = MagicRefTmpl {
        value: ref_numbers_value(refn),
        thr_id: ref_numbers_thr_id(refn),
        entry: None,
    };
    let (tblp, table0) = magic_ref_table(tmpl.thr_id);
    let found = hash_get_mb(tblp.read().hash, &tmpl).is_some();
    if !found {
        return;
    }
    let tep = {
        let table = tblp.write();
        table.hash.remove(&tmpl).map(NonNull::cast::<u8>)
    }
    .expect("the entry found under the read lock is still saved");
    erts_free(
        if table0 {
            ErtsAlcType::MREF_ENT
        } else {
            ErtsAlcType::MREF_NSCHED_ENT
        },
        tep,
    );
}

/// `erts_get_ref_numbers_thr_id` / `erts_get_ref_numbers_value` packed into the table key.
pub fn refn_key(refn: [u32; 3]) -> u64 {
    (u64::from(refn[1] & 0xffff) << 48)
        | (u64::from(refn[2]) << 32)
        | u64::from(refn[1] & 0xfffc_0000)
        | u64::from(refn[0] & 0x3ffff)
}

/// `erts_set_ref_numbers`: the reference numbers of a table key.
pub fn refn_for_key(id: u64) -> [u32; 3] {
    let value = id & 0x0000_ffff_ffff_ffff;
    let thr_id = (id >> 48) as u32;
    [
        value as u32 & 0x3ffff,
        (value as u32 & 0xfffc_0000) | thr_id | (1 << 17),
        (value >> 32) as u32,
    ]
}
