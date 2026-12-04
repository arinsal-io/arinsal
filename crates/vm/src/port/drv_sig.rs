//! Process to port signals of loaded-driver ports: an immediate driver call on the caller's
//! thread when the port is free, otherwise a port task.
//!
//! Port of erts/emulator/beam/io.c (try_imm_drv_call, erts_schedule_proc2port_signal,
//! port_sched_op_reply, erts_port_output, erts_port_exit, erts_port_connect,
//! erts_port_link, erts_port_unlink, erts_port_control), OTP-29.1.1.

use super::*;
use crate::drv::port_task::{
    ErtsPortTaskHandle, INVALID_CALLER, ImmFail, PT_FLG_ASYNC_NOSUSPEND, PT_FLG_NOSUSPEND,
    PT_FLG_WAIT_BUSY, PTS_FLG_BUSY_PORT, PTS_FLG_EXIT, PTS_FLG_PARALLELISM, PTS_FLGS_BUSY,
    PTS_FLGS_FORCE_SCHEDULE_OP, ScheduledOutputv, SigCallback, SigOp,
    erts_port_task_tmp_handle_detach,
};
use crate::drv::{ControlReply, Port, SFLGS_DEAD, SFLGS_INVALID_LOOKUP};
use crate::natives::external_dec::{erts_decode_ext, erts_decode_ext_size};
use arinsal_sched::ProcRef;
use arinsal_term::{Atom, HeapReservation, atoms, message::NodeFragment};
use std::cell::Cell;

// Port of erts/emulator/beam/erl_port.h:362-381 (ERTS_PORT_REDS_*), OTP-29.1.1.
const CONTEXT_REDS: i32 = 4000;
const REDS_CMD_OUTPUT: i32 = CONTEXT_REDS / 100;
const REDS_EXIT: i32 = CONTEXT_REDS / 100;
const REDS_CONNECT: i32 = CONTEXT_REDS / 200;
const REDS_BADSIG: i32 = CONTEXT_REDS / 200;
const REDS_LINK: i32 = CONTEXT_REDS / 200;
pub(super) const REDS_UNLINK: i32 = CONTEXT_REDS / 200;
pub(super) const REDS_UNLINK_ACK: i32 = CONTEXT_REDS / 200;
const REDS_DEMONITOR: i32 = CONTEXT_REDS / 200;
const REDS_MONITOR: i32 = CONTEXT_REDS / 200;
const REDS_CONTROL: i32 = CONTEXT_REDS / 100;
const REDS_CALL: i32 = CONTEXT_REDS / 50;
const REDS_INFO: i32 = CONTEXT_REDS / 100;
// io.c (ERTS_QUEUE_PORT_SCHED_OP_REPLY_SIZE): an ordinary reference and a two-tuple.
const REPLY_WORDS: usize = 6;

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

// Port of erts/emulator/beam/erl_port.h (ERTS_P2P_SIG_DATA_FLG_*), OTP-29.1.1.
const SIG_BANG: u32 = 1 << 4;
const SIG_REPLY: u32 = 1 << 5;
const SIG_BAD_OUTPUT: u32 = 1 << 8;
const SIG_BROKEN_LINK: u32 = 1 << 9;

/// `ErtsProc2PortSigData`, stored inline in the scheduled port task.
// Port of erts/emulator/beam/erl_port.h (ErtsProc2PortSigData_), OTP-29.1.1.
pub(crate) struct ProcSigData {
    flags: u32,
    pub(crate) caller: u64,
    reference: u64,
    pub(crate) payload: ProcSigPayload,
}

/// The operation-specific union of `ErtsProc2PortSigData`. The owner of the task state
/// consumes driver buffers and signal objects even when the operation aborts.
pub(crate) enum ProcSigPayload {
    Badsig,
    Output {
        from: Pid,
        size: usize,
        bytes: Cell<Vec<u8>>,
    },
    Outputv {
        from: Pid,
        size: usize,
        vector: ScheduledOutputv,
    },
    Connect {
        from: Pid,
        connected: Option<Pid>,
    },
    Exit {
        from: Pid,
        reason: Term,
        fragment: Cell<Option<NodeFragment>>,
    },
    Control {
        command: u32,
        bytes: Cell<Vec<u8>>,
    },
    Call {
        command: u32,
        bytes: Cell<Vec<u8>>,
    },
    Info {
        item: Option<Term>,
    },
    Link {
        port_id: Term,
        link: Cell<Option<crate::monitor_link::Link>>,
    },
    Unlink {
        port_id: Term,
        operation: Cell<Option<UnlinkOp>>,
    },
    UnlinkAck {
        operation: Cell<Option<UnlinkOp>>,
    },
    Monitor {
        port_id: Term,
        target: Cell<Option<crate::proc_create::ProcessMonitor>>,
    },
    Demonitor {
        origin: Cell<Option<crate::proc_create::ProcessMonitor>>,
    },
}

impl ProcSigData {
    fn new(caller: u64, flags: u32, reference: Option<u64>, payload: ProcSigPayload) -> Self {
        Self {
            flags: flags | if reference.is_some() { SIG_REPLY } else { 0 },
            caller,
            reference: reference.unwrap_or_default(),
            payload,
        }
    }

    /// `erts_proc2port_sig_command_data_size` reads only immutable queue metadata.
    // Port of erts/emulator/beam/erl_port.h (erts_proc2port_sig_command_data_size), OTP-29.1.1.
    pub(crate) fn command_data_size(&self) -> usize {
        match self.payload {
            ProcSigPayload::Output { size, .. } | ProcSigPayload::Outputv { size, .. } => size,
            _ => 0,
        }
    }

    fn reply_atom(&self, port: Option<&Port>, atom: Atom) {
        if self.flags & SIG_REPLY != 0 && self.caller != INVALID_CALLER {
            let (scheduler, from) = port_reply_source(port);
            port_sched_op_reply(
                scheduler,
                Pid::from_data(self.caller),
                from,
                self.reference,
                Term::atom(atom),
            );
        }
    }
}

