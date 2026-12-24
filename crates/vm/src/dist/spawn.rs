//! Distributed spawn: spawn requests and replies, and the bookkeeping of pending spawn
//! monitors when a process exits.
//!
//! Port of the spawn paths of erts/emulator/beam/dist.c (DOP_SPAWN_REQUEST, DOP_SPAWN_REPLY,
//! erts_dist_pend_spawn_exit_*), erl_proc_sig_queue.c (erts_proc_sig_send_dist_spawn_reply,
//! handle_dist_spawn_reply) and erl_process.c (proc_exit_handle_pend_spawn_monitors),
//! OTP-29.1.1.

use super::dsig::{DsigSendRes, ErtsDSigSendContext, erts_dsig_send};
use super::elink;
use super::emon;
use super::emon::erts_proc_exit_dist_demonitor;
use super::net_message::{
    DistInput, ctl_external_pid, ctl_internal_pid, ctl_is_internal_ref, ctl_is_pid, ctl_is_ref,
    ctl_is_this_node,
};
use super::raw;
use super::send::{atom_term, local_pid_term, monitor_dist_entry};
use crate::monitor_link::{MonLnkDist, MonLnkDistPtr};
use crate::process::MessageNode;
use crate::{Pid, Process, node_tables};
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};
use arinsal_term::raw::Tuple;
use arinsal_term::{HeapFactory, Term};

/// `ERTS_DIST_SPAWN_FLAG_LINK` (dist.h:185) in the flags of DOP_SPAWN_REPLY.
const DIST_SPAWN_FLAG_LINK: u64 = 1 << 0;
/// `ERTS_DIST_SPAWN_FLAG_MONITOR` (dist.h:186) in the flags of DOP_SPAWN_REPLY.
const DIST_SPAWN_FLAG_MONITOR: u64 = 1 << 1;

