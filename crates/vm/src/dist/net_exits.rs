//! A connection going down: `erts_do_net_exits`, the yielding cleanup of the monitors, links
//! and sequences of the connection, and killing a connection.
//!
//! Port of erts/emulator/beam/dist.c (erts_do_net_exits, con_monitor_link_seq_cleanup,
//! erts_kill_dist_connection), OTP-29.1.1.

use super::command::resume_dist_senders;
use super::connect::{abort_pending_connection_locally, delete_cache};
use super::elink;
use super::emon;
use super::out_queue::{
    clear_de_out_queues, de_qflags_read, de_qflags_read_set, erts_schedule_dist_command,
    free_de_out_queues, get_suspended_on_de,
};
use super::raw;
use crate::{Pid, node_tables};
use arinsal_term::Term;
use std::sync::atomic::Ordering;

/// `net_kernel` exited: kill every distribution controller port, abort the pending
/// connections and drop net_kernel's own `no_nodes` count; the node goes not-alive once the
/// last controller is gone.
// Port of erts/emulator/beam/dist.c:922 (erts_do_net_exits, `dep == erts_this_dist_entry`
// branch and the final dec_no_nodes), OTP-29.1.1.
fn net_kernel_exited(p: &mut crate::CP<'_>, reason: Term) {
    let reason_term = if reason == Term::atom(arinsal_term::atoms::NO_NETWORK) {
        Term::atom(arinsal_term::atoms::NO_NETWORK)
    } else {
        Term::atom(arinsal_term::atoms::NET_KERNEL_TERMINATED)
    };
    // The controllers of the hidden and visible (connected or exiting) entries and the
    // pending entries, under the read lock of erts_dist_table_rwmtx.
    let (dist_ctrl, pending) = {
        let table = node_tables::erts_dist_table_rlock();
        let no_dist_ctrl =
            table.count(node_tables::DeList::Hidden) + table.count(node_tables::DeList::Visible);
        let mut dist_ctrl = Vec::with_capacity(usize::try_from(no_dist_ctrl).unwrap_or(0));
        for list in [node_tables::DeList::Hidden, node_tables::DeList::Visible] {
            table.walk(list, |tdep| dist_ctrl.push(tdep.cid()));
        }
        let no_pending = table.count(node_tables::DeList::Pending);
        let mut pending = Vec::with_capacity(usize::try_from(no_pending).unwrap_or(0));
        table.walk(node_tables::DeList::Pending, |tdep| {
            pending.push(node_tables::DistEntryRef::from_live(tdep));
        });
        (dist_ctrl, pending)
    };
    for cid in dist_ctrl {
        if cid.is_port() {
            // erts_port_exit(NULL, ERTS_PORT_SIG_FLG_FORCE_SCHED, prt, ...): a port that is
            // gone needs no exit.
            crate::port::exit_port(p, cid, reason_term);
        } else if let Some(pid) = Pid::from_term(cid) {
            raw::schedule_kill_dist_ctrl_proc(pid);
        }
    }
    for dep in pending {
        let conn_id = dep.connection_id();
        abort_pending_connection_locally(&dep, conn_id);
    }
    node_tables::set_nodedown_reason(reason_term);
    node_tables::dec_no_nodes();
}

/// `erts_do_net_exits(dep, reason)` for the exit of an `F_DISTRIBUTION` process: net_kernel
/// (`dep == erts_this_dist_entry`) takes the node down, a process controller its
/// connection.
// Port of erts/emulator/beam/dist.c (erts_do_net_exits), OTP-29.1.1.
pub(crate) fn erts_do_net_exits(p: &mut crate::CP<'_>, dep: &node_tables::DistEntry, reason: Term) {
    if std::ptr::eq(node_tables::erts_this_dist_entry(), dep) {
        net_kernel_exited(p, reason)
    } else {
        erts_do_net_exits_ctrl(dep, reason)
    }
}

