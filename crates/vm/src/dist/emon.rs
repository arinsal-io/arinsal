//! External monitors of local processes: the `ERTS_MON_TYPE_DIST_PROC` monitors a remote
//! process holds on a local one.
//!
//! Port of the target-side paths of erts/emulator/beam/dist.c (DOP_MONITOR_P,
//! DOP_DEMONITOR_P, monitor_connection_down), erl_proc_sig_queue.c
//! (erts_proc_sig_send_dist_demonitor, ERTS_SIG_Q_TYPE_DIST_PROC_DEMONITOR) and
//! erl_process.c (erts_proc_exit_handle_monitor, target `ERTS_MON_TYPE_DIST_PROC`), OTP-29.1.1:
//! the origin half lives in the connection (`mld->monitors`, or `mld->orig_name_monitors` for a
//! monitor by name), the target half in the monitored process' monitor tree, and both share
//! the external watcher, the remote reference and the connection.

use super::elink::dsig_prepare_no_proc;
use super::{
    DsigPrep, DsigSendRes, DspLock, ErtsDSigSendContext, dsig_send_ctl, erts_dsig_prepare,
    erts_dsig_send, local_pid_term,
};
use crate::monitor_link::{Monitor, node_flag, node_type};
use crate::proc_create::{DistOrigin, ProcessMonitor};
use crate::{Pid, Signal, plain_event_node};
use arinsal_term::{Term, global_atoms};

/// The local process a `DOP_MONITOR_P` names, and the name it was named by: an internal
/// pid, a registered name (`erts_whereis_name_to_id`; a port or nobody resolves to no
/// process), or an old incarnation of this node (no process). `None` for anything else.
// Port of erts/emulator/beam/dist.c (erts_net_message, DOP_MONITOR_P: `watched`), OTP-29.1.1.
fn watched_process(watched: Term) -> Option<(Option<Pid>, Term)> {
    if let Some(pid) = watched.as_pid_data() {
        return Some((Some(Pid::from_data(pid)), Term::NIL));
    }
    if let Some(name) = watched.as_atom() {
        return Some((crate::register::whereis_proc(None, name), watched));
    }
    if super::ctl_external_pid(watched).is_some() && super::ctl_is_this_node(watched) {
        return Some((None, Term::NIL));
    }
    None
}

/// Incoming `DOP_MONITOR_P` from the external `remote`: create the monitor with `remote` as
/// origin, put its origin half into the connection and queue its target half to the local
/// process; a process that is not there gets a `noproc` `DOP_MONITOR_P_EXIT` back.
// Port of erts/emulator/beam/dist.c (erts_net_message, DOP_MONITOR_P), OTP-29.1.1.
pub(super) fn incoming_monitor(
    mld: &std::sync::Arc<crate::monitor_link::MonLnkDist>,
    remote: Term,
    watched: Term,
    reference: Term,
) -> Option<()> {
    let (pid, name) = watched_process(watched)?;
    let connection_id = mld.connection_id;
    if let Some(pid) = pid {
        let (origin, target): (ProcessMonitor, ProcessMonitor) = Monitor::create(
            node_type::MONITOR_DIST_PROC,
            reference,
            remote,
            pid.into(),
            name,
            None,
        );
        origin.set_dist(mld.clone());
        if let Err(origin) = mld.monitor_insert(origin) {
            // Race: connection down => do nothing.
            ProcessMonitor::release_both(origin, target);
            return Some(());
        }
        let signal = Signal::Monitor { half: target };
        let target = match crate::proc_queue_signal(
            None,
            remote,
            pid,
            plain_event_node(signal),
            false,
            arinsal_term::message::sigtag::OP_MONITOR,
        ) {
            Ok(()) => return Some(()),
            Err(error) => match error.into_parts().1.into_value().payload {
                Signal::Monitor { half } => half,
                _ => unreachable!("a rejected monitor send returns its monitor half"),
            },
        };
        // Failed to send to the local process: take the origin half back out of the
        // connection (`erts_monitor_dist_delete(&mdp->origin)`) and release it.
        if let Some(origin) = mld.monitor_delete_other(&target) {
            ProcessMonitor::release_both(origin, target);
        }
    }
    let mut ctx = ErtsDSigSendContext::default();
    if dsig_prepare_no_proc(&mut ctx, mld.nodename, connection_id, false) {
        let code = erts_dsig_send_m_exit(
            &mut ctx,
            None,
            remote,
            watched,
            reference,
            Term::atom(arinsal_term::atoms::NOPROC),
        );
        debug_assert_eq!(code, DsigSendRes::Ok);
    }
    Some(())
}

