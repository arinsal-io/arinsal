//! Distribution controller state and the VM side of the controller BIFs.
//!
//! Control tuples and packet framing follow `erts/emulator/beam/dist.c` in
//! OTP-29.1.1. Socket ownership remains in Erlang's distribution modules.

use crate::natives::bif::erts_bif_prep_error;
use arinsal_term::dist_ext::{ErtsDistExternal, ErtsDistExternalData};
use arinsal_term::{Term, TermBuilder};

mod bifs;
mod command;
mod connect;
mod controller;
mod dsig;
mod elink;
mod emon;
mod info;
mod net_exits;
mod net_message;
mod out_queue;
pub(crate) mod raw;
mod send;
mod spawn;
pub(crate) use bifs::{
    dist_ctrl_get_data_notification_1, dist_ctrl_get_opt_2, dist_ctrl_input_handler_2,
    dist_ctrl_set_opt_3, dist_get_stat_1, erts_internal_abort_pending_connection_2,
    erts_internal_create_dist_channel_3, erts_internal_get_creation_0, erts_internal_get_dflags_0,
    erts_internal_new_connection_1, net_kernel_dflag_unicode_io_1, node_0, node_1,
};
pub(crate) use command::{DistSend, dist_cmd, erts_dist_port_not_busy};
#[cfg(test)]
pub(crate) use connect::abort_pending_connection_locally;
use connect::erts_auto_connect;
pub(crate) use connect::{
    SetupConnDistCtrl, erts_abort_pending_connection_rwunlock, erts_dist_cache_size,
    erts_is_this_node_alive, init_dist_dflags_record,
};
pub(crate) use controller::{
    ERL_REFC_BITS_SIZE, dmonitor_node_trap, get_data, init_dist_trap_exports, put_data,
};
pub(crate) use dsig::{
    DsigPrep, DsigSendRes, DspLock, ErtsDSigSendContext, TERM_TO_BINARY_LOOP_FACTOR,
    dsend_continue, dsig_send_ctl, erts_dsend_export_trap_context, erts_dsig_prepare,
    erts_dsig_send,
};
pub(crate) use elink::{
    proc_exit_handle_dist_link, proc_exit_handle_link, reply_dist_unlink_ack,
    send_link_exit_noconnection,
};
pub(crate) use emon::{
    DemonitorRes, RemoteObject, demonitor_dist_proc, dist_demonitor_origin, handle_dist_demonitor,
    insert_spawn_child_monitor, proc_exit_handle_dist_monitor, proc_exit_handle_target,
    release_origin, remote_object,
};
pub(crate) use info::{distribution_info, erts_dist_print_procs_suspended_on_de};
use net_exits::{
    ERTS_MON_LNK_FIRE_REDS, ErtsConMonLnkSeqCleanup, ErtsConMonLnkSeqCleanupState,
    cleanup_connection,
};
pub(crate) use net_exits::{erts_do_net_exits, erts_do_net_exits_ctrl, erts_kill_dist_connection};
pub(crate) use net_message::{
    DistInput, ctl_external_pid, ctl_is_internal_ref, ctl_is_pid, ctl_is_this_node,
    erts_net_message,
};
pub(crate) use out_queue::{ERTS_DIST_BUF_BUSY_LIMIT, erts_dist_buf_busy_limit};
use out_queue::{
    de_qflags_read, de_qflags_read_set, erts_schedule_dist_command, notify_dist_data, update_qsizes,
};
use send::{copy_to_proc_heap, proc_exit_dist_send_result};
pub(crate) use send::{
    erts_dsig_send_msg, exit2_remote, link_remote, local_pid_term, monitor_dist_entry,
    monitor_remote, name_node_tuple, unlink_remote,
};
pub(crate) use spawn::{
    handle_dist_spawn_reply_exiting, pend_spawn_exit_parent_setup,
    proc_exit_handle_pend_spawn_monitors, spawn_reply_abandoned, spawn_request_abandon,
};

fn tuple(p: &mut crate::CP<'_>, values: Vec<Term>) -> Term {
    TermBuilder::new(p.heap_mut()).tuple(&values)
}

fn boolean(value: bool) -> Term {
    Term::atom(if value {
        arinsal_term::atoms::TRUE
    } else {
        arinsal_term::atoms::FALSE
    })
}
fn boolean_value(term: Term) -> Option<bool> {
    match term.as_atom()? {
        arinsal_term::atoms::TRUE => Some(true),
        arinsal_term::atoms::FALSE => Some(false),
        _ => None,
    }
}
fn integer(value: u64) -> Term {
    Term::small(value as i64).expect("controller statistic fits small int")
}
/// `BIF_ERROR(BIF_P, BADARG)` of a BIF helper: `THE_NON_VALUE` with `freason = BADARG`.
// Port of erts/emulator/beam/bif.h (BIF_ERROR), OTP-29.1.1.
fn badarg(p: &mut crate::CP<'_>) -> Term {
    erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG)
}

#[cfg(test)]
mod external_dist_tests;

#[cfg(test)]
mod tests;
