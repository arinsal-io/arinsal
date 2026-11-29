//! Port of erts/emulator/sys/common/erl_check_io.c (erts_io_handle_nif_select), OTP-29.1.1.

use super::MessageNode;
use arinsal_sched::{Payload, Signal};
use arinsal_term::Term;
use std::os::fd::RawFd;

/// The term and descriptor from a prepared NIF select signal.
pub(crate) fn nif_select_signal_data(node: &MessageNode) -> (Term, RawFd) {
    debug_assert!(matches!(node.payload, Payload::Signal(Signal::NifSelect)));
    // SAFETY: Message::nif_select_node writes the fragment tail before publishing
    // the signal. The queue keeps the node and its fragment intact.
    unsafe { node.nif_select_data() }
}