/// `erts_do_net_exits(dep, reason)` called from a distribution controller (port or
/// process) that exits: the connection goes down with `reason` (`{shutdown, R}` of a
/// process controller unwrapped to `R`), links and monitors over it are taken down, the
/// suspended senders resumed and the node monitors told `nodedown` (`connection_closed` for
/// `normal`).
// Port of erts/emulator/beam/dist.c:922 (erts_do_net_exits, "Call from distribution
// controller (port/process)"), OTP-29.1.1.
pub(crate) fn erts_do_net_exits_ctrl(dep: &node_tables::DistEntry, mut reason: Term) {
    dep.dist_cmd_scheduled.store(true, Ordering::SeqCst);
    let mut guard = dep.rwlock();
    let entry = &mut guard;
    let cid = dep.cid();
    if cid.is_port() {
        if dep.dist_cmd.is_scheduled() {
            // erts_port_task_abort(prt, &dep->dist_cmd).
            crate::port::port_tab_lookup_raw(cid, |port| {
                port.abort_task(&dep.dist_cmd);
            });
        }
    } else {
        debug_assert!(cid.is_pid());
        // Supervised distribution controllers may exit "normally" with {shutdown,Reason}.
        if let Ok(tpl) = arinsal_term::raw::Tuple::try_from(reason)
            && tpl.arity() == 2
            && tpl.get(0) == Some(Term::atom(arinsal_term::atoms::SHUTDOWN))
            && let Some(inner) = tpl.get(1)
        {
            reason = inner;
        }
    }
    let (dist, seq, flags, cache, suspendees, obuf) = {
        if entry.state == node_tables::ConnState::Exiting {
            debug_assert!(de_qflags_read(dep) & node_tables::ERTS_DE_QFLG_EXIT != 0);
        } else {
            debug_assert_eq!(entry.state, node_tables::ConnState::Connected);
            entry.state = node_tables::ConnState::Exiting;
            let q = dep.qlock();
            debug_assert!(de_qflags_read(dep) & node_tables::ERTS_DE_QFLG_EXIT == 0);
            de_qflags_read_set(dep, &q, node_tables::ERTS_DE_QFLG_EXIT);
        }
        let dist = entry.mld.take();
        let seq = std::mem::take(entry.rest.sequences.get_mut());
        let flags = entry.dflags;
        dep.input_handler.store(Term::NIL.word(), Ordering::Relaxed);
        let cache = entry.cache.take();
        let (obuf, suspendees) = {
            let mut q = dep.qlock();
            dep.in_.store(0, Ordering::Relaxed);
            dep.out.store(0, Ordering::Relaxed);
            let obuf = clear_de_out_queues(entry, &mut q);
            let suspendees = get_suspended_on_de(dep, &mut q, node_tables::ERTS_DE_QFLGS_ALL);
            (obuf, suspendees)
        };
        dep.notify.store(false, Ordering::Release);
        dep.dist_cmd_scheduled.store(false, Ordering::Relaxed);
        entry.rest.send = None;
        node_tables::erts_set_dist_entry_not_connected(dep, entry);
        entry.rest.pending_nodedown = true;
        (dist, seq, flags, cache, suspendees, obuf)
    };
    drop(guard);
    let nodedown_reason = if reason == Term::atom(arinsal_term::atoms::NORMAL) {
        Term::atom(arinsal_term::atoms::CONNECTION_CLOSED)
    } else {
        reason
    };
    let visibility = Term::atom(if flags & node_tables::DFLAG_PUBLISHED != 0 {
        arinsal_term::atoms::VISIBLE
    } else {
        arinsal_term::atoms::HIDDEN
    });
    let dep_ref = node_tables::DistEntryRef::from_live(dep);
    raw::schedule_con_monitor_link_seq_cleanup(
        dist,
        seq,
        Some(&dep_ref),
        visibility,
        nodedown_reason,
    );
    resume_dist_senders(suspendees);
    // delete_cache(cache).
    delete_cache(cache);
    free_de_out_queues(dep, obuf);
    // Port of erts/emulator/beam/dist.c:1114 (erts_do_net_exits: dec_no_nodes).
    node_tables::dec_no_nodes();
}

/// Detached distribution lists and trees with the cursor of the current phase.
// Port of erts/emulator/beam/dist.c (ErtsConMonLnkSeqCleanup), OTP-29.1.1.
#[repr(C)]
pub(super) struct ErtsConMonLnkSeqCleanup {
    pub(super) state: ErtsConMonLnkSeqCleanupState,
    pub(super) connection_id: u32,
    pub(super) dist: Option<crate::monitor_link::MonLnkDistCleanup>,
    pub(super) seq: raw::DistSeqTree,
    pub(super) dep: Option<node_tables::DistEntryRef>,
    pub(super) nodename: Term,
    pub(super) visibility: Term,
    pub(super) reason: Term,
    pub(super) oh: arinsal_term::message::InlineHeapOwners,
    pub(super) heap: [std::mem::MaybeUninit<u64>; 0],
}

type MonLnkListYieldState = crate::monitor_link::MonLnkListYieldState;
type MonLnkTreeYieldState =
    crate::monitor_link::MonLnkTreeYieldState<crate::proc_create::ProcessMonitor>;

// Port of erts/emulator/beam/dist.c (ErtsConMonLnkSeqCleanupState), OTP-29.1.1.
pub(super) enum ErtsConMonLnkSeqCleanupState {
    Links(MonLnkListYieldState),
    Monitors(MonLnkListYieldState),
    OnameMonitors(Option<MonLnkTreeYieldState>),
    PendSpawnExitMonitors(Option<MonLnkTreeYieldState>),
    Sequences(Option<raw::SeqYieldState>),
    NodeMonitors,
}

