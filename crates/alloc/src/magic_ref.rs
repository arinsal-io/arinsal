// Port of erts/emulator/beam/erl_bif_unique.c (magic_ref_table, erts_magic_ref_lookup_bin__,
// erts_magic_ref_save_bin__, erts_magic_ref_remove_bin) and erl_bif_unique.h
// (erts_get_ref_numbers_value, erts_set_ref_numbers), OTP-29.1.1.
//
//! The magic reference table: reference numbers to the magic `Binary` they name. It lives next
//! to `erts_bin_free` ([`crate::raw::erts_bin_free`]) because `erts_magic_binary_free` removes
//! the entry of every freed magic binary, whoever holds the last count (a BinRef, a driver, an
//! I/O queue or a magic reference thing).

use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};

/// Shards of the table, like erts' per-scheduler tables.
const TABLE_SHARDS: usize = 64;

type Shard = RwLock<HashMap<u64, usize>>;

fn magic_ref_table(id: u64) -> &'static Shard {
    static TABLE: OnceLock<Vec<Shard>> = OnceLock::new();
    &TABLE.get_or_init(|| (0..TABLE_SHARDS).map(|_| RwLock::default()).collect())
        [(id as usize) % TABLE_SHARDS]
}

/// `erts_magic_ref_save_bin`: make the reference numbers `id` resolve to the magic binary at
/// `block`. An existing entry is kept.
pub fn erts_magic_ref_save_bin(id: u64, block: usize) {
    let shard = magic_ref_table(id);
    if shard
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains_key(&id)
    {
        return;
    }
    shard
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(id)
        .or_insert(block);
}

/// `erts_magic_ref_lookup_bin`: run `retain` on the block saved under `id` while the read lock
/// keeps the entry (and so the block, see [`erts_magic_ref_remove_bin`]) from going away.
pub fn erts_magic_ref_lookup_bin<R>(id: u64, retain: impl FnOnce(usize) -> Option<R>) -> Option<R> {
    let shard = magic_ref_table(id)
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    shard.get(&id).copied().and_then(retain)
}

/// `erts_magic_ref_remove_bin`: a read-locked lookup first, the write lock only for a saved
/// entry. Runs before the block is freed.
pub fn erts_magic_ref_remove_bin(id: u64) {
    let shard = magic_ref_table(id);
    if !shard
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains_key(&id)
    {
        return;
    }
    shard
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&id);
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
