//! External links: the distribution side of links between a local and a remote process.
//!
//! Port of the `ERTS_LNK_TYPE_DIST_PROC` paths of erts/emulator/beam/dist.c (DOP_LINK,
//! DOP_EXIT, DOP_EXIT2, DOP_UNLINK_ID, DOP_UNLINK_ID_ACK), erl_proc_sig_queue.c
//! (erts_proc_sig_send_dist_*, reply_dist_unlink_ack, erts_proc_sig_send_link_exit_noconnection),
//! erl_process.c (erts_proc_exit_handle_link) and bif.c (link_opt, unlink_1), OTP-29.1.1.

use super::{CtlHeap, DsigSend, badarg, dsig_send_ctl, local_pid_term};
use crate::Process;
use crate::monitor_link::{Link, node_type};
use crate::node_tables;
use crate::process::Message;
use arinsal_etf::OwnedTerm;
use arinsal_sched::{Pid, Signal, plain_event_node};
use arinsal_term::{Term, global_atoms};
use std::sync::Arc;

/// The proc half of an external link in transit as a [`Signal::DistLink`] (erts queues
/// `&ldp->proc` itself). A half dropped without reaching a link tree takes its dist half out of
/// the connection, as erts does when the signal cannot be queued.
pub(crate) struct DistLinkHalf(std::sync::Mutex<Option<Link>>);

impl DistLinkHalf {
    fn new(link: Link) -> Self {
        Self(std::sync::Mutex::new(Some(link)))
    }