/// The reference term of a reply on the caller's heap.
pub(crate) fn reference_term(process: &mut Process, reference: u64) -> Term {
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    TermBuilder::new(&mut heap).local_ref(arinsal_sched::unique::ordinary_ref_words(reference))
}

// Port of erts/emulator/beam/io.c (port_sched_op_reply), OTP-29.1.1.
fn port_reply_source(port: Option<&Port>) -> (&'static Scheduler<Process>, Term) {
    if let Some(port) = port {
        (port.scheduler(), port.id())
    } else {
        (port_signal_scheduler(), Term::atom(atoms::UNDEFINED))
    }
}

fn port_signal_scheduler() -> &'static Scheduler<Process> {
    crate::erl_init::erts_runtime()
        .expect("port signals run after runtime startup")
        .scheduler()
        .expect("port signals run after scheduler startup")
}

// Port of erts/emulator/beam/io.c:1132 (port_sched_op_reply), OTP-29.1.1.
pub(super) fn port_sched_op_reply(
    scheduler: &Scheduler<Process>,
    to: Pid,
    from: Term,
    reference: u64,
    value: Term,
) {
    scheduler.with_proc_lookup_raw(to, |receiver| {
        let words = if value.is_immed() {
            0
        } else {
            arinsal_term::size_object(value)
        };
        queue_port_sched_op_reply(scheduler, receiver, from, reference, words, |heap| {
            if value.is_immed() {
                Some(value)
            } else {
                Some(arinsal_term::copy_struct(value, heap, words).expect("sized reply term"))
            }
        });
    });
}

// Port of erts/emulator/beam/io.c:1109 (queue_port_sched_op_reply), OTP-29.1.1.
fn queue_port_sched_op_reply(
    scheduler: &Scheduler<Process>,
    receiver: &ProcRef<Process>,
    from: Term,
    reference: u64,
    words: usize,
    build: impl FnOnce(&mut MessageHeapBuilder<'_>) -> Option<Term>,
) -> bool {
    Message::factory_message_create(
        Some(receiver),
        from,
        REPLY_WORDS + words,
        |heap| build(heap).map(|value| wrap_port_reply(heap, reference, value)),
        |node, locks| {
            let _ = scheduler.erts_queue_message(receiver, locks, node);
        },
    )
}

// Port of erts/emulator/beam/io.c:1109 (queue_port_sched_op_reply), OTP-29.1.1.
fn wrap_port_reply(heap: &mut MessageHeapBuilder<'_>, reference: u64, value: Term) -> Term {
    let mut builder = TermBuilder::new(heap);
    let reference = builder.local_ref(arinsal_sched::unique::ordinary_ref_words(reference));
    builder.tuple2(reference, value)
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
    Iov(crate::drv::CommandVector),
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
    handle: &Port,
    drv: &Port,
    bang: bool,
    caller: Option<Pid>,
    from: Pid,
    data: CommandData,
) {
    if bang && from != handle.owner_pid() {
        signal_badsig(handle, handle.id());
        return;
    }
    // io.c:1506 and :1379: trace_port_receive under prt->lock, before the driver callback.
    if crate::trace::is_port_handle_traced_fl(handle, crate::trace::RECEIVE) {
        let views = match &data {
            CommandData::Flat(bytes) => vec![crate::drv::IoPiece::Copied(bytes)],
            CommandData::Iov(pieces) => command_views(pieces),
        };
        let segments = match &data {
            CommandData::Iov(pieces) => drv.outputv_trace_segments(pieces),
            CommandData::Flat(_) => None,
        };
        let tracer = if bang { from } else { caller.unwrap_or(from) };
        trace_command_received(handle.runtime(), tracer, handle.id(), &views, segments);
    }
    let caller_data = caller.map_or(INVALID_CALLER, caller_data);
    match data {
        CommandData::Flat(bytes) => {
            drv.output_owned(bytes, caller_data);
        }
        CommandData::Iov(pieces) => {
            drv.outputv_owned(pieces, caller_data);
        }
    }
}

/// Queue an NIF port command as a port task, including when the port is currently idle.
// Port of erts/emulator/beam/io.c:1578-1690 (erts_port_output_async), OTP-29.1.1.
pub(crate) fn output_async(from: Pid, drv: &Port, data: Term) -> Option<()> {
    let command = if drv.driver().has_outputv() {
        let pieces = super::command_pieces(data)?;
        CommandData::Iov(pieces)
    } else {
        CommandData::Flat(super::iodata(data)?)
    };
    schedule_output(drv, INVALID_CALLER, from, command, 0, None, 0, None);
    Some(())
}

// Port of erts/emulator/beam/io.c (erts_port_output, erts_port_output_async), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn schedule_output(
    port: &Port,
    caller: u64,
    from: Pid,
    command: CommandData,
    flags: u32,
    reference: Option<u64>,
    task_flags: u32,
    handle: Option<&ErtsPortTaskHandle>,
) {
    let size = command.size();
    match command {
        CommandData::Flat(bytes) => {
            let payload = ProcSigPayload::Output {
                from,
                size,
                bytes: Cell::new(bytes),
            };
            port.schedule_signal(
                ProcSigData::new(caller, flags, reference, payload),
                port_sig_output,
                task_flags,
                handle,
            );
        }
        CommandData::Iov(pieces) => {
            let payload = ProcSigPayload::Outputv {
                from,
                size,
                vector: ScheduledOutputv::default(),
            };
            port.schedule_outputv(
                ProcSigData::new(caller, flags, reference, payload),
                port_sig_outputv,
                task_flags,
                handle,
                pieces,
            );
        }
    }
}

// Port of erts/emulator/beam/io.c (port_sig_output), OTP-29.1.1.
fn port_sig_output(port: Option<&Port>, state: u32, op: SigOp, data: &ProcSigData) -> i32 {
    let ProcSigPayload::Output { from, bytes, .. } = &data.payload else {
        unreachable!("output signal payload")
    };
    port_sig_command(
        port,
        state,
        op,
        data,
        *from,
        CommandData::Flat(bytes.take()),
    )
}

