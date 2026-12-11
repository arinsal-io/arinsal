// Port of erts/emulator/beam/erl_proc_sig_queue.c, OTP-29.1.1.

use crate::proc_create::raw;
use crate::process::Message;
use crate::signals::{ErtsProcSysTaskType, sys_index};
use crate::{ErtsSchedulerData, Pid, Priority, Process, SysTask};
use arinsal_term::{Term, TermBuilder, TermKind};

// Port of erts/emulator/beam/erl_proc_sig_queue.c:8893
// (erts_internal_dirty_process_handle_signals_1), OTP-29.1.1.
pub(crate) fn dirty_process_handle_signals(
    p: &mut crate::CP<'_>,
    esdp: &ErtsSchedulerData,
    target: Term,
) -> Term {
    // erts compares BIF_P with the three dirty signal handler processes.
    if !esdp.is_dirty_signal_handler() {
        return crate::natives::bif::erts_bif_prep_error(p, arinsal_term::exc::EXC_NOTSUP);
    }
    let Some(pid) = Pid::from_term(target) else {
        return Term::atom(arinsal_term::atoms::FALSE);
    };
    // `ERTS_BIF_REDS_LEFT(BIF_P)`: the caller's reductions bound the target's signal handling.
    let reds = p.heap().abi.fcalls.max(1);
    let mut used = 0;
    let result = crate::erts_internal_dirty_process_handle_signals_1(pid, |target, state| {
        used = reds;
        crate::erl_proc_sig_queue::handle::raw::handle_dirty_signals(target, state, &mut used)
    });
    if used > 0 {
        crate::natives::bif::bump_reds(p, used);
    }
    result
}

/// Wait for a dirty signal handler that is handling `c_p`'s signals to finish; returns the
/// state word, read again after a wait.
// Port of erts/emulator/beam/erl_proc_sig_queue.h (erts_proc_sig_check_wait_dirty_handle_signals),
// OTP-29.1.1.
#[inline]
pub(crate) fn erts_proc_sig_check_wait_dirty_handle_signals(
    c_p: &mut crate::CP<'_>,
    esdp: &ErtsSchedulerData,
    state_in: arinsal_term::PsFlg,
) -> arinsal_term::PsFlg {
    use crate::receive::FS_HANDLING_SIGS;
    let mut state = state_in;
    if c_p.heap().abi.sig_qs.flags & FS_HANDLING_SIGS != 0 {
        erts_proc_sig_do_wait_dirty_handle_signals__(c_p, esdp);
        state = c_p.process().proc_state().read_mb();
    }
    debug_assert_eq!(c_p.heap().abi.sig_qs.flags & FS_HANDLING_SIGS, 0);
    state
}

/// A dirty signal handler that is handling `c_p`'s signals released `c_p`'s main lock, so the
/// queue may be inconsistent: the scheduler sleeps on its event, with MAIN released, until
/// [`wake_handle_signals`].
// Port of erts/emulator/beam/erl_proc_sig_queue.c:9627
// (erts_proc_sig_do_wait_dirty_handle_signals__), OTP-29.1.1.
#[cold]
#[inline(never)]
fn erts_proc_sig_do_wait_dirty_handle_signals__(c_p: &mut crate::CP<'_>, esdp: &ErtsSchedulerData) {
    use crate::receive::{FS_HANDLING_SIGS, FS_WAIT_HANDLE_SIGS};
    use arinsal_thr_progress::ethread::{
        erts_tse_reset, erts_tse_return, erts_tse_use, erts_tse_wait,
    };
    debug_assert_ne!(c_p.heap().abi.sig_qs.flags & FS_HANDLING_SIGS, 0);
    debug_assert_eq!(c_p.heap().abi.sig_qs.flags & FS_WAIT_HANDLE_SIGS, 0);
    let event = esdp.ssi.event();
    raw::erts_proc_set_ts_event(c_p.psd_mut(), Some(event));
    c_p.heap_mut().abi.sig_qs.flags |= FS_WAIT_HANDLE_SIGS;
    erts_tse_use(event);
    loop {
        debug_assert_ne!(c_p.heap().abi.sig_qs.flags & FS_WAIT_HANDLE_SIGS, 0);
        erts_tse_reset(event);
        c_p.process().erts_proc_unlock_main();
        erts_tse_wait(event);
        c_p.process().erts_proc_lock_main();
        if c_p.heap().abi.sig_qs.flags & FS_HANDLING_SIGS == 0 {
            break;
        }
    }
    erts_tse_return(event);
    c_p.heap_mut().abi.sig_qs.flags &= !FS_WAIT_HANDLE_SIGS;
    raw::erts_proc_set_ts_event(c_p.psd_mut(), None);
}

