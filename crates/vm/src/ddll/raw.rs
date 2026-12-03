//! Port of erts/emulator/beam/erl_bif_ddll.c, OTP-29.1.1.

use std::sync::Arc;

use arinsal_drv::io::DeHandle;
use arinsal_sched::Scheduler;

use crate::Process;

// Port of erl_bif_ddll.c (erts_ddll_dereference_driver), OTP-29.1.1.
pub(super) fn schedule_no_more_references(scheduler: &Scheduler<Process>, handle: &Arc<DeHandle>) {
    scheduler.erts_schedule_misc_op(
        ddll_no_more_references,
        Arc::into_raw(Arc::clone(handle)).expose_provenance(),
    );
}

// Port of erl_bif_ddll.c (ddll_no_more_references), OTP-29.1.1.
fn ddll_no_more_references(handle: usize) {
    // SAFETY: Each queued operation owns one Arc from schedule_no_more_references and runs once.
    let handle = unsafe { Arc::from_raw(std::ptr::with_exposed_provenance::<DeHandle>(handle)) };
    super::ddll_no_more_references(&handle);
}