// Port of erts/emulator/beam/io.c (port_sig_outputv), OTP-29.1.1.
fn port_sig_outputv(port: Option<&Port>, state: u32, op: SigOp, data: &ProcSigData) -> i32 {
    let ProcSigPayload::Outputv { from, vector, .. } = &data.payload else {
        unreachable!("outputv signal payload")
    };
    port_sig_command(
        port,
        state,
        op,
        data,
        *from,
        CommandData::Iov(vector.take()),
    )
}

// Port of erts/emulator/beam/io.c (port_sig_output, port_sig_outputv), OTP-29.1.1.
fn port_sig_command(
    port: Option<&Port>,
    state: u32,
    op: SigOp,
    data: &ProcSigData,
    from: Pid,
    command: CommandData,
) -> i32 {
    let result = match op {
        SigOp::Exec if state & SFLGS_INVALID_LOOKUP == 0 => {
            let port = port.expect("executing output signal has a port");
            let caller = (data.caller != INVALID_CALLER).then(|| Pid::from_data(data.caller));
            call_driver_output(
                port,
                port,
                data.flags & SIG_BANG != 0,
                caller,
                from,
                command,
            );
            atoms::TRUE
        }
        SigOp::AbortNosuspend => atoms::FALSE,
        _ => atoms::BADARG,
    };
    data.reply_atom(port, result);
    REDS_CMD_OUTPUT
}

/// Port of erts/emulator/beam/io.c:1715 (erts_port_output). `want_ref` is a synchronous
/// `port_command` (`refp`); bang sends are asynchronous.
#[allow(clippy::too_many_arguments)]
pub(crate) fn output(
    process: &mut Process,
    caller: Pid,
    handle: &Port,
    drv: &Port,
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
        return bad_port_signal(process, handle, drv, flags.bang, true, want_ref);
    };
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
    let reference = want_ref.then(|| prepare_port_reply(process));
    // `esdp->nosuspend_port_task_handle`: a temporary handle for an asynchronous nosuspend
    // command, aborted or detached below before thread progress.
    let port_task_handle = ErtsPortTaskHandle::new();
    let ns_pthp = async_nosuspend.then_some(&port_task_handle);
    // erts_schedule_proc2port_signal always reports ERTS_PORT_OP_SCHEDULED.
    schedule_output(
        drv,
        caller_data(caller),
        from,
        command,
        if flags.bang { SIG_BANG } else { 0 },
        reference,
        task_flags,
        ns_pthp,
    );
    if !flags.force {
        let sched_flags = drv.sched_flags();
        if sched_flags & PTS_FLG_BUSY_PORT == 0 {
            if let Some(ns_pthp) = ns_pthp {
                erts_port_task_tmp_handle_detach(ns_pthp);
            }
        } else if let Some(ns_pthp) = ns_pthp {
            if drv.abort_task(ns_pthp) {
                return PortOp::Busy;
            }
            erts_port_task_tmp_handle_detach(ns_pthp);
        } else {
            return PortOp::BusyScheduled(reference);
        }
    }
    PortOp::Scheduled(reference)
}

/// Port of erts/emulator/beam/io.c:4268 (erts_port_control) for a loaded driver:
/// the reply term, or a reference the caller waits on.
pub(crate) fn control(
    process: &mut Process,
    caller: Pid,
    drv: &Port,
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
                let words = port_control_result_size(&reply);
                let result =
                    MessageHeapBuilder::with_process_heap(&mut process.heap, words, |heap| {
                        write_port_control_result(heap, reply).map_err(|_| badarg())
                    });
                crate::natives::bif::bump_reds(
                    &mut process.heap.abi.fcalls,
                    &process.psd,
                    REDS_CONTROL,
                );
                return result;
            }
            Err(ImmFail::InvalidPort) => return Ok(Term::atom(arinsal_term::atoms::BADARG)),
            Err(_) => {}
        }
    }
    let reference = prepare_port_reply(process);
    schedule(
        drv,
        caller,
        0,
        Some(reference),
        ProcSigPayload::Control {
            command: op,
            bytes: Cell::new(bytes.into_vec()),
        },
        port_sig_control,
    );
    Ok(reference_term(process, reference))
}

impl Port {
    /// Queue a control command from another port without a reply.
    // Port of erts/emulator/beam/io.c (erl_drv_port_control), OTP-29.1.1.
    pub fn port_control_async(&self, command: u32, bytes: Vec<u8>) -> bool {
        let payload = ProcSigPayload::Control {
            command,
            bytes: Cell::new(bytes),
        };
        self.schedule_signal(
            ProcSigData::new(INVALID_CALLER, SIG_REPLY, None, payload),
            port_sig_control,
            0,
            None,
        )
    }
}

// Port of erts/emulator/beam/io.c (port_sig_control), OTP-29.1.1.
fn port_sig_control(port: Option<&Port>, _state: u32, op: SigOp, data: &ProcSigData) -> i32 {
    let ProcSigPayload::Control { command, bytes } = &data.payload else {
        unreachable!("control signal payload")
    };
    let bytes = bytes.take();
    if op == SigOp::Exec {
        let port = port.expect("executing control signal has a port");
        if data.caller == INVALID_CALLER {
            let _ = port.control(*command, &bytes, INVALID_CALLER);
            return REDS_CONTROL;
        }
        let caller = Pid::from_data(data.caller);
        if let Some(result) = call_driver_control(port.runtime(), port, caller, *command, &bytes) {
            let scheduler = port.scheduler();
            scheduler.with_proc_lookup_raw(caller, |receiver| {
                let words = port_control_result_size(&result);
                queue_port_sched_op_reply(
                    scheduler,
                    receiver,
                    port.id(),
                    data.reference,
                    words,
                    |heap| write_port_control_result(heap, result).ok(),
                );
            });
            return REDS_CONTROL;
        }
    }
    data.reply_atom(port, atoms::BADARG);
    REDS_CONTROL
}

