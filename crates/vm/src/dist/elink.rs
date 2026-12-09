//! External links: the distribution side of links between a local and a remote process.
//!
//! Port of the `ERTS_LNK_TYPE_DIST_PROC` paths of erts/emulator/beam/dist.c (DOP_LINK,
//! DOP_EXIT, DOP_EXIT2, DOP_UNLINK_ID, DOP_UNLINK_ID_ACK), erl_proc_sig_queue.c
//! (erts_proc_sig_send_dist_*, reply_dist_unlink_ack, erts_proc_sig_send_link_exit_noconnection),
//! erl_process.c (erts_proc_exit_handle_link) and bif.c (link_opt, unlink_1), OTP-29.1.1.

use super::{
    DsigPrep, DsigSendRes, DspLock, ErtsDSigSendContext, dsig_send_ctl, erts_dsig_prepare,
    erts_dsig_send, local_pid_term,
};
use crate::Process;
use crate::monitor_link::{Link, node_type};
use crate::node_tables;
use crate::{Pid, Signal, plain_event_node};
use arinsal_term::Term;
use std::sync::Arc;

/// The proc half of an external link in transit as a [`Signal::DistLink`] (erts queues
/// `&ldp->proc` itself). A half dropped without reaching a link tree takes its dist half out of
/// the connection, as erts does when the signal cannot be queued.
pub(crate) struct DistLinkHalf(std::sync::Mutex<Option<Link>>);

impl DistLinkHalf {
    fn new(link: Link) -> Self {
        Self(std::sync::Mutex::new(Some(link)))
    }