/// Incoming `DOP_DEMONITOR_P`: an internal pid gets the demonitor signal, an old incarnation
/// of this node is ignored, a name takes the origin half out of `mld->orig_name_monitors`.
// Port of erts/emulator/beam/dist.c (erts_net_message, DOP_DEMONITOR_P), OTP-29.1.1.
pub(super) fn incoming_demonitor(
    mld: &std::sync::Arc<crate::monitor_link::MonLnkDist>,
    remote: Term,
    watched: Term,
    reference: Term,
) -> Option<()> {
    if let Some(pid) = watched.as_pid_data() {
        let payload = Signal::DistDemonitor(Term::NON_VALUE);
        let words = arinsal_term::size_object(reference);
        let mut node = crate::plain_event_node_with_fragment(payload, words);
        let reference = arinsal_term::copy_struct(
            reference,
            &mut node.heap_fragment().expect("distributed demonitor heap"),
            words,
        );
        node.payload = Signal::DistDemonitor(reference);
        let _ = crate::proc_queue_signal(
            None,
            remote,
            Pid::from_data(pid),
            node,
            false,
            arinsal_term::message::sigtag::OP_DEMONITOR,
        );
    } else if super::ctl_external_pid(watched).is_some() && super::ctl_is_this_node(watched) {
        // Old incarnation; ignore it.
    } else if watched.as_atom().is_some() {
        if let Some(origin) = mld.name_monitor_remove::<_, _, _>(reference) {
            let origin: ProcessMonitor = origin;
            let to = Pid::from_internal(origin.view().other());
            let payload = Signal::DemonitorOrigin(origin);
            let _ = crate::proc_queue_signal(
                None,
                remote,
                to,
                plain_event_node(payload),
                false,
                arinsal_term::message::sigtag::OP_DEMONITOR,
            );
        }
    } else {
        return None;
    }
    Some(())
}

/// `DFLAG_DIST_MONITOR | DFLAG_DIST_MONITOR_NAME` (dist.h).
const DFLAG_DIST_MONITOR_BOTH: u64 = 0x08 | 0x20;

/// `erts_dsig_send_m_exit`: `DOP_PAYLOAD_MONITOR_P_EXIT` with the reason as payload when the
/// peer takes it, else `DOP_MONITOR_P_EXIT`; nothing to a receiver without
/// `DOP_MONITOR_P_EXIT`.
// Port of erts/emulator/beam/dist.c (erts_dsig_send_m_exit), OTP-29.1.1.
pub(super) fn erts_dsig_send_m_exit(
    ctx: &mut ErtsDSigSendContext,
    c_p: Option<&mut crate::CP<'_>>,
    watcher: Term,
    watched: Term,
    reference: Term,
    reason: Term,
) -> DsigSendRes {
    if !ctx.dflags & DFLAG_DIST_MONITOR_BOTH != 0 {
        return DsigSendRes::Ok;
    }
    if ctx.dflags & crate::node_tables::DFLAG_EXIT_PAYLOAD != 0 {
        ctx.set_ctl(28, &[watched, watcher, reference]);
        ctx.set_msg(Some(reason));
    } else {
        ctx.set_ctl(21, &[watched, watcher, reference, reason]);
        ctx.set_msg(None);
    }
    erts_dsig_send(ctx, c_p)
}

