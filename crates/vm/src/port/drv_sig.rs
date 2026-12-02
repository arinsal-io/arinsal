//! Process to port signals of loaded-driver ports: an immediate driver call on the caller's
//! thread when the port is free, otherwise a port task.
//!
//! Port of erts/emulator/beam/io.c (try_imm_drv_call, erts_schedule_proc2port_signal,
//! port_sched_op_reply, erts_port_output, erts_port_exit, erts_port_connect,
//! erts_port_link, erts_port_unlink, erts_port_control), OTP-29.1.1.

use super::*;
use arinsal_drv::port_task::{
    INVALID_CALLER, ImmFail, PT_FLG_ASYNC_NOSUSPEND, PT_FLG_NOSUSPEND, PT_FLG_WAIT_BUSY,
    PTS_FLG_BUSY_PORT, PTS_FLG_EXIT, PTS_FLG_PARALLELISM, PTS_FLGS_BUSY,
    PTS_FLGS_FORCE_SCHEDULE_OP, ProcSig, SigOp,
};
use arinsal_drv::{DriverPort, SFLGS_DEAD, SFLGS_INVALID_LOOKUP};
use arinsal_sched::RunCtx;

// Port of erts/emulator/beam/erl_port.h:362-381 (ERTS_PORT_REDS_*), OTP-29.1.1.
const CONTEXT_REDS: i32 = 4000;
const REDS_CMD_OUTPUT: i32 = CONTEXT_REDS / 100;
const REDS_EXIT: i32 = CONTEXT_REDS / 100;
const REDS_CONNECT: i32 = CONTEXT_REDS / 200;
const REDS_LINK: i32 = CONTEXT_REDS / 200;
pub(super) const REDS_UNLINK: i32 = CONTEXT_REDS / 200;
pub(super) const REDS_UNLINK_ACK: i32 = CONTEXT_REDS / 200;
const REDS_DEMONITOR: i32 = CONTEXT_REDS / 200;
const REDS_CONTROL: i32 = CONTEXT_REDS / 100;
const REDS_INFO: i32 = CONTEXT_REDS / 100;

/// `ErtsPortOpResult`.
pub(crate) enum PortOp {
    /// `ERTS_PORT_OP_DONE`.
    Done,
    /// `ERTS_PORT_OP_DROPPED`.
    Dropped,
    /// `ERTS_PORT_OP_BADARG`.
    Badarg,
    /// `ERTS_PORT_OP_BUSY`: nothing was sent.
    Busy,
    /// `ERTS_PORT_OP_BUSY_SCHEDULED`: sent, but the port is busy now.
    BusyScheduled(Option<u64>),
    /// `ERTS_PORT_OP_SCHEDULED`, with the reply reference of a synchronous operation.
    Scheduled(Option<u64>),
}

/// `ERTS_PORT_SIG_FLG_*` of an output signal.
#[derive(Clone, Copy, Default)]
pub(crate) struct OutputFlags {
    pub(crate) bang: bool,
    pub(crate) nosuspend: bool,
    pub(crate) force: bool,
}

/// A `{Ref, Result}` reply to the caller of a scheduled synchronous operation
/// (`port_sched_op_reply`).
struct Reply {
    to: Pid,
    reference: u64,
    scheduler: Arc<Scheduler<Process>>,
}

/// The reference term of a reply on the caller's heap.
pub(crate) fn reference_term(process: &mut Process, reference: u64) -> Term {
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    TermBuilder::new(&mut heap).local_ref(arinsal_sched::unique::ordinary_ref_words(reference))
}

impl Reply {
    fn new(to: Pid, scheduler: Arc<Scheduler<Process>>) -> (Self, u64) {
        let reference = arinsal_sched::unique::next_ref_id();
        (
            Reply {
                to,
                reference,
                scheduler,
            },
            reference,
        )
    }

    fn send(self, build: impl FnOnce(&mut ProcessHeap) -> Option<Term>) {
        self.send_sized(64, build);
    }

    /// `send` for a value of up to `words` heap words (a control reply is a byte list).
    fn send_sized(self, words: usize, build: impl FnOnce(&mut ProcessHeap) -> Option<Term>) {
        let mut heap = ProcessHeap::with_words(64 + words);
        let Some(value) = build(&mut heap) else {
            return;
        };
        let reference = self.reference;
        let reference = TermBuilder::new(&mut heap)
            .local_ref(arinsal_sched::unique::ordinary_ref_words(reference));
        let Ok(message) = TermBuilder::new(&mut heap).tuple(&[reference, value]) else {
            return;
        };
        if let Ok(message) = Message::copy_from(message) {
            let _ = self.scheduler.send(self.to, self.to, message);
        }
    }