    /// `lnk_func` of the proc half a [`Signal::DistLink`] payload still holds.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_debug_foreach_sig,
    // ERTS_SIG_Q_OP_LINK), OTP-29.1.1.
    pub(crate) fn with_view(
        shared: &crate::SharedPayload,
        f: impl FnOnce(arinsal_term::monitor_link::LinkRef<'_>),
    ) {
        let Some(half) = shared.0.downcast_ref::<Self>() else {
            return;
        };
        let link = half
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(link) = link.as_ref() {
            f(link.view());
        }
    }

    /// Take the link half out of a [`Signal::DistLink`] payload.
    pub(crate) fn take(shared: &crate::SharedPayload) -> Option<Link> {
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

/// `ERTS_MAX_UINT64_HEAP_SIZE` (big.h, 64-bit): a one-digit bignum.
const ERTS_MAX_UINT64_HEAP_SIZE: usize = 1 + 1;

/// The unlink id of `erts_dsig_send_unlink` / `erts_dsig_send_unlink_ack`: a small, else
/// `erts_uint64_to_big` on the sender's `big_heap`.
// Port of erts/emulator/beam/dist.c (erts_dsig_send_unlink) and big.c (erts_uint64_to_big),
// OTP-29.1.1.
fn unlink_id_term(id: u64, big_heap: &mut [u64; ERTS_MAX_UINT64_HEAP_SIZE]) -> Term {
    match i64::try_from(id).ok().and_then(Term::small) {
        Some(small) => small,
        None => arinsal_term::pos_bignum_prefix_at(big_heap.as_mut_ptr(), 1, [id]),
    }
}

/// `erts_dsig_prepare(&ctx, dep, NULL, 0, ERTS_DSP_NO_LOCK, 1, 1, 0)` of a signal sent on
/// behalf of no process, on the connection to `nodename` if it is still `connection_id`
/// (`CONNECTED`, or `PENDING` too with `pending`).
// Port of erts/emulator/beam/dist.c (erts_dsig_prepare callers with `proc == NULL`), OTP-29.1.1.
pub(super) fn dsig_prepare_no_proc(
    ctx: &mut ErtsDSigSendContext,
    nodename: u32,
    connection_id: u32,
    pending: bool,
) -> bool {
    let Some(dep) = node_tables::find_dist_entry(arinsal_term::Atom(nodename)) else {
        return false;
    };
    let (code, _) = erts_dsig_prepare(ctx, &dep, None, DspLock::NoLock, true, true, false);
    (code == DsigPrep::Connected || (pending && code == DsigPrep::Pending))
        && ctx.connection_id == connection_id
}

/// `erts_dsig_send_exit`: `DOP_PAYLOAD_EXIT` with the reason as payload when the peer takes
/// it, else `DOP_EXIT`.
// Port of erts/emulator/beam/dist.c (erts_dsig_send_exit, dsig_send_exit), OTP-29.1.1.
pub(super) fn erts_dsig_send_exit(
    ctx: &mut ErtsDSigSendContext,
    c_p: Option<&mut crate::CP<'_>>,
    local: Term,
    remote: Term,
    reason: Term,
) -> DsigSendRes {
    exit_tt_control(ctx, local, remote, reason, None);
    erts_dsig_send(ctx, c_p)
}

/// The control message and payload of `erts_dsig_send_exit_tt` / `erts_dsig_send_exit` in
/// `ctx`: `DOP_PAYLOAD_EXIT[_TT]` with the reason as payload when the peer takes it, else
/// `DOP_EXIT[_TT]`.
// Port of erts/emulator/beam/dist.c (erts_dsig_send_exit_tt, erts_dsig_send_exit), OTP-29.1.1.
fn exit_tt_control(
    ctx: &mut ErtsDSigSendContext,
    from: Term,
    remote: Term,
    reason: Term,
    token: Option<Term>,
) {
    let exit_payload = ctx.dflags & node_tables::DFLAG_EXIT_PAYLOAD != 0;
    match (exit_payload, token) {
        (true, Some(token)) => ctx.set_ctl(25, &[from, remote, token]),
        (true, None) => ctx.set_ctl(24, &[from, remote]),
        (false, Some(token)) => ctx.set_ctl(13, &[from, remote, token, reason]),
        (false, None) => ctx.set_ctl(3, &[from, remote, reason]),
    }
    ctx.set_msg(exit_payload.then_some(reason));
}

/// `erts_dsig_send_exit_tt(ctx, c_p, remote, reason, SEQ_TRACE_TOKEN(c_p))`: with a token, the
/// process's serial is bumped and the exit signal traced. `ctx` was prepared with `c_p` or
/// without a process (`ctx->c_p`).
// Port of erts/emulator/beam/dist.c (erts_dsig_send_exit_tt), OTP-29.1.1.
pub(super) fn erts_dsig_send_exit_tt(
    ctx: &mut ErtsDSigSendContext,
    c_p: &mut crate::CP<'_>,
    remote: Term,
    reason: Term,
) -> DsigSendRes {
    let local = local_pid_term(
        c_p.process()
            .self_pid()
            .expect("a distribution sender has a pid"),
    );
    let token = crate::seq_trace::has_token(c_p.process()).then(|| {
        let token = crate::seq_trace::token_of(c_p.process());
        crate::seq_trace::update_serial(c_p.as_ptr());
        crate::seq_trace::seq_trace_output_exit(
            token,
            reason,
            crate::seq_trace::SEND,
            remote,
            local,
        );
        token
    });
    exit_tt_control(ctx, local, remote, reason, token);
    let send_p = ctx.c_p.then_some(c_p);
    erts_dsig_send(ctx, send_p)
}
/// Incoming `DOP_LINK` from the external `remote` to `to`: create the external link, put its
/// dist half into the connection and queue its proc half to the local process; an old
/// incarnation of this node or a dead process gets a `noproc` exit back.
// Port of erts/emulator/beam/dist.c (erts_net_message, DOP_LINK), OTP-29.1.1.
pub(super) fn incoming_link(
    mld: &std::sync::Arc<crate::monitor_link::MonLnkDist>,
    remote: Term,
    to: Term,
) -> Option<()> {
    let connection_id = mld.connection_id;
    if let Some(to) = Pid::from_term(to) {
        let (proc_half, dist_half) =
            Link::create_external(node_type::LINK_DIST_PROC, to.into(), remote);
        let not_inserted = dist_half.dist_insert(mld).err();
        let signal = Signal::DistLink(crate::SharedPayload(Arc::new(DistLinkHalf::new(proc_half))));
        if crate::proc_queue_signal(
            None,
            remote,
            to,
            plain_event_node(signal),
            false,
            arinsal_term::message::sigtag::OP_LINK,
        )
        .is_ok()
        {
            if let Some(dist_half) = not_inserted {
                // Race: connection already down => send link exit.
                send_link_exit_noconnection(dist_half);
            }
            return Some(());
        }
        // The dropped signal took the dist half out of the connection and released both.
        drop(not_inserted);
    }
    // Failed to send signal or old incarnation: reply noproc.
    let mut ctx = ErtsDSigSendContext::default();
    if dsig_prepare_no_proc(&mut ctx, mld.nodename, connection_id, false) {
        let code = erts_dsig_send_exit(
            &mut ctx,
            None,
            to,
            remote,
            Term::atom(arinsal_term::atoms::NOPROC),
        );
        debug_assert_eq!(code, DsigSendRes::Ok);
    }
    Some(())
}

/// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_link_exit_noconnection),
/// OTP-29.1.1: the `noconnection` exit of the local end of `dist_half`, marked with the link's
/// connection so that it leaves a link made over a newer connection alone.
pub(crate) fn send_link_exit_noconnection(dist_half: Link) {
    let dist = dist_half
        .view()
        .external_dist()
        .expect("distributed link connection");
    queue_link_exit_noconnection(&dist_half, dist);
}

/// Queue the connection-loss exit on the connection that supplied the link.
// Port of erts/emulator/beam/dist.c (erts_net_message, DOP_SPAWN_REPLY) and
// erl_proc_sig_queue.c (erts_proc_sig_send_link_exit_noconnection), OTP-29.1.1.
pub(super) fn queue_link_exit_noconnection(
    dist_half: &Link,
    dist: &crate::monitor_link::MonLnkDist,
) {
    let view = dist_half.view();
    let from = view.external_pid().expect("distributed link pid");
    let local = view.external_local().expect("distributed link local pid");
    let from_tag = Term::atom(arinsal_term::Atom(dist.nodename));
    crate::process::erts_proc_sig_send_link_exit_noconnection(
        from_tag,
        from,
        local,
        dist.connection_id,
    );
}

/// Send the connection-down signal for one detached link.
// Port of erts/emulator/beam/dist.c (link_connection_down), OTP-29.1.1.
pub(super) fn link_connection_down(link: Link) -> isize {
    send_link_exit_noconnection(link);
    super::ERTS_MON_LNK_FIRE_REDS
}

/// Incoming `DOP_UNLINK_ID` (`ack == false`) or `DOP_UNLINK_ID_ACK`.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_dist_unlink and
// erts_proc_sig_send_dist_unlink_ack: `dep->sysname`, `conn_id`), OTP-29.1.1.
pub(super) fn incoming_unlink(
    dep: &node_tables::DistEntry,
    conn_id: u32,
    id: u64,
    remote: Term,
    to: Pid,
    ack: bool,
) {
    let op = Box::new(crate::DistUnlinkOp {
        nodename: dep.sysname.0,
        connection_id: conn_id,
        local: to,
        remote: arinsal_term::raw::InlineExternalPid::copy_from(remote),
        id,
    });
    let signal = if ack {
        Signal::DistUnlinkAck(op)
    } else {
        Signal::DistUnlink(op)
    };
    let sig_op = if ack {
        arinsal_term::message::sigtag::OP_UNLINK_ACK
    } else {
        arinsal_term::message::sigtag::OP_UNLINK
    };
    if let Err(error) =
        crate::proc_queue_signal(None, remote, to, plain_event_node(signal), false, sig_op)
        && let Signal::DistUnlink(op) = error.into_parts().1.into_value().payload
    {
        reply_dist_unlink_ack(&op);
    }
}

/// Port of erts/emulator/beam/erl_proc_sig_queue.c (reply_dist_unlink_ack) and
/// dist.c:1478-1493 (erts_dsig_send_unlink_ack), OTP-29.1.1: the ack goes out only on the
/// connection the unlink arrived on.
pub(crate) fn reply_dist_unlink_ack(op: &crate::DistUnlinkOp) {
    if op.id == 0 {
        return;
    }
    // erts_dsig_send_unlink_ack: {DOP_UNLINK_ID_ACK, Id, Local, Remote}.
    let mut big_heap = [0; ERTS_MAX_UINT64_HEAP_SIZE];
    let id = unlink_id_term(op.id, &mut big_heap);
    let mut ctx = ErtsDSigSendContext::default();
    if dsig_prepare_no_proc(&mut ctx, op.nodename, op.connection_id, true) {
        ctx.set_ctl(36, &[id, local_pid_term(op.local), op.remote.term()]);
        let code = dsig_send_ctl(&mut ctx, None);
        debug_assert_eq!(code, DsigSendRes::Ok);
    }
}

/// The `ERTS_LNK_TYPE_DIST_PROC` case of erts_proc_exit_handle_link: the process `p` exits
/// (or a link reached it while exiting, with `noproc`), so the remote end gets an exit signal
/// over the connection the link was made on, unless an unlink is pending.
// Port of erts/emulator/beam/erl_process.c (erts_proc_exit_handle_link), OTP-29.1.1.
pub(crate) fn proc_exit_handle_link(p: &mut crate::CP<'_>, link: Link, reason: Term) {
    let view = link.view();
    let remote = view.external_pid();
    let unlinking = view.unlinking() != 0;
    let connection_id = view.external_dist().map(|dist| dist.connection_id);
    let deleted = link.dist_delete_other();
    if !unlinking
        && let Some(remote) = remote
        && let Some(dep) = node_tables::external_dist_entry(remote)
    {
        let mut ctx = ErtsDSigSendContext::default();
        let (code, _) = erts_dsig_prepare(&mut ctx, &dep, None, DspLock::NoLock, true, true, false);
        if matches!(code, DsigPrep::Connected | DsigPrep::Pending)
            && Some(ctx.connection_id) == connection_id
        {
            let code = erts_dsig_send_exit_tt(&mut ctx, p, remote, reason);
            debug_assert_eq!(code, DsigSendRes::Ok);
        }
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
    link: Link,
    pectxt: &mut crate::proc_create::ErtsProcExitContext,
    reds: isize,
) -> i32 {
    let p = &mut crate::CP::bif_p(pectxt.c_p.cast());
    let reason = pectxt.reason;
    let view = link.view();
    let remote = view
        .external_pid()
        .expect("a dist proc link names an external pid");
    let connection_id = view.external_dist().map(|dist| dist.connection_id);
    let deleted = link.dist_delete_other();
    let reds_consumed = proc_exit_send_exit_tt(p, remote, connection_id, reason, reds, pectxt);
    link.release_external(deleted);
    reds_consumed
}

/// `erts_dsig_prepare` with the exiting process (no connect, may suspend and trap) and
/// `erts_dsig_send_exit_tt` to `remote` on `reds` reductions, when the connection is still
/// `connection_id`; returns the reductions used.
// Port of erts/emulator/beam/erl_process.c:14011-14059 (erts_proc_exit_handle_dist_link) and
// :13708-13768 (proc_exit_handle_pend_spawn_monitors), OTP-29.1.1.
pub(super) fn proc_exit_send_exit_tt(
    p: &mut crate::CP<'_>,
    remote: Term,
    connection_id: Option<u32>,
    reason: Term,
    reds: isize,
    pectxt: &mut crate::proc_create::ErtsProcExitContext,
) -> i32 {
    let Some(dep) = super::monitor_dist_entry(remote) else {
        return 0;
    };
    let mut ctx = ErtsDSigSendContext::default();
    let (code, _) = erts_dsig_prepare(
        &mut ctx,
        &dep,
        Some(&mut *p),
        DspLock::NoLock,
        false,
        false,
        false,
    );
    ctx.reds = reds as i64 * super::dsig::TERM_TO_BINARY_LOOP_FACTOR;
    if !matches!(code, DsigPrep::Connected | DsigPrep::Pending)
        || Some(ctx.connection_id) != connection_id
    {
        return 0;
    }
    // `item = copy_struct(lnk->other.item, ...)` on c_p's heap (erts_factory_proc_init): the
    // link or monitor that holds the pid is released while the send may still continue.
    let remote = super::copy_to_proc_heap(p, remote);
    let code = erts_dsig_send_exit_tt(&mut ctx, p, remote, reason);
    super::proc_exit_dist_send_result(p, &mut ctx, code, reds, pectxt)
}

/// `link(Pid, Options)` for an external pid.
// Port of erts/emulator/beam/bif.c:136-365 (link_opt: is_external_pid), OTP-29.1.1.
pub(super) fn link_external(
    p: &mut crate::CP<'_>,
    dep: &node_tables::DistEntryRef,
    target: Term,
    priority: bool,
) -> Term {
    let remote = target;
    let me = p
        .process()
        .self_pid()
        .expect("a distribution link has a local owner");
    // `created` comes with the new link's dist half; an existing link being unlinked comes
    // with the connection it was made on and a prepared replacement (`pelnk`).
    let (dist_half, old_connection, prepared, was_priority, unlinking) = {
        let (mut link, dist_half) =
            p.links_mut()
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
        (false, true) => p.prio_item_added(crate::receive::PrioItemType::Link),
        (true, false) => {
            let (heap, _, psd) = p.rootset_mut();
            Process::prio_item_deleted(
                &mut heap.abi.sig_qs,
                psd,
                crate::receive::PrioItemType::Link,
            );
        }
        _ => {}
    }
    if dist_half.is_none() && prepared.is_none() && !unlinking {
        return Term::atom(arinsal_term::atoms::TRUE);
    }
    // erts_dsig_prepare(&ctx, dep, c_p, ERTS_PROC_LOCK_MAIN, ERTS_DSP_RLOCK, 0, 1, 1).
    let mut ctx = ErtsDSigSendContext::default();
    let (code, entry) = erts_dsig_prepare(
        &mut ctx,
        dep,
        Some(&mut *p),
        DspLock::RLock,
        false,
        true,
        true,
    );
    match code {
        DsigPrep::NotAlive | DsigPrep::NotConnected => {
            let mut dist_half = match (dist_half, prepared) {
                (Some(dist_half), _) => dist_half,
                // Unlinking an old link of an old connection: replace it with the prepared
                // one (`erts_link_tree_replace`, then `erts_link_release(rlnk)`).
                (None, Some((proc_half, dist_half))) => {
                    replace_proc_half(p, remote, proc_half, false);
                    dist_half
                }
                (None, None) => unreachable!("an existing link is replaced"),
            };
            dist_half.view_mut().set_dead_dist(dep.sysname.0);
            send_link_exit_noconnection(dist_half);
        }
        DsigPrep::Connected | DsigPrep::Pending => {
            let entry = entry.expect("ERTS_DSP_RLOCK keeps the prepared entry locked");
            let connection_id = ctx.connection_id;
            let mld = entry
                .mld
                .clone()
                .expect("a connected or pending entry has its mld");
            let inserting = match (dist_half, prepared) {
                (Some(dist_half), _) => Some(dist_half),
                (None, Some((proc_half, dist_half))) if old_connection != Some(connection_id) => {
                    // Unlinking an old link of an old connection: replace it, taking the old
                    // dist half out of its connection (`erts_link_dist_delete`).
                    replace_proc_half(p, remote, proc_half, true);
                    Some(dist_half)
                }
                (None, prepared) => {
                    // The same connection: the unlink is cancelled; `pelnk` is released.
                    if let Some((proc_half, dist_half)) = prepared {
                        Link::release_both(proc_half, dist_half);
                    }
                    if let Some(mut link) = p.links_mut().get_external_mut(remote) {
                        link.set_unlinking(0);
                    }
                    None
                }
            };
            if let Some(dist_half) = inserting
                && let Err(dist_half) = dist_half.dist_insert(&mld)
            {
                // The connection went down after the prepare.
                send_link_exit_noconnection(dist_half);
            }
            drop(entry);
            // erts_dsig_send_link: {DOP_LINK, Local, Remote}.
            ctx.set_ctl(1, &[local_pid_term(me), target]);
            if dsig_send_ctl(&mut ctx, Some(&mut *p)) == DsigSendRes::Yield {
                return crate::natives::bif::erts_bif_prep_yield_return(
                    p,
                    Term::atom(arinsal_term::atoms::TRUE),
                );
            }
        }
        DsigPrep::WouldSuspend => unreachable!("link allows suspension"),
    }
    Term::atom(arinsal_term::atoms::TRUE)
}

/// `erts_link_tree_replace` of the proc half keyed by `remote` with `proc_half`, then the
/// release of the old half: with its dist half when `delete_dist` takes that out of its
/// connection (`erts_link_release_both`), else alone (`erts_link_release`).
fn replace_proc_half(p: &mut crate::CP<'_>, remote: Term, proc_half: Link, delete_dist: bool) {
    if let Some(old) = p.links_mut().remove_external(remote) {
        let deleted = delete_dist && old.dist_delete_other();
        old.release_external(deleted);
    }
    p.links_mut().insert(proc_half);
}

/// `unlink(Pid)` for an external pid.
// Port of erts/emulator/beam/bif.c (unlink_1, ERTS_LNK_TYPE_DIST_PROC), OTP-29.1.1.
pub(super) fn unlink_external(
    p: &mut crate::CP<'_>,
    dep: &node_tables::DistEntryRef,
    target: Term,
) -> Term {
    let (id, connection_id, was_priority) = {
        let Some(mut link) = p.links_mut().get_external_mut(target) else {
            return Term::atom(arinsal_term::atoms::TRUE);
        };
        if link.view().unlinking() != 0 {
            return Term::atom(arinsal_term::atoms::TRUE);
        }
        let was_priority = link.view().is_priority();
        link.set_priority(false);
        let connection_id = link.view().external_dist().map(|dist| dist.connection_id);
        // Port of erts/emulator/beam/bif.c:1320 (unlink_1, erts_proc_sig_new_unlink_id),
        // OTP-29.1.1.
        let id = crate::process::erts_proc_sig_new_unlink_id(&mut p.heap_mut().abi.uniq);
        p.links_mut()
            .get_external_mut(target)
            .expect("external link checked under MAIN")
            .set_unlinking(id);
        (id, connection_id, was_priority)
    };
    // Port of bif.c:1318 (unlink_clear_prio): the process stops accepting priority link
    // messages as soon as unlink starts, before the unlink acknowledgement.
    if was_priority {
        {
            let (heap, _, psd) = p.rootset_mut();
            Process::prio_item_deleted(
                &mut heap.abi.sig_qs,
                psd,
                crate::receive::PrioItemType::Link,
            );
        };
    }
    // erts_dsig_prepare(&ctx, dep, BIF_P, ERTS_PROC_LOCK_MAIN, ERTS_DSP_NO_LOCK, 0, 1, 0).
    let mut ctx = ErtsDSigSendContext::default();
    let (code, _) = erts_dsig_prepare(
        &mut ctx,
        dep,
        Some(&mut *p),
        DspLock::NoLock,
        false,
        true,
        false,
    );
    // Do not send the unlink signal on another connection than the one the link was set up
    // on: the link waits, unlinking, for its `noconnection` exit.
    if matches!(code, DsigPrep::Connected | DsigPrep::Pending)
        && Some(ctx.connection_id) == connection_id
    {
        // Port of erts/emulator/beam/dist.c (erts_dsig_send_unlink), OTP-29.1.1:
        // {DOP_UNLINK_ID, Id, Local, Remote}.
        let me = p
            .process()
            .self_pid()
            .expect("a distribution link has a local owner");
        let mut big_heap = [0; ERTS_MAX_UINT64_HEAP_SIZE];
        let unlink_id = unlink_id_term(id, &mut big_heap);
        ctx.set_ctl(35, &[unlink_id, local_pid_term(me), target]);
        if dsig_send_ctl(&mut ctx, Some(&mut *p)) == DsigSendRes::Yield {
            return crate::natives::bif::erts_bif_prep_yield_return(
                p,
                Term::atom(arinsal_term::atoms::TRUE),
            );
        }
    }
    Term::atom(arinsal_term::atoms::TRUE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlink_id_control_tuple_handles_small_and_big_uint64() {
        let _node = crate::boot::test_node();
        let local = local_pid_term(Pid::new(1, 0));
        let remote = local_pid_term(Pid::new(2, 0));
        for id in [
            0u64,
            1,
            42,
            (1u64 << 59) - 1,
            1u64 << 59,
            (i64::MAX as u64) + 1,
            u64::MAX,
        ] {
            let mut big_heap = [0; ERTS_MAX_UINT64_HEAP_SIZE];
            let mut ctl_heap = [0; 8];
            let id_term = unlink_id_term(id, &mut big_heap);
            let control = arinsal_term::tuple_in(
                &mut ctl_heap,
                &[Term::small(35).unwrap(), id_term, local, remote],
            );
            let encoded_id = arinsal_term::erl_term::tuple_element(control, 1).unwrap();
            let decoded = encoded_id
                .as_small()
                .and_then(|v| u64::try_from(v).ok())
                .or_else(|| {
                    arinsal_term::raw::with_bignum_digits(encoded_id, |digits, negative| {
                        (!negative && digits.len() == 1).then(|| digits[0])
                    })
                    .flatten()
                });
            assert_eq!(decoded, Some(id));
        }
    }
}