/// `erts_dsig_send_monitor`: `DOP_MONITOR_P`; nothing to a receiver without it, which reduces
/// the monitor to one of the connection.
// Port of erts/emulator/beam/dist.c (erts_dsig_send_monitor), OTP-29.1.1.
pub(crate) fn erts_dsig_send_monitor(
    ctx: &mut ErtsDSigSendContext,
    c_p: Option<&mut crate::CP<'_>>,
    watcher: Term,
    watched: Term,
    reference: Term,
) -> DsigSendRes {
    if !ctx.dflags & DFLAG_DIST_MONITOR_BOTH != 0 {
        return DsigSendRes::Ok;
    }
    ctx.set_ctl(19, &[watcher, watched, reference]);
    dsig_send_ctl(ctx, c_p)
}

/// `erts_dsig_send_demonitor`: `DOP_DEMONITOR_P`; nothing to a receiver without it.
// Port of erts/emulator/beam/dist.c (erts_dsig_send_demonitor), OTP-29.1.1.
pub(super) fn erts_dsig_send_demonitor(
    ctx: &mut ErtsDSigSendContext,
    c_p: Option<&mut crate::CP<'_>>,
    watcher: Term,
    watched: Term,
    reference: Term,
) -> DsigSendRes {
    if !ctx.dflags & DFLAG_DIST_MONITOR_BOTH != 0 {
        return DsigSendRes::Ok;
    }
    ctx.set_ctl(20, &[watcher, watched, reference]);
    dsig_send_ctl(ctx, c_p)
}

/// The target `ERTS_MON_TYPE_DIST_PROC` case of erts_proc_exit_handle_monitor: the local
/// process `local` exits (or a monitor reached it while exiting, with `noproc`), so the
/// remote watcher gets `DOP_MONITOR_P_EXIT` over the connection the monitor was made on, and
/// the origin half leaves that connection.
// Port of erts/emulator/beam/erl_process.c (erts_proc_exit_handle_monitor), OTP-29.1.1.
pub(crate) fn proc_exit_handle_target(local: Pid, monitor: ProcessMonitor, reason: Term) {
    let view = monitor.view();
    let info = view.info();
    let Some(origin) = info.external_origin() else {
        return;
    };
    let watched = match info.name() {
        Some(name) => global_atoms().intern(name).map_or(Term::NIL, Term::atom),
        None => local_pid_term(local),
    };
    let mut ctx = ErtsDSigSendContext::default();
    if let Some(dep) = crate::node_tables::external_dist_entry(origin.watcher()) {
        let (code, _) = erts_dsig_prepare(&mut ctx, &dep, None, DspLock::NoLock, true, true, false);
        if matches!(code, DsigPrep::Connected | DsigPrep::Pending)
            && origin.dist().connection_id == ctx.connection_id
        {
            let code = erts_dsig_send_m_exit(
                &mut ctx,
                None,
                origin.watcher(),
                watched,
                origin.reference_term(),
                reason,
            );
            debug_assert_eq!(code, DsigSendRes::Ok);
        }
    }
    let dist = origin.dist().clone();
    match dist.monitor_delete_other(&monitor) {
        Some(origin) => ProcessMonitor::release_both(origin, monitor),
        None => drop(monitor),
    }
}

