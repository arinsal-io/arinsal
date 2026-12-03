//! Process-aware BIFs. These use the running process and scheduler context.
//! Port of erts/emulator/beam/erl_process.c and erl_proc_sig_queue.c, OTP-29.1.1.

use crate::process::Message;
use crate::{Process, VmError};
use arinsal_sched::{Pid, Priority, RunCtx, Signal, SysTask};
use arinsal_term::{Atom, Term, TermBuilder, TermKind, global_atoms, to_owned};
use std::sync::OnceLock;

// `static Export *flush_monitor_messages_trap` of erts/emulator/beam/bif.c:66, set once by
// `erts_init_bif` (bif.c:5553).
static FLUSH_MONITOR_MESSAGES_EXPORT: OnceLock<&'static arinsal_term::ExportEntry> =
    OnceLock::new();

/// Initialize the regular `erts_export_put` target used by `demonitor/2`.
// Port of erts/emulator/beam/bif.c:5542-5544 (`erts_init_bif`), OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    crate::bif_traps::init_export_ref(
        &FLUSH_MONITOR_MESSAGES_EXPORT,
        "erts_internal",
        "flush_monitor_messages",
        3,
    );
}

pub(crate) fn flush_monitor_messages_export() -> &'static arinsal_term::ExportEntry {
    FLUSH_MONITOR_MESSAGES_EXPORT
        .get()
        .copied()
        .expect("flush_monitor_messages initialized by erl_init")
}

#[cfg(feature = "pf-mem-counters")]
pub(crate) static PF_SPAWN_FUN_LOAD_NS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
#[cfg(feature = "pf-mem-counters")]
pub(crate) static PF_SPAWN_FUN_SETUP_NS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
#[cfg(feature = "pf-mem-counters")]
pub(crate) static PF_SPAWN_FUN_SCHED_NS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn badarg(_name: &str) -> VmError {
    VmError::Freason(arinsal_term::exc::EXC_BADARG)
}

fn system_limit() -> VmError {
    VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT)
}

pub(crate) fn each_list_item(term: Term, mut visit: impl FnMut(Term)) -> Option<()> {
    let mut current = term;
    while current.classify() == TermKind::List {
        // SAFETY: The source heap remains live during this BIF call.
        let (head, tail) = unsafe { current.cons_ref()? };
        visit(head);
        current = tail;
    }
    (current == Term::NIL).then_some(())
}

/// Length of a proper list, `None` for an improper one (erts `erts_list_length`).
pub(crate) fn list_length(term: Term) -> Option<usize> {
    let mut length = 0;
    each_list_item(term, |_| length += 1)?;
    Some(length)
}

pub(crate) fn list(term: Term) -> Option<Vec<Term>> {
    let mut values = Vec::new();
    each_list_item(term, |head| values.push(head))?;
    Some(values)
}

/// `demonitor/2` options, walked in place like `bif.c` `demonitor_2`.
/// `None` is a bad option list; the full BIF raises `badarg`.
pub(crate) fn demonitor_flags(term: Term) -> Option<(bool, bool)> {
    let flush_atom = Term::atom(arinsal_term::atoms::FLUSH);
    let info_atom = Term::atom(arinsal_term::atoms::INFO);
    let mut flush = false;
    let mut info = false;
    let mut bad = false;
    each_list_item(term, |option| {
        if option == flush_atom {
            flush = true;
        } else if option == info_atom {
            info = true;
        } else {
            bad = true;
        }
    })?;
    (!bad).then_some((flush, info))
}

/// The trap of `demonitor(Ref, [flush])` when the monitor is already gone: the flush runs as
/// `erts_internal:flush_monitor_messages(Ref, Multi, Res)`, with `Multi` false for a plain monitor.
// Port of erts/emulator/beam/bif.c:640-654 (demonitor_2 flush_messages: BIF_TRAP3
// flush_monitor_messages_trap), OTP-29.1.1.
pub(crate) fn flush_monitor_trap(reference: Term, result: Term) -> VmError {
    VmError::TrapExport(crate::ExportTrap::new(
        flush_monitor_messages_export(),
        vec![reference, Term::atom(arinsal_term::atoms::FALSE), result],
    ))
}

pub(crate) fn reference(process: &mut Process, id: u64) -> Term {
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    Term::local_ref(&mut heap, arinsal_sched::unique::ordinary_ref_words(id))
}

/// Create a local PID reference whose creator is `owner`.
// Port of erts_make_pid_ref (erl_bif_unique.c), OTP-29.1.1.
pub(crate) fn pid_reference(process: &mut Process, id: u64, owner: Pid) -> Result<Term, VmError> {
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    let owner = owner
        .to_term()
        .ok_or_else(|| VmError::Unsupported("PID reference owner is not representable".into()))?;
    Term::local_pid_ref(
        &mut heap,
        arinsal_sched::unique::ordinary_ref_words(id),
        owner,
    )
    .map_err(|error| VmError::Unsupported(format!("PID reference allocation: {error:?}")))
}