/// Handle DOP_SPAWN_REPLY / DOP_SPAWN_REPLY_TT on connection `handle`: queue one
/// `ERTS_SIG_Q_OP_DIST_SPAWN_REPLY` to the parent, or clean up when the parent is gone.
///
/// Port of erts/emulator/beam/dist.c:3017-3124 (DOP_SPAWN_REPLY), OTP-29.1.1.
pub(super) fn dist_spawn_reply(
    dep: &node_tables::DistEntry,
    tuple: Tuple<'_>,
    token: Term,
    mld: MonLnkDistPtr,
) -> Option<()> {
    let (reference, parent, flags_term, result) =
        (tuple.get(1)?, tuple.get(2)?, tuple.get(3)?, tuple.get(4)?);
    let Some(parent_pid) = ctl_internal_pid(parent) else {
        if ctl_external_pid(parent).is_some() && ctl_is_this_node(parent) {
            // Old incarnation of this node.
            return Some(());
        }
        return None;
    };
    let parent = parent_pid;
    if !ctl_is_internal_ref(reference) {
        if ctl_is_ref(reference) && ctl_is_this_node(reference) {
            // Old incarnation of this node.
            return Some(());
        }
        return None;
    }
    let flags = flags_term
        .as_small()
        .and_then(|flags| u64::try_from(flags).ok())?;
    if flags >= 1 << 27 {
        return None;
    }
    let remote_child = ctl_external_pid(result);
    if remote_child.is_none() && result.as_atom().is_none() {
        return None;
    }
    let (mut link, uninserted) = if remote_child.is_some() && flags & DIST_SPAWN_FLAG_LINK != 0 {
        let (proc_half, dist_half) = crate::monitor_link::Link::create_external(
            crate::monitor_link::node_type::LINK_DIST_PROC,
            parent.into(),
            result,
        );
        (Some(proc_half), dist_half.dist_insert(mld).err())
    } else {
        (None, None)
    };

    if erts_proc_sig_send_dist_spawn_reply(
        Term::atom(dep.sysname),
        parent,
        reference,
        result,
        &mut link,
        token,
    ) {
        // `erts_proc_sig_send_link_exit_noconnection(&ldp->dist)` of the uninserted half.
        if let Some(dist_half) = uninserted {
            elink::send_link_exit_noconnection(dist_half);
        }
    } else {
        if remote_child.is_some() && flags & DIST_SPAWN_FLAG_MONITOR != 0 {
            spawn_reply_demonitor(dep, mld.connection_id, parent, result, reference);
        }
        if let Some(link) = link {
            if let Some(dist_half) = uninserted {
                crate::monitor_link::Link::release_both(link, dist_half);
            } else {
                let deleted = link.dist_delete_other();
                link.release_external(deleted);
            }
        }
        if flags & DIST_SPAWN_FLAG_LINK != 0 {
            dist_pend_spawn_exit_save_child_result(result, reference, mld);
        }
    }
    Some(())
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_dist_spawn_reply),
// OTP-29.1.1.
fn erts_proc_sig_send_dist_spawn_reply(
    from: Term,
    parent: Pid,
    reference: Term,
    result: Term,
    link: &mut Option<crate::monitor_link::Link>,
    token: Term,
) -> bool {
    let mut node = Some(MessageNode::new_dist_spawn_reply(
        from,
        reference,
        result,
        link.take(),
        token,
    ));
    // Ordered against signals from the spawned process; a failed spawn is ordered from the
    // spawn service (erl_proc_sig_queue.c:3337-3352).
    let ordered_from = if result.as_atom().is_some() {
        crate::atom_cache::put("spawn_service")
    } else {
        result
    };
    let force_flush = result == Term::atom(arinsal_term::atoms::NOCONNECTION);
    if crate::proc_queue_signal(
        None,
        ordered_from,
        parent,
        &mut node,
        force_flush,
        arinsal_term::message::sigtag::OP_DIST_SPAWN_REPLY,
    ) {
        true
    } else {
        let node = node.expect("rejected dist spawn reply");
        *link = MessageNode::take_dist_spawn_reply_link_of(node.raw_header().cast());
        false
    }
}

/// Send the exit for an abandoned spawn-link over the pending monitor's connection.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_dist_spawn_reply,
// erts_dsig_send_exit_tt), OTP-29.1.1.
pub(crate) fn spawn_reply_abandoned(p: &mut crate::CP<'_>, dist: &MonLnkDist, result: Term) {
    let Some(dep) = monitor_dist_entry(result).filter(|dep| dep.sysname.0 == dist.nodename())
    else {
        return;
    };
    let mut ctx = ErtsDSigSendContext::default();
    if elink::dsig_prepare_no_proc(&mut ctx, &dep, dist.connection_id, true) {
        let code = elink::erts_dsig_send_exit_tt(
            &mut ctx,
            p,
            result,
            Term::atom(arinsal_term::atoms::ABANDONED),
        );
        debug_assert_eq!(code, DsigSendRes::Ok);
    }
}