/// The target `ERTS_MON_TYPE_DIST_PROC` monitor of an exiting process with a non-immediate
/// reason, sent from the `ERTS_CONTINUE_EXIT_DIST_MONITORS` phase: `erts_dsig_prepare` with the
/// process (connect, may suspend and trap), `erts_dsig_send_m_exit` on `reds` reductions;
/// returns the reductions it used.
// Port of erts/emulator/beam/erl_process.c:13551-13644 (erts_proc_exit_handle_dist_monitor),
// OTP-29.1.1.
pub(crate) fn proc_exit_handle_dist_monitor(
    monitor: ProcessMonitor,
    pectxt: &mut crate::proc_create::ErtsProcExitContext,
    reds: isize,
) -> i32 {
    let p = &mut crate::CP::bif_p(pectxt.c_p.cast());
    let reason = pectxt.reason;
    let view = monitor.view();
    let info = view.info();
    let origin = info
        .external_origin()
        .expect("a dist proc target monitor has its origin");
    let watched = match info.name() {
        Some(name) => global_atoms().intern(name).map_or(Term::NIL, Term::atom),
        None => local_pid_term(
            p.process()
                .self_pid()
                .expect("a distribution sender has a pid"),
        ),
    };
    let watcher = origin.watcher();
    let reference = origin.reference_term();
    let dist = origin.dist().clone();
    let mut reds_consumed = 0;
    if let Some(dep) = super::monitor_dist_entry(watcher) {
        let mut ctx = ErtsDSigSendContext::default();
        let (code, _) = erts_dsig_prepare(
            &mut ctx,
            &dep,
            Some(&mut *p),
            DspLock::NoLock,
            false,
            false,
            true,
        );
        ctx.reds = reds as i64 * super::dsig::TERM_TO_BINARY_LOOP_FACTOR;
        if matches!(code, DsigPrep::Connected | DsigPrep::Pending)
            && ctx.connection_id == dist.connection_id
        {
            // erl_process.c:13600-13606: the watcher and the reference are copied to c_p's
            // heap (erts_factory_proc_init), as the monitor is released while the send may
            // continue.
            let watcher = super::copy_to_proc_heap(p, watcher);
            let reference = super::copy_to_proc_heap(p, reference);
            let send_p = Some(&mut *p);
            let code = erts_dsig_send_m_exit(&mut ctx, send_p, watcher, watched, reference, reason);
            reds_consumed = super::proc_exit_dist_send_result(p, &mut ctx, code, reds, pectxt);
        }
    }
    match dist.monitor_delete_other(&monitor) {
        Some(origin) => ProcessMonitor::release_both(origin, monitor),
        None => drop(monitor),
    }
    reds_consumed
}

/// `ERTS_SIG_Q_TYPE_DIST_PROC_DEMONITOR`: take the target half `reference` out of the
/// receiver's monitor tree, and its origin half out of the connection.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_incoming,
// ERTS_SIG_Q_OP_DEMONITOR), OTP-29.1.1.
pub(crate) fn handle_dist_demonitor(
    monitors: &mut crate::proc_create::MonitorTree,
    reference: Term,
) -> bool {
    let Ok(Some(target)) = monitors.remove_if(reference, |flags| {
        flags & node_flag::TARGET != 0
            && flags & node_flag::TYPE_MASK == node_type::MONITOR_DIST_PROC
    }) else {
        return false;
    };
    let dist = target
        .view()
        .info()
        .external_origin()
        .map(|origin| origin.dist().clone());
    match dist.and_then(|dist| dist.monitor_delete_other(&target)) {
        Some(origin) => ProcessMonitor::release_both(origin, target),
        None => drop(target),
    }
    true
}

/// Deliver one detached monitor half as a DOWN or a demonitor signal.
// Port of erts/emulator/beam/dist.c (monitor_connection_down), OTP-29.1.1.
pub(super) fn monitor_connection_down(monitor: ProcessMonitor) -> isize {
    if monitor.view().is_target() {
        send_monitor_down_noconnection(monitor);
    } else {
        let to = Pid::from_internal(monitor.view().other());
        let from = monitor.view().watcher();
        let _ = crate::proc_queue_signal(
            None,
            from,
            to,
            crate::proc_create::ProcessMonitorData::origin_demonitor_signal(monitor),
            false,
            arinsal_term::message::sigtag::OP_DEMONITOR,
        );
    }
    super::ERTS_MON_LNK_FIRE_REDS
}