pub(crate) fn ref_id(term: Term) -> Option<u64> {
    if let Some(ids) = term.local_ref_numbers() {
        return Some(arinsal_sched::unique::ordinary_ref_key(ids));
    }
    match term.identity()? {
        arinsal_term::Identity::Ref { ids, .. } if ids.len() == 3 && ids[2] != u32::MAX => {
            Some(arinsal_sched::unique::ordinary_ref_key([
                ids[0], ids[1], ids[2],
            ]))
        }
        _ => None,
    }
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c:8893
// (erts_internal_dirty_process_handle_signals_1), OTP-29.1.1.
pub(crate) fn dirty_process_handle_signals(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    target: Term,
) -> Result<Term, VmError> {
    // erts compares BIF_P with the three dirty signal handler processes.
    if !process
        .runtime
        .dirty_signal_handlers
        .lock()
        .unwrap()
        .contains(&ctx.pid())
    {
        process.heap.abi.exc.freason = arinsal_term::exc::EXC_NOTSUP;
        return Ok(Term::NON_VALUE);
    }
    let Some(pid) = Pid::from_term(target) else {
        return Ok(Term::atom(arinsal_term::atoms::FALSE));
    };
    // `ERTS_BIF_REDS_LEFT(BIF_P)`: the caller's reductions bound the target's signal handling.
    let reds = process.heap.abi.fcalls.max(1);
    let mut used = 0;
    let result = arinsal_sched::erts_internal_dirty_process_handle_signals_1(
        ctx.esdp(),
        pid,
        |target, state| {
            used = reds;
            crate::process::sig_queue::raw::handle_dirty_signals(target, state, &mut used)
        },
    );
    if used != 0 {
        crate::process::bump_fcalls(&mut process.heap.abi.fcalls, used);
    }
    Ok(Term::atom(match result {
        arinsal_sched::DirtySignals::NoProc => arinsal_term::atoms::NOPROC,
        arinsal_sched::DirtySignals::Normal => arinsal_term::atoms::NORMAL,
        arinsal_sched::DirtySignals::More => arinsal_term::atoms::MORE,
        arinsal_sched::DirtySignals::Idle | arinsal_sched::DirtySignals::Handled => {
            arinsal_term::atoms::OK
        }
    }))
}

/// Clear alias state from this process's monitor tree, retaining an active monitor when present.
// Port of erts/emulator/beam/bif.c (unalias_1), OTP-29.1.1.
pub(crate) fn unalias_origin(process: &mut Process, id: Term) -> bool {
    let Some(prio) = process.monitors.clear_alias(id) else {
        return false;
    };
    if prio {
        Process::prio_item_deleted(
            &mut process.inbox,
            &mut process.psd,
            &mut process.heap.abi.sig_qs.recv_mrk_blk,
            crate::receive::PrioItemType::Alias,
        );
    }
    true
}

/// Complete the origin-side alias transition after removing a DOWN monitor from its tree.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_MONITOR_DOWN), OTP-29.1.1.
pub(crate) fn finish_origin_monitor_down(
    process: &mut Process,
    entry: &crate::proc_create::ProcessMonitor,
) {
    let view = entry.view();
    let id = view.reference_term();
    match view.alias_mode() {
        Some(crate::proc_create::AliasMode::ExplicitUnalias) => {
            insert_explicit_unalias(process, id);
        }
        Some(
            crate::proc_create::AliasMode::Demonitor
            | crate::proc_create::AliasMode::ReplyDemonitor,
        ) => {}
        None => {}
    }
}

/// The alias a monitor with `explicit_unalias` leaves behind once it is gone.
fn insert_explicit_unalias(process: &mut Process, id: Term) {
    let creator = process.self_pid().map_or(Term::NIL, Term::from);
    process
        .monitors
        .insert(crate::proc_create::origin_monitor_with_reference(
            crate::proc_create::monitor_reference(
                id,
                Some(crate::proc_create::AliasMode::ExplicitUnalias),
                false,
            ),
            creator,
            Term::NIL,
            crate::proc_create::OriginMonitor::Alias,
        ));
}

pub(crate) enum OriginDemonitor {
    Missing,
    Alias,
    /// The origin half of a local process monitor, to be sent to its target.
    Process(crate::proc_create::ProcessMonitor),
    Port(Option<Term>, Option<crate::proc_create::ProcessMonitor>),
    /// The origin half of a monitor of a remote process.
    Distributed(crate::proc_create::ProcessMonitor),
}

/// Send a local demonitor using its origin half, releasing it if there is no receiver.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_demonitor), OTP-29.1.1.
pub(crate) fn erts_proc_sig_send_demonitor(
    esdp: &arinsal_sched::ErtsSchedulerData<Process>,
    sender: &crate::erl_process::Process<Process>,
    origin: crate::proc_create::ProcessMonitor,
) {
    let other = origin.view().other();
    debug_assert!(other.is_pid() || other == Term::atom(arinsal_term::atoms::UNDEFINED));
    let signal = crate::proc_create::ProcessMonitorData::half_signal(origin);
    if let Some(to) = Pid::from_term(other) {
        let _ = arinsal_sched::erts_proc_sig_send_signal_node(
            esdp,
            sender,
            to,
            signal,
            arinsal_term::message::sigtag::OP_DEMONITOR,
        );
    }
}

// Port of erts/emulator/beam/bif.c (demonitor), OTP-29.1.1.
pub(crate) fn demonitor_origin(process: &mut Process, id: Term) -> OriginDemonitor {
    // The reference lookup also decides whether this is an alias placeholder; erts performs
    // the same classification from the found node's type before deleting it.
    // bif.c demonitor: a pending-spawn monitor is not removed until the spawn operation has
    // succeeded (`am_false`).
    let entry = match process.monitors.remove_for_demonitor(id) {
        Ok(Some(entry)) => entry,
        Ok(None) => return OriginDemonitor::Missing,
        Err(_) => return OriginDemonitor::Alias,
    };
    finish_demonitor_origin(process, id, entry)
}

fn finish_demonitor_origin(
    process: &mut Process,
    id: Term,
    entry: crate::proc_create::ProcessMonitor,
) -> OriginDemonitor {
    let mode = entry.view().alias_mode();
    if mode == Some(crate::proc_create::AliasMode::ExplicitUnalias) {
        insert_explicit_unalias(process, id);
    }
    // bif.c demonitor: `erts_proc_sig_prio_item_deleted` only for a priority monitor.
    if entry.view().prio_ml() {
        Process::prio_item_deleted(
            &mut process.inbox,
            &mut process.psd,
            &mut process.heap.abi.sig_qs.recv_mrk_blk,
            crate::receive::PrioItemType::Monitor,
        );
    }
    // The type of the deleted node (`ERTS_ML_GET_TYPE(mon)`), read in place.
    enum Kind {
        Process,
        Port(Option<Term>),
        DistPort,
        Distributed,
    }
    let kind = match entry.state() {
        Some(crate::proc_create::OriginMonitor::Process(_)) => Kind::Process,
        Some(crate::proc_create::OriginMonitor::Port { port_id, .. }) => Kind::Port(port_id),
        Some(crate::proc_create::OriginMonitor::DistPort { .. }) => Kind::DistPort,
        _ => Kind::Distributed,
    };
    match kind {
        Kind::Process => OriginDemonitor::Process(entry),
        Kind::Port(port_id) => OriginDemonitor::Port(port_id, Some(entry)),
        Kind::DistPort => OriginDemonitor::Port(None, None),
        Kind::Distributed => OriginDemonitor::Distributed(entry),
    }
}

/// `monitor(port, Target)`: a port id, a registered name or `{Name, node()}`.
// Port of erts/emulator/beam/bif.c:895-945 (monitor/3, type `port`), OTP-29.1.1.
pub(crate) fn monitor_port(
    process: &mut Process,
    me: Pid,
    target: Term,
    tag: Term,
    alias_mode: Option<crate::proc_create::AliasMode>,
) -> Result<Term, VmError> {
    let runtime = process.runtime;
    let reference_id = process.next_ref();
    let reference_term = if alias_mode.is_some() {
        pid_reference(process, reference_id, me)?
    } else {
        reference(process, reference_id)
    };
    // Port of erts/emulator/beam/bif.c:895-945 (monitor/3, type `port`), OTP-29.1.1.
    let local_node = || global_atoms().get(crate::node_tables::this_node().0);
    let (port_id, name) = if target.is_port() {
        (Some(target), None)
    } else if let Some(name) = target.as_atom() {
        (runtime.reg.whereis_port(name), Some(name))
    } else if let Some(name) = named_on_this_node(target, local_node()) {
        (runtime.reg.whereis_port(name), Some(name))
    } else if let Ok(object @ arinsal_etf::OwnedTerm::Port { .. }) = to_owned(target) {
        // A port of another node is badarg; a port of another incarnation of this node
        // never matches a live port (ERTS_MON_TYPE_DIST_PORT).
        if let arinsal_etf::OwnedTerm::Port { node, .. } = &object
            && *node != crate::node_tables::this_node().0
        {
            return Err(badarg("monitor/2"));
        }
        let (origin, target_half) = crate::proc_create::create_monitor_with_reference_at(
            process.heap.alloc_ix(),
            crate::proc_create::monitor_reference(reference_term, alias_mode, false),
            me.into(),
            Term::NIL,
            monitor_info_for(tag, None)?,
            crate::proc_create::OriginMonitor::DistPort { object: target },
        );
        process.monitors.insert(origin);
        send_port_noproc_down(runtime, me, target, target_half)?;
        return Ok(reference_term);
    } else {
        return Err(badarg("monitor/2"));
    };
    // The port monitor stays in the origin tree until its DOWN signal is processed,
    // just like the monitor object in `erts_proc_sig_send_monitor_down`.
    let (origin, target_half) = crate::proc_create::create_monitor_with_reference_at(
        process.heap.alloc_ix(),
        crate::proc_create::monitor_reference(reference_term, alias_mode, false),
        me.into(),
        port_id.unwrap_or(Term::atom(arinsal_term::atoms::UNDEFINED)),
        crate::proc_create::MonitorInfo::with_port_name(
            (tag != Term::atom(arinsal_term::atoms::DOWN)).then_some(tag),
            name,
        ),
        crate::proc_create::OriginMonitor::Port { port_id, name },
    );
    process.monitors.insert(origin);
    let mut target_half = Some(target_half);
    let registered = port_id.and_then(|id| {
        runtime
            .ports
            .lookup(id, arinsal_drv::SFLGS_INVALID_LOOKUP, |handle| {
                crate::port::monitor(handle, target_half.take().expect("unregistered monitor"))
            })
    });
    // `!prt || erts_port_monitor(..) == ERTS_PORT_OP_DROPPED`: the origin half stays in the
    // tree and the DOWN goes to this process as a signal.
    if let Some(target_half) = registered.and_then(Result::err).or(target_half) {
        let from = port_id.unwrap_or(Term::atom(arinsal_term::atoms::UNDEFINED));
        send_port_noproc_down(runtime, me, from, target_half)?;
    }
    Ok(reference_term)
}

/// The `noproc` DOWN of a port monitor whose port is gone, sent to the monitoring process
/// itself. It travels through the signal in-queue like any other DOWN, so it is handled (and
/// becomes a message) after the signals sent before it and after a receive marker reserved
/// before the `monitor/2` call; the origin half converts it (convert_to_down_message).
// Port of erts/emulator/beam/bif.c:912,932 (monitor/3, type `port`:
// erts_proc_sig_send_monitor_down(.., am_noproc)), OTP-29.1.1.
fn send_port_noproc_down(
    runtime: &crate::process::Runtime,
    me: Pid,
    from: Term,
    half: crate::proc_create::ProcessMonitor,
) -> Result<(), VmError> {
    runtime
        .scheduler()?
        .signal(
            from,
            me,
            Signal::MonitorDownHalf {
                half,
                reason: Term::atom(arinsal_term::atoms::NOPROC),
            },
        )
        .map_err(|error| VmError::Unsupported(format!("port monitor DOWN: {error}")))
}

/// `{Name, Node}` with both atoms and `Node` the local node: the by-name port target.
fn named_on_this_node(target: Term, local_node: Option<Atom>) -> Option<Atom> {
    // SAFETY: `target` is a BIF argument, rooted for the duration of the call.
    let tuple = unsafe { target.tuple_ref() }?;
    if tuple.len() != 2 {
        return None;
    }
    let (name, node) = (tuple.get(0)?.as_atom()?, tuple.get(1)?.as_atom()?);
    (Some(node) == local_node).then_some(name)
}

/// `ErtsProcSysTaskType` of an `ErtsProcSysTask` (`st->type`).
///
/// Port of erts/emulator/beam/erl_process.c (ErtsProcSysTaskType), OTP-29.1.1.
#[derive(Clone, Copy)]
pub enum RemoteOp {
    /// `ERTS_PSTT_GC_MAJOR` / `ERTS_PSTT_GC_MINOR`.
    Collect { major: bool },
    /// `ERTS_PSTT_CPC`: the module atom is `st->arg[0]`.
    CheckProcessCode,
    /// `erts_internal:request_system_task/3,4` `system_task_test` (erts `ERTS_PSTT_TEST`).
    SystemTaskTest,
    /// `ERTS_PSTT_CLA`: the `check_gc` / `need_gc` phase of a literal-area copy request (the
    /// `init` phase is the `ERTS_SIG_Q_OP_CLA` signal). `st->arg[0]` is `true` for `check_gc`;
    /// the area is the collector's current one (`ERTS_COPY_LITERAL_AREA()`).
    CopyLiteralArea,
    /// `ERTS_PSTT_PRIO_SIG`: a system task without reply whose only purpose is to elevate
    /// the target's priority until it has handled its incoming signals. `st->arg[0]` is
    /// `true` once its signals were fetched.
    PrioSig,
    /// `ERTS_PSTT_ETS_FREE_FIXATION`: remove a detached `DbFixation` from the target PSD list;
    /// `st->arg[0]` is the `DbFixation *`.
    FreeEtsFixation,
    /// `ERTS_PSTT_FTMQ`: deliver pending tracer NIF messages without a reply.
    FlushTraceMessages,
}

/// `schedule_generic_sys_task(pid, type, prio, arg0, arg1)`'s task: no requester, reply tag
/// or request id (`ERTS_PROC_SYS_TASK_SIZE(0)`).
// Port of erts/emulator/beam/erl_process.c:11634 (schedule_generic_sys_task), OTP-29.1.1.
pub(crate) fn generic_sys_task(ty: RemoteOp, arg0: Term, arg1: Term) -> SysTask {
    SysTask::new_generic(ty, [arg0, arg1])
}

/// `schedule_generic_sys_task(..., ERTS_PSTT_FTMQ, -1, NIL, NIL)`.
// Port of erts/emulator/beam/erl_process.c (erts_schedule_flush_trace_messages), OTP-29.1.1.
pub(crate) fn flush_trace_messages_task() -> SysTask {
    generic_sys_task(RemoteOp::FlushTraceMessages, Term::NIL, Term::NIL)
}

/// The system tasks of one process, per priority: erts' `ErtsProcSysTaskQs`. `p->sys_task_qs`
/// is owned by the scheduler's `ERTS_PROC_LOCK_STATUS`; the delayed GC queues in
/// `ERTS_PSD_DELAYED_GC_TASK_QS` are the process's own.
pub(crate) type SysTaskQueues = arinsal_sched::ErtsProcSysTaskQs;

/// The priority of system task queue `index` (`sys_task_qs->q[prio]`).
const SYS_PRIORITIES: [Priority; 4] = [
    Priority::Max,
    Priority::High,
    Priority::Normal,
    Priority::Low,
];

pub(crate) fn sys_index(priority: Priority) -> usize {
    match priority {
        Priority::Max => 0,
        Priority::High => 1,
        Priority::Normal => 2,
        Priority::Low => 3,
    }
}

/// Whether `pid` of the runtime at `runtime` already began its exit.
// Port of erts/emulator/beam/erl_nif.c:2323 (enif_is_process_alive: erts_proc_lookup),
// OTP-29.1.1: erts removes an exiting process from the process table while its dirty NIF
// still runs; this scheduler keeps the entry until the NIF returns, so exit start decides.
pub(crate) fn has_begun_exit(runtime: &crate::process::Runtime, pid: Pid) -> bool {
    proc_is_exiting_runtime(runtime, pid)
}

fn proc_is_exiting_runtime(runtime: &crate::process::Runtime, pid: Pid) -> bool {
    runtime
        .scheduler()
        .ok()
        .and_then(|scheduler| {
            scheduler.with_proc_state(pid, |state| {
                state.load(std::sync::atomic::Ordering::Acquire) & arinsal_sched::psflg::EXITING
                    != 0
            })
        })
        .unwrap_or(false)
}

/// The priority atom `st->prio` names (`am_max`, `am_high`, `am_normal`, `am_low`).
pub(crate) fn priority_atom(priority: Priority) -> Term {
    Term::atom(match priority {
        Priority::Max => arinsal_term::atoms::MAX,
        Priority::High => arinsal_term::atoms::HIGH,
        Priority::Normal => arinsal_term::atoms::NORMAL,
        Priority::Low => arinsal_term::atoms::LOW,
    })
}

/// `request_system_task(c_p, requester, target, priority, operation)` after `st` is built and
/// its type checked: a task the requester sends to itself while the target has signals in its
/// queues travels as a priority rpc signal, so it does not overtake them; any other task is
/// linked straight into the target's `sys_task_qs` by `schedule_process_sys_task`, which
/// refuses an exiting target and, for `check_process_code`, a target executing dirty
/// (`dispatch_system_task`). `alive` is `rp != NULL`. Returns the BIF result.
// Port of erts/emulator/beam/erl_process.c:11309-11515 (request_system_task), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
pub(crate) fn request_system_task(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    st: SysTask,
    alive: bool,
    target: Pid,
    prio: Priority,
    operation: Term,
) -> Result<Term, VmError> {
    use arinsal_sched::psflg;
    let ok = Term::atom(arinsal_term::atoms::OK);
    // Every request type answers `false` when there is no process.
    let noproc_res = Term::atom(arinsal_term::atoms::FALSE);
    let signal = st.requester() == ctx.pid().into()
        && matches!(
            st.ty(),
            RemoteOp::Collect { .. } | RemoteOp::CheckProcessCode
        );
    let mut fail_state = psflg::EXITING;
    if matches!(st.ty(), RemoteOp::CheckProcessCode) {
        // If the process should start executing dirty code it is important that this task is
        // aborted.
        fail_state |= psflg::DIRTY_RUNNING;
    }
    if !alive {
        notify_sys_task_executed(process, ctx.esdp(), st, noproc_res);
        return Ok(ok);
    }
    let st = if signal {
        let state = ctx.process_state_of(target).unwrap_or(psflg::FREE);
        if state & fail_state & psflg::EXITING != 0 || state & psflg::FREE != 0 {
            notify_sys_task_executed(process, ctx.esdp(), st, noproc_res);
            return Ok(ok);
        }
        if state & (psflg::SIG_Q | psflg::NMSG_SIG_IN_Q | psflg::MSG_SIG_IN_Q) != 0 {
            // Send rpc request signal without reply, and reply from the system task.
            let mut arg = Some(crate::process::RpcArg::SysTask(st));
            let sent = crate::process::erts_proc_sig_send_rpc_request_prio(
                process,
                target,
                false,
                sched_sig_sys_task,
                &mut arg,
                Some(prio),
            )?;
            if sent.is_some() {
                return Ok(ok); // signal sent...
            }
            let Some(crate::process::RpcArg::SysTask(st)) = arg else {
                unreachable!("an unsent rpc request hands back its argument");
            };
            notify_sys_task_executed(process, ctx.esdp(), st, noproc_res);
            return Ok(ok);
        }
        // Schedule the system task directly since we won't violate signal order.
        st
    } else {
        st
    };
    match ctx.schedule_process_sys_task(target, prio, st, fail_state) {
        Ok(()) => Ok(ok),
        Err(refused) if refused.fail_state & (psflg::EXITING | psflg::FREE) != 0 => {
            notify_sys_task_executed(process, ctx.esdp(), refused.task, noproc_res);
            Ok(ok)
        }
        Err(refused) if refused.fail_state & psflg::DIRTY_RUNNING != 0 => {
            // `goto cleanup_return`: the task is freed after the dispatch.
            dispatch_system_task(process, ctx, &refused.task, target, operation)
        }
        Err(refused) => panic!(
            "Unknown failure schedule_process_sys_task() with state {:#x}",
            refused.fail_state
        ),
    }
}

/// `sched_sig_sys_task`: the rpc function of a system task that waited behind the signals of
/// its own target. It runs in the target and schedules the task on itself, answering from the
/// task, so no reply is sent for the signal.
// Port of erts/emulator/beam/erl_process.c:11518 (sched_sig_sys_task), OTP-29.1.1.
fn sched_sig_sys_task(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    arg: Option<crate::process::RpcArg>,
    redsp: Option<&mut i32>,
    _bp: Option<&mut Option<arinsal_term::message::MessageHeapBlock>>,
) -> Term {
    use arinsal_sched::psflg;
    let Some(crate::process::RpcArg::SysTask(st)) = arg else {
        unreachable!("a system task rpc carries its task");
    };
    let prio = match st.prio().as_atom() {
        Some(arinsal_term::atoms::MAX) => Priority::Max,
        Some(arinsal_term::atoms::HIGH) => Priority::High,
        Some(arinsal_term::atoms::NORMAL) => Priority::Normal,
        Some(arinsal_term::atoms::LOW) => Priority::Low,
        _ => panic!("Invalid prio"),
    };
    let mut fail_state = psflg::EXITING;
    match st.ty() {
        RemoteOp::Collect { .. } => {}
        RemoteOp::CheckProcessCode => fail_state |= psflg::DIRTY_RUNNING,
        _ => panic!("system task not supported as signal"),
    }
    let me = ctx.pid();
    match ctx.schedule_process_sys_task(me, prio, st, fail_state) {
        Ok(()) => {}
        Err(refused) if refused.fail_state & (psflg::EXITING | psflg::FREE) != 0 => {
            notify_sys_task_executed(
                process,
                ctx.esdp(),
                refused.task,
                Term::atom(arinsal_term::atoms::FALSE),
            );
        }
        Err(refused) if refused.fail_state & psflg::DIRTY_RUNNING != 0 => {
            // `{reply_tag, req_id, arg[0], ...}` on a stack heap, the terms in place in the
            // task's heap.
            let st = refused.task;
            let mut heap = [0_u64; 1 + 2 + arinsal_sched::ERTS_MAX_PROC_SYS_TASK_ARGS];
            let hp = heap.as_mut_ptr();
            let (tag, req_id, arg0, arg1) = (st.reply_tag(), st.req_id(), st.arg(0), st.arg(1));
            let operation = if arg0.is_non_value() {
                arinsal_term::tuple2_at(hp, tag, req_id)
            } else if arg1.is_non_value() {
                arinsal_term::tuple3_at(hp, tag, req_id, arg0)
            } else {
                arinsal_term::tuple4_at(hp, tag, req_id, arg0, arg1)
            };
            let _ = dispatch_system_task(process, ctx, &st, me, operation);
        }
        Err(refused) => panic!(
            "Unknown failure schedule_process_sys_task() with state {:#x}",
            refused.fail_state
        ),
    }
    if let Some(redsp) = redsp {
        *redsp = 1;
    }
    Term::NON_VALUE
}

/// `dispatch_system_task`: a `check_process_code` task for a process executing dirty goes to the
/// dirty process signal handler of its priority as `{Requester, Target, Prio, Operation}`; the
/// handler does the check through `erts_internal:check_dirty_process_code/2`.
// Port of erts/emulator/beam/erl_process.c:11242 (dispatch_system_task), OTP-29.1.1.
fn dispatch_system_task(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    st: &arinsal_sched::ErtsProcSysTask,
    target: Pid,
    operation: Term,
) -> Result<Term, VmError> {
    let RemoteOp::CheckProcessCode = st.ty() else {
        panic!("Non-dispatchable system task");
    };
    let priority = match st.prio().as_atom() {
        Some(arinsal_term::atoms::MAX) => Priority::Max,
        Some(arinsal_term::atoms::HIGH) => Priority::High,
        _ => Priority::Normal,
    };
    let handler = ctx
        .dirty_signal_handler(priority)
        .expect("the dirty process signal handlers exist before a process executes dirty");
    if handler == ctx.pid() {
        return Ok(Term::atom(arinsal_term::atoms::DIRTY_EXECUTION));
    }
    // `copy_struct(operation)` and `TUPLE4(st->requester, target, st->prio, msg)` in the
    // handler's message heap.
    let mut heap = [0_u64; 5];
    let msg = arinsal_term::tuple4_at(
        heap.as_mut_ptr(),
        st.requester(),
        target.to_term().expect("a target is a pid"),
        st.prio(),
        operation,
    );
    let message = Message::copy_from(msg)?;
    let scheduler = process
        .runtime
        .scheduler()
        .expect("running process has its scheduler");
    match scheduler.send(Term::atom(arinsal_term::atoms::SYSTEM), handler, message) {
        Ok(()) | Err(arinsal_sched::Error::NoProcess) => Ok(Term::atom(arinsal_term::atoms::OK)),
        Err(error) => Err(VmError::Unsupported(format!(
            "dispatch_system_task: {error}"
        ))),
    }
}

/// Queue `ERTS_PSTT_ETS_FREE_FIXATION` on the process that owns the PSD node.
// Port of erts/emulator/beam/erl_process.c:11660-11672 (schedule_generic_sys_task with
// prio -1, `erts_schedule_ets_free_fixation`), OTP-29.1.1.
pub(crate) fn submit_ets_free_fixation(
    esdp: &arinsal_sched::ErtsSchedulerData<crate::Process>,
    target: Pid,
    address: usize,
) {
    // `(Eterm) fix`: the pointer word itself, never read as a term.
    let task = generic_sys_task(
        RemoteOp::FreeEtsFixation,
        SysTask::pointer_arg(address),
        Term::NIL,
    );
    arinsal_sched::erts_schedule_ets_free_fixation(esdp, target, task);
}

/// Raise `target`'s priority to `prio`, or to the caller's user priority, while it handles
/// incoming signals.
///
/// Port of erts/emulator/beam/erl_proc_sig_queue.c:1275 (maybe_elevate_sig_handling_prio) and
/// erl_process.c:11678 (erts_sig_prio), OTP-29.1.1. The elevation is a reply-less system task
/// at the priority; the scheduler notifies a dirty signal handler when the target executes
/// dirty.
pub(crate) fn maybe_elevate_sig_handling_prio(
    process: &Process,
    esdp: &arinsal_sched::ErtsSchedulerData<Process>,
    target: Pid,
    prio: Option<Priority>,
) -> bool {
    let min_prio = prio.unwrap_or_else(|| crate::natives::proc::user_priority(process));
    match arinsal_sched::erts_proc_priority(esdp, target) {
        Some(other) if sys_index(other) > sys_index(min_prio) => {}
        Some(_) => return true,
        None => return false,
    }
    // `schedule_generic_sys_task(pid, ERTS_PSTT_PRIO_SIG, prio, am_false, NIL)`.
    let task = generic_sys_task(
        RemoteOp::PrioSig,
        Term::atom(arinsal_term::atoms::FALSE),
        Term::NIL,
    );
    if esdp
        .erts_schedule_process_sys_task(target, min_prio, task, arinsal_sched::psflg::FREE)
        .is_ok()
    {
        // Ensure handled if dirty executing.
        esdp.erts_ensure_dirty_proc_signals_handled(target, min_prio);
        true
    } else {
        false
    }
}

/// Run one fetched system task of priority queue `index`: a GC task may be saved or moved to
/// a dirty scheduler first.
// Port of erts/emulator/beam/erl_process.c (execute_sys_tasks), OTP-29.1.1.
fn run_request(
    c_p: &mut crate::process::CP<'_>,
    ctx: &mut RunCtx<'_, crate::Process>,
    index: usize,
    mut pending: SysTask,
    in_reds: i32,
    minor_gc: &mut bool,
    major_gc: &mut bool,
) -> i32 {
    use crate::proc_create::raw;
    use arinsal_term::pflags::{
        F_DIRTY_CHECK_CLA, F_DIRTY_CLA, F_DIRTY_MAJOR_GC, F_DIRTY_MINOR_GC, F_DISABLE_GC,
        F_HIBERNATED, F_NEED_FULLSWEEP,
    };

    if matches!(pending.ty(), RemoteOp::FlushTraceMessages) {
        return ctx.flush_trace_messages();
    }
    if let RemoteOp::PrioSig = pending.ty() {
        if pending.arg(0) == Term::atom(arinsal_term::atoms::FALSE) {
            raw::fetch_signals(c_p.as_ptr());
            pending.set_arg(0, Term::atom(arinsal_term::atoms::TRUE));
        }
        let mut sig_reds = in_reds;
        let mut state = ctx.proc_state().load(std::sync::atomic::Ordering::Acquire);
        let done = raw::handle_incoming(c_p.as_ptr(), &mut state, &mut sig_reds, in_reds, true);
        if state & arinsal_sched::psflg::EXITING != 0 {
            ctx.exit_permanent_sys_task_priority(SYS_PRIORITIES[index]);
        } else if !done {
            // Reschedule the task: `schedule_process_sys_task(c_p, st_prio, st, &fail_state)`.
            let me = ctx.pid();
            if ctx
                .schedule_process_sys_task(
                    me,
                    SYS_PRIORITIES[index],
                    pending,
                    arinsal_sched::psflg::EXITING,
                )
                .is_err()
            {
                ctx.exit_permanent_sys_task_priority(SYS_PRIORITIES[index]);
            }
        }
        return sig_reds;
    }
    if let RemoteOp::FreeEtsFixation = pending.ty() {
        // `erts_db_execute_free_fixation(c_p, (DbFixation*)st->arg[0])`.
        return crate::natives::ets::erts_db_execute_free_fixation(
            raw::psd(c_p),
            pending.arg(0).word() as usize,
        );
    }
    // Port of erts/emulator/beam/erl_process.c:10829-10833 and 10878-10895 (execute_sys_tasks,
    // F_DISABLE_GC with ERTS_PSTT_GC_MAJOR/MINOR/CLA), OTP-29.1.1: the task waits (reply
    // included) in the delayed queue until `erts_set_gc_state(1)` moves it back.
    if raw::process_flags(c_p) & F_DISABLE_GC != 0
        && matches!(
            pending.ty(),
            RemoteOp::Collect { .. } | RemoteOp::CopyLiteralArea
        )
    {
        // Only ERTS_PSTT_GC_MAJOR/MINOR charge a reduction for saving the task.
        let cost = i32::from(matches!(pending.ty(), RemoteOp::Collect { .. }));
        save_gc_task(raw::psd_mut(c_p), ctx, pending, index);
        return cost;
    }
    if let RemoteOp::Collect { major } = pending.ty()
        && (!*minor_gc || (!*major_gc && major))
        && raw::process_flags(c_p) & F_HIBERNATED == 0
    {
        if major {
            *raw::process_flags_mut(c_p) |= F_NEED_FULLSWEEP;
        }
        let gc_reds = raw::scheduler_gc_proc(c_p.as_ptr(), in_reds);
        if raw::process_flags(c_p) & (F_DIRTY_MAJOR_GC | F_DIRTY_MINOR_GC) != 0 {
            raw::dirty_sys_tasks(c_p).push(pending);
            ctx.set_dirty_active_sys();
            return gc_reds;
        }
        *minor_gc = true;
        if major {
            *major_gc = true;
        }
        return gc_reds + reply_sys_task(c_p, ctx, pending);
    }
    // `ERTS_PSTT_CLA` with the check flag is only queued when the signal handler
    // already estimated that a normal-scheduler scan is too expensive. erts moves it
    // directly to dirty system execution, where `F_DIRTY_CHECK_CLA` scans without a
    // second maximum-reductions check.
    if let RemoteOp::CopyLiteralArea = pending.ty() {
        if pending.arg(0) == Term::atom(arinsal_term::atoms::TRUE) {
            *raw::process_flags_mut(c_p) |= F_DIRTY_CHECK_CLA;
            raw::dirty_sys_tasks(c_p).push(pending);
            ctx.set_dirty_active_sys();
            return 0;
        }
        let fcalls = if crate::trace::saves_calls(raw::psd(c_p)) {
            in_reds - crate::process::CONTEXT_REDS
        } else {
            in_reds
        };
        let gc_reds = crate::natives::sys::copy_literal_area(c_p.task(), fcalls)
            .expect("literal-copy system tasks have no failure result in erts");
        if raw::process_flags(c_p) & F_DIRTY_CLA != 0 {
            raw::dirty_sys_tasks(c_p).push(pending);
            return gc_reds;
        }
        *minor_gc = true;
        *major_gc = true;
        return gc_reds.saturating_add(reply_sys_task(c_p, ctx, pending));
    }
    reply_sys_task(c_p, ctx, pending)
}

/// Execute dirty collections before answering the tasks that requested them.
// Port of erts/emulator/beam/erl_process.c:11094 (erts_execute_dirty_system_task), OTP-29.1.1.
pub(crate) fn execute_dirty_sys_tasks(
    c_p: &mut crate::process::CP<'_>,
    ctx: &mut RunCtx<'_, crate::Process>,
) {
    use crate::proc_create::raw;
    use arinsal_term::pflags::{F_DIRTY_CHECK_CLA, F_DIRTY_CLA};

    if raw::process_flags(c_p) & (F_DIRTY_CHECK_CLA | F_DIRTY_CLA) != 0 {
        if raw::process_flags(c_p) & F_DIRTY_CHECK_CLA != 0 {
            *raw::process_flags_mut(c_p) &= !F_DIRTY_CHECK_CLA;
            // Without a current area, or without references to it, no copy literals GC is
            // needed.
            if raw::check_dirty_literal_area(c_p) == Some(true) {
                *raw::process_flags_mut(c_p) |= F_DIRTY_CLA;
            } else {
                *raw::process_flags_mut(c_p) &= !F_DIRTY_CLA;
            }
        }
        if raw::process_flags(c_p) & F_DIRTY_CLA != 0 {
            let process = c_p.task();
            crate::natives::sys::copy_literal_area(process, process.heap.abi.fcalls)
                .expect("dirty literal-copy system tasks have no failure result in erts");
        }
    }
    Process::run_dirty_gc(c_p);
    while let Some(pending) = raw::dirty_sys_tasks(c_p).pop() {
        reply_sys_task(c_p, ctx, pending);
    }
    // erl_process.c:11238 (erts_execute_dirty_system_task), OTP-29.1.1:
    // leave DIRTY_ACTIVE_SYS set if schedule-in migrated before executing this task.
    ctx.proc_state().fetch_and(
        !arinsal_sched::psflg::DIRTY_ACTIVE_SYS,
        std::sync::atomic::Ordering::Release,
    );
}

/// `save_gc_task`: the task joins the delayed GC queue of its priority, which
/// `erts_set_gc_state(c_p, 1)` moves back, and `ERTS_PSFLG_DELAYED_SYS` keeps the actual
/// priority elevated meanwhile.
// Port of erts/emulator/beam/erl_process.c:11758 (save_gc_task), OTP-29.1.1.
fn save_gc_task(
    psd: &mut std::sync::atomic::AtomicPtr<crate::proc_create::raw::ErtsPSD>,
    ctx: &RunCtx<'_, crate::Process>,
    task: SysTask,
    prio: usize,
) {
    let qs = crate::proc_create::raw::erts_psd_get_mut::<SysTaskQueues>(
        psd,
        crate::proc_create::raw::ERTS_PSD_DELAYED_GC_TASK_QS,
    );
    match qs {
        Some(qs) => qs.enqueue(prio, task),
        None => {
            let qs = arinsal_sched::SysTaskQsRef::alloc(prio, task);
            crate::proc_create::raw::erts_psd_set_delayed_gc_task_qs(psd, Some(qs));
        }
    }
    ctx.save_gc_task_state(SYS_PRIORITIES[prio]);
}

/// `qmask` of `ERTS_PSD_DELAYED_GC_TASK_QS`, which `fetch_sys_task` and
/// `erts_set_process_priority` take into account while `ERTS_PSFLG_DELAYED_SYS` is set.
pub(crate) fn delayed_gc_qmask(
    psd: &std::sync::atomic::AtomicPtr<crate::proc_create::raw::ErtsPSD>,
) -> u8 {
    crate::proc_create::raw::erts_psd_get::<SysTaskQueues>(
        psd,
        crate::proc_create::raw::ERTS_PSD_DELAYED_GC_TASK_QS,
    )
    .map_or(0, SysTaskQueues::qmask)
}

/// Port of erts/emulator/beam/erl_process.c:10803 (execute_sys_tasks), OTP-29.1.1: run the
/// system tasks queued for the process at its scheduling point.
pub(crate) fn execute_sys_tasks(
    c_p: &mut crate::process::CP<'_>,
    ctx: &mut RunCtx<'_, crate::Process>,
    in_reds: i32,
) -> i32 {
    let mut reds = in_reds;
    let mut minor_gc = false;
    let mut major_gc = false;
    loop {
        let state = ctx.proc_state().load(std::sync::atomic::Ordering::Acquire);
        if state & arinsal_sched::psflg::EXITING != 0 {
            break;
        }
        let (task, qmask) =
            ctx.fetch_sys_task(state, delayed_gc_qmask(crate::proc_create::raw::psd(c_p)));
        let Some((priority, pending)) = task else {
            break;
        };
        reds -= run_request(
            c_p,
            ctx,
            sys_index(priority),
            pending,
            reds,
            &mut minor_gc,
            &mut major_gc,
        );
        if qmask == 0 || reds <= 0 {
            break;
        }
    }
    if in_reds < reds {
        in_reds
    } else {
        in_reds - reds
    }
}

/// Send a system task result, using the request-owned terms for fixed replies.
// Port of erts/emulator/beam/erl_process.c (execute_sys_tasks, erts_execute_dirty_system_task,
// notify_sys_task_executed), OTP-29.1.1.
fn reply_sys_task(
    c_p: &mut crate::process::CP<'_>,
    ctx: &mut RunCtx<'_, crate::Process>,
    pending: SysTask,
) -> i32 {
    let process = c_p.task();
    let result = match pending.ty() {
        RemoteOp::Collect { .. } | RemoteOp::SystemTaskTest | RemoteOp::CopyLiteralArea => {
            Term::atom(if matches!(pending.ty(), RemoteOp::CopyLiteralArea) {
                arinsal_term::atoms::OK
            } else {
                arinsal_term::atoms::TRUE
            })
        }
        RemoteOp::CheckProcessCode => {
            // Port of erl_process.c (execute_sys_tasks, ERTS_PSTT_CPC), OTP-29.1.1.
            let module = pending
                .arg(0)
                .as_atom()
                .expect("ERTS_PSTT_CPC arg[0] is an atom");
            let (references, reds) = crate::natives::code::check_process_code(process, &module);
            let result = Term::atom(if references {
                arinsal_term::atoms::TRUE
            } else {
                arinsal_term::atoms::FALSE
            });
            return reds.saturating_add(notify_sys_task_executed(
                process,
                ctx.esdp(),
                pending,
                result,
            ));
        }
        RemoteOp::PrioSig | RemoteOp::FreeEtsFixation | RemoteOp::FlushTraceMessages => {
            unreachable!("internal system tasks do not request replies")
        }
    };
    notify_sys_task_executed(process, ctx.esdp(), pending, result)
}

/// `notify_sys_task_executed(c_p, st, st_result, normal_sched)`: the requester lookup precedes
/// the reply-heap allocation; `{st->reply_tag, st->req_id, st_result}` is built in the
/// requester's message heap and the task is freed. Returns 1 when the requester was found.
// Port of erts/emulator/beam/erl_process.c:10574 (notify_sys_task_executed), OTP-29.1.1.
pub(crate) fn notify_sys_task_executed(
    process: &mut Process,
    esdp: &arinsal_sched::ErtsSchedulerData<Process>,
    st: SysTask,
    st_result: Term,
) -> i32 {
    debug_assert!(st_result.is_immed());
    let sender = *process
        .signal_probe()
        .expect("system task sender holds MAIN");
    let c_p = sender.process::<Process>();
    let from = c_p.pid();
    let tag = st.reply_tag();
    debug_assert!(tag.is_immed());
    // `erts_proc_lookup(NIL)` of a task without requester finds no process.
    let Some(requester) = Pid::from_term(st.requester()) else {
        return 0;
    };
    let reply = |receiver: &arinsal_sched::ProcRef<Process>| {
        let current = if requester == from {
            Some(process)
        } else {
            None
        };
        let req_id_sz = st.req_id_sz();
        Message::alloc_message_heap(
            receiver,
            current,
            from.into(),
            req_id_sz + 4,
            |hp| {
                let req_id = if req_id_sz == 0 {
                    st.req_id()
                } else {
                    arinsal_term::copy_struct(st.req_id(), hp, req_id_sz)
                        .expect("system task request id size")
                };
                TermBuilder::new(hp).tuple3(tag, req_id, st_result)
            },
            |node, locks| {
                let _ = arinsal_sched::erts_queue_proc_message(esdp, c_p, receiver, locks, node);
            },
        );
    };
    let found = if esdp.scheduler_type() == arinsal_sched::SchedulerType::Normal {
        i32::from(
            arinsal_sched::erts_proc_lookup(esdp, requester, |rp| reply(rp.proc_ref())).is_some(),
        )
    } else {
        let caller = arinsal_sched::erts_current_proc_ref(esdp);
        i32::from(
            arinsal_sched::erts_pid2proc_opt(
                esdp,
                &caller,
                arinsal_sched::ERTS_PROC_LOCK_MAIN,
                requester,
                0,
                0,
                |_, receiver, _| reply(receiver),
            )
            .is_ok(),
        )
    };
    // `erts_cleanup_offheap(&st->off_heap)`, `erts_free(ERTS_ALC_T_PROC_SYS_TSK, st)`.
    drop(st);
    found
}

/// Queue a copied group leader signal and arbitrate its reply with the receiver.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:2970 (erts_proc_sig_send_group_leader).
pub(crate) fn erts_proc_sig_send_group_leader(
    process: &mut Process,
    ctx: &mut RunCtx<'_, Process>,
    to: Pid,
    leader: Term,
    reference: Term,
) {
    let requester = ctx.pid();
    let (node, sender) = arinsal_sched::erts_sig_group_leader(leader, requester.into(), reference);
    let sender = sender.expect("group leader signal has a sender");
    let op = arinsal_term::message::sigtag::OP_GROUP_LEADER;
    let failed = match ctx.signal_node(to, node, op) {
        Ok(()) => sender.finish(maybe_elevate_sig_handling_prio(
            process,
            ctx.esdp(),
            to,
            None,
        )),
        Err(_) => {
            drop(sender);
            true
        }
    };
    if failed {
        group_leader_reply(process, ctx, requester, reference, false);
    }
}

/// Run the group leader signal on a live or exiting process under MAIN.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:5294 (handle_group_leader).
pub(crate) fn handle_group_leader(
    process: &mut Process,
    ctx: &mut RunCtx<'_, Process>,
    signal: arinsal_sched::GroupLeaderRequest,
) {
    signal.handle(|leader, reply_to, reference| {
        let success = crate::natives::bif::erts_set_group_leader(process, leader);
        if let Some(requester) = Pid::from_term(reply_to) {
            group_leader_reply(process, ctx, requester, reference, success);
        }
    });
}

/// Send the `{Ref, Result}` reply from `group_leader/3` to its requester.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:5261-5292 (group_leader_reply), OTP-29.1.1.
fn group_leader_reply(
    process: &mut Process,
    ctx: &RunCtx<'_, Process>,
    requester: Pid,
    reference: Term,
    success: bool,
) {
    let esdp = ctx.esdp();
    arinsal_sched::erts_proc_lookup(esdp, requester, |rp| {
        let current = if requester == ctx.pid() {
            Some(process)
        } else {
            None
        };
        let from = Term::atom(arinsal_term::atoms::SYSTEM);
        let result = Term::atom(if success {
            arinsal_term::atoms::TRUE
        } else {
            arinsal_term::atoms::BADARG
        });
        let ref_words = arinsal_term::size_object(reference);
        Message::alloc_message_heap(
            rp.proc_ref(),
            current,
            from,
            ref_words + 3,
            |heap| {
                let reference = arinsal_term::copy_struct(reference, heap, ref_words)
                    .expect("group leader reply reference size");
                TermBuilder::new(heap).tuple2(reference, result)
            },
            |node, locks| {
                let _ = arinsal_sched::erts_queue_message(esdp, rp.proc_ref(), locks, node);
            },
        );
    });
}

/// `{Ref, undefined}` to the requester of a `process_info` signal the exiting target never ran.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:5376-5415 (handle_process_info), OTP-29.1.1.
pub(crate) fn reply_request_failure(
    esdp: &crate::process::ErtsSchedulerData,
    c_p: &crate::erl_process::Process<Process>,
    request: &arinsal_sched::ProcessInfoRequest,
) {
    arinsal_sched::erts_proc_lookup(esdp, request.requester(), |rp| {
        let result = Term::atom(arinsal_term::atoms::UNDEFINED);
        Message::alloc_message_heap(
            rp.proc_ref(),
            None,
            c_p.pid().into(),
            6,
            |heap| {
                let reference = arinsal_term::copy_struct(request.reference(), heap, 3)
                    .expect("ordinary reference fits in its reservation");
                TermBuilder::new(heap).tuple2(reference, result)
            },
            |node, locks| {
                let _ =
                    arinsal_sched::erts_queue_proc_message(esdp, c_p, rp.proc_ref(), locks, node);
            },
        );
    });
}

/// `cleanup_sys_tasks(c_p, in_state, in_reds)`: each task the exiting process will never run is
/// answered with its failure result and freed, while reductions remain. Returns the reductions
/// left; the caller yields when they are used up and calls again.
// Port of erts/emulator/beam/erl_process.c:11000 (cleanup_sys_tasks), OTP-29.1.1.
pub(crate) fn cleanup_sys_tasks(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    in_state: u32,
    in_reds: i32,
) -> i32 {
    use std::sync::atomic::Ordering;

    let mut state = in_state;
    let mut reds = in_reds;
    // Set to 1 to force looping as long as there are dirty tasks.
    let mut qmask = 1;
    loop {
        let (st, st_prio) = match process.dirty_sys_tasks.pop() {
            Some(st) => (st, Priority::Max),
            None => {
                let (task, remaining) = ctx.fetch_sys_task(state, delayed_gc_qmask(&process.psd));
                qmask = remaining;
                let Some((st_prio, st)) = task else {
                    break;
                };
                (st, st_prio)
            }
        };
        let st_res = match st.ty() {
            RemoteOp::PrioSig => {
                ctx.exit_permanent_sys_task_priority(st_prio);
                arinsal_term::atoms::FALSE
            }
            RemoteOp::Collect { .. }
            | RemoteOp::CheckProcessCode
            | RemoteOp::FreeEtsFixation
            | RemoteOp::SystemTaskTest => arinsal_term::atoms::FALSE,
            RemoteOp::CopyLiteralArea => arinsal_term::atoms::OK,
            RemoteOp::FlushTraceMessages => {
                reds -= ctx.flush_trace_messages();
                arinsal_term::atoms::TRUE
            }
        };
        reds -= notify_sys_task_executed(process, ctx.esdp(), st, Term::atom(st_res));
        state = ctx.proc_state().load(Ordering::Acquire);
        if qmask == 0 || reds <= 0 {
            break;
        }
    }
    reds
}

/// Options of `monitor/3` and nested spawn monitors: `{tag, Tag}`, `{alias, Mode}` and `priority`.
// Port of erts/emulator/beam/bif.c (erts_monitor_opts), OTP-29.1.1.
pub(crate) fn monitor_options(
    args: &[Term],
) -> Result<(Term, Option<crate::proc_create::AliasMode>, bool), VmError> {
    if args.len() != 3 {
        return parse_monitor_option_items(&[], "monitor/3");
    }
    // Option lists are one or two items: keep them off the heap.
    let mut small = [Term::NIL; 4];
    let mut count = 0;
    let mut overflow = Vec::new();
    each_list_item(args[2], |item| {
        if overflow.is_empty() && count < small.len() {
            small[count] = item;
            count += 1;
        } else {
            if overflow.is_empty() {
                overflow.extend_from_slice(&small[..count]);
            }
            overflow.push(item);
        }
    })
    .ok_or_else(|| badarg("monitor/3"))?;
    if overflow.is_empty() {
        parse_monitor_option_items(&small[..count], "monitor/3")
    } else {
        parse_monitor_option_items(&overflow, "monitor/3")
    }
}

/// Parse nested options using the same rules as `erts_monitor_opts`.
// Port of erts/emulator/beam/bif.c (erts_monitor_opts), OTP-29.1.1.
pub(crate) fn spawn_monitor_options(
    options: Term,
) -> Option<(Option<Term>, Option<crate::proc_create::AliasMode>, bool)> {
    let items = list(options)?;
    let (tag, alias_mode, priority) = parse_monitor_option_items(&items, "spawn_request").ok()?;
    let tag = (tag != Term::atom(arinsal_term::atoms::DOWN)).then_some(tag);
    Some((tag, alias_mode, priority))
}

fn parse_monitor_option_items(
    options: &[Term],
    caller: &str,
) -> Result<(Term, Option<crate::proc_create::AliasMode>, bool), VmError> {
    let mut tag = Term::atom(arinsal_term::atoms::DOWN);
    let mut alias_mode = None;
    let mut priority = false;
    for &option in options {
        if option == Term::atom(arinsal_term::atoms::PRIORITY) {
            priority = true;
            continue;
        }
        // SAFETY: Each option is rooted in the caller's heap.
        let tuple = unsafe { option.tuple_ref() }.ok_or_else(|| badarg(caller))?;
        if tuple.len() != 2 {
            return Err(badarg(caller));
        }
        match (tuple.get(0), tuple.get(1)) {
            (Some(key), Some(value)) if key == Term::atom(arinsal_term::atoms::TAG) => tag = value,
            (Some(key), Some(value)) if key == Term::atom(arinsal_term::atoms::ALIAS) => {
                alias_mode = Some(parse_alias_mode(value).ok_or_else(|| badarg(caller))?);
            }
            _ => return Err(badarg(caller)),
        }
    }
    Ok((tag, alias_mode, priority))
}

fn parse_alias_mode(term: Term) -> Option<crate::proc_create::AliasMode> {
    if term == Term::atom(arinsal_term::atoms::DEMONITOR) {
        return Some(crate::proc_create::AliasMode::Demonitor);
    }
    Some(
        if term == Term::atom(arinsal_term::atoms::EXPLICIT_UNALIAS) {
            crate::proc_create::AliasMode::ExplicitUnalias
        } else if term == Term::atom(arinsal_term::atoms::REPLY_DEMONITOR) {
            crate::proc_create::AliasMode::ReplyDemonitor
        } else {
            return None;
        },
    )
}

/// The object of a local process monitor's `DOWN`: `{Name, node()}` for a name, else the pid.
/// The `noproc` DOWN of a monitor whose target does not exist. It is a monitor-down signal
/// to the monitoring process itself, so it queues behind the signals sent before it and
/// enters the message queue after a receive marker reserved before the monitor call.
// Port of erts/emulator/beam/bif.c:790-823 (monitor: erts_proc_sig_send_monitor_down with
// am_noproc), OTP-29.1.1.
/// The shared part of a monitor with this DOWN tag and registered name (erts `ErtsMonitorData`).
pub(crate) fn monitor_info_for(
    tag: Term,
    name: Option<&str>,
) -> Result<crate::proc_create::MonitorInfo, VmError> {
    let tag = (tag != Term::atom(arinsal_term::atoms::DOWN)).then_some(tag);
    Ok(crate::proc_create::MonitorInfo::new(
        tag,
        name.map(str::to_owned),
    ))
}

#[allow(clippy::too_many_arguments)] // Keep monitor creation fields aligned with the erts call path.
pub(crate) fn send_noproc_down(
    process: &mut Process,
    me: Pid,
    reference: Term,
    name: Option<&str>,
    target_pid: Option<Pid>,
    target: Term,
    tag: Term,
    alias_mode: Option<crate::proc_create::AliasMode>,
    priority: bool,
) -> Result<(), VmError> {
    // A named target is reported by name; the signal sender is then irrelevant.
    let from = target_pid
        .map(Term::from)
        .or_else(|| name.map(|_| Term::atom(arinsal_term::atoms::UNDEFINED)));
    if let Some(from) = from {
        let runtime = process.runtime;
        let info = monitor_info_for(tag, name)?;
        let (origin, target_half) = crate::proc_create::create_monitor_with_reference_at(
            process.heap.alloc_ix(),
            crate::natives::bif::prio_ml(
                crate::proc_create::monitor_reference(reference, alias_mode, false),
                priority,
            ),
            me.into(),
            from,
            info,
            crate::proc_create::OriginMonitor::Process(crate::proc_create::OriginHalf),
        );
        process.monitors.insert(origin);
        // bif.c monitor `done:`: a priority monitor is a priority item until its DOWN.
        if priority {
            process.prio_item_added(crate::receive::PrioItemType::Monitor);
        }
        return runtime
            .scheduler()?
            .signal(
                from,
                me,
                Signal::MonitorDownHalf {
                    half: target_half,
                    reason: Term::atom(arinsal_term::atoms::NOPROC),
                },
            )
            .map_err(|error| VmError::Unsupported(format!("monitor: {error}")));
    }
    // Port of erts/emulator/beam/bif.c:816-823 (monitor/3, an external pid of this node:
    // ERTS_MON_TYPE_DIST_PROC origin, then erts_proc_sig_send_monitor_down(.., am_noproc)),
    // OTP-29.1.1: the origin half goes into the tree and the DOWN reaches this process as a
    // signal through its in-queue, behind a receive marker reserved before the call.
    let info = monitor_info_for(tag, None)?;
    let (origin, target_half) = crate::proc_create::create_monitor_with_reference_at(
        process.heap.alloc_ix(),
        crate::natives::bif::prio_ml(
            crate::proc_create::monitor_reference(reference, alias_mode, false),
            priority,
        ),
        me.into(),
        target,
        info,
        crate::proc_create::OriginMonitor::Distributed,
    );
    process.monitors.insert(origin);
    if priority {
        process.prio_item_added(crate::receive::PrioItemType::Monitor);
    }
    process
        .runtime
        .scheduler()?
        .signal(
            target,
            me,
            Signal::MonitorDownHalf {
                half: target_half,
                reason: Term::atom(arinsal_term::atoms::NOPROC),
            },
        )
        .map_err(|error| VmError::Unsupported(format!("monitor: {error}")))
}

/// Send `am_noproc` using the target half returned by a rejected monitor signal.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_monitor_down), OTP-29.1.1.
pub(crate) fn send_noproc_down_half(
    process: &mut Process,
    me: Pid,
    target: Pid,
    half: crate::proc_create::ProcessMonitor,
) -> Result<(), VmError> {
    let view = half.view();
    let priority = view.prio_ml();
    if priority {
        process.prio_item_added(crate::receive::PrioItemType::Monitor);
    }
    process
        .runtime
        .scheduler()?
        .signal(
            target,
            me,
            Signal::MonitorDownHalf {
                half,
                reason: Term::atom(arinsal_term::atoms::NOPROC),
            },
        )
        .map_err(|error| VmError::Unsupported(format!("monitor: {error}")))
}

/// The target's answer to an `ERTS_SIG_Q_OP_IS_ALIVE` signal: `{Ref, Alive}` as an ordinary
/// message to the requester.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:3625 (is_alive_response), OTP-29.1.1.
pub(crate) fn alive_response(
    ctx: &mut RunCtx<'_, crate::Process>,
    requester: Pid,
    id: u64,
    alive: bool,
) {
    // erts patches the reply the requester prepared in the signal's fragment; the target's
    // heap is not used.
    let mut heap = arinsal_term::message::MessageHeapBlock::with_words(3 + 3);
    let reference = Term::local_ref(&mut heap, arinsal_sched::unique::ordinary_ref_words(id));
    let tuple = TermBuilder::new(&mut heap).tuple2(
        reference,
        Term::atom(if alive {
            arinsal_term::atoms::TRUE
        } else {
            arinsal_term::atoms::FALSE
        }),
    );
    let message = Message::from_heap_block(tuple, heap);
    match ctx.send(requester, message) {
        Ok(()) | Err(arinsal_sched::Error::NoProcess) => {}
        Err(error) => panic!("an is_alive reply has no send error except NoProcess: {error}"),
    }
}

// Port of erts/emulator/beam/erl_bif_info.c:4049 (erts_internal_is_process_alive_2), OTP-29.1.1.
pub(crate) fn is_process_alive_2(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    pid: Term,
    reference: Term,
) -> Result<Term, VmError> {
    let pid = Pid::from_term(pid).ok_or_else(|| badarg("is_process_alive/2"))?;
    let id = ref_id(reference).ok_or_else(|| badarg("is_process_alive/2"))?;
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:3027 (erts_proc_sig_send_is_alive_request):
    // queue the signal; a target that is gone is answered here, on the requester itself.
    match ctx.signal(
        pid,
        Signal::IsAlive {
            requester: ctx.pid(),
            id,
        },
    ) {
        Ok(()) => {
            maybe_elevate_sig_handling_prio(process, ctx.esdp(), pid, None);
            Ok(Term::atom(arinsal_term::atoms::OK))
        }
        Err(error) if error.error() == arinsal_sched::Error::NoProcess => {
            // Port of erl_proc_sig_queue.c:3065-3070: reply `{Ref, false}` to self with
            // `erts_queue_message`, through this process's signal in-queue. The receive marker
            // `erts_internal:is_process_alive/1` bound before this call is in that queue too, so
            // the reply lands after it; put straight into the message queue it lands before the
            // marker and `receive {Ref, Res}` never sees it.
            let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
            let reply = TermBuilder::new(&mut heap)
                .tuple(&[reference, Term::atom(arinsal_term::atoms::FALSE)])
                .map_err(|_| system_limit())?;
            ctx.send(ctx.pid(), Message::copy_from(reply)?)
                .map_err(|error| VmError::Unsupported(format!("alive reply: {error}")))?;
            // Port of erl_bif_info.c:4053-4056: if we have incoming signals, handle them
            // before returning `ok`.
            if ctx.has_incoming_signals() {
                return Err(VmError::TrapExport(crate::ExportTrap::new(
                    crate::natives::sys::bif_handle_signals_return_export(),
                    vec![
                        pid.to_term().unwrap_or(Term::NIL),
                        Term::atom(arinsal_term::atoms::OK),
                    ],
                )));
            }
            Ok(Term::atom(arinsal_term::atoms::OK))
        }
        Err(error) => Err(VmError::Unsupported(format!("alive request: {error}"))),
    }
}

/// `erlang:trace_delivered/1`: the reply is a system message that the last scheduler sends
/// when it has run the request at its next scheduling point, so every trace message the
/// schedulers produced before it is in the caller's queue first.
// Port of erts/emulator/beam/erl_bif_trace.c (trace_delivered_1, reply_trace_delivered_all),
// OTP-29.1.1: `erts_schedule_multi_misc_aux_work` over all schedulers with `refc` set to their
// number; the one that drops it to zero does `erts_send_sys_msg_proc`.
pub(crate) fn trace_delivered(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    target: Term,
) -> Result<Term, VmError> {
    if target != Term::atom(arinsal_term::atoms::ALL) && Pid::from_term(target).is_none() {
        return Err(badarg("trace_delivered/1"));
    }
    let id = process.next_ref();
    let reference = reference(process, id);
    let reply = arinsal_etf::OwnedTerm::Tuple(vec![
        arinsal_etf::OwnedTerm::Atom("trace_delivered".into()),
        to_owned(target).map_err(|_| badarg("trace_delivered/1"))?,
        to_owned(reference).map_err(|_| badarg("trace_delivered/1"))?,
    ]);
    let caller = ctx.pid();
    let refc = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(
        ctx.esdp().scheduler_count().max(1),
    ));
    ctx.erts_schedule_multi_misc_aux_work(move |_| {
        if refc.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) != 1 {
            return;
        }
        let Ok(message) = Message::system_message_owned(&reply) else {
            return;
        };
        // erts_send_sys_msg_proc(rp->common.id, rp->common.id, msg, bp).
        crate::erl_trace::send_sys_msg_proc(caller, caller, message);
    });
    Ok(reference)
}