/// Port of erts/emulator/beam/io.c:4018 (call_driver_control) with its receive trace,
/// the `{Port, {control, Reply}}` send trace and long_schedule accounting.
fn call_driver_control(
    runtime: &'static crate::process::Runtime,
    drv: &Port,
    caller: Pid,
    op: u32,
    bytes: &[u8],
) -> Option<crate::drv::ControlReply> {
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
    let handle = drv;
    if crate::trace::is_port_handle_traced_fl(handle, crate::trace::SEND) {
        let response = match &reply {
            crate::drv::ControlReply::Nil => &[][..],
            crate::drv::ControlReply::Binary(bytes) | crate::drv::ControlReply::List(bytes) => {
                bytes.as_slice()
            }
            ControlReply::DriverBinary(binary) => {
                let len = binary.capacity().expect("driver binary size");
                binary.payload(0, len).expect("driver binary payload")
            }
        };
        let mut trace_heap = VecHeap::new();
        if let Ok(binary) = TermBuilder::new(&mut trace_heap).binary(response)
            && let Ok(control) = TermBuilder::new(&mut trace_heap)
                .tuple(&[Term::atom(arinsal_term::atoms::CONTROL), binary])
            && let Ok(message) = TermBuilder::new(&mut trace_heap).tuple(&[id, control])
        {
            trace_port_send(handle.scheduler(), handle, caller, message, true);
        }
    }
    Some(reply)
}

// Port of erts/emulator/beam/io.c:4093 (port_control_result_size), OTP-29.1.1.
fn port_control_result_size(reply: &ControlReply) -> usize {
    match reply {
        ControlReply::Nil => 0,
        ControlReply::Binary(bytes) if bytes.len() > crate::drv::ERL_ONHEAP_BINARY_LIMIT => 8,
        ControlReply::Binary(bytes) => arinsal_term::heap_bits_size(bytes.len() * 8),
        ControlReply::DriverBinary(binary) => {
            let len = binary.capacity().expect("driver binary size");
            if len > crate::drv::ERL_ONHEAP_BINARY_LIMIT {
                8
            } else {
                arinsal_term::heap_bits_size(len * 8)
            }
        }
        ControlReply::List(bytes) => bytes.len() * 2,
    }
}

// Port of erts/emulator/beam/io.c:4120 (write_port_control_result), OTP-29.1.1.
fn write_port_control_result(
    heap: &mut MessageHeapBuilder<'_>,
    reply: ControlReply,
) -> Result<Term, arinsal_term::TermError> {
    let mut builder = TermBuilder::new(heap);
    match reply {
        ControlReply::Nil => Ok(Term::NIL),
        ControlReply::Binary(bytes) => builder.binary(&bytes),
        ControlReply::List(bytes) => builder.bytes_to_list(&bytes),
        ControlReply::DriverBinary(binary) => {
            let len = binary.capacity().expect("driver binary size");
            let bytes = binary.payload(0, len).expect("driver binary payload");
            if len > crate::drv::ERL_ONHEAP_BINARY_LIMIT {
                let payload = bytes.as_ptr();
                Ok(builder.wrap_refc_bitstring(binary, payload, 0, len * 8))
            } else {
                builder.binary(bytes)
            }
        }
    }
}

/// Execute or schedule a driver `call` and decode its external term on the result heap.
// Port of erts/emulator/beam/io.c:4618 (erts_port_call), OTP-29.1.1.
pub(super) fn call(process: &mut Process, handle: &Port, drv: &Port, op: u32, data: Term) -> Term {
    let badarg = Term::atom(arinsal_term::atoms::BADARG);
    let flags = drv.sched_flags();
    if flags & PTS_FLG_EXIT != 0 {
        return badarg;
    }
    let Ok(bytes) = arinsal_external::encode_term_to_binary(data) else {
        return badarg;
    };
    let caller = process.self_pid().expect("a port caller has a pid");
    if flags & PTS_FLGS_FORCE_SCHEDULE_OP == 0 {
        match drv.try_imm_call(
            SFLGS_INVALID_LOOKUP,
            0,
            false,
            "call",
            process.heap.abi.fcalls.max(0) as u32,
        ) {
            Ok(imm) => {
                let result = call_driver_call(handle, drv, caller, op, &bytes);
                drop(imm);
                let result = result.as_deref().and_then(|bytes| {
                    let (words, body) = erts_decode_ext_size(bytes)?;
                    let mark = process.heap.factory_mark();
                    let term = MessageHeapBuilder::with_process_heap(
                        &mut process.heap,
                        words + 3,
                        |heap| decode_port_call_result(heap, words, body),
                    );
                    if term.is_none() {
                        process.heap.factory_undo(mark);
                    }
                    term
                });
                crate::natives::bif::bump_reds(
                    &mut process.heap.abi.fcalls,
                    &process.psd,
                    REDS_CALL,
                );
                return result.unwrap_or(badarg);
            }
            Err(ImmFail::InvalidPort) => return badarg,
            Err(_) => {}
        }
    }
    let reference = prepare_port_reply(process);
    schedule(
        drv,
        caller,
        0,
        Some(reference),
        ProcSigPayload::Call {
            command: op,
            bytes: Cell::new(bytes),
        },
        port_sig_call,
    );
    reference_term(process, reference)
}

