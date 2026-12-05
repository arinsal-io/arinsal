//! Table-accounted allocation.
//! Port of erts/emulator/beam/erl_db.h (`ERTS_DB_ALC_MEM_UPDATE_`, `erts_db_alloc`,
//! `erts_db_free`, `erts_db_realloc`, `erts_schedule_db_free`), OTP-29.1.1. These are the only
//! writers of `ERTS_DB_TABLE_MEM_COUNTER_ID`, which counts bytes as in erts.

use super::flxctr::FlxCtr;
use super::{ETS_MISC_MEM_SIZE, MEM_COUNTER_ID};
use arinsal_alloc::typed::{
    ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free, erts_realloc, erts_realloc_enomem,
};
use arinsal_drv::misc_aux_work::erts_schedule_thr_prgr_later_cleanup_op_from_thread;
use arinsal_thr_progress::ErtsThrPrgrLaterOp;
use std::ptr::NonNull;
use std::sync::atomic::Ordering;

/// `ERTS_DB_ALC_MEM_UPDATE_(tb, free_sz, alloc_sz)`: add `alloc_sz - free_sz` bytes to
/// `ERTS_DB_TABLE_MEM_COUNTER_ID`. `ets:info(T, memory)` rounds the byte counter up to words.
#[inline(always)]
pub(in crate::db) fn erts_db_alc_mem_update(counters: &FlxCtr, free_sz: usize, alloc_sz: usize) {
    counters.add(MEM_COUNTER_ID, alloc_sz as isize - free_sz as isize);
}

/// `erts_db_alloc(type, tab, size)`: `erts_alloc` plus the table memory update.
#[inline(always)]
pub(in crate::db) fn erts_db_alloc(ty: ErtsAlcType, counters: &FlxCtr, size: usize) -> NonNull<u8> {
    let block = erts_db_alloc_nt(ty, size);
    erts_db_alc_mem_update(counters, 0, size);
    block
}

/// `erts_db_alloc_nt(type, size)`: memory not associated with a table.
#[inline(always)]
pub(in crate::db) fn erts_db_alloc_nt(ty: ErtsAlcType, size: usize) -> NonNull<u8> {
    erts_alloc_fnf(ty, size).unwrap_or_else(|_| erts_alloc_enomem(ty, size))
}

/// `erts_db_realloc_nt(type, ptr, old_size, size)`: memory not associated with a table.
#[inline(always)]
pub(in crate::db) fn erts_db_realloc_nt(
    ty: ErtsAlcType,
    ptr: NonNull<u8>,
    old_size: usize,
    size: usize,
) -> NonNull<u8> {
    erts_realloc(ty, ptr, old_size, size).unwrap_or_else(|_| erts_realloc_enomem(ty, size))
}

/// `erts_db_realloc(type, tab, ptr, old_size, size)`: `erts_realloc` plus the table memory
/// update.
#[inline(always)]
pub(in crate::db) fn erts_db_realloc(
    ty: ErtsAlcType,
    counters: &FlxCtr,
    ptr: NonNull<u8>,
    old_size: usize,
    size: usize,
) -> NonNull<u8> {
    let block = erts_db_realloc_nt(ty, ptr, old_size, size);
    erts_db_alc_mem_update(counters, old_size, size);
    block
}

/// `erts_db_free(type, tab, ptr, size)`: the table memory update plus `erts_free`.
#[inline(always)]
pub(in crate::db) fn erts_db_free(
    ty: ErtsAlcType,
    counters: &FlxCtr,
    ptr: NonNull<u8>,
    size: usize,
) {
    erts_db_alc_mem_update(counters, size, 0);
    erts_free(ty, ptr);
}

/// `ERTS_ETS_MISC_MEM_ADD(sz)`: bytes of ETS memory served by allocators other than `ets_alloc`,
/// reported by `erts_get_ets_misc_mem_size` and added to `erlang:memory(ets)`.
#[inline(always)]
pub(in crate::db) fn ets_misc_mem_add(size: isize) {
    ETS_MISC_MEM_SIZE.fetch_add(size as usize, Ordering::Relaxed);
}

/// `erts_schedule_db_free(tab, free_func, ptr, lop, size)`: the table is charged here because it
/// may be gone when `free_func` finally runs after thread progress.
pub(in crate::db) fn erts_schedule_db_free(
    counters: &FlxCtr,
    free_func: fn(*mut ()),
    ptr: NonNull<u8>,
    lop: *mut ErtsThrPrgrLaterOp,
    size: usize,
) {
    erts_db_alc_mem_update(counters, size, 0);
    erts_schedule_thr_prgr_later_cleanup_op_from_thread(free_func, ptr.as_ptr().cast(), lop, size);
}
