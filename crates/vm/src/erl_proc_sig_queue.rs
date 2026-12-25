// Port of erts/emulator/beam/erl_proc_sig_queue.c, OTP-29.1.1.

mod altact;
pub(crate) mod bif;
mod direct;
mod enqueue;
pub(crate) mod handle;
pub(crate) mod links;
pub(crate) mod mailbox;
#[path = "erl_proc_sig_queue/process_info/raw.rs"]
mod process_info_raw;
pub(crate) mod queues;
mod raw;
pub(crate) mod receive;
mod requests;
pub(crate) use requests::{erts_proc_sig_check_wait_dirty_handle_signals, wake_handle_signals};
mod types;

pub(crate) use direct::{
    collect_after_reply, give_back_unfetched, try_apply_held_monitor, try_push_private, try_unlink,
};
pub(crate) use enqueue::{PendingSlot, init_dirty_signal_handlers};
pub use enqueue::{
    erts_internal_dirty_process_handle_signals_1, erts_proc_notify_new_message,
    erts_proc_sig_send_link, erts_proc_sig_send_monitor, erts_proc_sig_send_nif_select,
    erts_schedule_sched_sig_notify,
};
pub(crate) use enqueue::{erts_proc_sig_send_pending, proc_queue_signal, with_pending_slot};
pub use process_info_raw::ProcessInfoRequest;
pub(crate) use requests::*;
pub use types::{
    DistUnlinkOp, Event, LiteralAreaCopyRequest, Signal, plain_event_node,
    plain_event_node_with_fragment, signal_event_node_with_fragment,
};