// Port of erts/emulator/beam/io.c (port_sig_call), OTP-29.1.1.
fn port_sig_call(port: Option<&Port>, _state: u32, op: SigOp, data: &ProcSigData) -> i32 {
    let ProcSigPayload::Call { command, bytes } = &data.payload else {
        unreachable!("call signal payload")
    };
    let bytes = bytes.take();
    let caller = Pid::from_data(data.caller);
    if op == SigOp::Exec {
        let port = port.expect("executing call signal has a port");
        if let Some(bytes) = call_driver_call(port, port, caller, *command, &bytes) {
            let scheduler = port.scheduler();
            let sent = scheduler.with_proc_lookup_raw(caller, |receiver| {
                let Some((words, body)) = erts_decode_ext_size(&bytes) else {
                    return false;
                };
                queue_port_sched_op_reply(
                    scheduler,
                    receiver,
                    port.id(),
                    data.reference,
                    words + 3,
                    |heap| decode_port_call_result(heap, words, body),
                )
            });
            if sent != Some(false) {
                return REDS_CALL;
            }
        }
    }
    data.reply_atom(port, atoms::BADARG);
    REDS_CALL
}
// Port of erts/emulator/beam/io.c:4460 (call_driver_call), OTP-29.1.1.
fn call_driver_call(
    handle: &Port,
    drv: &Port,
    caller: Pid,
    op: u32,
    bytes: &[u8],
) -> Option<Vec<u8>> {
    trace_port_receive_indexed_rt(handle.runtime(), caller, handle.id(), "call", op, bytes);
    let reply = drv.call(op, bytes, caller_data(caller))?;
    if crate::trace::is_port_handle_traced_fl(handle, crate::trace::SEND) {
        let mut heap = VecHeap::new();
        let mut builder = TermBuilder::new(&mut heap);
        let binary = builder.new_binary_from_data(&reply);
        let call = builder.tuple2(Term::atom(arinsal_term::atoms::CALL), binary);
        trace_port_send(
            handle.scheduler(),
            handle,
            caller,
            builder.tuple2(handle.id(), call),
            true,
        );
    }
    Some(reply)
}

// Port of erts/emulator/beam/io.c (port_sig_call and erts_port_call), OTP-29.1.1.
fn decode_port_call_result(
    heap: &mut MessageHeapBuilder<'_>,
    words: usize,
    body: arinsal_external::external_dec_size::ValidatedBytes<'_>,
) -> Option<Term> {
    let term = erts_decode_ext(&mut HeapReservation::new(heap, words), body)?;
    Some(TermBuilder::new(heap).tuple2(Term::atom(arinsal_term::atoms::OK), term))
}

// Port of erts/emulator/beam/io.c:4872 (erts_port_info) and :4826 (port_sig_info), OTP-29.1.1.
pub(super) fn info(
    process: &mut Process,
    handle: &Port,
    item: Option<Term>,
) -> Result<Term, VmError> {
    let drv = handle;
    let reductions_left = process.heap.abi.fcalls.max(0) as u32;
    match drv.try_imm_call(SFLGS_INVALID_LOOKUP, 0, false, "info", reductions_left) {
        Ok(imm) => {
            let registered_name = handle.registered_atom();
            let mut words = 0;
            let value = make_port_info_term::<MessageHeapBuilder<'_>>(
                None,
                &mut words,
                handle,
                item,
                registered_name,
            )?;
            let result = if words == 0 {
                drop(imm);
                value
            } else {
                let mut fragment = arinsal_term::message::NodeFragment::new_message_buffer(words);
                let mut fragment_heap = fragment.fragment_mut();
                let value = fragment_heap.build_message_heap(|heap| {
                    make_port_info_term(Some(heap), &mut 0, handle, item, registered_name)
                })?;
                let used = fragment_heap.used();
                drop(imm);
                MessageHeapBuilder::with_process_heap(&mut process.heap, used, |heap| {
                    arinsal_term::copy_struct(value, heap, used).expect("sized port info")
                })
            };
            crate::natives::bif::bump_reds(&mut process.heap.abi.fcalls, &process.psd, REDS_INFO);
            return Ok(result);
        }
        Err(ImmFail::InvalidPort) => return Ok(Term::atom(arinsal_term::atoms::UNDEFINED)),
        Err(_) => {}
    }
    let caller = process.self_pid().expect("a port caller has a pid");
    let reference = prepare_port_reply(process);
    schedule(
        drv,
        caller,
        0,
        Some(reference),
        ProcSigPayload::Info { item },
        port_sig_info,
    );
    Ok(reference_term(process, reference))
}

// Port of erts/emulator/beam/io.c (port_sig_info), OTP-29.1.1.
fn port_sig_info(port: Option<&Port>, _state: u32, op: SigOp, data: &ProcSigData) -> i32 {
    let ProcSigPayload::Info { item } = data.payload else {
        unreachable!("info signal payload")
    };
    if op != SigOp::Exec {
        data.reply_atom(port, atoms::UNDEFINED);
        return REDS_INFO;
    }
    let port = port.expect("executing info signal has a port");
    let scheduler = port.scheduler();
    scheduler.with_proc_lookup_raw(Pid::from_data(data.caller), |receiver| {
        let registered_name = port.registered_atom();
        let mut words = REPLY_WORDS;
        if make_port_info_term::<MessageHeapBuilder<'_>>(
            None,
            &mut words,
            port,
            item,
            registered_name,
        )
        .is_err()
        {
            return;
        }
        let mut node = Message::alloc_message_fragment(port.id(), words, false, |fragment| {
            fragment.build_message_heap(|heap| {
                let value = make_port_info_term(Some(heap), &mut 0, port, item, registered_name)
                    .expect("sized port info item");
                wrap_port_reply(heap, data.reference, value)
            })
        });
        Message::factory_trim_and_close(&mut node);
        let _ = scheduler.erts_queue_message(receiver, 0, node);
    });
    REDS_INFO
}