/// A `DOP_SPAWN_REQUEST[_TT]` queued toward a pending connection whose peer turned out not to
/// support distributed spawn: decode its control message and answer the spawning process with
/// `notsup`.
// Port of erts/emulator/beam/external.c (transcode_dist_obuf: transcode_decode_ctl_msg,
// erts_proc_sig_send_dist_spawn_reply(dep->sysname, ref, pid, NULL, am_notsup, token)),
// OTP-29.1.1.
pub(super) fn transcode_spawn_notsup(dep: &node_tables::DistEntry, ctl: &[u8]) {
    use arinsal_external::external_dec_size::{B2tSizeState, ValidatedBytes, decoded_size};
    use arinsal_external::external_dec_term::erts_decode_ext;
    // transcode_decode_ctl_msg: `hsz = decoded_size(buf_start, buf_end, 0, NULL)` and
    // `dec_term(NULL, &factory, buf_start, &ctl_msg, NULL, 0)`. This node encoded the control
    // message, so both succeed (erts ASSERTs it).
    let mut sc = B2tSizeState::default();
    let mut reds = i64::MAX;
    let mut validation = None;
    let hsz = decoded_size(ctl, &mut sc, &mut reds, &mut validation)
        .ok()
        .flatten()
        .expect("decoded_size of a locally encoded control message");
    let body = ValidatedBytes::of(validation, ctl).expect("the size pass accepted ctl");
    let mut buf = AllocBlock::new(ErtsAlcType::TMP, hsz);
    let mut factory = HeapFactory::tmp_init(buf.as_mut_ptr(), hsz, ErtsAlcType::TMP);
    let ctl_msg = erts_decode_ext(&mut factory, body, 0).map(|(ctl_msg, _)| ctl_msg);
    let Some(tuple) = ctl_msg.and_then(|ctl| arinsal_term::raw::Tuple::try_from(ctl).ok()) else {
        return;
    };
    let (Some(reference), Some(parent)) = (tuple.get(1), tuple.get(2).and_then(ctl_internal_pid))
    else {
        return;
    };
    let notsup = atom_term("notsup");
    let token = tuple.get(6).unwrap_or(Term::NIL);
    erts_proc_sig_send_dist_spawn_reply(
        Term::atom(dep.sysname),
        parent,
        reference,
        notsup,
        &mut None,
        token,
    );
}

/// The `am_pending` other item of a spawn request still waiting for its reply.
fn is_pending(item: Term) -> bool {
    item == Term::atom(arinsal_term::atoms::PENDING)
}

/// The distribution target of a pending-spawn monitor half.
fn spawn_target<'a>(
    monitor: crate::proc_create::ProcessMonitorRef<'a>,
) -> crate::proc_create::ProcessMonitorRef<'a> {
    monitor
        .info()
        .dist_target()
        .expect("a pending-spawn monitor has a distribution target")
}

/// Store the result of a spawn with link for its terminating parent and resume the parent if
/// it suspended waiting for it. A parent that did not reach its pending-spawn phase yet finds
/// the result in a record monitor in `dist_pend_spawn_exit`.
///
/// Port of erts/emulator/beam/dist.c:552-640 (dist_pend_spawn_exit_save_child_result),
/// OTP-29.1.1: erts_resume after `dist->mtx` is released.
fn dist_pend_spawn_exit_save_child_result(result: Term, reference: Term, dist: MonLnkDistPtr) {
    let mut new_mdp: Option<crate::proc_create::ProcessMonitor> = None;
    let mut resume = None;
    loop {
        let done = dist
            .with_pend_spawn_exit(|tree: &mut crate::proc_create::MonitorTree| {
                match tree.get(reference) {
                    None => match new_mdp.take() {
                        Some(record) => {
                            // Save info so the parent can get the child pid when handling
                            // links during termination.
                            tree.insert(record);
                            true
                        }
                        None => false,
                    },
                    Some(monitor) => {
                        // The terminating parent is waiting for this signal: store the
                        // child's pid and resume the parent if it has suspended.
                        let target = spawn_target(monitor);
                        resume = raw::spawn_waiter(target);
                        target.set_item(result);
                        true
                    }
                }
            })
            // !dist->alive
            .unwrap_or(true);
        if done {
            break;
        }
        // No monitor previously saved by the parent; create one and store the child pid.
        let (origin, target) = crate::proc_create::ProcessMonitor::create(
            crate::monitor_link::node_type::MONITOR_DIST_PROC,
            reference,
            Term::atom(arinsal_term::atoms::UNDEFINED),
            result,
            Term::NIL,
            None,
        );
        raw::set_spawn_waiter(target.view(), None);
        origin.set_dist(dist);
        drop(origin);
        new_mdp = Some(target);
    }
    if let Some(proc) = resume {
        crate::erl_process::resume_process(&proc);
    }
    drop(new_mdp);
}