    fn atom(self, name: &'static str) {
        self.send(|_| Some(crate::atom_cache::put(name)));
    }
}

fn caller_data(pid: Pid) -> u64 {
    packed_pid(pid)
}

// Port of erts/emulator/beam/io.c:1005-1055 (try_imm_drv_call and
// finalize_imm_drv_call), OTP-29.1.1.
// The caller (`c_p`) traces its own `out`/`in` around the immediate call (trace_sched).
fn trace_immediate_process(process: &mut Process, pid: Pid, name: &str) {
    if crate::trace::is_traced_fl(process, pid, crate::trace::RUNNING_PROCS) {
        crate::trace::emit_process(process, pid, crate::trace::RUNNING_PROCS, name, &[]);
    }
}

/// The data of one `command` signal: a native driver takes one flat buffer, a loaded driver the
/// pieces of `erts_ioq_iolist_to_vec` (`true` marks a reference-counted binary).
// OTP keeps the command's small I/O vector in the erts_port_output stack frame.
#[allow(clippy::large_enum_variant)]
enum CommandData {
    Flat(Vec<u8>),
    /// A native driver's vector with referenced refc binaries (`outputv`).
    Iov(arinsal_drv::CommandVector),
}

impl CommandData {
    fn size(&self) -> usize {
        match self {
            CommandData::Flat(bytes) => bytes.len(),
            CommandData::Iov(pieces) => pieces.iter().map(|piece| piece.bytes().len()).sum(),
        }
    }
}

/// Port of erts/emulator/beam/io.c:1468 (call_driver_output) and io.c:1354
/// (call_driver_outputv): the bang form checks the connected process first.
fn call_driver_output(
    handle: &PortHandle,
    drv: &DriverPort,
    bang: bool,
    caller: Option<Pid>,
    from: Pid,
    data: CommandData,
) {
    if bang && from != handle.owner_pid() {
        signal_badsig(handle, handle.id);
        return;
    }
    let size = data.size();
    let caller_data = caller.map_or(INVALID_CALLER, caller_data);
    let done = match data {
        CommandData::Flat(bytes) => drv.output_owned(bytes, caller_data),
        CommandData::Iov(pieces) => drv.outputv_owned(pieces, caller_data),
    };
    if done {
        handle.add_bytes_out(size);
    }
}

/// Queue an NIF port command as a port task, including when the port is currently idle.
// Port of erts/emulator/beam/io.c:1578-1690 (erts_port_output_async), OTP-29.1.1.
pub(crate) fn output_async(
    from: Pid,
    handle: &Arc<PortHandle>,
    drv: &DriverPort,
    data: Term,
) -> Option<()> {
    let command = if drv.driver().has_outputv() {
        let pieces = super::command_pieces(data)?;
        CommandData::Iov(pieces)
    } else {
        CommandData::Flat(super::iodata(data)?)
    };
    let size = command.size();
    let task_handle = Arc::clone(handle);
    let task_drv = drv.arc();
    let _ = drv.schedule_signal(ProcSig {
        caller: INVALID_CALLER,
        flags: 0,
        size,
        deadline: None,
        callback: Box::new(move |op| {
            if op == SigOp::Exec && task_drv.accepts_signals() {
                call_driver_output(&task_handle, &task_drv, false, None, from, command);
            }
            REDS_CMD_OUTPUT
        }),
    });
    Some(())
}