// Port of erts/emulator/beam/erl_bif_trace.c:650
// (erts_trace_cleaner_send_trace_clean_signal_1), OTP-29.1.1.
pub(crate) fn trace_cleaner_send(process: &mut Process, to: Term) -> Result<Term, VmError> {
    let runtime = process.runtime;
    let is_cleaner = runtime.reg.whereis_proc_str("erts_trace_cleaner") == process.self_pid();
    if !is_cleaner {
        process.heap.abi.exc.freason = arinsal_term::exc::EXC_NOTSUP;
        return Ok(Term::NON_VALUE);
    }
    if let Some(pid) = Pid::from_term(to) {
        let sent = crate::process::erts_proc_sig_send_rpc_request(
            process,
            pid,
            false,
            crate::trace::handle_trace_clean_rpc,
            None,
        )?
        .is_some();
        return Ok(Term::atom(if sent {
            arinsal_term::atoms::TRUE
        } else {
            arinsal_term::atoms::FALSE
        }));
    }
    if to.is_port() {
        crate::trace::delete_unalive_port_refs(runtime, to);
        return Ok(Term::atom(arinsal_term::atoms::FALSE));
    }
    Err(badarg("send_trace_clean_signal/1"))
}

#[cfg(test)]
mod task_latency_tests {
    use arinsal_difftest::RefErl;
    use similar_asserts::assert_eq;