/// A target half in `dist_pend_spawn_exit` of a connection that went down: resume the parent
/// waiting for a spawn result that will not come.
// Port of erts/emulator/beam/dist.c:326 (dist_pend_spawn_exit_connection_down), OTP-29.1.1.
pub(super) fn dist_pend_spawn_exit_connection_down(
    scheduler: &crate::Scheduler,
    monitor: ProcessMonitor,
) -> isize {
    if let Some(target) = monitor.view().info().dist_target()
        && target.target() == Term::atom(arinsal_term::atoms::PENDING)
        && let Some(proc) = super::raw::swap_spawn_waiter(target, None)
    {
        scheduler.erts_resume_process(proc);
    }
    1
}

/// The `noconnection` DOWN carried by a target half which left the connection or could
/// never join it.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_monitor_down with
// am_noconnection), OTP-29.1.1.
pub(crate) fn send_monitor_down_noconnection(half: ProcessMonitor) {
    let view = half.view();
    let watcher = Pid::from_internal(view.other());
    let _ = crate::erts_proc_sig_send_from(
        view.target(),
        watcher,
        Signal::MonitorDownHalf {
            half,
            reason: Term::atom(arinsal_term::atoms::NOCONNECTION),
        },
    );
}

/// `ToProc` of the `DOP_DEMONITOR_P` of a monitor of a remote process: the name of a
/// monitor by name, otherwise the external pid.
fn watched_remote(target: crate::proc_create::ProcessMonitorRef<'_>) -> Term {
    match target.port_name() {
        Some(name) => Term::atom(name),
        None => target.target(),
    }
}

/// Create a monitor of the remote `target` by the local `watcher` on connection `mld`, or a
/// dead-dist monitor (bif.c monitor, `remote_process`): insert the target half into the
/// connection, or send it to the watcher as a `noconnection` DOWN.
// Port of erts/emulator/beam/bif.c (erts_internal_monitor_process_2, remote_process),
// OTP-29.1.1.
pub(crate) fn create_origin(
    reference: Term,
    add_oflags: u32,
    watcher: Pid,
    (target, name, tag): (Term, Term, Option<Term>),
    dist: std::sync::Arc<crate::monitor_link::MonLnkDist>,
) -> (ProcessMonitor, Option<ProcessMonitor>) {
    let (origin, target) = Monitor::create_with_oflags(
        node_type::MONITOR_DIST_PROC,
        reference,
        add_oflags,
        watcher.into(),
        target,
        name,
        tag,
    );
    origin.set_dist(dist.clone());
    (origin, dist.monitor_insert(target).err())
}

/// [`create_origin`] followed by the `noconnection` DOWN when the target half reached no
/// connection, for an origin half the caller inserts itself.
pub(crate) fn create_origin_or_down(
    reference: Term,
    add_oflags: u32,
    watcher: Pid,
    target: (Term, Term, Option<Term>),
    dist: std::sync::Arc<crate::monitor_link::MonLnkDist>,
) -> ProcessMonitor {
    let (origin, rejected) = create_origin(reference, add_oflags, watcher, target, dist);
    if let Some(target) = rejected {
        send_monitor_down_noconnection(target);
    }
    origin
}

/// Release an origin half of a monitor of a remote process that leaves the watcher's
/// monitor tree, taking its target half out of the connection (`erts_monitor_dist_delete(
/// &mdp->u.target)`). Returns whether the target half was still in the connection.
pub(crate) fn release_origin(origin: ProcessMonitor) -> bool {
    let dist = origin
        .view()
        .info()
        .dist_target()
        .map(|target| target.dist().clone());
    match dist.and_then(|dist| dist.monitor_delete_other(&origin)) {
        Some(target) => {
            ProcessMonitor::release_both(origin, target);
            true
        }
        None => {
            drop(origin);
            false
        }
    }
}

