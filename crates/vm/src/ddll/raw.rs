//! Port of erts/emulator/beam/erl_bif_ddll.c, OTP-29.1.1.

use crate::Scheduler;
use crate::drv::io::HandlePtr;

// Port of erl_bif_ddll.c (erts_ddll_dereference_driver), OTP-29.1.1.
pub(super) fn schedule_no_more_references(scheduler: &Scheduler, handle: HandlePtr) {
    scheduler.erts_schedule_misc_op(ddll_no_more_references, handle.addr());
}

// Port of erl_bif_ddll.c (ddll_no_more_references), OTP-29.1.1.
fn ddll_no_more_references(vdh: usize) {
    // The handle is freed only by this operation, under the write lock, once `refc` is
    // zero; a reference taken after scheduling adds one for this operation to release.
    super::ddll_no_more_references(HandlePtr::from_addr(vdh));
}

/// `erts_free(ERTS_ALC_T_DDLL_HANDLE, dh)`: the handle has no driver, references or
/// process entries left.
// Port of erl_bif_ddll.c (ddll_no_more_references, load_driver_entry), OTP-29.1.1.
pub(super) fn free_handle(handle: HandlePtr) {
    // SAFETY: The caller holds the write lock and `refc` is zero: no port, job or process
    // references the handle, its driver was unloaded or never listed, and no misc op is
    // left to run for it.
    drop(unsafe { Box::from_raw(handle.as_ptr()) });
}