/// Mark the outstanding spawn request `id` of `process` abandoned, or drop it when it has no
/// link. Returns false when `id` is not an outstanding request of `process`.
///
/// Port of erts/emulator/beam/bif.c:1166 (spawn_request_abandon_1), OTP-29.1.1, for a
/// distributed request.
pub(crate) fn spawn_request_abandon(p: &mut crate::CP<'_>, id: Term) -> bool {
    use crate::monitor_link::node_flag;
    let Some(flags) = p.process().monitors().get(id).map(|omon| omon.flags()) else {
        return false;
    };
    if flags & (node_flag::SPAWN_PENDING | node_flag::SPAWN_ABANDONED) != node_flag::SPAWN_PENDING
        || flags & node_flag::TARGET != 0
    {
        // Not an outstanding spawn_request of this process.
        return false;
    }
    if flags & node_flag::SPAWN_LINK != 0 {
        // Leave it for the reply.
        if let Some(mut omon) = p.monitors_mut().get_mut(id) {
            omon.update_flags(node_flag::SPAWN_ABANDONED, node_flag::PRIO_ML);
        }
    } else if let Some(origin) = p.monitors_mut().remove(id) {
        // We don't need it anymore; remove it.
        emon::release_origin(origin);
    }
    if flags & node_flag::PRIO_ML != 0 {
        {
            let (heap, _, psd) = p.rootset_mut();
            Process::prio_item_deleted(
                &mut heap.abi.sig_qs,
                psd,
                crate::receive::PrioItemType::Monitor,
            );
        };
    }
    true
}

/// `erts_dist_pend_spawn_exit_delete(&mdp->u.target)`: take the target half of `origin` out of
/// `dist_pend_spawn_exit`, when the connection is alive and holds it.
// Port of erts/emulator/beam/dist.c:641 (erts_dist_pend_spawn_exit_delete), OTP-29.1.1.
fn dist_pend_spawn_exit_delete(
    origin: &crate::proc_create::ProcessMonitor,
) -> Option<crate::proc_create::ProcessMonitor> {
    let view = origin.view();
    let dist = spawn_target(view).dist();
    let id = view.reference_term();
    dist.with_pend_spawn_exit(|tree: &mut crate::proc_create::MonitorTree| tree.remove(id))
        .flatten()
}

/// Handle a spawn reply that reaches its parent while the parent is exiting: a monitored child
/// is demonitored and a linked child gets the parent's exit reason, or `abandoned`.
///
/// Port of erts/emulator/beam/erl_proc_sig_queue.c:5927 (handle_dist_spawn_reply_exiting),
/// OTP-29.1.1.
pub(crate) fn handle_dist_spawn_reply_exiting(
    p: &mut crate::CP<'_>,
    signal: MessageNode,
    pectxt: &mut crate::proc_create::ErtsProcExitContext,
) -> i32 {
    use crate::monitor_link::node_flag;
    let node = signal.raw_header().cast();
    let data = MessageNode::dist_spawn_reply_data_of(node);
    let (reference, result) = (data.reference, data.result);
    let Some(omon) = pectxt.pend_spawn_monitors.remove(reference) else {
        // May happen when the connection concurrently closed.
        drop(signal);
        return 3;
    };
    let mut cnt = 4;
    let flags = omon.view().flags();
    // `None`: the connection closed or is closing.
    let target = dist_pend_spawn_exit_delete(&omon);
    if result.as_atom().is_none() {
        if flags & node_flag::SPAWN_MONITOR != 0 && target.is_some() {
            cnt += 1;
            erts_proc_exit_dist_demonitor(
                p.process(),
                node_tables::external_dist_entry(result).as_deref(),
                spawn_target(omon.view()).dist().connection_id,
                reference,
                result,
            );
        }
        if let Some(link) = MessageNode::take_dist_spawn_reply_link_of(node) {
            cnt += 1;
            // erts_proc_exit_handle_link: the link exit carries the actual reason, unless the
            // operation was abandoned.
            if flags & node_flag::SPAWN_ABANDONED != 0 {
                let abandoned = Term::atom(arinsal_term::atoms::ABANDONED);
                Process::erts_proc_exit_handle_link(
                    link,
                    &mut crate::proc_create::ErtsProcExitContext::new(p.as_ptr(), abandoned),
                    -1,
                );
            } else {
                Process::erts_proc_exit_handle_link(link, pectxt, -1);
            }
        }
    }
    match target {
        Some(target) => crate::proc_create::ProcessMonitor::release_both(omon, target),
        None => drop(omon),
    }
    drop(signal);
    cnt
}