/// Port of erts/emulator/beam/io.c:1715 (erts_port_output). `want_ref` is a synchronous
/// `port_command` (`refp`); bang sends are asynchronous.
#[allow(clippy::too_many_arguments)]
pub(crate) fn output(
    process: &mut Process,
    ctx: Option<&mut RunCtx<'_, crate::Process>>,
    caller: Pid,
    handle: &Arc<PortHandle>,
    drv: &DriverPort,
    from: Pid,
    data: Term,
    flags: OutputFlags,
    want_ref: bool,
) -> PortOp {
    let asynchronous = !want_ref;
    let busy_flgs = if flags.force { 0 } else { PTS_FLGS_BUSY };
    let mut invalid_flags = busy_flgs;
    if !want_ref {
        invalid_flags |= PTS_FLG_PARALLELISM;
    }
    let sched_flags = drv.sched_flags();
    if sched_flags & (busy_flgs | PTS_FLG_EXIT) != 0 {
        return if sched_flags & PTS_FLG_EXIT != 0 {
            PortOp::Dropped
        } else {
            PortOp::Busy
        };
    }
    let async_nosuspend = asynchronous && flags.nosuspend && !flags.force;
    let try_call = sched_flags & (invalid_flags | PTS_FLGS_FORCE_SCHEDULE_OP) == 0;
    // Port of erts/emulator/beam/io.c:1778 (erts_port_output): a driver with outputv receives
    // the ErlIOVec, any other driver the flattened buffer.
    let command = if drv.driver().has_outputv() {
        command_pieces(data).map(CommandData::Iov)
    } else {
        super::iodata(data).map(CommandData::Flat)
    };
    let Some(command) = command else {
        // io.c:2160 bad_value: bad_port_signal with ERTS_PORT_SIG_FLG_BAD_OUTPUT;
        // badsig_received logs the bad value and, for a bang operation, signals badsig.
        let runtime = process.runtime;
        crate::utils::send_error_to_logger_nogl(
            runtime,
            process.self_pid(),
            &format!("Bad value on output port '{}'\n", handle.port_name()),
        );
        if flags.bang {
            signal_badsig(handle, handle.id);
            return PortOp::Dropped;
        }
        return PortOp::Badarg;
    };
    // erl_trace.c trace_port_receive for `command` (io.c:1503, call_driver_output).
    if crate::trace::is_port_handle_traced_fl(handle, crate::trace::RECEIVE) {
        let views = match &command {
            CommandData::Flat(bytes) => vec![arinsal_drv::IoPiece::Copied(bytes)],
            CommandData::Iov(pieces) => command_views(pieces),
        };
        let segments = match &command {
            CommandData::Iov(pieces) => drv.outputv_trace_segments(pieces),
            CommandData::Flat(_) => None,
        };
        let tracer = if flags.bang { from } else { caller };
        trace_command_received(process, tracer, handle.id, &views, segments);
    }
    if try_call {
        let reductions_left = u32::try_from(process.heap.abi.fcalls.max(0)).unwrap_or(0);
        match drv.try_imm_call(
            SFLGS_INVALID_LOOKUP,
            invalid_flags,
            asynchronous,
            "command",
            reductions_left,
        ) {
            Ok(imm) => {
                // Port of erts/emulator/beam/io.c:1005-1055 (try_imm_drv_call and
                // finalize_imm_drv_call), OTP-29.1.1.
                trace_immediate_process(process, caller, "out");
                call_driver_output(handle, drv, flags.bang, Some(caller), from, command);
                let reductions_used = imm.reductions_used();
                drop(imm);
                trace_immediate_process(process, caller, "in");
                // BUMP_REDS on FCALLS; the slice folds it (`fold_fcalls`).
                process.heap.abi.fcalls = process
                    .heap
                    .abi
                    .fcalls
                    .saturating_sub(i32::try_from(reductions_used).unwrap_or(i32::MAX));
                return PortOp::Done;
            }
            Err(ImmFail::InvalidPort) => return PortOp::Dropped,
            Err(ImmFail::InvalidSchedFlags(sched_flags))
                if async_nosuspend && sched_flags & (busy_flgs | PTS_FLG_EXIT) != 0 =>
            {
                return if sched_flags & PTS_FLG_EXIT != 0 {
                    PortOp::Dropped
                } else {
                    PortOp::Busy
                };
            }
            Err(_) => {}
        }
    }
    let mut task_flags = PT_FLG_WAIT_BUSY;
    if flags.force || flags.nosuspend {
        task_flags = 0;
        if flags.force {
        } else if async_nosuspend {
            task_flags = PT_FLG_WAIT_BUSY | PT_FLG_ASYNC_NOSUSPEND;
        } else {
            task_flags = PT_FLG_NOSUSPEND;
        }
    }
    let Ok(scheduler) = process.runtime.scheduler_arc() else {
        return PortOp::Dropped;
    };
    let (reply, reference) = if want_ref {
        let (reply, reference) = Reply::new(caller, scheduler);
        (Some(reply), Some(reference))
    } else {
        (None, None)
    };
    // Port of erts/emulator/beam/io.c:1203 (erts_schedule_proc2port_signal): the caller moves its
    // save pointer before the signal is scheduled, so the reply cannot be queued before it.
    if let Some(ctx) = ctx.filter(|_| want_ref) {
        set_save_end(process, ctx);
    }
    let size = command.size();
    let task_handle = Arc::clone(handle);
    let task_drv = drv.arc();
    let bang = flags.bang;
    let callback = Box::new(move |op: SigOp| {
        // Port of erts/emulator/beam/io.c:1531 (port_sig_output), OTP-29.1.1.
        let result = match op {
            SigOp::Exec if task_drv.accepts_signals() => {
                call_driver_output(&task_handle, &task_drv, bang, Some(caller), from, command);
                "true"
            }
            SigOp::AbortNosuspend => "false",
            SigOp::Exec | SigOp::Abort | SigOp::AbortClosed => "badarg",
        };
        if let Some(reply) = reply {
            reply.atom(result);
        }
        REDS_CMD_OUTPUT
    });
    let Some(task) = drv.schedule_signal(ProcSig {
        caller: caller_data(caller),
        flags: task_flags,
        size,
        deadline: None,
        callback,
    }) else {
        return PortOp::Scheduled(reference);
    };
    if !flags.force {
        let sched_flags = drv.sched_flags();
        if sched_flags & PTS_FLG_BUSY_PORT != 0 {
            if !async_nosuspend {
                return PortOp::BusyScheduled(reference);
            }
            if drv.abort_task(&task) {
                return PortOp::Busy;
            }
        }
    }
    PortOp::Scheduled(reference)
}

