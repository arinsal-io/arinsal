// Port of erts/emulator/beam/erl_bif_unique.c (magic_ref_table, erts_magic_ref_lookup_bin__,
// erts_magic_ref_save_bin__, erts_magic_ref_remove_bin) and erl_bif_unique.h
// (erts_get_ref_numbers_value, erts_set_ref_numbers), OTP-29.1.1.
//
//! The magic reference table: reference numbers to the magic `Binary` they name. It lives next
//! to `erts_bin_free` ([`crate::raw::erts_bin_free`]) because `erts_magic_binary_free` removes
//! the entry of every freed magic binary, whoever holds the last count (a BinRef, a driver, an
//! I/O queue or a magic reference thing).

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, DefaultHasher};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{PoisonError, RwLock};

/// `ERTS_MAX_NO_OF_SCHEDULERS` (erl_process.h).
const ERTS_MAX_NO_OF_SCHEDULERS: usize = 1024;

/// `hash` of `ErtsMagicRefTable`: the entry's value (and `thr_id` in table 0), packed as
/// [`refn_key`], to the magic binary.
type Hash = HashMap<u64, usize, BuildHasherDefault<DefaultHasher>>;

/// `ErtsAlignedMagicRefTable`: an `ErtsMagicRefTable` (`rwmtx` around `hash`) padded to a
/// cache line. `None` is a table `hash_init` has not run on, which holds no entry.
#[repr(align(64))]
struct ErtsMagicRefTable {
    rwmtx: RwLock<Option<Hash>>,
}

/// `magic_ref_table`: table 0 for numbers made outside a normal scheduler, then one per
/// scheduler. Sized for the largest `erts_no_schedulers` so that it is a plain static array;
/// it is all zeros (no load-time work), and only the tables [`init_magic_ref_tables`] puts in
/// use are ever touched.
static MAGIC_REF_TABLE: [ErtsMagicRefTable; ERTS_MAX_NO_OF_SCHEDULERS + 1] = [const {
    ErtsMagicRefTable {
        rwmtx: RwLock::new(None),
    }
};
    ERTS_MAX_NO_OF_SCHEDULERS + 1];

/// `erts_no_schedulers` as this table indexes by it; written once by
/// [`init_magic_ref_tables`] before any scheduler thread exists.
static ERTS_NO_SCHEDULERS: AtomicUsize = AtomicUsize::new(0);

/// `init_magic_ref_tables`, run once by `erts_bif_unique_init` from `erl_init`.
pub fn init_magic_ref_tables(erts_no_schedulers: usize) {
    assert!(erts_no_schedulers <= ERTS_MAX_NO_OF_SCHEDULERS);
    for table in &MAGIC_REF_TABLE[..=erts_no_schedulers] {
        // `hash_init`.
        *table.rwmtx.write().unwrap_or_else(PoisonError::into_inner) = Some(Hash::default());
    }
    ERTS_NO_SCHEDULERS.store(erts_no_schedulers, Ordering::Relaxed);
}

/// The table of the reference numbers `id`, chosen by their `thr_id`.
#[inline]
fn magic_ref_table(id: u64) -> &'static ErtsMagicRefTable {
    let thr_id = (id >> 48) as usize;
    if thr_id > ERTS_NO_SCHEDULERS.load(Ordering::Relaxed) {
        &MAGIC_REF_TABLE[0]
    } else {
        &MAGIC_REF_TABLE[thr_id]
    }
}

/// `erts_magic_ref_save_bin__`: make the reference numbers `id` resolve to the magic binary at
/// `block`. An existing entry is kept.
pub fn erts_magic_ref_save_bin(id: u64, block: usize) {
    let tblp = magic_ref_table(id);
    let saved = tblp
        .rwmtx
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .is_some_and(|hash| hash.contains_key(&id));
    if !saved {
        tblp.rwmtx
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert_default()
            .entry(id)
            .or_insert(block);
    }
}

/// `erts_magic_ref_lookup_bin__`: run `retain` on the block saved under `id` while the read
/// lock keeps the entry (and so the block, see [`erts_magic_ref_remove_bin`]) from going away.
pub fn erts_magic_ref_lookup_bin<R>(id: u64, retain: impl FnOnce(usize) -> Option<R>) -> Option<R> {
    let hash = magic_ref_table(id)
        .rwmtx
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    hash.as_ref()?.get(&id).copied().and_then(retain)
}

/// `erts_magic_ref_remove_bin`: a read-locked lookup first, the write lock only for a saved
/// entry. Runs before the block is freed.
pub fn erts_magic_ref_remove_bin(id: u64) {
    let tblp = magic_ref_table(id);
    let saved = tblp
        .rwmtx
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .is_some_and(|hash| hash.contains_key(&id));
    if saved
        && let Some(hash) = tblp
            .rwmtx
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
    {
        hash.remove(&id);
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup(id: u64) -> Option<usize> {
        erts_magic_ref_lookup_bin(id, Some)
    }

    /// `thr_id` of 1..=erts_no_schedulers has its own table; every other one uses table 0.
    #[test]
    fn entries_live_in_the_table_of_their_scheduler() {
        init_magic_ref_tables(4);
        let key = |thr_id: u32, value: u32| refn_key([value, thr_id | (1 << 17), 0]);
        for (thr_id, table) in [(0, 0), (1, 1), (4, 4), (5, 0), (0xffff, 0)] {
            let id = key(thr_id, 7);
            assert!(std::ptr::eq(magic_ref_table(id), &MAGIC_REF_TABLE[table]));
            erts_magic_ref_save_bin(id, 8 + thr_id as usize);
            // An existing entry is kept.
            erts_magic_ref_save_bin(id, 1);
            assert_eq!(lookup(id), Some(8 + thr_id as usize));
        }
        // Table 0 tells equal values of different `thr_id`s apart.
        assert_eq!(lookup(key(0, 7)), Some(8));
        assert_eq!(lookup(key(5, 7)), Some(13));
        erts_magic_ref_remove_bin(key(5, 7));
        assert_eq!(lookup(key(5, 7)), None);
        assert_eq!(lookup(key(0, 7)), Some(8));
    }
}