    #[test]
    fn process_info_exit_reply_matches_erts() {
        let Ok(reference) = RefErl::start_with_erl_args(&["+S", "1"]) else {
            eprintln!("erl unavailable; skipping process_info differential test");
            return;
        };
        let source = r#"
-module(info_exit_reply_diff).
-export([live/0]).
live() ->
    process_flag(priority, high),
    Parent = self(),
    {Target, TargetMonitor} = spawn_opt(fun() -> receive stop -> ok end end,
                                       [monitor, {priority, low}]),
    {Requester, RequestMonitor} = spawn_opt(
        fun() ->
            receive request -> ok end,
            Parent ! {reply, process_info(Target, status)}
        end, [monitor, {priority, max}]),
    exit(Target, kill),
    Requester ! request,
    receive {'DOWN', TargetMonitor, process, Target, killed} -> ok after 5000 -> error(target) end,
    receive {'DOWN', RequestMonitor, process, Requester, normal} -> ok after 5000 -> error(requester) end,
    receive {reply, Value} -> Value after 5000 -> error(reply) end.
"#;
        let beam = reference
            .compile_named("info_exit_reply_diff", source, &[])
            .unwrap();
        reference.load("info_exit_reply_diff", &beam).unwrap();
        crate::Vm::request_eval_plus_s(1);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let expected = reference.call("info_exit_reply_diff", "live", &[]);
        similar_asserts::assert_eq!(
            expected,
            arinsal_difftest::CallResult::Ok(arinsal_etf::OwnedTerm::Atom("undefined".into())),
        );
        let actual = vm
            .eval_scheduled("info_exit_reply_diff", "live", &[], 1)
            .unwrap()
            .term;
        similar_asserts::assert_eq!(expected, arinsal_difftest::CallResult::Ok(actual));
    }