/// Queue `op` as a port task (`erts_schedule_proc2port_signal`).
fn schedule(drv: &DriverPort, caller: Pid, op: impl FnOnce(SigOp) -> i32 + Send + 'static) {
    let _ = drv.schedule_signal(ProcSig {
        caller: caller_data(caller),
        flags: 0,
        size: 0,
        deadline: None,
        callback: Box::new(op),
    });
}

/// Run `op` now when the port is free (`try_imm_drv_call`), else as a port task whose
/// callback gets the abort reason. `Err` is `ERTS_PORT_OP_DROPPED`/`BADARG`.
fn imm_or_schedule(
    drv: &DriverPort,
    caller: Pid,
    asynchronous: bool,
    where_: &'static str,
    op: impl FnOnce(SigOp) -> i32 + Send + 'static,
) -> Result<bool, ()> {
    match drv.try_imm_call(
        SFLGS_INVALID_LOOKUP,
        0,
        asynchronous,
        where_,
        (CONTEXT_REDS / 10) as u32,
    ) {
        Ok(imm) => {
            op(SigOp::Exec);
            drop(imm);
            Ok(true)
        }
        Err(ImmFail::InvalidPort) => Err(()),
        Err(_) => {
            schedule(drv, caller, op);
            Ok(false)
        }
    }
}

/// Port of erts/emulator/beam/io.c:4268 (erts_port_control) for a loaded driver:
/// the reply term, or a reference the caller waits on.
pub(crate) fn control(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    caller: Pid,
    drv: &DriverPort,
    op: u32,
    bytes: smallvec::SmallVec<[u8; 256]>,
) -> Result<Term, VmError> {
    let runtime = process.runtime;
    let sched_flags = drv.sched_flags();
    if sched_flags & PTS_FLGS_FORCE_SCHEDULE_OP == 0 {
        match drv.try_imm_call(
            SFLGS_INVALID_LOOKUP,
            0,
            false,
            "control",
            (CONTEXT_REDS / 10) as u32,
        ) {
            Ok(imm) => {
                let reply = call_driver_control(runtime, drv, caller, op, &bytes);
                drop(imm);
                let Some(reply) = reply else {
                    return Ok(Term::atom(arinsal_term::atoms::BADARG));
                };
                let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
                return control_term(&mut heap, reply).map_err(|_| badarg());
            }
            Err(ImmFail::InvalidPort) => return Ok(Term::atom(arinsal_term::atoms::BADARG)),
            Err(_) => {}
        }
    }
    let (reply, reference) = Reply::new(caller, runtime.scheduler_arc()?);
    // Port of erts/emulator/beam/io.c:1203 (erts_schedule_proc2port_signal), OTP-29.1.1.
    set_save_end(process, ctx);
    let task_drv = drv.arc();
    let _ = drv.schedule_signal(ProcSig {
        caller: caller_data(caller),
        flags: 0,
        size: 0,
        deadline: None,
        callback: Box::new(move |sig: SigOp| {
            // Port of erts/emulator/beam/io.c:4160 (port_sig_control), OTP-29.1.1.
            let result = match sig {
                SigOp::Exec if task_drv.accepts_signals() => {
                    call_driver_control(runtime, &task_drv, caller, op, &bytes)
                }
                _ => None,
            };
            // A list reply takes two words per byte, a binary its bytes.
            let words = match &result {
                Some(arinsal_drv::ControlReply::List(bytes)) => bytes.len() * 2,
                Some(arinsal_drv::ControlReply::Binary(bytes)) => bytes.len() / 8 + 8,
                _ => 0,
            };
            reply.send_sized(words, |heap| match result {
                Some(result) => control_term(heap, result).ok(),
                None => Some(Term::atom(arinsal_term::atoms::BADARG)),
            });
            REDS_CONTROL
        }),
    });
    Ok(reference_term(process, reference))
}

