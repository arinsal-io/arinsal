//! Process-aware BIFs. These use the running process and scheduler context.

use crate::process::Message;
use crate::{Process, Vm, VmError};
use arinsal_sched::{Pid, Priority, RunCtx, Signal};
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

pub(crate) fn atom_name(term: Term) -> Option<String> {
    global_atoms()
        .text(term.as_atom()?)
        .map(|name| name.to_string())
}

fn badarg(_name: &str) -> VmError {
    VmError::Trap(crate::exceptions::Trap::error(Term::atom(
        arinsal_term::atoms::BADARG,
    )))
}

fn system_limit() -> VmError {
    VmError::Trap(crate::exceptions::Trap::error(Term::atom(
        arinsal_term::atoms::SYSTEM_LIMIT,
    )))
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

/// The reference of the monitor `id` built in `heap`: a pid reference when it has a
/// `creator`.
// Port of erts/emulator/beam/erl_message.h (STORE_NC of `mdp->ref`), OTP-29.1.1.
pub(crate) fn monitor_reference_term<H: arinsal_term::HeapAlloc + ?Sized>(
    heap: &mut H,
    id: u64,
    creator: Option<Term>,
) -> Result<Term, VmError> {
    let ids = arinsal_sched::unique::ordinary_ref_words(id);
    let Some(owner) = creator else {
        return Ok(Term::local_ref(heap, ids));
    };
    Term::local_pid_ref(heap, ids, owner)
        .map_err(|error| VmError::Unsupported(format!("PID reference allocation: {error:?}")))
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
    vm: &mut Vm,
    process: &Process,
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
        return Err(VmError::Trap(crate::exceptions::Trap::error(Term::atom(
            arinsal_term::atoms::NOTSUP,
        ))));
    }
    let Some(pid) = Pid::from_term(target) else {
        return Ok(Term::atom(arinsal_term::atoms::FALSE));
    };
    // `ERTS_BIF_REDS_LEFT(BIF_P)`: the caller's reductions bound the target's signal handling.
    let reds = process.heap.abi.fcalls.max(1);
    let result = ctx.handle_dirty_signals(pid, &mut |target, target_ctx| {
        target.handle_dirty_signals(vm, target_ctx, reds)
    });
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
pub(crate) fn unalias_origin(process: &mut Process, id: u64) -> bool {
    let mut remove = false;
    let (node_alias, prio) = process.monitors.get(id).map_or((false, false), |entry| {
        (entry.alias_mode().is_some(), entry.alias_priority())
    });
    let owned = {
        match process.monitors.get_state_mut(id) {
            Some(crate::proc_create::OriginMonitor::Process(_)) => node_alias,
            Some(crate::proc_create::OriginMonitor::Alias) => {
                remove = true;
                true
            }
            Some(crate::proc_create::OriginMonitor::Distributed) => node_alias,
            Some(
                crate::proc_create::OriginMonitor::Port { .. }
                | crate::proc_create::OriginMonitor::DistPort { .. },
            ) => node_alias,
            Some(crate::proc_create::OriginMonitor::PortOrigin) | None => false,
        }
    };
    if owned && remove {
        process.monitors.remove(id);
    }
    if owned && prio {
        process.prio_item_deleted(crate::receive::PrioItemType::Alias);
    }
    owned
}

/// Apply the alias transition that erts performs when an origin monitor reports DOWN.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_monitor_down), OTP-29.1.1.
pub(crate) fn take_origin_monitor_down(
    process: &mut Process,
    id: u64,
) -> Option<crate::proc_create::ProcessMonitor> {
    let view = process.monitors.get(id)?;
    if view.kind() == crate::monitor_link::node_type::MONITOR_ALIAS {
        return None;
    }
    let mode = view.alias_mode();
    let entry = process.monitors.remove(id)?;
    if let Some(cold) = process.cold.as_mut() {
        cold.dist_monitors.remove(&id);
    }
    match mode {
        Some(crate::proc_create::AliasMode::ExplicitUnalias) => {
            insert_explicit_unalias(process, id);
        }
        Some(
            crate::proc_create::AliasMode::Demonitor
            | crate::proc_create::AliasMode::ReplyDemonitor,
        ) => {}
        None => {}
    }
    Some(entry)
}

/// The alias a monitor with `explicit_unalias` leaves behind once it is gone.
fn insert_explicit_unalias(process: &mut Process, id: u64) {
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

// Port of erts/emulator/beam/bif.c (demonitor), OTP-29.1.1.
pub(crate) fn demonitor_origin(process: &mut Process, id: u64) -> OriginDemonitor {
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
    id: u64,
    entry: crate::proc_create::ProcessMonitor,
) -> OriginDemonitor {
    let mode = entry.view().alias_mode();
    if mode == Some(crate::proc_create::AliasMode::ExplicitUnalias) {
        insert_explicit_unalias(process, id);
    }
    // bif.c demonitor: `erts_proc_sig_prio_item_deleted` only for a priority monitor.
    if entry.view().prio_ml() {
        process.prio_item_deleted(crate::receive::PrioItemType::Monitor);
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
        Some(crate::proc_create::OriginMonitor::Port { port_id, .. }) => Kind::Port(*port_id),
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
        let (origin, _target) = crate::proc_create::create_monitor_with_reference_at(
            process.heap.alloc_ix(),
            crate::proc_create::monitor_reference(reference_id, alias_mode, false),
            me.into(),
            Term::NIL,
            monitor_info_for(tag, None)?,
            crate::proc_create::OriginMonitor::DistPort {
                object: std::mem::ManuallyDrop::new(Box::new(object)),
            },
        );
        process.monitors.insert(origin);
        send_port_noproc_down(runtime, me, reference_id)?;
        return Ok(reference_term);
    } else {
        return Err(badarg("monitor/2"));
    };
    // The port monitor stays in the origin tree until its DOWN signal is processed,
    // just like the monitor object in `erts_proc_sig_send_monitor_down`.
    let (origin, target_half) = crate::proc_create::create_monitor_with_reference_at(
        process.heap.alloc_ix(),
        crate::proc_create::monitor_reference(reference_id, alias_mode, false),
        me.into(),
        Term::NIL,
        crate::proc_create::MonitorInfo::with_port_name(
            (tag != Term::atom(arinsal_term::atoms::DOWN)).then_some(tag),
            name,
        ),
        crate::proc_create::OriginMonitor::Port { port_id, name },
    );
    process.monitors.insert(origin);
    let registered = port_id.and_then(|id| {
        runtime
            .ports
            .with_from(id, process.on_normal_scheduler(), |handle| {
                crate::port::monitor(process, id, handle, target_half, true)
            })
    });
    // `!prt || erts_port_monitor(..) == ERTS_PORT_OP_DROPPED`: the origin half stays in the
    // tree and the DOWN goes to this process as a signal.
    if !registered.transpose()?.unwrap_or(false) {
        send_port_noproc_down(runtime, me, reference_id)?;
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
    reference_id: u64,
) -> Result<(), VmError> {
    runtime
        .scheduler()?
        .signal(
            me,
            me,
            Signal::MonitorDownImmediate {
                reference: reference_id,
                reason: Term::atom(arinsal_term::atoms::NOPROC).word(),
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

/// Work a target process runs when it next handles signals.
///
/// Port of the signal-request ops in
/// `erts/emulator/beam/erl_proc_sig_queue.c` (`ERTS_SIG_Q_OP_PROCESS_INFO`,
/// `ERTS_SIG_Q_OP_GROUP_LEADER`, `ERTS_SIG_Q_OP_IS_ALIVE`),
/// OTP-29.1.1. The scheduler `Signal` enum has no request variant, so the
/// payload lives here and [`Signal::UnlinkAck`] carries the id as a wakeup.
pub(crate) enum RemoteOp {
    /// `process_info/1` (`items == None`) or `process_info/2`.
    Info { items: Option<Message> },
    /// `group_leader(Leader, Pid)`.
    GroupLeader { leader: Pid },
    /// `garbage_collect` request. `request_id` is the term in the reply tuple.
    Collect { request_id: Message, major: bool },
    /// Check whether the target still has a direct reference to old module code.
    CheckProcessCode {
        /// Module atom text; `erts_check_process_code` looks up `Module.old` of
        /// `erts_get_module(module, erts_active_code_ix())` when the task runs.
        module: String,
        async_request: Option<Message>,
        kill: bool,
    },
    /// `erts_internal:request_system_task/3,4` `system_task_test` (erts `ERTS_PSTT_TEST`).
    SystemTaskTest { request_id: Message },
    /// `ERTS_PSTT_CLA`: the `check_gc` / `need_gc` phase of a literal-area copy request; the
    /// `init` phase is the `ERTS_SIG_Q_OP_CLA` signal. `request` is the reply envelope.
    CopyLiteralArea {
        area_id: u64,
        request: Message,
        how: arinsal_sched::LiteralCopyHow,
    },
    /// `ERTS_PSTT_PRIO_SIG`: a system task without reply whose only purpose is to elevate
    /// the target's priority until it has handled its incoming signals.
    PrioSig { fetched: bool },
    /// `ERTS_PSTT_ETS_FREE_FIXATION`: remove a detached `DbFixation` from the target PSD list.
    FreeEtsFixation { address: usize },
    /// `ERTS_PSTT_FTMQ`: deliver pending tracer NIF messages without a reply.
    FlushTraceMessages,
}

pub(crate) enum Submit {
    /// The task is in the target's queue, or on its way as a signal.
    Sent,
    /// The target had already exited.
    Dead,
    /// The caller is the dirty signal handler the task was dispatched to: it does the work
    /// itself (`dispatch_system_task` returns `am_dirty_execution`).
    DirtyExecution,
}

/// A queued signal request; `Collect` ones may be saved while GC is disabled.
pub struct Pending {
    pub(crate) id: u64,
    pub(crate) from: Pid,
    pub(crate) op: RemoteOp,
}

impl Pending {
    /// `schedule_generic_sys_task(..., ERTS_PSTT_FTMQ, -1, NIL, NIL)`.
    // Port of erts/emulator/beam/erl_process.c:11634 (schedule_generic_sys_task), OTP-29.1.1.
    pub(crate) fn flush_trace_messages(pid: Pid) -> Self {
        Self {
            id: 0,
            from: pid,
            op: RemoteOp::FlushTraceMessages,
        }
    }
}

/// The system tasks of one process, per priority: erts' `ErtsProcSysTaskQs`. `p->sys_task_qs`
/// is owned by the scheduler's `ERTS_PROC_LOCK_STATUS`; the delayed GC queues in
/// `ERTS_PSD_DELAYED_GC_TASK_QS` are the process's own.
pub(crate) type SysTaskQueues = arinsal_sched::ErtsProcSysTaskQs<Pending>;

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

/// Queue a process system task on `target` at `priority`; the reply goes to `requester`.
///
/// Port of erts/emulator/beam/erl_process.c:11425-11460 (request_system_task, after the type
/// switch): a task the requester sends to itself while the target has signals in its queues
/// travels as a priority rpc signal, so it does not overtake them; any other task is linked
/// straight into the target's `sys_task_qs` by `schedule_process_sys_task`, which refuses an
/// exiting target and, for `check_process_code`, a target executing dirty
/// (`dispatch_system_task`), OTP-29.1.1.
pub(crate) fn submit_sys_task(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    requester: Pid,
    target: Pid,
    op: RemoteOp,
    priority: Priority,
) -> Result<Submit, VmError> {
    use arinsal_sched::psflg;
    let id = process.next_ref();
    let signal = requester == ctx.pid()
        && matches!(
            op,
            RemoteOp::Collect { .. } | RemoteOp::CheckProcessCode { .. }
        );
    let mut fail_state = psflg::EXITING;
    if matches!(op, RemoteOp::CheckProcessCode { .. }) {
        // If the process should start executing dirty code it is important that this task is
        // aborted.
        fail_state |= psflg::DIRTY_RUNNING;
    }
    let task = Pending {
        id,
        from: requester,
        op,
    };
    if signal {
        let state = ctx.process_state_of(target).unwrap_or(psflg::FREE);
        if state & fail_state & psflg::EXITING != 0 || state & psflg::FREE != 0 {
            return Ok(Submit::Dead);
        }
        if state & (psflg::SIG_Q | psflg::NMSG_SIG_IN_Q | psflg::MSG_SIG_IN_Q) != 0 {
            // Send rpc request signal without reply, and reply from the system task.
            return match crate::process::erts_proc_sig_send_rpc_request_prio(
                process,
                ctx,
                target,
                false,
                sched_sig_sys_task,
                Some(crate::process::RpcArg::SysTask(Box::new(task), priority)),
                Some(priority),
            )? {
                Some(_) => Ok(Submit::Sent),
                None => Ok(Submit::Dead),
            };
        }
        // Schedule the system task directly since we won't violate signal order.
    }
    match ctx.schedule_process_sys_task(target, priority, task, fail_state) {
        Ok(()) => Ok(Submit::Sent),
        Err(refused) if refused.fail_state & (psflg::EXITING | psflg::FREE) != 0 => {
            Ok(Submit::Dead)
        }
        Err(refused) if refused.fail_state & psflg::DIRTY_RUNNING != 0 => {
            dispatch_system_task(process, ctx, refused.task, target, priority)
        }
        Err(refused) => Err(VmError::Unsupported(format!(
            "schedule_process_sys_task refused with state {:#x}",
            refused.fail_state
        ))),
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
    // The rpc argument is the task and its `st->prio`.
    let Some(crate::process::RpcArg::SysTask(task, priority)) = arg else {
        unreachable!("a system task rpc carries its task");
    };
    let task = *task;
    assert!(
        matches!(
            task.op,
            RemoteOp::Collect { .. } | RemoteOp::CheckProcessCode { .. }
        ),
        "system task not supported as signal"
    );
    let mut fail_state = psflg::EXITING;
    if matches!(task.op, RemoteOp::CheckProcessCode { .. }) {
        fail_state |= psflg::DIRTY_RUNNING;
    }
    let me = ctx.pid();
    match ctx.schedule_process_sys_task(me, priority, task, fail_state) {
        Ok(()) => {}
        Err(refused) if refused.fail_state & (psflg::EXITING | psflg::FREE) != 0 => {
            fail_sys_task(process, ctx, refused.task);
        }
        Err(refused) if refused.fail_state & psflg::DIRTY_RUNNING != 0 => {
            let target = ctx.pid();
            let _ = dispatch_system_task(process, ctx, refused.task, target, priority);
        }
        Err(refused) => {
            panic!(
                "schedule_process_sys_task refused with state {:#x}",
                refused.fail_state
            )
        }
    }
    if let Some(redsp) = redsp {
        *redsp = 1;
    }
    Term::NON_VALUE
}

/// `dispatch_system_task`: a `check_process_code` task for a process executing dirty goes to the
/// dirty process signal handler of its priority as `{Requester, Target, Prio, Operation}`; the
/// handler does the check through `erts_internal:check_dirty_process_code/2`.
// Port of erts/emulator/beam/erl_process.c:11255 (dispatch_system_task), OTP-29.1.1.
fn dispatch_system_task(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    task: Pending,
    target: Pid,
    priority: Priority,
) -> Result<Submit, VmError> {
    let RemoteOp::CheckProcessCode {
        module,
        async_request,
        ..
    } = task.op
    else {
        unreachable!("non-dispatchable system task");
    };
    let handler = ctx
        .dirty_signal_handler(priority)
        .expect("the dirty process signal handlers exist before a process executes dirty");
    if handler == ctx.pid() {
        return Ok(Submit::DirtyExecution);
    }
    let request_id = async_request
        .expect("a check_process_code system task has its request id")
        .decode_into(process)?;
    let operation = crate::natives::proc::make_tuple(
        process,
        &[
            crate::atom_cache::put("check_process_code"),
            request_id,
            crate::atom_cache::put(&module),
        ],
    )?;
    let msg = crate::natives::proc::make_tuple(
        process,
        &[
            task.from.to_term().expect("a requester is a pid"),
            target.to_term().expect("a target is a pid"),
            crate::atom_cache::put(match priority {
                Priority::Max => "max",
                Priority::High => "high",
                Priority::Normal => "normal",
                Priority::Low => "low",
            }),
            operation,
        ],
    )?;
    let message = Message::copy_from(msg)?;
    let scheduler = process
        .runtime
        .scheduler()
        .expect("running process has its scheduler");
    match scheduler.send(Term::atom(arinsal_term::atoms::SYSTEM), handler, message) {
        Ok(()) | Err(arinsal_sched::Error::NoProcess) => Ok(Submit::Sent),
        Err(error) => Err(VmError::Unsupported(format!(
            "dispatch_system_task: {error}"
        ))),
    }
}

/// Queue `ERTS_PSTT_ETS_FREE_FIXATION` on the process that owns the PSD node.
// Port of erts/emulator/beam/erl_process.c:11660-11672 (schedule_generic_sys_task with
// prio -1, `erts_schedule_ets_free_fixation`), OTP-29.1.1.
pub(crate) fn submit_ets_free_fixation(
    ctx: &mut RunCtx<'_, crate::Process>,
    target: Pid,
    address: usize,
) -> Result<(), VmError> {
    let Some(priority) = ctx.process_priority(target) else {
        return Ok(());
    };
    let task = Pending {
        id: 0,
        from: ctx.pid(),
        op: RemoteOp::FreeEtsFixation { address },
    };
    // `fail_state = ERTS_PSFLG_EXITING`: the fixation of an exiting process goes with it.
    let _ = ctx.schedule_process_sys_task(target, priority, task, arinsal_sched::psflg::EXITING);
    Ok(())
}

/// Raise `target`'s priority to `prio`, or to the caller's user priority, while it handles
/// incoming signals.
///
/// Port of erts/emulator/beam/erl_proc_sig_queue.c:1275 (maybe_elevate_sig_handling_prio) and
/// erl_process.c:11678 (erts_sig_prio), OTP-29.1.1. The elevation is a reply-less system task
/// at the priority; the scheduler notifies a dirty signal handler when the target executes
/// dirty.
fn elevate_sig_handling_prio(
    process: &Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    target: Pid,
    prio: Option<Priority>,
) -> Result<(), VmError> {
    let min_prio = prio.unwrap_or_else(|| crate::natives::proc::user_priority(process));
    match ctx.process_priority(target) {
        Some(other) if sys_index(other) > sys_index(min_prio) => {}
        _ => return Ok(()),
    }
    let id = process.next_ref();
    let task = Pending {
        id,
        from: ctx.pid(),
        op: RemoteOp::PrioSig { fetched: false },
    };
    if ctx
        .schedule_process_sys_task(target, min_prio, task, arinsal_sched::psflg::FREE)
        .is_ok()
    {
        // Ensure handled if dirty executing.
        ctx.ensure_dirty_signals_handled(target, min_prio);
    }
    Ok(())
}

/// `maybe_elevate_sig_handling_prio(c_p, prio, to)` from outside this module.
pub(crate) fn elevate_for_signal_request(
    process: &Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    target: Pid,
    prio: Option<Priority>,
) -> Result<(), VmError> {
    elevate_sig_handling_prio(process, ctx, target, prio)
}

/// Run one fetched system task of priority queue `index`: a GC task may be saved or moved to
/// a dirty scheduler first.
// Port of erts/emulator/beam/erl_process.c (execute_sys_tasks), OTP-29.1.1.
fn run_request(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    index: usize,
    mut pending: Pending,
    in_reds: i32,
    minor_gc: &mut bool,
    major_gc: &mut bool,
) -> i32 {
    if matches!(pending.op, RemoteOp::FlushTraceMessages) {
        return ctx.flush_trace_messages();
    }
    if let RemoteOp::PrioSig { fetched } = &mut pending.op {
        if !*fetched {
            process.fetch_signals(ctx);
            *fetched = true;
        }
        let mut sig_reds = in_reds;
        let done = process.handle_incoming(ctx, &mut sig_reds, in_reds, true);
        let state = ctx.proc_state().load(std::sync::atomic::Ordering::Acquire);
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
    if let RemoteOp::FreeEtsFixation { address } = &pending.op {
        crate::natives::ets::with_current_fixed_tables(process, |fixations, _| {
            fixations.remove_address(*address);
        });
        return 1;
    }
    // Port of erts/emulator/beam/erl_process.c:10829-10833 and 10878-10895 (execute_sys_tasks,
    // F_DISABLE_GC with ERTS_PSTT_GC_MAJOR/MINOR/CLA), OTP-29.1.1: the task waits (reply
    // included) in the delayed queue until `erts_set_gc_state(1)` moves it back.
    if !process.heap.gc_enabled()
        && matches!(
            pending.op,
            RemoteOp::Collect { .. } | RemoteOp::CopyLiteralArea { .. }
        )
    {
        save_gc_task(process, ctx, pending, index);
        return 1;
    }
    if let RemoteOp::Collect { major, .. } = &pending.op
        && (!*minor_gc || (!*major_gc && *major))
        && !process.hibernated()
        && !ctx.scheduler_type().is_dirty()
    {
        if *major {
            process.heap.request_full_sweep();
        }
        crate::natives::code::code_mod_permission_before_gc(process, ctx.pid());
        let stats = crate::natives::proc::collect_heap(process, *major, &mut []);
        crate::natives::code::code_mod_permission_after_gc(process, ctx.pid());
        let gc_reds = stats.reductions.min(i32::MAX as u32) as i32;
        if process.heap.has_flag(
            arinsal_term::pflags::F_DIRTY_MAJOR_GC | arinsal_term::pflags::F_DIRTY_MINOR_GC,
        ) {
            process.cold_mut().dirty_sys_tasks.push(pending);
            ctx.set_dirty_active_sys();
            return gc_reds;
        }
        *minor_gc = true;
        if *major {
            *major_gc = true;
        }
        return gc_reds.saturating_add(reply_request(process, ctx, pending));
    }
    // `ERTS_PSTT_CLA` with the check flag is only queued when the signal handler
    // already estimated that a normal-scheduler scan is too expensive. erts moves it
    // directly to dirty system execution, where `F_DIRTY_CHECK_CLA` scans without a
    // second maximum-reductions check.
    if matches!(
        pending.op,
        RemoteOp::CopyLiteralArea {
            how: arinsal_sched::LiteralCopyHow::CheckGc,
            ..
        }
    ) && !ctx.scheduler_type().is_dirty()
    {
        process.cold_mut().dirty_sys_tasks.push(pending);
        ctx.set_dirty_active_sys();
        return 0;
    }
    reply_request(process, ctx, pending)
}

/// Port of erts/emulator/beam/erl_process.c:11196-11250 (erts_execute_dirty_system_task, the
/// `c_p->dirty_sys_tasks` loop), OTP-29.1.1: answer the tasks saved for the dirty scheduler.
pub(crate) fn execute_dirty_sys_tasks(process: &mut Process, ctx: &mut RunCtx<'_, crate::Process>) {
    let tasks = process
        .cold
        .as_mut()
        .map(|cold| std::mem::take(&mut cold.dirty_sys_tasks))
        .unwrap_or_default();
    for pending in tasks {
        reply_request(process, ctx, pending);
    }
}

/// `save_gc_task`: the task joins the delayed GC queue of its priority, which
/// `erts_set_gc_state(c_p, 1)` moves back, and `ERTS_PSFLG_DELAYED_SYS` keeps the actual
/// priority elevated meanwhile.
// Port of erts/emulator/beam/erl_process.c:11758 (save_gc_task), OTP-29.1.1.
fn save_gc_task(
    process: &mut Process,
    ctx: &RunCtx<'_, crate::Process>,
    task: Pending,
    prio: usize,
) {
    let qs = crate::proc_create::raw::erts_psd_get_mut::<SysTaskQueues>(
        &mut process.psd,
        crate::proc_create::raw::ERTS_PSD_DELAYED_GC_TASK_QS,
    );
    match qs {
        Some(qs) => qs.enqueue(prio, task),
        None => {
            let mut qs = SysTaskQueues::default();
            qs.enqueue(prio, task);
            crate::proc_create::raw::erts_psd_set(
                &mut process.psd,
                crate::proc_create::raw::ERTS_PSD_DELAYED_GC_TASK_QS,
                Some(Box::new(qs)),
            );
        }
    }
    ctx.save_gc_task_state(SYS_PRIORITIES[prio]);
}

/// `qmask` of `ERTS_PSD_DELAYED_GC_TASK_QS`, which `fetch_sys_task` and
/// `erts_set_process_priority` take into account while `ERTS_PSFLG_DELAYED_SYS` is set.
pub(crate) fn delayed_gc_qmask(process: &Process) -> u8 {
    crate::proc_create::raw::erts_psd_get::<SysTaskQueues>(
        &process.psd,
        crate::proc_create::raw::ERTS_PSD_DELAYED_GC_TASK_QS,
    )
    .map_or(0, SysTaskQueues::qmask)
}

/// Port of erts/emulator/beam/erl_process.c:10803 (execute_sys_tasks), OTP-29.1.1: run the
/// system tasks queued for the process at its scheduling point.
pub(crate) fn execute_sys_tasks(
    process: &mut Process,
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
        let (task, qmask) = ctx.fetch_sys_task(state, delayed_gc_qmask(process));
        let Some((priority, pending)) = task else {
            break;
        };
        reds -= run_request(
            process,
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

/// Run a queued request and send its reply.
pub(crate) fn reply_request(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    pending: Pending,
) -> i32 {
    let Pending { id, from, op } = pending;
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_process_info), OTP-29.1.1: the
    // reply to a process_info request is built in the reply message's own heap fragment, not
    // on the target's heap, which a parked target would never collect.
    // Port of erts/emulator/beam/erl_process.c:11028 (ERTS_PSTT_PRIO_SIG): nothing to run.
    if matches!(op, RemoteOp::PrioSig { .. }) {
        return 0;
    }
    // Port of erts/emulator/beam/erl_process.c:11144-11170 (F_DIRTY_CHECK_CLA): the dirty
    // system task performs the root scan unconditionally, then copies the live switched-out
    // registers if a literal reference remains.
    if let RemoteOp::CopyLiteralArea {
        area_id,
        request,
        how,
    } = op
    {
        crate::natives::sys::copy_literal_area(process, ctx, area_id, request, how, from)
            .expect("literal-copy system tasks have no failure result in erts");
        return 0;
    }
    if let RemoteOp::GroupLeader { leader } = op {
        let success = match crate::natives::proc::set_group_leader(process, leader) {
            Ok(()) => true,
            Err(VmError::Freason(reason))
                if arinsal_term::exc::exc_index(reason)
                    == arinsal_term::exc::exc_index(arinsal_term::exc::EXC_BADARG) =>
            {
                false
            }
            Err(error) => panic!("erts_set_group_leader has only a badarg failure: {error}"),
        };
        group_leader_reply(process, from, id, success);
        return 0;
    }
    if let RemoteOp::Collect { request_id, .. } = op {
        let message = crate::natives::proc::fulfill_collect(process, request_id);
        return notify_sys_task_executed(ctx, from, message);
    }
    let process_info = matches!(op, RemoteOp::Info { .. });
    if process_info {
        process.heap.begin_detached();
    }
    let (term, reds) = crate::natives::proc::fulfill_request(process, ctx, id, op)
        .unwrap_or_else(|error| panic!("queued system request is valid in erts: {error}"));
    let message =
        Message::copy_from(term).expect("reply message heap allocation is infallible in erts");
    if process_info {
        process.heap.end_detached();
    }
    let notify_reds = if process_info {
        send_process_info_reply(ctx, from, message);
        0
    } else {
        notify_sys_task_executed(ctx, from, message)
    };
    reds.saturating_add(notify_reds)
}

/// `notify_sys_task_executed`: target lookup precedes reply-heap allocation and costs one red.
// Port of erts/emulator/beam/erl_process.c:10574-10652, OTP-29.1.1.
fn notify_sys_task_executed(
    ctx: &mut RunCtx<'_, crate::Process>,
    requester: Pid,
    message: Message,
) -> i32 {
    match ctx.send(requester, message) {
        Ok(()) => 1,
        Err(arinsal_sched::Error::NoProcess) => 0,
        Err(error) => panic!("erts message-heap reply send cannot fail: {error}"),
    }
}

fn send_process_info_reply(ctx: &mut RunCtx<'_, crate::Process>, requester: Pid, message: Message) {
    match ctx.send(requester, message) {
        Ok(()) | Err(arinsal_sched::Error::NoProcess) => {}
        Err(error) => panic!("erts process_info reply send cannot fail: {error}"),
    }
}

/// Send the `{Ref, Result}` reply from `group_leader/3` to its requester.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:5261-5292 (group_leader_reply), OTP-29.1.1.
pub(crate) fn group_leader_reply(process: &mut Process, requester: Pid, id: u64, success: bool) {
    let mut heap = arinsal_term::message::MessageHeapBlock::with_words(6);
    let reference = Term::local_ref(&mut heap, arinsal_sched::unique::ordinary_ref_words(id));
    let reply = TermBuilder::new(&mut heap)
        .tuple(&[
            reference,
            Term::atom(if success {
                arinsal_term::atoms::TRUE
            } else {
                arinsal_term::atoms::BADARG
            }),
        ])
        .expect("group_leader_reply has an infallible message heap in erts");
    let message = crate::process::Message::from_heap_block(reply, heap);
    // Port of erl_proc_sig_queue.c (group_leader_reply): the result is queued from `am_system`.
    let scheduler = process
        .runtime
        .scheduler()
        .expect("running process has its scheduler");
    match scheduler.send(Term::atom(arinsal_term::atoms::SYSTEM), requester, message) {
        Ok(()) | Err(arinsal_sched::Error::NoProcess) => {}
        Err(error) => panic!("group_leader_reply send failed: {error}"),
    }
}

/// `{Ref, undefined}` to the requester of a `process_info` signal the exiting target never ran.
pub(crate) fn reply_request_failure(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    requester: Pid,
    id: u64,
) {
    reply_failure(process, ctx, requester, id, RemoteOp::Info { items: None })
}

/// The failure reply of request `op` to the requester of a signal the exiting target never ran.
pub(crate) fn reply_failure(
    process: &mut Process,
    _ctx: &mut RunCtx<'_, crate::Process>,
    requester: Pid,
    id: u64,
    op: RemoteOp,
) {
    if matches!(&op, RemoteOp::GroupLeader { .. }) {
        group_leader_reply(process, requester, id, false);
        return;
    }
    let reply = crate::natives::proc::failure_reply(process, id, op)
        .and_then(Message::copy_from)
        .expect("cleanup_sys_tasks has an infallible failure reply in erts");
    match _ctx.send(requester, reply) {
        Ok(()) | Err(arinsal_sched::Error::NoProcess) => {}
        Err(error) => panic!("cleanup_sys_tasks reply send failed: {error}"),
    }
}

/// Port of erts/emulator/beam/erl_process.c:11039 (cleanup_sys_tasks), OTP-29.1.1: the failure
/// reply of a system task the process will never run.
fn fail_sys_task(process: &mut Process, ctx: &mut RunCtx<'_, crate::Process>, task: Pending) {
    match task.op {
        RemoteOp::FlushTraceMessages => {
            crate::process::bump_fcalls(process, ctx.flush_trace_messages());
        }
        RemoteOp::PrioSig { .. } => {}
        RemoteOp::FreeEtsFixation { .. } => {}
        // ERTS_PSTT_CLA of an exiting process answers `ok`.
        RemoteOp::CopyLiteralArea { request, .. } => {
            crate::natives::sys::reply_exiting_literal_area(process, ctx, request, task.from)
                .expect("exiting literal-area request always replies ok in erts");
        }
        op => {
            let message = Message::copy_from(
                crate::natives::proc::failure_reply(process, task.id, op)
                    .expect("cleanup_sys_tasks failure reply is infallible in erts"),
            )
            .expect("cleanup_sys_tasks reply heap allocation is infallible in erts");
            match ctx.send(task.from, message) {
                Ok(()) | Err(arinsal_sched::Error::NoProcess) => {}
                Err(error) => panic!("cleanup_sys_tasks reply send failed: {error}"),
            }
        }
    }
}

/// The exit-time state of a process that begins to exit.
pub(crate) fn process_exiting(process: &mut Process, ctx: &mut RunCtx<'_, crate::Process>) {
    // OTP destroys the trapped BIF state together with the exiting process.
    // Persistent get/0's snapshot retains a table generation and its literals.
    if let Some(cold) = process.cold.as_mut() {
        cold.persistent_get_all = None;
    }
    // Port of erts/emulator/beam/erl_process.c:13485 (set_self_exiting: ERTS_PSFLG_EXITING
    // and ERTS_PSFLG_ACTIVE set in `c_p->state` by change_proc_schedule_state), OTP-29.1.1:
    // a receive's wait in this slice may have cleared ACTIVE already.
    ctx.proc_state().fetch_or(
        arinsal_sched::psflg::EXITING | arinsal_sched::psflg::ACTIVE,
        std::sync::atomic::Ordering::AcqRel,
    );
}

/// `cleanup_sys_tasks`: every task still queued on an exiting process gets its failure reply, the
/// tasks saved for a dirty scheduler first. A sender that won the `EXITING` race linked its task
/// under `ERTS_PROC_LOCK_STATUS`, which `fetch_sys_task` waits for, so no task is missed.
// Port of erts/emulator/beam/erl_process.c:11039 (cleanup_sys_tasks, run by the
// ERTS_CONTINUE_EXIT_CLEAN_SYS_TASKS stage of erts_continue_exit_process), OTP-29.1.1.
pub(crate) fn cleanup_sys_tasks(process: &mut Process, ctx: &mut RunCtx<'_, crate::Process>) {
    let dirty = process
        .cold
        .as_mut()
        .map(|cold| std::mem::take(&mut cold.dirty_sys_tasks))
        .unwrap_or_default();
    for pending in dirty {
        fail_sys_task(process, ctx, pending);
    }
    loop {
        let state = ctx.proc_state().load(std::sync::atomic::Ordering::Acquire);
        let (task, qmask) = ctx.fetch_sys_task(state, delayed_gc_qmask(process));
        let Some((priority, pending)) = task else {
            break;
        };
        if matches!(pending.op, RemoteOp::PrioSig { .. }) {
            ctx.exit_permanent_sys_task_priority(priority);
        }
        fail_sys_task(process, ctx, pending);
        if qmask == 0 {
            break;
        }
    }
    if let Some(mut delayed) = crate::proc_create::raw::erts_psd_set::<SysTaskQueues>(
        &mut process.psd,
        crate::proc_create::raw::ERTS_PSD_DELAYED_GC_TASK_QS,
        None,
    ) {
        let pending: Vec<_> = delayed.drain().map(|(_, pending)| pending).collect();
        for pending in pending {
            fail_sys_task(process, ctx, pending);
        }
    }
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
    id: u64,
    name: Option<&str>,
    target_pid: Option<Pid>,
    target: Term,
    tag: Term,
    alias_mode: Option<crate::proc_create::AliasMode>,
    priority: bool,
) -> Result<(), VmError> {
    // A named target is reported by name; the signal sender is then irrelevant.
    let from = target_pid.or_else(|| name.map(|_| me));
    if let Some(from) = from {
        let runtime = process.runtime;
        let info = monitor_info_for(tag, name)?;
        let (origin, _target) = crate::proc_create::create_monitor_with_reference_at(
            process.heap.alloc_ix(),
            crate::natives::bif::prio_ml(
                crate::proc_create::monitor_reference(id, alias_mode, false),
                priority,
            ),
            me.into(),
            from.into(),
            info,
            crate::proc_create::OriginMonitor::Process(crate::proc_create::OriginHalf),
        );
        process.monitors.insert(origin);
        // bif.c monitor `done:`: a priority monitor is a priority item until its DOWN.
        if priority {
            process.prio_item_added(crate::receive::PrioItemType::Monitor);
        }
        let reason = Message::copy_from(Term::atom(arinsal_term::atoms::NOPROC))?;
        return runtime
            .scheduler()?
            .signal(
                from,
                me,
                Signal::MonitorDown {
                    reference: id,
                    reason: Box::new(reason),
                },
            )
            .map_err(|error| VmError::Unsupported(format!("monitor: {error}")));
    }
    // A pid of another incarnation of this node: no local sender to report it.
    let object = monitor_object(
        &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
        name,
        target,
    )?;
    let reference = if alias_mode.is_some() {
        pid_reference(process, id, me)?
    } else {
        reference(process, id)
    };
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    let down = TermBuilder::new(&mut heap)
        .tuple(&[
            tag,
            reference,
            Term::atom(arinsal_term::atoms::PROCESS),
            object,
            Term::atom(arinsal_term::atoms::NOPROC),
        ])
        .map_err(|error| VmError::Unsupported(format!("DOWN tuple: {error:?}")))?;
    // Port of erts/emulator/beam/bif.c:816-823 (monitor/3, an external pid of this node:
    // ERTS_MON_TYPE_DIST_PROC origin, then erts_proc_sig_send_monitor_down(.., am_noproc)),
    // OTP-29.1.1: the origin half goes into the tree and the DOWN reaches this process as a
    // signal through its in-queue, behind a receive marker reserved before the call.
    let (origin, _target) = crate::proc_create::create_monitor_with_reference_at(
        process.heap.alloc_ix(),
        crate::natives::bif::prio_ml(
            crate::proc_create::monitor_reference(id, alias_mode, false),
            priority,
        ),
        me.into(),
        Term::NIL,
        monitor_info_for(tag, name)?,
        crate::proc_create::OriginMonitor::Distributed,
    );
    process.monitors.insert(origin);
    if priority {
        process.prio_item_added(crate::receive::PrioItemType::Monitor);
    }
    let message = Message::copy_from(down)?;
    process
        .runtime
        .scheduler()?
        .signal(
            me,
            me,
            Signal::MonitorDownMsg {
                reference: id,
                message: Box::new(message),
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
        .signal(target, me, arinsal_sched::Signal::MonitorDownHalf { half })
        .map_err(|error| VmError::Unsupported(format!("monitor: {error}")))
}

pub(crate) fn monitor_object<H: arinsal_term::HeapAlloc + ?Sized>(
    heap: &mut H,
    name: Option<&str>,
    target: Term,
) -> Result<Term, VmError> {
    let Some(name) = name else {
        return Ok(target);
    };
    let node = crate::node_tables::this_node().0.to_owned();
    TermBuilder::new(heap)
        .tuple(&[crate::atom_cache::put(name), crate::atom_cache::put(&node)])
        .map_err(|error| VmError::Unsupported(format!("monitor object: {error:?}")))
}

/// The monitored object of a local port monitor in `'DOWN'` messages and `process_info`.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (convert_to_down_message), OTP-29.1.1:
// a monitor created by name reports `{Name, node()}`, otherwise the port id.
pub(crate) fn port_monitor_object<H: arinsal_term::HeapAlloc + ?Sized>(
    heap: &mut H,
    port_id: Option<Term>,
    name: Option<Atom>,
) -> Result<Term, VmError> {
    if let Some(name) = name {
        let node = crate::node_tables::this_node().0.to_owned();
        return TermBuilder::new(heap)
            .tuple(&[Term::atom(name), crate::atom_cache::put(&node)])
            .map_err(|error| VmError::Unsupported(format!("monitor object: {error:?}")));
    }
    port_id.ok_or_else(|| VmError::Unsupported("port monitor without a port id".into()))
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
    match ctx.signal(pid, Signal::IsAlive(id)) {
        Ok(()) => {
            elevate_sig_handling_prio(process, ctx, pid, None)?;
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
        ctx.scheduler_count().max(1),
    ));
    ctx.erts_schedule_multi_misc_aux_work(move |_| {
        if refc.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) != 1 {
            return;
        }
        let Ok(message) = Message::from_owned(&reply) else {
            return;
        };
        // erts_send_sys_msg_proc(rp->common.id, rp->common.id, msg, bp).
        crate::erl_trace::send_sys_msg_proc(caller, caller, message);
    });
    Ok(reference)
}

// Port of erts/emulator/beam/erl_bif_trace.c:650
// (erts_trace_cleaner_send_trace_clean_signal_1), OTP-29.1.1.
pub(crate) fn trace_cleaner_send(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    to: Term,
) -> Result<Term, VmError> {
    let runtime = process.runtime;
    let is_cleaner = runtime.reg.whereis_proc_str("erts_trace_cleaner") == process.self_pid();
    if !is_cleaner {
        return Err(VmError::Trap(crate::exceptions::Trap::error(Term::atom(
            arinsal_term::atoms::NOTSUP,
        ))));
    }
    if let Some(pid) = Pid::from_term(to) {
        let sent = crate::process::erts_proc_sig_send_rpc_request(
            process,
            ctx,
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
    Ref = erlang:start_timer(5, self(), done),
    Until = erlang:monotonic_time(millisecond) + 20,
    busy_wait(Until),
    Cancel = erlang:cancel_timer(Ref),
    receive {timeout, Ref, done} -> {Cancel =:= false, received}
    after 100 -> timeout end.
busy_wait(Until) ->
    case erlang:monotonic_time(millisecond) >= Until of
        true -> ok;
        false -> busy_wait(Until)
    end.
"#;
        let beam = reference
            .compile_named("queued_timeout_cancel_probe", source, &[])
            .expect("compile queued-timeout cancellation probe");
        reference
            .load("queued_timeout_cancel_probe", &beam)
            .unwrap();
        let expected = reference.call("queued_timeout_cancel_probe", "run", &[]);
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