    /// Take the link half.
    pub(crate) fn take_half(&self) -> Option<Link> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// Take the link half out of a [`Signal::DistLink`] payload.
    pub(crate) fn take(shared: &arinsal_sched::SharedPayload) -> Option<Link> {
        shared
            .0
            .downcast_ref::<Self>()?
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}

impl Drop for DistLinkHalf {
    fn drop(&mut self) {
        let link = self
            .0
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(link) = link {
            let deleted = link.dist_delete_other();
            link.release_external(deleted);
        }
    }
}

/// The external link of a successful `spawn_request` with link, from `parent` to the child
/// `result`, its dist half put into the connection.
// Port of erts/emulator/beam/dist.c (erts_net_message, DOP_SPAWN_REPLY), OTP-29.1.1.
pub(super) fn spawn_reply_link(
    runtime: &crate::process::Runtime,
    handle: u64,
    parent: Pid,
    remote: Term,
) -> Result<DistLinkHalf, crate::VmError> {
    let (_node, _connection_id, mld) = connection_of_handle(handle).ok_or_else(badarg)?;
    let (proc_half, dist_half) =
        Link::create_external(node_type::LINK_DIST_PROC, parent.into(), remote);
    if let Err(dist_half) = dist_half.dist_insert(&mld) {
        send_link_exit_noconnection(runtime, dist_half);
    }
    Ok(DistLinkHalf::new(proc_half))
}

/// The node name, connection id and `mld` of the connection with handle `handle`.
pub(super) fn connection_of_handle(
    handle: u64,
) -> Option<(String, u32, Arc<crate::monitor_link::MonLnkDist>)> {
    let dep = node_tables::lock().dep_by_handle(handle)?;
    let entry = dep.lock();
    Some((entry.name.clone(), entry.connection_id, entry.mld.clone()?))
}

/// `erts_dsig_prepare(dep)` with a connection id check, then send: queue `control` on the
/// connection to `nodename` only if it is still connection `connection_id` (connected or
/// pending). Never sets up a connection.
pub(super) fn send_on_connection(
    runtime: &crate::process::Runtime,
    nodename: u32,
    connection_id: u32,
    control: Term,
    payload: Option<Term>,
) {
    let Some(node) = global_atoms().text(arinsal_term::Atom(nodename)) else {
        return;
    };
    let Some(dep) = node_tables::find_dist_entry(node) else {
        return;
    };
    let handle = {
        let mut entry = dep.lock();
        if entry.connection_id != connection_id {
            return;
        }
        match entry.state {
            node_tables::ConnState::Connected => match entry.dist.as_ref() {
                Some(state) => state.handle,
                None => return,
            },
            node_tables::ConnState::Pending => {
                if let Ok(signal) =
                    node_tables::encode_pending(control, payload, super::dsig_from(None))
                {
                    entry.pending_out.push_back(signal);
                }
                return;
            }
            _ => return,
        }
    };
    let _ = super::emit_control_message_on_entry(runtime, &dep, handle, control, payload);
}

/// Whether the connection to `node` is up with this id (for a reply on the same connection).
pub(super) fn exit_payload_flag(nodename: u32) -> bool {
    let Some(node) = global_atoms().text(arinsal_term::Atom(nodename)) else {
        return false;
    };
    node_tables::find_dist_entry(node).is_some_and(|dep| {
        dep.lock()
            .dist
            .as_ref()
            .is_some_and(|state| state.flags & node_tables::DFLAG_EXIT_PAYLOAD != 0)
    })
}

/// `erts_dsig_send_exit_tt(ctx, from, to, reason)` on connection `connection_id`.
pub(super) fn send_exit(
    runtime: &crate::process::Runtime,
    nodename: u32,
    connection_id: u32,
    local: Pid,
    remote: Term,
    reason: Term,
) {
    send_exit_from(
        runtime,
        nodename,
        connection_id,
        local_pid_term(local),
        remote,
        reason,
    );
}

/// [`send_exit`] from any `from` term: the `noproc` reply to a `DOP_LINK` names the link
/// target as the remote sent it (an old incarnation of this node included).
// Port of erts/emulator/beam/dist.c (erts_dsig_send_exit_tt), OTP-29.1.1.
fn send_exit_from(
    runtime: &crate::process::Runtime,
    nodename: u32,
    connection_id: u32,
    from: Term,
    remote: Term,
    reason: Term,
) {
    let mut ctl = CtlHeap::new();
    let built = if exit_payload_flag(nodename) {
        ctl.control(24, &[from, remote]).map(|c| (c, Some(reason)))
    } else {
        ctl.control(3, &[from, remote, reason]).map(|c| (c, None))
    };
    if let Ok((control, payload)) = built {
        send_on_connection(runtime, nodename, connection_id, control, payload);
    }
}

/// Incoming `DOP_LINK` from the external `remote` to `to`: create the external link, put its
/// dist half into the connection and queue its proc half to the local process; an old
/// incarnation of this node or a dead process gets a `noproc` exit back.
// Port of erts/emulator/beam/dist.c (erts_net_message, DOP_LINK), OTP-29.1.1.
pub(super) fn incoming_link(
    runtime: &crate::process::Runtime,
    handle: u64,
    remote: Term,
    to: Term,
) -> Result<(), crate::VmError> {
    let (_node, connection_id, mld) = connection_of_handle(handle).ok_or_else(badarg)?;
    if let Some(to) = Pid::from_term(to) {
        let (proc_half, dist_half) =
            Link::create_external(node_type::LINK_DIST_PROC, to.into(), remote);
        let not_inserted = dist_half.dist_insert(&mld).err();
        let signal = Signal::DistLink(arinsal_sched::SharedPayload(Arc::new(DistLinkHalf::new(
            proc_half,
        ))));
        if runtime
            .scheduler()?
            .signal_ordered_node(remote, to, plain_event_node(signal))
            .is_ok()
        {
            if let Some(dist_half) = not_inserted {
                // Race: connection already down => send link exit.
                send_link_exit_noconnection(runtime, dist_half);
            }
            return Ok(());
        }
        // The dropped signal took the dist half out of the connection and released both.
        drop(not_inserted);
    }
    // Failed to send signal or old incarnation: reply noproc.
    send_exit_from(
        runtime,
        mld.nodename,
        connection_id,
        to,
        remote,
        Term::atom(arinsal_term::atoms::NOPROC),
    );
    Ok(())
}

/// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_link_exit_noconnection),
/// OTP-29.1.1: the `noconnection` exit of the local end of `dist_half`, marked with the link's
/// connection so that it leaves a link made over a newer connection alone.
pub(crate) fn send_link_exit_noconnection(runtime: &crate::process::Runtime, dist_half: Link) {
    let view = dist_half.view();
    let from = view.external_pid().expect("distributed link pid");
    let local = view.external_local().expect("distributed link local pid");
    let dist = view.external_dist().expect("distributed link connection");
    let from_tag = Term::atom(arinsal_term::Atom(dist.nodename));
    let to = Pid::from_internal(local);
    if let Ok(scheduler) = runtime.scheduler() {
        let node = Message::link_exit_signal(
            from_tag,
            from,
            Term::atom(arinsal_term::atoms::NOCONNECTION),
            Some(dist.connection_id),
            Term::NIL,
        );
        scheduler.proc_queue_signal(from, to, node);
    }
    drop(dist_half);
}

/// The links of a connection that went down (dist.c link_connection_down for each link of
/// `mld->links`).
pub(super) fn links_connection_down(
    runtime: &crate::process::Runtime,
    mld: Option<Arc<crate::monitor_link::MonLnkDist>>,
) {
    let Some(mld) = mld else {
        return;
    };
    for dist_half in mld.take_links() {
        send_link_exit_noconnection(runtime, dist_half);
    }
}

/// Incoming `DOP_EXIT`/`DOP_PAYLOAD_EXIT` (`linked`) or `DOP_EXIT2`/`DOP_PAYLOAD_EXIT2` (also an
/// exit `DOP_ALTACT_SIG_SEND`): `send_gen_exit_signal(NULL, dep->sysname, from, am_process, to,
/// op, reason, dist_ext, hfrag, NIL, token, 0, 0, 0, prio)`. `to` is a pid or an alias of the
/// process `pid`; `reason` is `THE_NON_VALUE` when `dist_ext` holds it encoded.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_dist_link_exit and
// erts_proc_sig_send_dist_exit), OTP-29.1.1.
#[allow(clippy::too_many_arguments)] // The fields are those of send_gen_exit_signal.
pub(super) fn send_dist_exit(
    scheduler: &arinsal_sched::Scheduler<crate::Process>,
    sysname: arinsal_term::Atom,
    from: Term,
    to: Term,
    pid: Pid,
    linked: bool,
    reason: Term,
    dist_ext: Option<super::DistInput<'_>>,
    token: Term,
    prio: bool,
) {
    use arinsal_term::message::sigtag;
    let alias = to.is_pointer();
    let node = Message::gen_exit_signal(
        if linked {
            sigtag::OP_EXIT_LINKED
        } else {
            sigtag::OP_EXIT
        },
        Term::atom(sysname),
        from,
        Term::atom(arinsal_term::atoms::PROCESS),
        alias,
        if alias { to } else { Term::NIL },
        reason,
        dist_ext,
        token,
        false,
        None,
        prio,
    );
    // A dead process takes the signal along (dist.c: "Process not alive").
    scheduler.proc_queue_signal(from, pid, node);
}

/// Incoming `DOP_UNLINK_ID` (`ack == false`) or `DOP_UNLINK_ID_ACK`.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_dist_unlink and
// erts_proc_sig_send_dist_unlink_ack), OTP-29.1.1.
pub(super) fn incoming_unlink(
    runtime: &crate::process::Runtime,
    handle: u64,
    id: u64,
    remote: Term,
    to: Pid,
    ack: bool,
) -> Result<(), crate::VmError> {
    let (_node, connection_id, mld) = connection_of_handle(handle).ok_or_else(badarg)?;
    let op = Box::new(arinsal_sched::DistUnlinkOp {
        nodename: mld.nodename,
        connection_id,
        local: to,
        remote: arinsal_term::raw::InlineExternalPid::copy_from(remote),
        id,
    });
    let signal = if ack {
        Signal::DistUnlinkAck(op)
    } else {
        Signal::DistUnlink(op)
    };
    if let Err(error) =
        runtime
            .scheduler()?
            .signal_ordered_node(remote, to, plain_event_node(signal))
        && let Signal::DistUnlink(op) = error.into_parts().1
    {
        reply_dist_unlink_ack(runtime, &op);
    }
    Ok(())
}

/// Port of erts/emulator/beam/erl_proc_sig_queue.c (reply_dist_unlink_ack), OTP-29.1.1: the
/// ack goes out only on the connection the unlink arrived on.
pub(crate) fn reply_dist_unlink_ack(
    runtime: &crate::process::Runtime,
    op: &arinsal_sched::DistUnlinkOp,
) {
    if op.id == 0 {
        return;
    }
    // erts_dsig_send_unlink_ack: {DOP_UNLINK_ID_ACK, Id, Local, Remote}.
    let mut ctl = CtlHeap::new();
    let remote = op.remote.term();
    let Ok(id) = ctl.owned(&OwnedTerm::Int(op.id as i64)) else {
        return;
    };
    if let Ok(control) = ctl.control(36, &[id, local_pid_term(op.local), remote]) {
        send_on_connection(runtime, op.nodename, op.connection_id, control, None);
    }
}

/// The `ERTS_LNK_TYPE_DIST_PROC` case of erts_proc_exit_handle_link: the local process `local`
/// exits (or a link reached it while exiting, with `noproc`), so the remote end gets an exit
/// signal over the connection the link was made on, unless an unlink is pending.
// Port of erts/emulator/beam/erl_process.c (erts_proc_exit_handle_link), OTP-29.1.1.
pub(crate) fn proc_exit_handle_link(
    runtime: &crate::process::Runtime,
    local: Pid,
    link: Link,
    reason: Term,
) {
    let view = link.view();
    let remote = view.external_pid();
    let unlinking = view.unlinking() != 0;
    let dist = view
        .external_dist()
        .map(|dist| (dist.nodename, dist.connection_id));
    let deleted = link.dist_delete_other();
    if !unlinking && let (Some(remote), Some((nodename, connection_id))) = (remote, dist) {
        send_exit(runtime, nodename, connection_id, local, remote, reason);
    }
    link.release_external(deleted);
}

/// The `ERTS_LNK_TYPE_DIST_PROC` link of an exiting process with a non-immediate reason, sent
/// from the `ERTS_CONTINUE_EXIT_DIST_LINKS` phase: `erts_dsig_prepare` with the process
/// (no connect, may suspend and trap), `erts_dsig_send_exit_tt` on `reds` reductions; returns
/// the reductions it used.
// Port of erts/emulator/beam/erl_process.c:13981-14066 (erts_proc_exit_handle_dist_link),
// OTP-29.1.1.
pub(crate) fn proc_exit_handle_dist_link(
    process: &mut crate::Process,
    ctx: &mut arinsal_sched::RunCtx<'_, crate::Process>,
    link: Link,
    reason: Term,
    reds: i32,
    pectxt: &mut super::ProcExitDistYield<'_>,
) -> i32 {
    let view = link.view();
    let remote = view
        .external_pid()
        .expect("a dist proc link names an external pid");
    let connection_id = view
        .external_dist()
        .expect("a dist proc link has its connection")
        .connection_id;
    let deleted = link.dist_delete_other();
    let mut reds_consumed = 0;
    if let Some(dep) = super::monitor_dist_entry(remote)
        && let Ok(super::DsigPrepare::Connected {
            connection_id: cid,
            dflags,
            ..
        }) = super::dsig_prepare(process, ctx, &dep, false, true)
        && cid == connection_id
    {
        // erts_dsig_send_exit_tt: DOP_PAYLOAD_EXIT with the reason as payload, or DOP_EXIT.
        let mut ctl = CtlHeap::new();
        let local = local_pid_term(ctx.pid());
        let built = if dflags & node_tables::DFLAG_EXIT_PAYLOAD != 0 {
            ctl.control(24, &[local, remote]).map(|c| (c, Some(reason)))
        } else {
            ctl.control(3, &[local, remote, reason]).map(|c| (c, None))
        };
        if let Ok((control, payload)) = built {
            reds_consumed =
                super::proc_exit_dist_send(process, ctx, &dep, cid, control, payload, reds, pectxt);
        }
    }
    link.release_external(deleted);
    reds_consumed
}

/// `link(Pid, Options)` for an external pid.
// Port of erts/emulator/beam/bif.c:136-365 (link_opt: is_external_pid), OTP-29.1.1.
pub(super) fn link_external(
    process: &mut crate::Process,
    ctx: &mut arinsal_sched::RunCtx<'_, crate::Process>,
    dep: &node_tables::DistEntryRef,
    target: Term,
    priority: bool,
) -> Result<Term, crate::VmError> {
    let remote = target;
    let me = ctx.pid();
    // `created` comes with the new link's dist half; an existing link being unlinked comes
    // with the connection it was made on and a prepared replacement (`pelnk`).
    let (dist_half, old_connection, prepared, was_priority, unlinking) = {
        let (mut link, dist_half) =
            process
                .links
                .lookup_create_external(node_type::LINK_DIST_PROC, me.into(), remote);
        let was_priority = link.view().is_priority();
        let unlinking = link.view().unlinking() != 0;
        link.set_priority(priority);
        match dist_half {
            Some(dist_half) => (Some(dist_half), None, None, was_priority, false),
            None => {
                if !unlinking {
                    (None, None, None, was_priority, false)
                } else {
                    let old_connection = link.view().external_dist().map(|dist| dist.connection_id);
                    let (mut proc_half, dist_half) =
                        Link::create_external(node_type::LINK_DIST_PROC, me.into(), remote);
                    proc_half.view_mut().set_priority(priority);
                    (
                        None,
                        old_connection,
                        Some((proc_half, dist_half)),
                        was_priority,
                        true,
                    )
                }
            }
        }
    };
    match (was_priority, priority) {
        (false, true) => process.prio_item_added(crate::receive::PrioItemType::Link),
        (true, false) => Process::prio_item_deleted(
            &mut process.inbox,
            &mut process.psd,
            &mut process.heap.abi.sig_qs.recv_mrk_blk,
            crate::receive::PrioItemType::Link,
        ),
        _ => {}
    }
    if dist_half.is_none() && prepared.is_none() && !unlinking {
        return Ok(Term::atom(arinsal_term::atoms::TRUE));
    }
    let runtime = process.runtime;
    match super::dsig_prepare(process, ctx, dep, true, true)? {
        super::DsigPrepare::NotAlive | super::DsigPrepare::NotConnected => {
            let mut dist_half = match (dist_half, prepared) {
                (Some(dist_half), _) => dist_half,
                // Unlinking an old link of an old connection: replace it with the prepared
                // one (`erts_link_tree_replace`, then `erts_link_release(rlnk)`).
                (None, Some((proc_half, dist_half))) => {
                    replace_proc_half(process, remote, proc_half, false);
                    dist_half
                }
                (None, None) => unreachable!("an existing link is replaced"),
            };
            dist_half.view_mut().set_dead_dist(dep.sysname.0);
            send_link_exit_noconnection(runtime, dist_half);
        }
        super::DsigPrepare::Connected {
            connection_id, mld, ..
        } => {
            let inserting = match (dist_half, prepared) {
                (Some(dist_half), _) => Some(dist_half),
                (None, Some((proc_half, dist_half))) if old_connection != Some(connection_id) => {
                    // Unlinking an old link of an old connection: replace it, taking the old
                    // dist half out of its connection (`erts_link_dist_delete`).
                    replace_proc_half(process, remote, proc_half, true);
                    Some(dist_half)
                }
                (None, prepared) => {
                    // The same connection: the unlink is cancelled; `pelnk` is released.
                    if let Some((proc_half, dist_half)) = prepared {
                        Link::release_both(proc_half, dist_half);
                    }
                    if let Some(mut link) = process.links.get_external_mut(remote) {
                        link.set_unlinking(0);
                    }
                    None
                }
            };
            if let Some(dist_half) = inserting
                && let Err(dist_half) = dist_half.dist_insert(&mld)
            {
                // The connection went down after the prepare.
                send_link_exit_noconnection(runtime, dist_half);
            }
            // erts_dsig_send_link: {DOP_LINK, Local, Remote}.
            let mut ctl = CtlHeap::new();
            let control = ctl.control(1, &[local_pid_term(me), target])?;
            if dsig_send_ctl(process, ctx, dep, connection_id, control)? == DsigSend::Yield {
                return Ok(crate::natives::bif::erts_bif_prep_yield_return(
                    process,
                    Term::atom(arinsal_term::atoms::TRUE),
                ));
            }
        }
        super::DsigPrepare::WouldSuspend => unreachable!("link allows suspension"),
    }
    Ok(Term::atom(arinsal_term::atoms::TRUE))
}

/// `erts_link_tree_replace` of the proc half keyed by `remote` with `proc_half`, then the
/// release of the old half: with its dist half when `delete_dist` takes that out of its
/// connection (`erts_link_release_both`), else alone (`erts_link_release`).
fn replace_proc_half(
    process: &mut crate::Process,
    remote: Term,
    proc_half: Link,
    delete_dist: bool,
) {
    if let Some(old) = process.links.remove_external(remote) {
        let deleted = delete_dist && old.dist_delete_other();
        old.release_external(deleted);
    }
    process.links.insert(proc_half);
}

/// `unlink(Pid)` for an external pid.
// Port of erts/emulator/beam/bif.c (unlink_1, ERTS_LNK_TYPE_DIST_PROC), OTP-29.1.1.
pub(super) fn unlink_external(
    process: &mut crate::Process,
    ctx: &mut arinsal_sched::RunCtx<'_, crate::Process>,
    dep: &node_tables::DistEntryRef,
    target: Term,
) -> Result<Term, crate::VmError> {
    let id = process.next_ref();
    let (connection_id, was_priority) = {
        let Some(mut link) = process.links.get_external_mut(target) else {
            return Ok(Term::atom(arinsal_term::atoms::TRUE));
        };
        if link.view().unlinking() != 0 {
            return Ok(Term::atom(arinsal_term::atoms::TRUE));
        }
        let was_priority = link.view().is_priority();
        link.set_priority(false);
        link.set_unlinking(id);
        (
            link.view().external_dist().map(|dist| dist.connection_id),
            was_priority,
        )
    };
    // Port of bif.c:1318 (unlink_clear_prio): the process stops accepting priority link
    // messages as soon as unlink starts, before the unlink acknowledgement.
    if was_priority {
        Process::prio_item_deleted(
            &mut process.inbox,
            &mut process.psd,
            &mut process.heap.abi.sig_qs.recv_mrk_blk,
            crate::receive::PrioItemType::Link,
        );
    }
    let current = {
        let entry = dep.lock();
        matches!(
            entry.state,
            node_tables::ConnState::Connected | node_tables::ConnState::Pending
        )
        .then_some(entry.connection_id)
    };
    // Not connected, or connected over another connection than the one the link was set up
    // on: nothing is sent and the link waits, unlinking, for its `noconnection` exit.
    if let Some(cur_id) = current
        && current == connection_id
    {
        // erts_dsig_send_unlink: {DOP_UNLINK_ID, Id, Local, Remote}.
        let mut ctl = CtlHeap::new();
        let fields = [
            ctl.owned(&OwnedTerm::Int(id as i64))?,
            local_pid_term(ctx.pid()),
            target,
        ];
        let control = ctl.control(35, &fields)?;
        if dsig_send_ctl(process, ctx, dep, cur_id, control)? == DsigSend::Yield {
            return Ok(crate::natives::bif::erts_bif_prep_yield_return(
                process,
                Term::atom(arinsal_term::atoms::TRUE),
            ));
        }
    }
    Ok(Term::atom(arinsal_term::atoms::TRUE))
}