/// Port of erts/emulator/beam/io.c:4018 (call_driver_control) with its receive trace,
/// the `{Port, {control, Reply}}` send trace and long_schedule accounting.
fn call_driver_control(
    runtime: &'static crate::process::Runtime,
    drv: &DriverPort,
    caller: Pid,
    op: u32,
    bytes: &[u8],
) -> Option<arinsal_drv::ControlReply> {
    let id = drv.id();
    trace_port_receive_indexed_rt(runtime, caller, id, "control", op, bytes);
    let started = std::time::Instant::now();
    let reply = drv.control(op, bytes, caller_data(caller));
    crate::natives::erts_debug::after_port_task(
        runtime,
        id,
        caller,
        "proc_sig",
        started.elapsed().as_nanos() as u64,
    );
    let reply = reply?;
    if let Some(handle) = runtime.ports.get(id)
        && crate::trace::is_port_handle_traced_fl(&handle, crate::trace::SEND)
    {
        let response = match &reply {
            arinsal_drv::ControlReply::Nil => &[][..],
            arinsal_drv::ControlReply::Binary(bytes) | arinsal_drv::ControlReply::List(bytes) => {
                bytes.as_slice()
            }
        };
        let mut trace_heap = VecHeap::new();
        if let Ok(binary) = TermBuilder::new(&mut trace_heap).binary(response)
            && let Ok(control) = TermBuilder::new(&mut trace_heap)
                .tuple(&[Term::atom(arinsal_term::atoms::CONTROL), binary])
            && let Ok(message) = TermBuilder::new(&mut trace_heap).tuple(&[id, control])
        {
            trace_port_send(&handle.scheduler, &handle, caller, message);
        }
    }
    Some(reply)
}

fn control_term<H: arinsal_term::HeapAlloc + ?Sized>(
    heap: &mut H,
    reply: arinsal_drv::ControlReply,
) -> Result<Term, arinsal_term::TermError> {
    let mut builder = TermBuilder::new(heap);
    match reply {
        arinsal_drv::ControlReply::Nil => Ok(Term::NIL),
        arinsal_drv::ControlReply::Binary(bytes) => builder.binary(&bytes),
        arinsal_drv::ControlReply::List(bytes) => builder.bytes_to_list(&bytes),
    }
}

// Port of erts/emulator/beam/io.c:4872 (erts_port_info) and :4826 (port_sig_info), OTP-29.1.1.
pub(super) fn info(
    process: &mut Process,
    ctx: &mut RunCtx<'_, Process>,
    handle: &Arc<PortHandle>,
    item: Option<Term>,
) -> Result<Term, VmError> {
    let drv = handle
        .drv_port_state()
        .expect("info signal to a driver port");
    let reductions_left = process.heap.abi.fcalls.max(0) as u32;
    match drv.try_imm_call(SFLGS_INVALID_LOOKUP, 0, false, "info", reductions_left) {
        Ok(_imm) => {
            let heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
            let result = make_port_info_term(heap, handle, item);
            process.heap.abi.fcalls = process.heap.abi.fcalls.saturating_sub(REDS_INFO);
            return result;
        }
        Err(ImmFail::InvalidPort) => return Ok(Term::atom(arinsal_term::atoms::UNDEFINED)),
        Err(_) => {}
    }
    let caller = ctx.pid();
    let (reply, reference) = Reply::new(caller, process.runtime.scheduler_arc()?);
    set_save_end(process, ctx);
    let handle = Arc::clone(handle);
    schedule(drv, caller, move |op| {
        if op == SigOp::Exec {
            reply.send(|heap| {
                Some(
                    make_port_info_term(heap, &handle, item)
                        .unwrap_or(Term::atom(arinsal_term::atoms::BADARG)),
                )
            });
        } else {
            reply.atom("undefined");
        }
        REDS_INFO
    });
    Ok(reference_term(process, reference))
}