/// DOP_DEMONITOR of a child spawned for a parent that no longer takes the reply.
// Port of erts/emulator/beam/dist.c:3092-3101 (erts_dsig_send_demonitor), OTP-29.1.1.
fn spawn_reply_demonitor(
    dep: &node_tables::DistEntry,
    conn_id: u32,
    parent: Pid,
    child: Term,
    reference: Term,
) {
    let mut ctx = ErtsDSigSendContext::default();
    if elink::dsig_prepare_no_proc(&mut ctx, dep, conn_id, false) {
        let code = emon::erts_dsig_send_demonitor(
            &mut ctx,
            None,
            local_pid_term(parent),
            child,
            reference,
        );
        debug_assert_eq!(code, DsigSendRes::Ok);
    }
}

/// The MONITORS phase of an exiting parent meets a pending-spawn origin monitor: move the
/// target half from the connection to `dist_pend_spawn_exit`, where a reply that arrives from
/// now on stores the child for this process. Returns false when the monitor is to be dropped:
/// the connection is closing, or the spawn already failed.
///
/// Port of erts/emulator/beam/dist.c:665 (erts_dist_pend_spawn_exit_parent_setup),
/// OTP-29.1.1.
pub(crate) fn pend_spawn_exit_parent_setup(origin: &crate::proc_create::ProcessMonitor) -> bool {
    let target = spawn_target(origin.view());
    let dist = target.dist();
    let id = origin.view().reference_term();
    let Some(target_half) = dist.monitor_delete_other(origin) else {
        return false;
    };
    raw::set_spawn_waiter(target, None);
    let mut target_half = Some(target_half);
    loop {
        let found = dist.with_pend_spawn_exit(|tree: &mut crate::proc_create::MonitorTree| {
            let found = tree.remove(id);
            if found.is_none()
                && let Some(half) = target_half.take()
            {
                tree.insert(half);
            }
            found
        });
        match found {
            None => {
                // !dist->alive
                drop(target_half);
                return false;
            }
            Some(None) => return true,
            Some(Some(record)) => {
                // The child had responded: copy its pid, then store the original target end.
                // `item` lives in the record's heap fragment: it is copied before
                // erts_monitor_release(tmp_mon) frees it.
                let item = spawn_target(record.view()).target();
                if item.as_atom().is_some() {
                    // The spawn failed; drop it.
                    drop(record);
                    drop(target_half);
                    return false;
                }
                // A result already stored means the peer sent more than one response.
                if is_pending(target.target()) {
                    target.set_item(item);
                }
                drop(record);
            }
        }
    }
}