/// What bif.c `demonitor` returns for a monitor: `am_false`, `am_true` or `am_yield` (the
/// caller suspended on a busy connection).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DemonitorRes {
    False,
    True,
    Yield,
}

/// The `ERTS_MON_TYPE_DIST_PROC` case of bif.c `demonitor`: the entry of the monitored pid
/// (or, for a monitor by name, the connected entry of its node) is prepared with the
/// process (`ERTS_DSP_RLOCK`, may suspend, no trap, no connect); the target half leaves the
/// connection under the entry lock (`erts_monitor_dist_delete(&mdp->u.target)`), then
/// `DOP_DEMONITOR_P` is sent, which may suspend the caller on a busy entry (`am_yield`).
// Port of erts/emulator/beam/bif.c (demonitor, ERTS_MON_TYPE_DIST_PROC), OTP-29.1.1.
pub(crate) fn demonitor_dist_proc(p: &mut crate::CP<'_>, origin: ProcessMonitor) -> DemonitorRes {
    let view = origin.view();
    let info = view.info();
    let to = info.target();
    let dep = match crate::node_tables::external_dist_entry(to) {
        Some(dep) => Some(dep),
        // Monitoring a name at node `to`.
        None => to
            .as_atom()
            .and_then(crate::node_tables::erts_sysname_to_connected_dist_entry),
    };
    let Some(dep) = dep.filter(|dep| !dep.is_this()) else {
        drop(origin);
        return DemonitorRes::False;
    };
    let watched = watched_remote(info);
    let reference = info.reference_term();
    let watcher = local_pid_term(p.process().pid());
    let mut ctx = ErtsDSigSendContext::default();
    let (code, entry) = erts_dsig_prepare(
        &mut ctx,
        &dep,
        Some(&mut *p),
        DspLock::RLock,
        false,
        true,
        false,
    );
    let target_half = info
        .dist_target()
        .map(|target| target.dist().clone())
        .and_then(|dist| dist.monitor_delete_other(&origin));
    let code = match code {
        // The node can go down just before the call to demonitor.
        DsigPrep::NotAlive | DsigPrep::NotConnected => DsigSendRes::Ok,
        DsigPrep::Pending | DsigPrep::Connected => {
            drop(entry);
            // Soft (no force) send; yield if necessary.
            erts_dsig_send_demonitor(&mut ctx, Some(p), watcher, watched, reference)
        }
        DsigPrep::WouldSuspend => unreachable!("demonitor prepares with no_suspend = 0"),
    };
    match target_half {
        Some(target) => ProcessMonitor::release_both(origin, target),
        None => drop(origin),
    }
    if code == DsigSendRes::Yield {
        DemonitorRes::Yield
    } else {
        DemonitorRes::True
    }
}

/// `DOP_DEMONITOR_P` from `c_p`, without a process in the send: only on the connection
/// `conn_id` of `dep` the monitor was made on.
// Port of erts/emulator/beam/erl_process.c (erts_proc_exit_dist_demonitor), OTP-29.1.1.
pub(crate) fn erts_proc_exit_dist_demonitor(
    c_p: &crate::Process,
    dep: Option<&crate::node_tables::DistEntryRef>,
    conn_id: u32,
    reference: Term,
    watched: Term,
) {
    // erts_dsig_prepare: no entry is ERTS_DSIG_PREP_NOT_CONNECTED.
    let Some(dep) = dep else {
        return;
    };
    let mut ctx = ErtsDSigSendContext::default();
    let (code, _) = erts_dsig_prepare(&mut ctx, dep, None, DspLock::NoLock, true, true, false);
    if matches!(code, DsigPrep::Connected | DsigPrep::Pending) && conn_id == ctx.connection_id {
        let watcher = local_pid_term(c_p.pid());
        let code = erts_dsig_send_demonitor(&mut ctx, None, watcher, watched, reference);
        debug_assert_eq!(code, DsigSendRes::Ok);
    }
}