/// Port of erts/emulator/beam/io.c:2164 (call_deliver_port_exit) for `port_close/1`,
/// `Port ! {Pid, close}` and `exit(Port, Reason)`: terminate the port with links and
/// monitors notified. `bang` checks the connected process.
fn deliver_exit(
    handle: &PortHandle,
    bang: bool,
    from: Pid,
    reason: Term,
    broken_link: bool,
    trace_close: bool,
) -> bool {
    let id = handle.id;
    if !handle.is_alive() {
        return false;
    }
    if bang && from != handle.owner_pid() {
        signal_badsig(handle, id);
        return true;
    }
    if broken_link && handle.links.lock().remove(from.into()).is_none() {
        return false;
    }
    if trace_close {
        trace_close_receive(handle.runtime, id, from);
    }
    // io.c:3841 (erts_deliver_port_exit): links and monitors first, then
    // terminate_port runs `stop`, whose output still reaches the connected process.
    erts_deliver_port_exit(handle, from, reason, bang, broken_link)
}

/// `trace_port_receive(prt, from, am_close)` (io.c:2196).
fn trace_close_receive(runtime: &crate::process::Runtime, id: Term, from: Pid) {
    let Some(caller) = from.to_term() else {
        return;
    };
    let mut heap = VecHeap::new();
    if let Ok(event) =
        TermBuilder::new(&mut heap).tuple(&[caller, Term::atom(arinsal_term::atoms::CLOSE)])
    {
        crate::trace::emit_port_event(runtime, id, crate::trace::RECEIVE, "receive", &[event]);
    }
}

/// Port of erts/emulator/beam/io.c:2241 (erts_port_exit) for a loaded driver.
/// `want_ref` is `port_close/1`: its result goes to the returned reference id when
/// scheduled. `Err` is `badarg`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn exit(
    process: &mut Process,
    ctx: Option<&mut RunCtx<'_, crate::Process>>,
    caller: Pid,
    handle: &Arc<PortHandle>,
    drv: &DriverPort,
    bang: bool,
    from: Pid,
    reason: OwnedTerm,
    want_ref: bool,
) -> Result<Option<u64>, VmError> {
    let runtime = process.runtime;
    // port_close/1 traces `receive {Caller, close}` when the signal executes
    // (io.c:2196 call_deliver_port_exit).
    let trace_close = want_ref;
    match drv.try_imm_call(
        SFLGS_INVALID_LOOKUP,
        0,
        !want_ref,
        "close",
        (CONTEXT_REDS / 10) as u32,
    ) {
        Ok(imm) => {
            let mut heap = ProcessHeap::with_words(64);
            let reason = from_owned(&reason, &mut heap)
                .unwrap_or_else(|_| Term::atom(arinsal_term::atoms::NORMAL));
            let done = deliver_exit(handle, bang, from, reason, false, trace_close);
            drop(imm);
            return if done { Ok(None) } else { Err(badarg()) };
        }
        Err(ImmFail::InvalidPort) => return Err(badarg()),
        Err(_) => {}
    }
    if want_ref && ctx.is_none() {
        // The light BIF declines: nothing was done yet, the executor schedules the signal.
        return Err(VmError::Unsupported(
            "close needs the scheduler context".into(),
        ));
    }
    let (reply, reference) = if want_ref {
        let (reply, reference) = Reply::new(caller, runtime.scheduler_arc()?);
        (Some(reply), Some(reference))
    } else {
        (None, None)
    };
    // Port of erts/emulator/beam/io.c:1203 (erts_schedule_proc2port_signal), OTP-29.1.1.
    if let Some(ctx) = ctx.filter(|_| want_ref) {
        set_save_end(process, ctx);
    }
    let task_handle = Arc::clone(handle);
    schedule(drv, caller, move |op| {
        // Port of erts/emulator/beam/io.c:2212 (port_sig_exit), OTP-29.1.1.
        let mut heap = ProcessHeap::with_words(64);
        let reason = from_owned(&reason, &mut heap)
            .unwrap_or_else(|_| Term::atom(arinsal_term::atoms::NORMAL));
        let ok =
            op == SigOp::Exec && deliver_exit(&task_handle, bang, from, reason, false, trace_close);
        if let Some(reply) = reply {
            reply.atom(if ok { "true" } else { "badarg" });
        }
        REDS_EXIT
    });
    Ok(reference)
}

