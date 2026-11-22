//! Raw writes to an exclusively owned monitor half.
//!
//! Port of erts/emulator/beam/erl_proc_sig_queue.c (`erts_proc_sig_send_monitor_down`), OTP-29.1.1.

use super::NodePtr;
/// Store the immediate DOWN reason in `ErtsMonitor.other.item` before its node is queued.
pub(super) fn set_other(node: NodePtr, value: u64) {
    // SAFETY: the caller owns this monitor half, which is not in a process tree or signal queue.
    unsafe { (*node.as_ptr()).other = value }
}