    #[test]
    fn process_info_reply_to_exiting_requester_does_not_allocate() {
        use arinsal_sched::{Priority, ProcessInfoRequest, psflg};
        use arinsal_term::{ProcessHeap, Term};
        use std::{sync::atomic::Ordering, time::Duration};

        crate::Vm::request_eval_plus_s(1);
        let runtime = crate::boot::test_runtime();
        let scheduler = runtime.scheduler().unwrap();
        let requester = scheduler
            .spawn_unscheduled_handle(crate::Process::new(runtime), Priority::Normal)
            .unwrap();
        let pid = requester.pid();
        scheduler
            .with_proc_state(pid, |state| {
                state.fetch_or(psflg::EXITING, Ordering::Release)
            })
            .unwrap();
        assert!(scheduler.lookup(pid));
        assert!(!scheduler.erts_proc_lookup(pid));

        let mut heap = ProcessHeap::with_words(8);
        let reference = Term::local_ref(&mut heap, [1, 2, 3]);
        let request = ProcessInfoRequest::new(pid, reference, &[], None, 0, 0);
        let sender = scheduler
            .spawn_unscheduled_handle(crate::Process::new(runtime), Priority::Normal)
            .unwrap();
        let sender_pid = sender.pid();
        let scheduler_ref = scheduler.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        scheduler.erts_schedule_misc_aux_work(1, move || {
            arinsal_sched::erts_get_scheduler_data::<crate::Process, _>(|esdp| {
                let alloc_calls = |name| {
                    arinsal_alloc::typed::allocator_info(name, esdp.no())
                        .unwrap()
                        .call_counts
                        .alloc
                };
                let before = (alloc_calls("eheap_alloc"), alloc_calls("std_alloc"));
                scheduler_ref
                    .with_proc_lookup(sender_pid, |sender| {
                        super::reply_request_failure(esdp, sender, &request);
                    })
                    .unwrap();
                let after = (alloc_calls("eheap_alloc"), alloc_calls("std_alloc"));
                tx.send((before, after)).unwrap();
            })
            .unwrap();
        });
        let (before, after) = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        similar_asserts::assert_eq!(before, after);
    }