/// Deliver the system's halt exit to a loaded driver, scheduling the callback if busy.
///
/// Port of erts/emulator/beam/erl_process.c:2570-2576 and io.c:2164-2198, OTP-29.1.1.
pub(crate) fn exit_for_halt(handle: Arc<PortHandle>, from: Pid, reason: OwnedTerm) {
    let Some(drv) = handle.drv_port() else {
        return;
    };
    match drv.try_imm_call(SFLGS_INVALID_LOOKUP, 0, true, "close", REDS_EXIT as u32) {
        Ok(imm) => {
            let mut heap = ProcessHeap::with_words(64);
            let reason = from_owned(&reason, &mut heap)
                .unwrap_or_else(|_| Term::atom(arinsal_term::atoms::KILLED));
            deliver_exit(&handle, false, from, reason, false, false);
            drop(imm);
        }
        Err(ImmFail::InvalidPort) => {}
        Err(_) => {
            schedule(&drv, from, move |op| {
                if op == SigOp::Exec {
                    let mut heap = ProcessHeap::with_words(64);
                    let reason = from_owned(&reason, &mut heap)
                        .unwrap_or_else(|_| Term::atom(arinsal_term::atoms::KILLED));
                    deliver_exit(&handle, false, from, reason, false, false);
                }
                REDS_EXIT
            });
        }
    }
}

/// Queue the forced port exit used when a process exits while linked to a driver port.
/// Port of erts/emulator/beam/erl_process.c:14068 (`erts_proc_exit_handle_link`) and
/// erts/emulator/beam/io.c:2212 (`port_sig_exit`), OTP-29.1.1.
pub(crate) fn exit_for_process_termination(handle: Arc<PortHandle>, from: Pid, reason: OwnedTerm) {
    let Some(drv) = handle.drv_port() else {
        return;
    };
    schedule(&drv, from, move |op| {
        if op == SigOp::Exec {
            // Port of erts/emulator/beam/io.c:2187 (`call_deliver_port_exit`),
            // OTP-29.1.1: the forced exit breaks the exiting process's port link.
            let mut heap = ProcessHeap::with_words(64);
            let reason = from_owned(&reason, &mut heap)
                .unwrap_or_else(|_| Term::atom(arinsal_term::atoms::NORMAL));
            deliver_exit(&handle, false, from, reason, true, false);
        }
        REDS_EXIT
    });
}

/// Port of erts/emulator/beam/io.c:2434 (erts_port_connect) for `Port ! {From, {connect,
/// Pid}}` on a loaded driver.
pub(crate) fn connect(
    process: &Process,
    caller: Pid,
    handle: &Arc<PortHandle>,
    drv: &DriverPort,
    from: Pid,
    pid: Pid,
) {
    let runtime = process.runtime;
    let task_handle = Arc::clone(handle);
    let _ = imm_or_schedule(drv, caller, true, "connect", move |op| {
        // Port of erts/emulator/beam/io.c:2366 (port_sig_connect), OTP-29.1.1.
        if op != SigOp::Exec || !task_handle.is_alive() {
            return REDS_CONNECT;
        }
        let handle = &task_handle;
        if from != handle.owner_pid() {
            signal_badsig(handle, handle.id);
            return REDS_CONNECT;
        }
        let Ok(scheduler) = runtime.scheduler() else {
            return REDS_CONNECT;
        };
        if !scheduler.lookup(pid) {
            signal_badsig(handle, handle.id);
            return REDS_CONNECT;
        }
        // io.c set_port_connected (bang_op): the new owner is connected, not linked.
        handle.owner.set(pid);
        connected_message(scheduler, from, handle.id, handle, true);
        REDS_CONNECT
    });
}

/// Port of erts/emulator/beam/io.c (erts_port_link), OTP-29.1.1.
/// Returns `false` when the port is gone (`ERTS_PORT_OP_BADARG`).
pub(crate) fn link(
    runtime: &'static crate::process::Runtime,
    handle: &Arc<PortHandle>,
    drv: &DriverPort,
    pid: Pid,
) -> bool {
    let task_runtime = runtime;
    let task_handle = Arc::clone(handle);
    imm_or_schedule(drv, pid, true, "link", move |op| {
        let handle = &task_handle;
        // Port of erts/emulator/beam/io.c (port_sig_link), OTP-29.1.1.
        if op == SigOp::Exec && handle.is_alive() {
            let _ = handle
                .links
                .lock()
                .lookup_insert(crate::proc_create::port_peer_link(pid));
            trace_link(task_runtime, handle.id, pid, "getting_linked");
        } else {
            let node = Message::link_exit_signal(
                handle.id,
                handle.id,
                Term::atom(arinsal_term::atoms::NOPROC),
                None,
                None,
            );
            handle.scheduler.proc_queue_signal(handle.id, pid, node);
        }
        REDS_LINK
    })
    .is_ok()
}