/// Port of erts/emulator/beam/io.c:2164 (call_deliver_port_exit) for `port_close/1`,
/// `Port ! {Pid, close}` and `exit(Port, Reason)`: terminate the port with links and
/// monitors notified. `bang` checks the connected process.
fn deliver_exit(
    handle: &Port,
    bang: bool,
    from: Pid,
    reason: Term,
    broken_link: bool,
    trace_close: bool,
) -> bool {
    let id = handle.id();
    if !handle.is_alive() {
        return false;
    }
    if bang && from != handle.owner_pid() {
        signal_badsig(handle, id);
        return true;
    }
    if broken_link
        && handle
            .links
            .with(handle, |links| links.remove(from.into()))
            .is_none()
    {
        return false;
    }
    if trace_close {
        trace_close_receive(handle.runtime(), id, from);
    }
    // io.c:3841 (erts_deliver_port_exit): links and monitors first, then
    // terminate_port runs `stop`, whose output still reaches the connected process.
    erts_deliver_port_exit(handle, from.into(), reason, bang, broken_link)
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
    caller: Pid,
    handle: &Port,
    drv: &Port,
    bang: bool,
    from: Pid,
    reason: Term,
    want_ref: bool,
) -> PortOp {
    match drv.try_imm_call(
        SFLGS_INVALID_LOOKUP,
        0,
        !want_ref,
        "close",
        (CONTEXT_REDS / 10) as u32,
    ) {
        Ok(imm) => {
            let done = deliver_exit(handle, bang, from, reason, false, true);
            drop(imm);
            if done {
                crate::natives::bif::bump_reds(
                    &mut process.heap.abi.fcalls,
                    &process.psd,
                    REDS_EXIT,
                );
            }
            return if done { PortOp::Done } else { PortOp::Badarg };
        }
        Err(ImmFail::InvalidPort) => return PortOp::Dropped,
        Err(_) => {}
    }
    let reference = want_ref.then(|| prepare_port_reply(process));
    schedule(
        drv,
        caller,
        if bang { SIG_BANG } else { 0 },
        reference,
        exit_signal_payload(from, reason),
        port_sig_exit,
    );
    PortOp::Scheduled(reference)
}

// Port of erts/emulator/beam/io.c (erts_port_exit), OTP-29.1.1.
fn exit_signal_payload(from: Pid, reason: Term) -> ProcSigPayload {
    let (reason, fragment) = if reason.is_immed() {
        (reason, None)
    } else {
        let words = arinsal_term::size_object(reason);
        let mut fragment = NodeFragment::new_message_buffer(words);
        let reason = fragment.fragment_mut().build_message_heap(|heap| {
            arinsal_term::copy_struct(reason, heap, words).expect("sized port exit reason")
        });
        (reason, Some(fragment))
    };
    ProcSigPayload::Exit {
        from,
        reason,
        fragment: Cell::new(fragment),
    }
}

// Port of erts/emulator/beam/io.c (port_sig_exit), OTP-29.1.1.
fn port_sig_exit(port: Option<&Port>, _state: u32, op: SigOp, data: &ProcSigData) -> i32 {
    let ProcSigPayload::Exit {
        from,
        reason,
        fragment,
    } = &data.payload
    else {
        unreachable!("exit signal payload")
    };
    let mut result = atoms::BADARG;
    if op == SigOp::Exec {
        let port = port.expect("executing exit signal has a port");
        let broken_link = data.flags & SIG_BROKEN_LINK != 0;
        if deliver_exit(
            port,
            data.flags & SIG_BANG != 0,
            *from,
            *reason,
            broken_link,
            !broken_link,
        ) {
            result = atoms::TRUE;
        }
    }
    drop(fragment.take());
    data.reply_atom(port, result);
    REDS_EXIT
}

/// Queue the forced port exit used when a process exits while linked to a driver port.
/// Port of erts/emulator/beam/erl_process.c:14068 (`erts_proc_exit_handle_link`) and
/// erts/emulator/beam/io.c:2212 (`port_sig_exit`), OTP-29.1.1.
pub(crate) fn exit_for_process_termination(drv: &Port, from: Pid, reason: Term) {
    schedule(
        drv,
        from,
        SIG_BROKEN_LINK,
        None,
        exit_signal_payload(from, reason),
        port_sig_exit,
    );
}

/// Port of erts/emulator/beam/io.c (erts_port_connect, set_port_connected), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
pub(crate) fn connect(
    process: &mut Process,
    handle: &Port,
    drv: &Port,
    bang: bool,
    from: Pid,
    to: Option<Pid>,
    want_ref: bool,
) -> PortOp {
    let caller = process.self_pid().expect("a port caller has a pid");
    match drv.try_imm_call(
        SFLGS_INVALID_LOOKUP,
        0,
        !want_ref,
        "connect",
        (CONTEXT_REDS / 10) as u32,
    ) {
        Ok(imm) => {
            let done = set_port_connected(handle, bang, from, to);
            drop(imm);
            if done {
                crate::natives::bif::bump_reds(
                    &mut process.heap.abi.fcalls,
                    &process.psd,
                    REDS_CONNECT,
                );
                return PortOp::Done;
            }
            return PortOp::Dropped;
        }
        Err(ImmFail::InvalidPort) => return PortOp::Dropped,
        Err(_) => {}
    }
    let reference = want_ref.then(|| prepare_port_reply(process));
    schedule(
        drv,
        caller,
        if bang { SIG_BANG } else { 0 },
        reference,
        ProcSigPayload::Connect {
            from,
            connected: to,
        },
        port_sig_connect,
    );
    PortOp::Scheduled(reference)
}

// Port of erts/emulator/beam/io.c (port_sig_connect), OTP-29.1.1.
fn port_sig_connect(port: Option<&Port>, _state: u32, op: SigOp, data: &ProcSigData) -> i32 {
    let ProcSigPayload::Connect { from, connected } = data.payload else {
        unreachable!("connect signal payload")
    };
    let done = op == SigOp::Exec
        && set_port_connected(
            port.expect("executing connect signal has a port"),
            data.flags & SIG_BANG != 0,
            from,
            connected,
        );
    data.reply_atom(port, if done { atoms::TRUE } else { atoms::BADARG });
    REDS_CONNECT
}

/// `erts_schedule_proc2port_signal` prepares the reply before scheduling the port task.
// Port of erts/emulator/beam/io.c (erts_schedule_proc2port_signal), OTP-29.1.1.
fn prepare_port_reply(process: &mut Process) -> u64 {
    let reference = process.next_ref();
    set_save_end(process);
    reference
}

// Port of erts/emulator/beam/io.c (erts_schedule_proc2port_signal), OTP-29.1.1.
fn schedule(
    port: &Port,
    caller: Pid,
    flags: u32,
    reference: Option<u64>,
    payload: ProcSigPayload,
    callback: SigCallback,
) {
    port.schedule_signal(
        ProcSigData::new(caller_data(caller), flags, reference, payload),
        callback,
        0,
        None,
    );
}