    const SOURCE: &str = concat!(
        "-module(task_latency_probe). -export([run/0]).\n",
        "task() -> Ref=make_ref(), Pid=spawn(fun() -> receive {Alias, Ref} -> Alias ! {Ref, ok} end end),\n",
        "Alias=erlang:monitor(process, Pid, [{alias,demonitor}]), Pid ! {Alias,Ref}, {Pid,Alias,Ref}.\n",
        "await({Pid,Alias,Ref}) -> receive {Ref,ok} -> erlang:demonitor(Alias,[flush]), ok;\n",
        "{'DOWN',Alias,process,Pid,Reason} -> erlang:error(Reason) after 5000 -> erlang:error(timeout) end.\n",
        "round() -> Tasks=[task() || _ <- lists:seq(1,8)], [await(T) || T <- Tasks], ok.\n",
        "sample() -> T0=erlang:monotonic_time(microsecond),\n",
        "[round() || _ <- lists:seq(1,20)], T1=erlang:monotonic_time(microsecond),\n",
        "(T1-T0) div 20.\n",
        "run() -> round(), [sample() || _ <- lists:seq(1,25)]."
    );

    #[test]
    fn eight_alias_monitor_replies_wake_the_waiter_without_exit_poll_delay() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping task latency regression test");
            return;
        };
        let beam = reference
            .compile_named("task_latency_probe", SOURCE, &[])
            .expect("compile alias monitor latency probe");
        // `+S 1`: the probe measures one scheduler's wake path. `eval_scheduled`
        // honours its worker count only before the node starts, so request it first.
        crate::Vm::request_eval_plus_s(1);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam)
            .expect("load alias monitor latency probe");
        let elapsed = vm
            .eval_scheduled("task_latency_probe", "run", &[], 1)
            .expect("run alias monitor latency probe")
            .term;
        let arinsal_etf::OwnedTerm::List { ref elems, .. } = elapsed else {
            panic!("expected sampled microseconds, got {elapsed:?}");
        };
        let micros = elems
            .iter()
            .map(|sample| match sample {
                arinsal_etf::OwnedTerm::Int(micros) => *micros,
                other => panic!("expected elapsed microseconds, got {other:?}"),
            })
            .min()
            .expect("at least one sample");
        // A reply that waits for a poll tick delays every sample by the tick; OS
        // preemption of the scheduler thread delays only the samples it hits. The
        // fastest sample therefore measures the runtime, not the machine load.
        assert!(
            micros < 1_000,
            "eight alias monitor replies took {micros} us at best, expected under 1000 us"
        );
    }

    #[test]
    fn priority_monitor_and_sync_suspend_match_erts_under_busy_low_priority_targets() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping monitor/suspend priority differential test");
            return;
        };
        let source = r#"
