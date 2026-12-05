//! Table-accounted allocation.
//! Port of erts/emulator/beam/erl_db.h (`ERTS_DB_ALC_MEM_UPDATE_`, `erts_db_alloc`,
//! `erts_schedule_db_free`), OTP-29.1.1. `erts_db_free` is the update plus `erts_free`; the
//! CA-tree frees through `erts_schedule_db_free` or the node free helpers.

use super::MEM_COUNTER_ID;
use super::flxctr::FlxCtr;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf};
use arinsal_drv::misc_aux_work::erts_schedule_thr_prgr_later_cleanup_op_from_thread;
use arinsal_thr_progress::ErtsThrPrgrLaterOp;
use std::ptr::NonNull;

/// `ERTS_DB_ALC_MEM_UPDATE_(tb, free_sz, alloc_sz)`: adjust `ERTS_DB_TABLE_MEM_COUNTER_ID` by
/// byte counts. Arinsal's counter holds words (the `ets:info` unit and what every row insert
/// adds), so the byte counts of table-owned blocks must be whole words.
pub(in crate::db) fn erts_db_alc_mem_update(counters: &FlxCtr, free_sz: usize, alloc_sz: usize) {
    debug_assert!(
        free_sz.is_multiple_of(size_of::<usize>()) && alloc_sz.is_multiple_of(size_of::<usize>())
    );
    counters.add(
        MEM_COUNTER_ID,
        (alloc_sz as isize - free_sz as isize) / size_of::<usize>() as isize,
    );
}

/// `erts_db_alloc(type, tab, size)`: `erts_alloc` plus the table memory update.
pub(in crate::db) fn erts_db_alloc(ty: ErtsAlcType, counters: &FlxCtr, size: usize) -> NonNull<u8> {
    let block = erts_alloc_fnf(ty, size).unwrap_or_else(|_| erts_alloc_enomem(ty, size));
    erts_db_alc_mem_update(counters, 0, size);
    block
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
