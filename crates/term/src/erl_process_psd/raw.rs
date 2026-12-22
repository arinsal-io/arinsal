//! Raw access of the `ErtsPSD` slot array `p->psd` points at: the slot dereference
//! `ERTS_PSD_GET` performs, behind a safe API.
//!
//! Port of erts/emulator/beam/erl_process.h:2307-2325 (`erts_psd_get`), OTP-29.1.1.

use super::{ERTS_PSD_SIZE, ErtsPSD};
use std::sync::atomic::{AtomicPtr, Ordering};

/// Read one process-specific pointer (`erts_psd_get`).
// Port of erts/emulator/beam/erl_process.h:2307-2325, OTP-29.1.1.
pub fn erts_psd_get<T>(process_psd: &AtomicPtr<ErtsPSD>, ix: usize) -> Option<&T> {
    assert!(ix < ERTS_PSD_SIZE);
    let psd = process_psd.load(Ordering::Acquire);
    if psd.is_null() {
        return None;
    }
    std::hint::cold_path();
    // SAFETY: the published PSD allocation lives until Process drop; the slot is only changed
    // under its owning process lock, and the shared borrow prevents a local writer.
    let data = unsafe { (*psd).data[ix].load(Ordering::Acquire) };
    // SAFETY: the slot's owner provides a live T for the duration of this process borrow.
    unsafe { data.cast::<T>().as_ref() }
}

/// Mutably read one process-specific pointer (`erts_psd_get`).
// Port of erts/emulator/beam/erl_process.h:2307-2325, OTP-29.1.1.
pub fn erts_psd_get_mut<T>(process_psd: &mut AtomicPtr<ErtsPSD>, ix: usize) -> Option<&mut T> {
    assert!(ix < ERTS_PSD_SIZE);
    let psd = process_psd.load(Ordering::Acquire);
    if psd.is_null() {
        return None;
    }
    std::hint::cold_path();
    // SAFETY: the published PSD allocation lives until Process drop.
    let data = unsafe { (*psd).data[ix].load(Ordering::Acquire) };
    // SAFETY: the slot's owner provides a live T and the process borrow excludes other access.
    unsafe { data.cast::<T>().as_mut() }
}