/// Wake the scheduler waiting in [`erts_proc_sig_check_wait_dirty_handle_signals`] for
/// `proc_`; the dirty signal handler calling this holds `proc_`'s main lock.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:9686 (wake_handle_signals), OTP-29.1.1.
pub(crate) fn wake_handle_signals(proc_: &mut crate::CP<'_>) {
    use crate::receive::{FS_HANDLING_SIGS, FS_WAIT_HANDLE_SIGS};
    debug_assert_ne!(proc_.heap().abi.sig_qs.flags & FS_WAIT_HANDLE_SIGS, 0);
    proc_.heap_mut().abi.sig_qs.flags &= !FS_HANDLING_SIGS;
    let event = raw::erts_proc_get_ts_event(proc_.psd_mut())
        .expect("a process waiting for its signal handling published its event");
    arinsal_thr_progress::ethread::erts_tse_set(event);
}

/// The alias transition of an origin monitor whose DOWN was delivered: an
/// `ERTS_ML_STATE_ALIAS_UNALIAS` monitor leaves an alias of the same reference behind, which
/// takes over the alias state and `ERTS_ML_FLG_PRIO_ALIAS`; the other states end the alias
/// with the monitor.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:6466-6492 (erts_proc_sig_handle_incoming,
// ERTS_SIG_Q_OP_MONITOR_DOWN), OTP-29.1.1.
pub(crate) fn finish_origin_monitor_down(
    p: &mut crate::CP<'_>,
    omon: &crate::proc_create::ProcessMonitor,
) {
    use crate::monitor_link::node_flag;
    let flags = omon.view().flags();
    if flags & (node_flag::STATE_ALIAS_MASK | node_flag::SPAWN_PENDING)
        == node_flag::STATE_ALIAS_UNALIAS
    {
        let add_flags = flags & (node_flag::STATE_ALIAS_MASK | node_flag::PRIO_ALIAS);
        let creator = p.process().self_pid().map_or(Term::NIL, Term::from);
        let alias = crate::proc_create::ProcessMonitor::create_alias(
            omon.view().reference_term(),
            add_flags,
            creator,
        );
        p.monitors_mut().insert(alias);
    }
}