// dist.c: the cost shared by link_connection_down and monitor_connection_down.
pub(super) const ERTS_MON_LNK_FIRE_REDS: isize = 40;

// Port of erts/emulator/beam/dist.c (con_monitor_link_seq_cleanup), OTP-29.1.1.
pub(super) fn cleanup_connection(cleanup_state: &mut ErtsConMonLnkSeqCleanup) -> bool {
    let mut reds = arinsal_erts_process::CONTEXT_REDS_SYS as isize;
    use ErtsConMonLnkSeqCleanupState::*;
    loop {
        let (remaining, next) = match &mut cleanup_state.state {
            Links(cursor) => (
                cleanup_state
                    .dist
                    .as_mut()
                    .expect("detached mld")
                    .links_foreach_delete_yielding(cursor, reds, |link, _| {
                        elink::link_connection_down(link)
                    }),
                Monitors(MonLnkListYieldState::default()),
            ),
            Monitors(cursor) => (
                cleanup_state
                    .dist
                    .as_mut()
                    .expect("detached mld")
                    .monitors_foreach_delete_yielding(cursor, reds, |monitor, _| {
                        emon::monitor_connection_down(monitor)
                    }),
                OnameMonitors(None),
            ),
            OnameMonitors(cursor) => (
                cleanup_state
                    .dist
                    .as_mut()
                    .expect("detached mld")
                    .name_monitors_foreach_delete_yielding(cursor, reds, |monitor, _| {
                        emon::monitor_connection_down(monitor)
                    }),
                PendSpawnExitMonitors(None),
            ),
            PendSpawnExitMonitors(cursor) => {
                let remaining = cleanup_state
                    .dist
                    .as_mut()
                    .expect("detached mld")
                    .pend_spawn_exit_foreach_delete_yielding(cursor, reds, |monitor, _| {
                        emon::dist_pend_spawn_exit_connection_down(monitor)
                    });
                if remaining > 0 {
                    cleanup_state.dist.take().expect("detached mld").release();
                }
                (remaining, Sequences(None))
            }
            Sequences(cursor) => (
                raw::erts_dist_seq_tree_foreach_delete_yielding(
                    &mut cleanup_state.seq,
                    cursor,
                    reds,
                ),
                NodeMonitors,
            ),
            NodeMonitors => {
                if let Some(dep) = cleanup_state.dep.take() {
                    node_tables::send_nodes_mon_msgs(
                        Term::atom(arinsal_term::atoms::NODEDOWN),
                        cleanup_state.nodename,
                        cleanup_state.connection_id,
                        cleanup_state.visibility,
                        cleanup_state.reason,
                    );
                    let waiter = {
                        let entry = dep.rwlock();
                        debug_assert!(matches!(
                            entry.state,
                            node_tables::ConnState::Idle | node_tables::ConnState::Pending
                        ));
                        debug_assert!(entry.rest.pending_nodedown);
                        let waiter = entry.rest.suspended_nodeup.take();
                        entry.rest.pending_nodedown = false;
                        waiter
                    };
                    drop(dep);
                    if let Some(waiter) = waiter {
                        waiter.erts_resume();
                    }
                }
                return true;
            }
        };
        if remaining <= 0 {
            return false;
        }
        reds = remaining;
        cleanup_state.state = next;
    }
}

/// `erts_kill_dist_connection(dep, conn_id)`: a connected entry of that connection goes
/// `EXITING`; a port controller gets the dist command task, which terminates the port
/// (`killed`) and so runs `erts_do_net_exits`.
// Port of erts/emulator/beam/dist.c (erts_kill_dist_connection, kill_connection),
// OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_kill_dist_connection(
    dep: &arinsal_term::DistEntryHead,
    connection_id: u32,
) {
    let dep = node_tables::raw::dist_entry_of_head(dep);
    let mut entry = dep.rwlock();
    if dep.connection_id() != connection_id || entry.state != node_tables::ConnState::Connected {
        return;
    }
    entry.state = node_tables::ConnState::Exiting;
    {
        let q = dep.qlock();
        debug_assert!(de_qflags_read(dep) & node_tables::ERTS_DE_QFLG_EXIT == 0);
        de_qflags_read_set(dep, &q, node_tables::ERTS_DE_QFLG_EXIT);
    }
    let cid = dep.cid();
    if cid.is_port() {
        erts_schedule_dist_command(dep, cid);
    } else if let Some(pid) = Pid::from_term(cid) {
        raw::schedule_kill_dist_ctrl_proc(pid);
    }
}
const _: arinsal_external::ErtsKillDistConnectionFn = erts_kill_dist_connection;