-module(sig_prio_mon_probe).
-export([monitor_busy/0, suspend_busy/0]).
spin() -> spin().
monitor_busy() ->
    process_flag(priority, high),
    Pid = spawn_opt(fun() -> receive stop -> ok end end, [{priority, low}]),
    Ref = erlang:monitor(process, Pid),
    Pid ! stop,
    receive {'DOWN', Ref, process, Pid, normal} -> ok after 5000 -> timeout end.
suspend_busy() ->
    process_flag(priority, high),
    Pid = spawn_opt(fun spin/0, [{priority, low}]),
    Ref = erlang:monitor(process, Pid),
    true = erlang:suspend_process(Pid),
    true = erlang:resume_process(Pid),
    exit(Pid, kill),
    receive {'DOWN', Ref, process, Pid, killed} -> ok after 5000 -> timeout end.
"#;
        let beam = reference
            .compile_named("sig_prio_mon_probe", source, &[])
            .expect("compile monitor/suspend priority probe");
        reference.load("sig_prio_mon_probe", &beam).unwrap();
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam)
            .expect("load monitor/suspend priority probe");

        for function in ["monitor_busy", "suspend_busy"] {
            let expected = match reference.call("sig_prio_mon_probe", function, &[]) {
                arinsal_difftest::CallResult::Ok(term) => term,
                failure => panic!("erts {function} failed: {failure:?}"),
            };
            let actual = vm
                .eval_scheduled("sig_prio_mon_probe", function, &[], 2)
                .unwrap_or_else(|error| panic!("Arinsal {function} failed: {error:?}"));
            assert_eq!(actual.term, expected, "{function} differs from erts");
        }
    }

    #[test]
    fn spawn_opt_scheduler_bindings_are_accepted_for_each_online_scheduler() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping spawn scheduler option differential test");
            return;
        };
        let source = r#"
