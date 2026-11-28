//! Raw thread-specific slot of `erts_sched_data_key`.
// Port of erts/emulator/beam/erl_process.h (erts_get_scheduler_data), OTP-29.1.1.

use crate::ErtsSchedulerData;
use std::any::TypeId;
use std::cell::Cell;

type Slot = (*const ErtsSchedulerData, Option<TypeId>);

thread_local! {
    static SCHED_DATA: Cell<Slot> = const { Cell::new((std::ptr::null(), None)) };
}

/// The scheduler data that was bound before the current binding.
pub struct Previous(Slot);

/// Bind this thread's scheduler data.
///
/// # Safety
/// The data must stay live on this thread until the previous binding is restored.
/// `ty` must identify the task of the full scheduler data, whose first field is this data.
pub unsafe fn set(data: *const ErtsSchedulerData, ty: TypeId) -> Previous {
    Previous(SCHED_DATA.with(|key| key.replace((data, Some(ty)))))
}

/// Restore the previous binding on this thread.
///
/// # Safety
/// Restore the binding on the thread that set it, in reverse binding order.
pub unsafe fn restore(previous: &Previous) {
    SCHED_DATA.with(|key| key.set(previous.0));
}

/// The scheduler data address when its task type matches the caller.
#[inline]
pub fn typed_data(ty: TypeId) -> *const ErtsSchedulerData {
    let (data, current_ty) = SCHED_DATA.with(Cell::get);
    if current_ty == Some(ty) {
        data
    } else {
        std::ptr::null()
    }
}

/// Read the calling thread's scheduler data, if it is a scheduler.
#[inline]
pub fn with_head<R>(f: impl for<'a> FnOnce(&'a ErtsSchedulerData) -> R) -> Option<R> {
    let (data, _) = SCHED_DATA.with(Cell::get);
    // SAFETY: Each TLS binding names live scheduler data on its own thread. The callback
    // runs synchronously and cannot retain the reference.
    unsafe { data.as_ref() }.map(f)
}