/// Send a local demonitor using its origin half, releasing it if there is no receiver.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:2930 (erts_proc_sig_send_demonitor), OTP-29.1.1.
#[inline]
pub(crate) fn erts_proc_sig_send_demonitor(
    sender: Option<&crate::Process>,
    from: Term,
    system: bool,
    origin: crate::proc_create::ProcessMonitor,
) {
    let other = origin.view().other();
    debug_assert!(other.is_pid() || other == Term::atom(arinsal_term::atoms::UNDEFINED));
    let Some(to) = Pid::from_term(other) else {
        drop(origin);
        return;
    };
    let node = crate::proc_create::ProcessMonitorData::origin_demonitor_signal(origin);
    crate::proc_queue_signal(
        sender,
        from,
        to,
        &mut Some(node),
        !system && !matches!(from.classify(), TermKind::Pid | TermKind::Port),
        arinsal_term::message::sigtag::OP_DEMONITOR,
    );
}
/// Raise `target`'s priority to `prio`, or to the caller's user priority, while it handles
/// incoming signals.
///
/// Port of erts/emulator/beam/erl_proc_sig_queue.c:1275 (maybe_elevate_sig_handling_prio) and
/// erl_process.c:11678 (erts_sig_prio), OTP-29.1.1. The elevation is a reply-less system task
/// at the priority; the scheduler notifies a dirty signal handler when the target executes
/// dirty.
pub(crate) fn elevate_sig_handling_prio(
    c_p: *mut Process,
    target: Pid,
    prio: Option<Priority>,
) -> bool {
    let p = &mut crate::CP::bif_p(c_p.cast());
    let min_prio = prio.unwrap_or_else(|| {
        Priority::from_index(crate::psflg::usr_prio(p.process().proc_state().read_nob()) as u8)
    });
    raw::with_proc_sched_data(c_p, |esdp| {
        crate::erts_proc_lookup_raw(esdp, target, |rp| {
            if crate::psflg::usr_prio(rp.state()) as usize <= sys_index(min_prio) {
                return true;
            }
            let scheduled = crate::schedule_generic_sys_task(esdp, target, Some(min_prio), || {
                SysTask::new_generic(
                    ErtsProcSysTaskType::PrioSig,
                    [Term::atom(arinsal_term::atoms::FALSE), Term::NIL],
                )
            });
            if scheduled {
                esdp.erts_ensure_dirty_proc_signals_handled(rp, min_prio);
            }
            scheduled
        })
        .unwrap_or(false)
    })
}
/// Queue a copied group leader signal and arbitrate its reply with the receiver.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:2970 (erts_proc_sig_send_group_leader).
pub(crate) fn erts_proc_sig_send_group_leader(
    sender: Option<(&mut crate::CP<'_>, &ErtsSchedulerData)>,
    to: Pid,
    leader: Term,
    reference: Term,
) {
    let process = sender.as_ref().map(|(p, _)| p.process());
    let requester = process.map_or(Term::NIL, |p| p.pid().into());
    let (node, flags) = crate::erts_sig_group_leader(leader, requester, reference);
    let mut node = Some(node);
    let sent = crate::proc_queue_signal(
        process,
        requester,
        to,
        &mut node,
        false,
        arinsal_term::message::sigtag::OP_GROUP_LEADER,
    );
    if let Some((p, esdp)) = sender {
        let flags = flags.expect("group leader signal has a sender");
        let failed = if sent {
            flags.finish(elevate_sig_handling_prio(p.as_ptr(), to, None))
        } else {
            drop(node);
            drop(flags);
            true
        };
        if failed {
            let requester = p.pid();
            group_leader_reply(p, esdp, requester, reference, false);
        }
    }
}

/// Run the group leader signal on a live or exiting process under MAIN.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:5294 (handle_group_leader).
pub(crate) fn handle_group_leader(
    p: &mut crate::CP<'_>,
    esdp: &ErtsSchedulerData,
    signal: crate::GroupLeaderRequest,
) {
    signal.handle(|leader, reply_to, reference| {
        let success = crate::natives::bif::erts_set_group_leader(p, leader);
        if let Some(requester) = Pid::from_term(reply_to) {
            group_leader_reply(p, esdp, requester, reference, success);
        }
    });
}

/// Send the `{Ref, Result}` reply from `group_leader/3` to its requester.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:5261-5292 (group_leader_reply), OTP-29.1.1.
fn group_leader_reply(
    p: &mut crate::CP<'_>,
    esdp: &ErtsSchedulerData,
    requester: Pid,
    reference: Term,
    success: bool,
) {
    crate::erts_proc_lookup(esdp, requester, |rp| {
        let from = Term::atom(arinsal_term::atoms::SYSTEM);
        let result = Term::atom(if success {
            arinsal_term::atoms::TRUE
        } else {
            arinsal_term::atoms::BADARG
        });
        let ref_words = arinsal_term::size_object(reference);
        let sz = ref_words + 3;
        let mut rp_locks = if Some(requester) == p.process().self_pid() {
            crate::ERTS_PROC_LOCK_MAIN
        } else {
            0
        };
        let (mut mp, mut hp) = crate::erts_alloc_message_heap(rp.proc_ref(), &mut rp_locks, sz);
        let msg = hp.build(&mut mp, sz, |heap| {
            let reference = arinsal_term::copy_struct(reference, heap, ref_words);
            TermBuilder::new(heap).tuple2(reference, result)
        });
        crate::erts_queue_message(rp.proc_ref(), rp_locks, mp, msg, from, None);
        drop(hp);
    });
}

/// `{Ref, undefined}` to the requester of a `process_info` signal the exiting target never ran.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:5376-5415 (handle_process_info), OTP-29.1.1.
pub(crate) fn reply_request_failure(
    esdp: &crate::process::ErtsSchedulerData,
    c_p: &crate::Process,
    request: &crate::ProcessInfoRequest,
) {
    crate::erts_proc_lookup(esdp, request.requester(), |rp| {
        let result = Term::atom(arinsal_term::atoms::UNDEFINED);
        let mut rp_locks = 0;
        let (mut mp, mut hp) = crate::erts_alloc_message_heap(rp.proc_ref(), &mut rp_locks, 6);
        let msg = hp.build(&mut mp, 6, |heap| {
            let reference = arinsal_term::copy_struct(request.reference(), heap, 3);
            TermBuilder::new(heap).tuple2(reference, result)
        });
        mp.message_words_mut()
            .set_token(Term::atom(arinsal_term::atoms::UNDEFINED));
        crate::erts_queue_proc_message(c_p, rp.proc_ref(), rp_locks, mp, msg, None);
        drop(hp);
    });
}
/// Send `am_noproc` using the target half returned by a rejected monitor signal.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_monitor_down), OTP-29.1.1.
pub(crate) fn send_noproc_down_half(
    p: &mut crate::CP<'_>,
    target: Pid,
    half: crate::proc_create::ProcessMonitor,
) {
    let priority = half.view().flags() & crate::monitor_link::node_flag::PRIO_ML != 0;
    if priority {
        p.prio_item_added(crate::receive::PrioItemType::Monitor);
    }
    crate::process::erts_proc_sig_send_monitor_down(
        None,
        target.into(),
        half,
        Term::atom(arinsal_term::atoms::NOPROC),
    );
}

/// The target's answer to an `ERTS_SIG_Q_OP_IS_ALIVE` signal: `{Ref, Alive}` as an ordinary
/// message to the requester.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:3625 (is_alive_response), OTP-29.1.1.
pub(crate) fn alive_response(
    esdp: &ErtsSchedulerData,
    mut node: crate::process::MessageNode,
    alive: bool,
) {
    let requester = Message::is_alive_reply(&mut node, alive);
    // `alive_req->message`, the reply tuple the request carries.
    let msg = node.message_words().term;
    crate::erts_proc_lookup(esdp, requester, |rp| {
        let from = Term::atom(arinsal_term::atoms::SYSTEM);
        crate::erts_queue_message(rp.proc_ref(), 0, node, msg, from, None);
    });
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c:3027 (erts_proc_sig_send_is_alive_request),
// OTP-29.1.1.
pub(crate) fn erts_proc_sig_send_is_alive_request(
    p: &mut crate::CP<'_>,
    pid: Pid,
    reference: Term,
) -> bool {
    let c_p = p.proc_ptr();
    let from = c_p.pid().into();
    let mut request = Some(crate::process::MessageNode::new_is_alive_request(
        reference, from,
    ));
    if crate::proc_queue_signal(
        Some(p.process()),
        from,
        pid,
        &mut request,
        false,
        arinsal_term::message::sigtag::OP_IS_ALIVE,
    ) {
        elevate_sig_handling_prio(p.as_ptr(), pid, None);
        true
    } else {
        let mut reply = request.expect("rejected is-alive request");
        Message::is_alive_reply(&mut reply, false);
        let msg = reply.message_words().term;
        let from = Term::atom(arinsal_term::atoms::SYSTEM);
        crate::erts_queue_message(&c_p, crate::ERTS_PROC_LOCK_MAIN, reply, msg, from, None);
        false
    }
}