/// One pending-spawn monitor of an exiting parent: drop one without a link, send the link
/// exit to a child whose pid is known, or suspend the parent until the spawn reply or the
/// loss of the connection and keep the monitor in `pectxt.wait_pend_spawn_monitor`. Returns
/// the reductions it used.
/// The suspend is recorded under `dist->mtx`, so a reply cannot slip between test and
/// suspend.
// Port of erts/emulator/beam/erl_process.c:13647-13780 (proc_exit_handle_pend_spawn_monitors)
// with dist.c:641 (erts_dist_pend_spawn_exit_delete) and dist.c:758-790
// (erts_dist_pend_spawn_exit_parent_wait), OTP-29.1.1.
pub(crate) fn proc_exit_handle_pend_spawn_monitors(
    omon: crate::proc_create::ProcessMonitor,
    pectxt: &mut crate::proc_create::ErtsProcExitContext,
    reds: isize,
) -> i32 {
    use crate::monitor_link::node_flag;
    let p = &mut crate::CP::bif_p(pectxt.c_p.cast());
    let flags = omon.view().flags();
    if flags & node_flag::SPAWN_LINK == 0 {
        // Just cleanup.
        match dist_pend_spawn_exit_delete(&omon) {
            Some(target) => crate::proc_create::ProcessMonitor::release_both(omon, target),
            None => drop(omon),
        }
        return 0;
    }
    let process = p.proc_ptr();
    let id = omon.view().reference_term();
    let target = spawn_target(omon.view());
    let dist = target.dist();
    // erts_dist_pend_spawn_exit_parent_wait: > 0 the child pid is in the monitor, 0 the
    // connection is not alive, < 0 suspended.
    let code = dist.with_pend_spawn_exit(|tree: &mut crate::proc_create::MonitorTree| {
        if !is_pending(target.target()) {
            Ok(tree.remove(id))
        } else {
            // `mdp->u.target.other.ptr = c_p; erts_suspend(c_p, ...)`.
            raw::set_spawn_waiter(target, Some(process));
            process.erts_suspend();
            Err(())
        }
    });
    let target_half = match code {
        Some(Err(())) => {
            pectxt.wait_pend_spawn_monitor = Some(omon);
            pectxt.yield_ = true;
            return reds as i32;
        }
        Some(Ok(target_half)) => target_half,
        // Connection closing; cleanup.
        None => {
            drop(omon);
            return 0;
        }
    };
    let item = spawn_target(omon.view()).target();
    let mut reds_consumed = 0;
    // An atom: the spawn failed; `am_pending`: dropped without a result.
    if ctl_external_pid(item).is_some() {
        let reason = if flags & node_flag::SPAWN_ABANDONED != 0 {
            Term::atom(arinsal_term::atoms::ABANDONED)
        } else {
            pectxt.reason
        };
        reds_consumed =
            elink::proc_exit_send_exit_tt(p, item, Some(dist.connection_id), reason, reds, pectxt);
    }
    match target_half {
        Some(target) => crate::proc_create::ProcessMonitor::release_both(omon, target),
        None => drop(omon),
    }
    reds_consumed
}