-module(spawn_scheduler_probe).
-export([run/0]).
run() ->
    Count = erlang:system_info(schedulers_online),
    Processes = [spawn_opt(fun() -> ok end, [{scheduler, I}]) || I <- lists:seq(1, Count)],
    length(Processes).
"#;
        let beam = reference
            .compile_named("spawn_scheduler_probe", source, &[])
            .unwrap();
        reference.load("spawn_scheduler_probe", &beam).unwrap();
        let expected = reference.call("spawn_scheduler_probe", "run", &[]);
        let workers = match reference
            .eval("erlang:system_info(schedulers_online)")
            .unwrap()
        {
            arinsal_etf::OwnedTerm::Int(workers) => workers as usize,
            value => panic!("expected scheduler count, got {value:?}"),
        };
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm
            .eval_scheduled("spawn_scheduler_probe", "run", &[], workers)
            .unwrap()
            .term;
        assert_eq!(expected, arinsal_difftest::CallResult::Ok(actual));
    }

    #[test]
    fn light_spawn_variants_match_erts() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping light spawn differential test");
            return;
        };
        let source = r#"
-module(light_spawn_probe).
-export([run/0]).
run() ->
    P = self(),
    {Pid, Ref} = spawn_opt(erlang, apply, [fun() -> receive go -> P ! went end end, []],
                           [monitor, link, {priority, high}, {min_heap_size, 1000}]),
    Pid ! go,
    Went = receive went -> ok after 1000 -> timeout end,
    Down = receive {'DOWN', Ref, process, Pid, X} -> X after 1000 -> timeout end,
    {links, Links} = process_info(self(), links),
    {Pid2, Ref2} = spawn_opt(fun() -> exit(boom) end, [{monitor, [{tag, tg}]}]),
    Down2 = receive {tg, Ref2, process, Pid2, X2} -> X2 after 1000 -> timeout end,
    Q = spawn_link(erlang, apply, [fun() -> P ! linked end, []]),
    Linked = receive linked -> ok after 1000 -> timeout end,
    Bad = [catch_error(fun() -> spawn(a, b, c) end),
           catch_error(fun() -> spawn_opt(m, f, [], [bogus]) end),
           catch_error(fun() -> spawn_link(m, 1, []) end)],
    {Went, Down, lists:member(Pid, Links), Down2, is_pid(Q), Linked, Bad}.
catch_error(F) -> try F() catch error:R -> R end.
"#;
        let beam = reference
            .compile_named("light_spawn_probe", source, &[])
            .unwrap();
        reference.load("light_spawn_probe", &beam).unwrap();
        let expected = reference.call("light_spawn_probe", "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm
            .eval_scheduled("light_spawn_probe", "run", &[], 2)
            .unwrap()
            .term;
        assert_eq!(expected, arinsal_difftest::CallResult::Ok(actual));
    }

    #[test]
    fn absolute_timer_deadline_matches_otp_monotonic_clock() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping absolute timer differential test");
            return;
        };
        let source = "-module(absolute_timer_probe). -export([run/0]). run() -> Deadline=erlang:monotonic_time(millisecond)+25, Ref=erlang:start_timer(Deadline,self(),done,[{abs,true}]), receive {timeout,Ref,done} -> ok after 1000 -> timeout end.";
        let beam = reference
            .compile_named("absolute_timer_probe", source, &[])
            .unwrap();
        reference.load("absolute_timer_probe", &beam).unwrap();
        let expected = reference.call("absolute_timer_probe", "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm
            .eval_scheduled("absolute_timer_probe", "run", &[], 2)
            .unwrap_or_else(|error| panic!("absolute timer VM error: {error:?}"));
        assert_eq!(expected, arinsal_difftest::CallResult::Ok(actual.term));
    }

    #[test]
    fn cancel_after_timeout_is_queued_keeps_the_original_reference() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping queued-timeout cancellation differential test");
            return;
        };
        let source = r#"
-module(queued_timeout_cancel_probe).
-export([run/0]).
run() ->
    {Pid, Monitor} = spawn_opt(fun() -> exit(probe()) end, [monitor, {scheduler, 1}]),
    receive {'DOWN', Monitor, process, Pid, Result} -> Result
    after 1000 -> barrier_timeout end.
probe() ->
    Ref = erlang:start_timer(5, self(), done),
    %% Both timers belong to this scheduler. Receiving the later expiry
    %% leaves the earlier timeout queued for the receive below.
    Barrier = erlang:start_timer(20, self(), barrier),
    receive {timeout, Barrier, barrier} -> ok after 500 -> error(barrier_timeout) end,
    Cancel = erlang:cancel_timer(Ref),
    receive {timeout, Ref, done} -> {Cancel =:= false, received}
    after 100 -> timeout end.
"#;
        let beam = reference
            .compile_named("queued_timeout_cancel_probe", source, &[])
            .expect("compile queued-timeout cancellation probe");
        reference
            .load("queued_timeout_cancel_probe", &beam)
            .unwrap();
        let expected = reference.call("queued_timeout_cancel_probe", "run", &[]);
        assert_eq!(
            arinsal_difftest::CallResult::Ok(arinsal_etf::OwnedTerm::Tuple(vec![
                arinsal_etf::OwnedTerm::Atom("true".into()),
                arinsal_etf::OwnedTerm::Atom("received".into()),
            ])),
            expected
        );
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm
            .eval_scheduled("queued_timeout_cancel_probe", "run", &[], 2)
            .unwrap_or_else(|error| panic!("queued-timeout cancellation VM error: {error:?}"));
        assert_eq!(expected, arinsal_difftest::CallResult::Ok(actual.term));
    }

    #[test]
    fn timers_for_dead_pids_match_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping dead-pid timer differential test");
            return;
        };
        let source = concat!(
            "-module(dead_pid_timer_probe). -export([run/0]).\n",
            "run() -> P=spawn(fun()->ok end), wait_dead(P), ",
            "R1=erlang:start_timer(60000,P,probe), ",
            "R2=erlang:send_after(60000,P,probe), ",
            "{erlang:read_timer(R1),erlang:cancel_timer(R1), ",
            "erlang:read_timer(R2),erlang:cancel_timer(R2)}.\n",
            "wait_dead(P) -> case erlang:is_process_alive(P) of ",
            "true -> erlang:yield(), wait_dead(P); false -> ok end."
        );
        let beam = reference
            .compile_named("dead_pid_timer_probe", source, &[])
            .unwrap();
        reference.load("dead_pid_timer_probe", &beam).unwrap();
        let expected = reference.call("dead_pid_timer_probe", "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm
            .eval_scheduled("dead_pid_timer_probe", "run", &[], 2)
            .unwrap_or_else(|error| panic!("dead-pid timer VM error: {error:?}"));
        assert_eq!(expected, arinsal_difftest::CallResult::Ok(actual.term));
    }

    #[test]
    fn read_timer_preserves_deadlines_above_signed_32_bit_range() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping wide timer differential test");
            return;
        };
        let source = concat!(
            "-module(wide_timer_probe). -export([run/0]).\n",
            "run() -> R=erlang:send_after(2147488000,self(),probe), ",
            "Left=erlang:read_timer(R), erlang:cancel_timer(R), ",
            "is_integer(Left) andalso Left > 2147483647."
        );
        let beam = reference
            .compile_named("wide_timer_probe", source, &[])
            .unwrap();
        reference.load("wide_timer_probe", &beam).unwrap();
        let expected = reference.call("wide_timer_probe", "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm
            .eval_scheduled("wide_timer_probe", "run", &[], 2)
            .unwrap_or_else(|error| panic!("wide timer VM error: {error:?}"));
        assert_eq!(expected, arinsal_difftest::CallResult::Ok(actual.term));
    }

    /// Port of erl_hl_timer.c:2237 (access_bif_timer): a synchronous cancel or read of a
    /// timer owned by another scheduler waits for the owner's reply message, so two
    /// schedulers accessing each other's timers at the same time make progress.
    #[test]
    fn cross_scheduler_sync_timer_access_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping cross-scheduler timer differential test");
            return;
        };
        let source = concat!(
            "-module(cross_timer_probe). -export([run/0]).\n",
            "run() -> S=self(), ",
            "Ps=[spawn_opt(fun() -> worker(S) end, [{scheduler, N}]) || N <- [1,2]], ",
            "[P ! {peers, Ps} || P <- Ps], ",
            "Rs=lists:sort([receive {P, R} -> R end || P <- Ps]), ",
            "[P ! stop || P <- Ps], Rs.\n",
            "worker(S) -> receive {peers, Ps} -> ok end, ",
            "Ts=[erlang:send_after(60000, self(), x) || _ <- lists:seq(1,200)], ",
            "[P ! {timers, self(), Ts} || P <- Ps, P =/= self()], ",
            "Other=receive {timers, _, O} -> O end, ",
            "Read=[erlang:read_timer(T) || T <- Other], ",
            "Cancel=[erlang:cancel_timer(T, [{info, false}]) || T <- Other], ",
            "Again=[erlang:cancel_timer(T) || T <- Other], ",
            "S ! {self(), {lists:all(fun is_integer/1, Read), lists:usort(Cancel), ",
            "lists:usort(Again), length(Ts)}}, ",
            "receive stop -> ok end."
        );
        let beam = reference
            .compile_named("cross_timer_probe", source, &[])
            .unwrap();
        reference.load("cross_timer_probe", &beam).unwrap();
        let expected = reference.call("cross_timer_probe", "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm
            .eval_scheduled("cross_timer_probe", "run", &[], 2)
            .unwrap_or_else(|error| panic!("cross-scheduler timer VM error: {error:?}"));
        assert_eq!(expected, arinsal_difftest::CallResult::Ok(actual.term));
    }

    #[test]
    fn unresolved_registered_timer_destination_resolves_at_expiry_like_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping registered-name timer differential test");
            return;
        };
        let source = concat!(
            "-module(registered_timer_probe). -export([run/0]).\n",
            "run() -> Ref=make_ref(), T1=erlang:start_timer(25,late_timer_probe,Ref), ",
            "T2=erlang:send_after(25,late_timer_probe,Ref), ",
            "true=register(late_timer_probe,self()), ",
            "receive {timeout,T1,Ref}->ok after 1000->timeout1 end, ",
            "receive Ref->ok after 1000->timeout2 end, ",
            "{erlang:read_timer(T1),erlang:read_timer(T2)}."
        );
        let beam = reference
            .compile_named("registered_timer_probe", source, &[])
            .unwrap();
        reference.load("registered_timer_probe", &beam).unwrap();
        let expected = reference.call("registered_timer_probe", "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm
            .eval_scheduled("registered_timer_probe", "run", &[], 2)
            .unwrap_or_else(|error| panic!("registered-name timer VM error: {error:?}"));
        assert_eq!(expected, arinsal_difftest::CallResult::Ok(actual.term));
    }
}