/// Queue `badsig` in port-operation order when the port lock is unavailable.
// Port of erts/emulator/beam/io.c (bad_port_signal, port_badsig), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
pub(super) fn bad_port_signal(
    process: &mut Process,
    handle: &Port,
    drv: &Port,
    bang: bool,
    bad_output: bool,
    want_ref: bool,
) -> PortOp {
    let caller = process.self_pid().expect("port operation has a caller");
    let flags = (if bang { SIG_BANG } else { 0 }) | (if bad_output { SIG_BAD_OUTPUT } else { 0 });
    match drv.try_imm_call(
        SFLGS_INVALID_LOOKUP,
        0,
        !want_ref,
        "command",
        (CONTEXT_REDS / 10) as u32,
    ) {
        Ok(imm) => {
            // io.c (try_imm_drv_call) leaves c_p current while the port lock is held.
            // utils.c (do_allocate_logger_message) uses its pid even for no-gl reports.
            badsig_received(handle, flags, Some(caller));
            drop(imm);
            crate::natives::bif::bump_reds(&mut process.heap.abi.fcalls, &process.psd, REDS_BADSIG);
            return PortOp::Badarg;
        }
        Err(ImmFail::InvalidPort) => return PortOp::Dropped,
        Err(_) => {}
    }
    let reference = want_ref.then(|| prepare_port_reply(process));
    schedule(
        drv,
        caller,
        flags,
        reference,
        ProcSigPayload::Badsig,
        port_badsig,
    );
    PortOp::Scheduled(reference)
}

// Port of erts/emulator/beam/io.c (badsig_received), OTP-29.1.1.
fn badsig_received(port: &Port, flags: u32, current_pid: Option<Pid>) {
    if flags & SIG_BAD_OUTPUT != 0 {
        crate::utils::send_error_to_logger_nogl(
            port.runtime(),
            current_pid,
            &format!("Bad value on output port '{}'\n", port.port_name()),
        );
    }
    if flags & SIG_BANG != 0 {
        signal_badsig(port, port.id());
    }
}

// Port of erts/emulator/beam/io.c (port_badsig), OTP-29.1.1.
fn port_badsig(port: Option<&Port>, state: u32, op: SigOp, data: &ProcSigData) -> i32 {
    if op == SigOp::Exec && state & SFLGS_INVALID_LOOKUP == 0 {
        badsig_received(
            port.expect("executing bad signal has a port"),
            data.flags,
            None,
        );
    }
    data.reply_atom(port, atoms::BADARG);
    REDS_BADSIG
}

/// Port of erts/emulator/beam/io.c (erts_port_link), OTP-29.1.1.
/// Returns `false` when the port is gone (`ERTS_PORT_OP_BADARG`).
pub(crate) fn link(port: &Port, pid: Pid) -> bool {
    let link = crate::proc_create::port_peer_link(pid);
    match port.try_imm_call(
        SFLGS_INVALID_LOOKUP,
        0,
        true,
        "link",
        (CONTEXT_REDS / 10) as u32,
    ) {
        Ok(imm) => {
            port_link_signal(port, pid, link);
            drop(imm);
        }
        Err(ImmFail::InvalidPort) => return false,
        Err(_) => schedule(
            port,
            pid,
            0,
            None,
            ProcSigPayload::Link {
                port_id: port.id(),
                link: Cell::new(Some(link)),
            },
            port_sig_link,
        ),
    }
    true
}

// Port of erts/emulator/beam/io.c (port_link), OTP-29.1.1.
fn port_link_signal(port: &Port, pid: Pid, link: crate::monitor_link::Link) {
    if port
        .links
        .with(port, |links| links.lookup_insert(link))
        .is_ok()
    {
        trace_link(port.runtime(), port.id(), pid, "getting_linked");
    }
}

// Port of erts/emulator/beam/io.c (port_sig_link, port_link_failure), OTP-29.1.1.
fn port_sig_link(port: Option<&Port>, state: u32, op: SigOp, data: &ProcSigData) -> i32 {
    let ProcSigPayload::Link { port_id, link } = &data.payload else {
        unreachable!("link signal payload")
    };
    let link = link.take().expect("unconsumed port link");
    let pid = Pid::from_data(data.caller);
    if op == SigOp::Exec && state & SFLGS_INVALID_LOOKUP == 0 {
        port_link_signal(port.expect("executing link signal has a port"), pid, link);
    } else {
        let node = Message::link_exit_signal(
            *port_id,
            *port_id,
            Term::atom(atoms::NOPROC),
            None,
            Term::NIL,
        );
        port_reply_source(port)
            .0
            .proc_queue_signal(*port_id, pid, node);
    }
    REDS_LINK
}

/// Execute or schedule a process-to-port unlink with ownership of the operation.
// Port of erts/emulator/beam/io.c (erts_port_unlink, port_sig_unlink), OTP-29.1.1.
pub(super) fn unlink(
    process: &mut Process,
    handle: &Port,
    drv: &Port,
    operation: UnlinkOp,
) -> Result<Option<Term>, VmError> {
    let synchronous = process.runtime.port_synchronous_ops;
    let reductions_left = process.heap.abi.fcalls.max(0) as u32;
    match drv.try_imm_call(SFLGS_DEAD, 0, !synchronous, "unlink", reductions_left) {
        Ok(imm) => {
            port_unlink(handle, operation);
            drop(imm);
            crate::natives::bif::bump_reds(&mut process.heap.abi.fcalls, &process.psd, REDS_UNLINK);
            return Ok(None);
        }
        Err(ImmFail::InvalidPort) => {
            send_unlink_ack(handle.scheduler(), handle.id(), operation);
            return Ok(None);
        }
        Err(_) => {}
    }
    let (caller, _) = operation.fields();
    let caller = Pid::from_internal(caller);
    let reference = synchronous.then(|| prepare_port_reply(process));
    let retval = reference.map(|reference| reference_term(process, reference));
    schedule(
        drv,
        caller,
        0,
        reference,
        ProcSigPayload::Unlink {
            port_id: handle.id(),
            operation: Cell::new(Some(operation)),
        },
        port_sig_unlink,
    );
    Ok(retval)
}