/// The origin end of a monitor of a remote process leaves an exiting process (or an
/// `ERTS_ML_STATE_ALIAS_ONCE` alias that got its message): demonitor and release. Returns
/// whether the monitor had its connection (`dist`); without one the target part is in the
/// process's own signal queue.
// Port of erts/emulator/beam/erl_process.c (erts_proc_exit_handle_monitor, origin
// ERTS_MON_TYPE_DIST_PROC) and erl_proc_sig_queue.c (handle_altact_msg,
// ERTS_MON_TYPE_DIST_PROC), OTP-29.1.1.
pub(crate) fn dist_demonitor_origin(c_p: &crate::Process, origin: ProcessMonitor) -> bool {
    let connected = if let Some(mon) = origin.view().info().dist_target() {
        let dist = mon.dist();
        let watched = watched_remote(mon);
        let dep = match mon.port_name() {
            Some(_) => crate::node_tables::erts_sysname_to_connected_dist_entry(
                arinsal_term::Atom(dist.nodename),
            ),
            None => crate::node_tables::external_dist_entry(watched),
        };
        erts_proc_exit_dist_demonitor(
            c_p,
            dep.as_ref(),
            dist.connection_id,
            mon.reference_term(),
            watched,
        );
        true
    } else {
        false
    };
    release_origin(origin);
    connected
}

/// The monitored object of a DOWN or `process_info(monitors)` entry of a monitor of a remote
/// process: the external pid in the monitor's heap, or `{Name, Node}` for a monitor by name.
/// It refers to the monitor's heap: build it while the monitor is held.
#[derive(Clone, Copy)]
pub(crate) struct RemoteObject {
    name: Option<arinsal_term::Atom>,
    target: Term,
}

impl RemoteObject {
    /// The object on `heap`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (convert_to_down_message: copy of
    // `mdep->md.origin.other.item` / TUPLE2(name, node)), OTP-29.1.1.
    pub(crate) fn build(
        self,
        heap: &mut impl arinsal_term::HeapAlloc,
    ) -> Result<Term, arinsal_term::TermError> {
        match self.name {
            Some(name) => {
                arinsal_term::TermBuilder::new(heap).tuple(&[Term::atom(name), self.target])
            }
            None => Ok(arinsal_term::copy_term(self.target, heap)),
        }
    }

    pub(crate) fn heap_words(self) -> usize {
        self.name
            .map_or_else(|| arinsal_term::size_object(self.target), |_| 3)
    }
}

/// The [`RemoteObject`] of a monitor of a remote process.
pub(crate) fn remote_object(
    info: crate::proc_create::ProcessMonitorRef<'_>,
) -> Option<RemoteObject> {
    let target = info.dist_target()?;
    let name = info.port_name();
    Some(RemoteObject {
        name,
        target: target.target(),
    })
}

/// The monitor of a child spawned by a remote `spawn_request` with `monitor`: the origin half
/// (the remote parent) goes into the connection, the target half into the child's monitor
/// tree; both are released when the connection is gone.
// Port of erts/emulator/beam/erl_process.c (erl_create_process, SPO_MONITOR), OTP-29.1.1.
pub(crate) fn insert_spawn_child_monitor(
    child: &mut crate::CP<'_>,
    pid: Pid,
    origin: DistOrigin,
    tag: Option<Term>,
) {
    let reference = origin.reference();
    let dist = origin.dist.clone();
    let (origin, target): (ProcessMonitor, ProcessMonitor) = Monitor::create(
        node_type::MONITOR_DIST_PROC,
        reference,
        origin.watcher,
        pid.into(),
        Term::NIL,
        tag,
    );
    origin.set_dist(dist.clone());
    match dist.monitor_insert(origin) {
        Ok(()) => child.monitors_mut().insert(target),
        Err(origin) => ProcessMonitor::release_both(origin, target),
    }
}