// Port of erts/emulator/beam/dist.c:2885-3011 (erts_net_message, DOP_SPAWN_REQUEST /
// DOP_SPAWN_REQUEST_TT), OTP-29.1.1.
pub(super) fn handle_spawn_request(
    dep: &node_tables::DistEntry,
    conn_id: u32,
    tuple: Tuple<'_>,
    token: Term,
    edep: &mut Option<DistInput<'_>>,
    mld: MonLnkDistPtr,
) -> Option<()> {
    use crate::natives::erl_process::{
        CreateError, ErlSpawnOpts, ParseResult, erts_parse_spawn_opts,
    };
    let (ref_term, from_term, gl, mfa_term, opts) = (
        tuple.get(1)?,
        tuple.get(2)?,
        tuple.get(3)?,
        tuple.get(4)?,
        tuple.get(5)?,
    );
    if !ctl_is_ref(ref_term) || ctl_is_internal_ref(ref_term) {
        return None;
    }
    ctl_external_pid(from_term)?;
    if !ctl_is_pid(gl) {
        return None;
    }
    let mfa = Tuple::try_from(mfa_term).ok()?;
    if mfa.arity() != 3 {
        return None;
    }
    let (Some(module), Some(function), Some(arity)) = (
        mfa.get(0).and_then(Term::as_atom),
        mfa.get(1).and_then(Term::as_atom),
        mfa.get(2).and_then(Term::as_small),
    ) else {
        return None;
    };
    // Keep `edep` alive until the reply is encoded: for a fragmented signal, the control
    // terms (`ref_term`, `from_term`, `gl`, `mfa_term`, `opts`, `token`) live inside `edep`'s
    // heap fragment (`ede_hfrag`). On success `edep` moves into the main-locked child's queue
    // and stays alive there until `schedule_spawn(child)` runs after the reply is sent.
    let mut so = ErlSpawnOpts::new();
    let (child_to_schedule, error_atom, link, monitor) =
        match erts_parse_spawn_opts(&mut so, opts, None, false) {
            ParseResult::NotList => return None,
            ParseResult::BadOpt => (None, arinsal_term::atoms::BADOPT, false, false),
            ParseResult::Ok => {
                so.mref = ref_term;
                so.mfa = Some((module, function, arity as usize));
                so.opts = opts;
                let link = so.link;
                let monitor_tag = so.monitor.as_ref().and_then(|monitor| monitor.tag);
                let monitor = so.monitor.is_some();
                let monitor_origin = monitor.then(|| {
                    (
                        crate::proc_create::DistOrigin::new(from_term, ref_term, mld),
                        monitor_tag,
                    )
                });
                match crate::process::spawn_mfa_unscheduled(
                    mfa_term,
                    &so,
                    edep,
                    token,
                    link.then_some(mld),
                    monitor_origin,
                    from_term,
                    gl,
                ) {
                    Ok(child) => (Some(child), arinsal_term::atoms::OK, link, monitor),
                    Err(CreateError::SystemLimit) => {
                        (None, arinsal_term::atoms::SYSTEM_LIMIT, false, false)
                    }
                    Err(CreateError::Badarg) => return None,
                }
            }
        };
    // The child stays main-locked by this thread until the reply is sent (erl_create_process
    // sends the dist spawn reply before `erts_proc_unlock(p, locks & ERTS_PROC_LOCK_MAIN)`).
    let result = child_to_schedule.as_ref().map_or_else(
        || Term::atom(error_atom),
        |child| local_pid_term(child.pid()),
    );
    let flags = if child_to_schedule.is_some() {
        (i64::from(monitor) << 1) | i64::from(link)
    } else {
        0
    };
    // Port of erts/emulator/beam/dist.c:1875-1898 (erts_dsig_send_spawn_reply), OTP-29.1.1.
    // `so->mld` is `ede.mld`.
    let mut ctx = ErtsDSigSendContext::default();
    if elink::dsig_prepare_no_proc(&mut ctx, dep, conn_id, false) {
        let flags = Term::small(flags).expect("spawn reply flags are a small");
        let code = erts_dsig_send_spawn_reply(&mut ctx, ref_term, from_term, flags, result, token);
        debug_assert_eq!(code, DsigSendRes::Ok);
    }
    // erl_create_process: `schedule_process(p, state, 0)` whatever the reply's outcome.
    if let Some(child) = child_to_schedule {
        crate::process::schedule_spawn(child);
    }
    Some(())
}

/// `erts_dsig_send_spawn_reply`: `DOP_SPAWN_REPLY`, or `DOP_SPAWN_REPLY_TT` with a seq_trace
/// token.
// Port of erts/emulator/beam/dist.c (erts_dsig_send_spawn_reply), OTP-29.1.1.
fn erts_dsig_send_spawn_reply(
    ctx: &mut ErtsDSigSendContext,
    reference: Term,
    to: Term,
    flags: Term,
    result: Term,
    token: Term,
) -> DsigSendRes {
    if token == Term::NIL {
        ctx.set_ctl(31, &[reference, to, flags, result]);
    } else {
        ctx.set_ctl(32, &[reference, to, flags, result, token]);
    }
    ctx.set_msg(None);
    erts_dsig_send(ctx, None)
}