// Port of erts/emulator/beam/io.c (port_sig_unlink), OTP-29.1.1.
fn port_sig_unlink(port: Option<&Port>, _state: u32, op: SigOp, data: &ProcSigData) -> i32 {
    let ProcSigPayload::Unlink { port_id, operation } = &data.payload else {
        unreachable!("unlink signal payload")
    };
    let operation = operation.take().expect("unconsumed unlink operation");
    if op == SigOp::Exec {
        port_unlink(port.expect("executing unlink signal has a port"), operation);
    } else {
        send_unlink_ack(port_signal_scheduler(), *port_id, operation);
    }
    data.reply_atom(port, atoms::TRUE);
    REDS_UNLINK
}

/// Complete a port-originated unlink, immediately or from the port task queue.
// Port of erts/emulator/beam/io.c (erts_port_unlink_ack, port_sig_unlink_ack), OTP-29.1.1.
pub(super) fn unlink_ack(
    psd: &std::sync::atomic::AtomicPtr<crate::proc_create::raw::ErtsPSD>,
    fcalls: &mut i32,
    handle: &Port,
    drv: &Port,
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
            schedule(
                drv,
                Pid::from_internal(caller),
                0,
                None,
                ProcSigPayload::UnlinkAck {
                    operation: Cell::new(Some(operation)),
                },
                port_sig_unlink_ack,
            );
        }
    }
}

// Port of erts/emulator/beam/io.c (port_sig_unlink_ack), OTP-29.1.1.
fn port_sig_unlink_ack(port: Option<&Port>, _state: u32, op: SigOp, data: &ProcSigData) -> i32 {
    let ProcSigPayload::UnlinkAck { operation } = &data.payload else {
        unreachable!("unlink ack signal payload")
    };
    let operation = operation.take().expect("unconsumed unlink acknowledgement");
    if op == SigOp::Exec {
        port_unlink_ack(port.expect("executing unlink ack has a port"), operation);
    }
    REDS_UNLINK_ACK
}

/// Install the target half of a port monitor or enqueue it in port-signal order.
// Port of erts/emulator/beam/io.c (erts_port_monitor), OTP-29.1.1.
pub(crate) fn monitor(
    process: &mut Process,
    caller: Pid,
    port: &Port,
    target: crate::proc_create::ProcessMonitor,
) -> Result<(), crate::proc_create::ProcessMonitor> {
    let reductions = process.heap.abi.fcalls.max(0) as u32;
    match port.try_imm_call(SFLGS_INVALID_LOOKUP, 0, true, "monitor", reductions) {
        Ok(imm) => {
            port.lt_monitors
                .with(port, |monitors| monitors.insert(target));
            drop(imm);
            crate::natives::bif::bump_reds(
                &mut process.heap.abi.fcalls,
                &process.psd,
                REDS_MONITOR,
            );
        }
        Err(ImmFail::InvalidPort) => return Err(target),
        Err(_) => schedule(
            port,
            caller,
            0,
            None,
            ProcSigPayload::Monitor {
                port_id: port.id(),
                target: Cell::new(Some(target)),
            },
            port_sig_monitor,
        ),
    }
    Ok(())
}

// Port of erts/emulator/beam/io.c (port_sig_monitor, port_monitor_failure), OTP-29.1.1.
fn port_sig_monitor(port: Option<&Port>, state: u32, op: SigOp, data: &ProcSigData) -> i32 {
    let ProcSigPayload::Monitor { port_id, target } = &data.payload else {
        unreachable!("monitor signal payload")
    };
    let target = target.take().expect("unconsumed port monitor");
    if op == SigOp::Exec && state & SFLGS_INVALID_LOOKUP == 0 {
        let port = port.expect("executing monitor signal has a port");
        port.lt_monitors
            .with(port, |monitors| monitors.insert(target));
    } else {
        let caller = Pid::from_internal(target.view().other());
        let _ = port_reply_source(port).0.signal(
            *port_id,
            caller,
            arinsal_sched::Signal::MonitorDownHalf {
                half: target,
                reason: Term::atom(atoms::NOPROC),
            },
        );
    }
    REDS_MONITOR
}

/// Port of erts/emulator/beam/io.c:2850 (`erts_port_demonitor`) and :2836
/// (`port_sig_demonitor`), OTP-29.1.1. The origin monitor is already gone; this
/// deletes the target half on the port, or drops it when the signal is aborted.
pub(crate) fn demonitor(
    handle: &Port,
    drv: &Port,
    caller: Pid,
    origin: crate::proc_create::ProcessMonitor,
) {
    if demonitor_now(handle, drv, &origin) {
        return;
    }
    schedule(
        drv,
        caller,
        0,
        None,
        ProcSigPayload::Demonitor {
            origin: Cell::new(Some(origin)),
        },
        port_sig_demonitor,
    );
}

// Port of erts/emulator/beam/io.c (port_sig_demonitor), OTP-29.1.1.
fn port_sig_demonitor(port: Option<&Port>, _state: u32, op: SigOp, data: &ProcSigData) -> i32 {
    let ProcSigPayload::Demonitor { origin } = &data.payload else {
        unreachable!("demonitor signal payload")
    };
    let origin = origin.take().expect("unconsumed demonitor operation");
    if op == SigOp::Exec {
        let port = port.expect("executing demonitor signal has a port");
        let _ = port
            .lt_monitors
            .with(port, |monitors| monitors.remove_target_of(&origin));
    }
    REDS_DEMONITOR
}
/// `erts_port_demonitor` when the port is free (`try_imm_drv_call`): `false` when the signal
/// has to be scheduled as a port task.
pub(crate) fn demonitor_now(
    handle: &Port,
    drv: &Port,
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
            let _ = handle
                .lt_monitors
                .with(handle, |monitors| monitors.remove_target_of(origin));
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