/// Execute or schedule a process-to-port unlink with ownership of the operation.
// Port of erts/emulator/beam/io.c (erts_port_unlink, port_sig_unlink), OTP-29.1.1.
pub(super) fn unlink(
    process: &mut Process,
    handle: &Arc<PortHandle>,
    drv: &DriverPort,
    operation: UnlinkOp,
) {
    let reductions_left = process.heap.abi.fcalls.max(0) as u32;
    match drv.try_imm_call(SFLGS_DEAD, 0, true, "unlink", reductions_left) {
        Ok(imm) => {
            port_unlink(handle, operation);
            drop(imm);
            crate::natives::bif::bump_reds(&mut process.heap.abi.fcalls, &process.psd, REDS_UNLINK);
        }
        Err(ImmFail::InvalidPort) => send_unlink_ack(handle, operation),
        Err(_) => {
            let (caller, _) = operation.fields();
            let handle = Arc::clone(handle);
            schedule(drv, Pid::from_internal(caller), move |op| {
                if op == SigOp::Exec {
                    port_unlink(&handle, operation);
                } else {
                    send_unlink_ack(&handle, operation);
                }
                REDS_UNLINK
            });
        }
    }
}

/// Complete a port-originated unlink, immediately or from the port task queue.
// Port of erts/emulator/beam/io.c (erts_port_unlink_ack, port_sig_unlink_ack), OTP-29.1.1.
pub(super) fn unlink_ack(
    psd: &std::sync::atomic::AtomicPtr<crate::proc_create::raw::ErtsPSD>,
    fcalls: &mut i32,
    handle: &Arc<PortHandle>,
    drv: &DriverPort,
    operation: UnlinkOp,
) {
    let reductions_left = (*fcalls).max(0) as u32;
    match drv.try_imm_call(SFLGS_DEAD, 0, true, "unlink", reductions_left) {
        Ok(imm) => {
            port_unlink_ack(handle, operation);
            drop(imm);
            crate::natives::bif::bump_reds(fcalls, psd, REDS_UNLINK_ACK);
        }
        Err(ImmFail::InvalidPort) => drop(operation),
        Err(_) => {
            let (caller, _) = operation.fields();
            let handle = Arc::clone(handle);
            schedule(drv, Pid::from_internal(caller), move |op| {
                if op == SigOp::Exec {
                    port_unlink_ack(&handle, operation);
                }
                REDS_UNLINK_ACK
            });
        }
    }
}

/// Port of erts/emulator/beam/io.c:2850 (`erts_port_demonitor`) and :2836
/// (`port_sig_demonitor`), OTP-29.1.1. The origin monitor is already gone; this
/// deletes the target half on the port, or drops it when the signal is aborted.
pub(crate) fn demonitor(
    handle: &Arc<PortHandle>,
    drv: &DriverPort,
    caller: Pid,
    origin: crate::proc_create::ProcessMonitor,
) {
    if demonitor_now(handle, drv, &origin) {
        return;
    }
    let task_handle = Arc::clone(handle);
    schedule(drv, caller, move |op| {
        if op == SigOp::Exec {
            let _ = task_handle.lt_monitors.lock().remove_target_of(&origin);
        }
        REDS_DEMONITOR
    });
}

/// `erts_port_demonitor` when the port is free (`try_imm_drv_call`): `false` when the signal
/// has to be scheduled as a port task.
pub(crate) fn demonitor_now(
    handle: &PortHandle,
    drv: &DriverPort,
    origin: &crate::proc_create::ProcessMonitor,
) -> bool {
    match drv.try_imm_call(
        SFLGS_INVALID_LOOKUP,
        0,
        true,
        "demonitor",
        (CONTEXT_REDS / 10) as u32,
    ) {
        Ok(imm) => {
            let _ = handle.lt_monitors.lock().remove_target_of(origin);
            drop(imm);
            true
        }
        Err(ImmFail::InvalidPort) => true,
        Err(_) => false,
    }
}

/// `trace_port(prt, am_getting_linked | am_getting_unlinked, Pid, F_TRACE_PORTS)`.
fn trace_link(runtime: &crate::process::Runtime, id: Term, pid: Pid, what: &str) {
    if let Some(pid_term) = pid.to_term() {
        crate::trace::emit_port_event(runtime, id, crate::trace::PORTS, what, &[pid_term]);
    }
}
