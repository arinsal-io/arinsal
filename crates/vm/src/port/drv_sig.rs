//! Process to port signals of loaded-driver ports: an immediate driver call on the caller's
//! thread when the port is free, otherwise a port task.
//!
//! Port of erts/emulator/beam/io.c (try_imm_drv_call, erts_schedule_proc2port_signal,
//! port_sched_op_reply, erts_port_output, erts_port_exit, erts_port_connect,
//! erts_port_link, erts_port_unlink, erts_port_control), OTP-29.1.1.

use super::*;
use crate::natives::external_dec::{erts_decode_ext, erts_decode_ext_size};
use arinsal_drv::port_task::{
    INVALID_CALLER, ImmFail, PT_FLG_ASYNC_NOSUSPEND, PT_FLG_NOSUSPEND, PT_FLG_WAIT_BUSY,
    PTS_FLG_BUSY_PORT, PTS_FLG_EXIT, PTS_FLG_PARALLELISM, PTS_FLGS_BUSY,
    PTS_FLGS_FORCE_SCHEDULE_OP, ProcSig, SigOp,
};
use arinsal_drv::{ControlReply, DriverPort, SFLGS_DEAD, SFLGS_INVALID_LOOKUP};
use arinsal_sched::{ProcRef, RunCtx};
use arinsal_term::{Atom, HeapReservation, atoms};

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

/// A `{Ref, Result}` reply to the caller of a scheduled synchronous operation
/// (`port_sched_op_reply`).
struct Reply {
    to: Pid,
    from: Term,
    reference: u64,
    scheduler: Arc<Scheduler<Process>>,
}

/// The reference term of a reply on the caller's heap.
pub(crate) fn reference_term(process: &mut Process, reference: u64) -> Term {
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    TermBuilder::new(&mut heap).local_ref(arinsal_sched::unique::ordinary_ref_words(reference))
}

impl Reply {
    fn new(
        process: &Process,
        to: Pid,
        from: Term,
        scheduler: Arc<Scheduler<Process>>,
    ) -> (Self, u64) {
        let reference = process.next_ref();
        (
            Reply {
                to,
                from,
                reference,
                scheduler,
            },
            reference,
        )
    }

    fn build(
        &self,
        receiver: &ProcRef<Process>,
        value_words: usize,
        build: impl FnOnce(&mut MessageHeapBuilder<'_>) -> Option<Term>,
    ) -> bool {
        queue_port_sched_op_reply(
            &self.scheduler,
            receiver,
            self.from,
            self.reference,
            value_words,
            build,
        )
    }

    fn atom(self, atom: Atom) {
        port_sched_op_reply(
            &self.scheduler,
            self.to,
            self.from,
            self.reference,
            Term::atom(atom),
        );
    }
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
        receiver,
        from,
        REPLY_WORDS + words,
        |heap| build(heap).map(|value| wrap_port_reply(heap, reference, value)),
        |node| {
            let _ = scheduler.erts_queue_message(receiver, node);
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
pub(crate) fn output_async(from: Pid, drv: &DriverPort, data: Term) -> Option<()> {
    let command = if drv.driver().has_outputv() {
        let pieces = super::command_pieces(data)?;
        CommandData::Iov(pieces)
    } else {
        CommandData::Flat(super::iodata(data)?)
    };
    let size = command.size();
    let _ = drv.schedule_signal(ProcSig {
        caller: INVALID_CALLER,
        flags: 0,
        size,
        deadline: None,
        callback: Box::new(move |port, _| {
            if let Some(port) = port.filter(|port| port.accepts_signals()) {
                call_driver_output(raw::port_handle(port), port, false, None, from, command);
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
    handle: &PortHandle,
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
        return bad_port_signal(process, ctx, handle, drv, flags.bang, true, want_ref);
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
    let (reply, reference) = if want_ref {
        let ctx = ctx.expect("synchronous output has a scheduler context");
        let (reply, reference) = prepare_port_reply(process, ctx, handle);
        (Some(reply), Some(reference))
    } else {
        (None, None)
    };
    let size = command.size();
    let bang = flags.bang;
    let callback = Box::new(move |port: Option<&DriverPort>, op| {
        // Port of erts/emulator/beam/io.c:1531 (port_sig_output), OTP-29.1.1.
        let result = match (port, op) {
            (Some(port), _) if port.accepts_signals() => {
                call_driver_output(
                    raw::port_handle(port),
                    port,
                    bang,
                    Some(caller),
                    from,
                    command,
                );
                atoms::TRUE
            }
            (_, SigOp::AbortNosuspend) => atoms::FALSE,
            _ => atoms::BADARG,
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
fn schedule(
    drv: &DriverPort,
    caller: Pid,
    op: impl FnOnce(Option<&DriverPort>, SigOp) -> i32 + Send + 'static,
) {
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
    op: impl FnOnce(Option<&DriverPort>, SigOp) -> i32 + Send + 'static,
) -> Result<bool, ()> {
    match drv.try_imm_call(
        SFLGS_INVALID_LOOKUP,
        0,
        asynchronous,
        where_,
        (CONTEXT_REDS / 10) as u32,
    ) {
        Ok(imm) => {
            op(Some(drv), SigOp::Exec);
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
    let (reply, reference) = Reply::new(process, caller, drv.id(), runtime.scheduler_arc()?);
    // Port of erts/emulator/beam/io.c:1203 (erts_schedule_proc2port_signal), OTP-29.1.1.
    set_save_end(process);
    let _ = drv.schedule_signal(ProcSig {
        caller: caller_data(caller),
        flags: 0,
        size: 0,
        deadline: None,
        callback: Box::new(move |port, _| {
            // Port of erts/emulator/beam/io.c:4160 (port_sig_control), OTP-29.1.1.
            let result = port
                .filter(|port| port.accepts_signals())
                .and_then(|port| call_driver_control(runtime, port, caller, op, &bytes));
            if let Some(result) = result {
                reply.scheduler.with_proc_lookup_raw(reply.to, |receiver| {
                    let words = port_control_result_size(&result);
                    reply.build(receiver, words, |heap| {
                        write_port_control_result(heap, result).ok()
                    });
                });
            } else {
                reply.atom(atoms::BADARG);
            }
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
    let handle = raw::port_handle(drv);
    if crate::trace::is_port_handle_traced_fl(handle, crate::trace::SEND) {
        let response = match &reply {
            arinsal_drv::ControlReply::Nil => &[][..],
            arinsal_drv::ControlReply::Binary(bytes) | arinsal_drv::ControlReply::List(bytes) => {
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
            trace_port_send(&handle.scheduler, handle, caller, message, true);
        }
    }
    Some(reply)
}

// Port of erts/emulator/beam/io.c:4093 (port_control_result_size), OTP-29.1.1.
fn port_control_result_size(reply: &ControlReply) -> usize {
    match reply {
        ControlReply::Nil => 0,
        ControlReply::Binary(bytes) if bytes.len() > arinsal_drv::ERL_ONHEAP_BINARY_LIMIT => 8,
        ControlReply::Binary(bytes) => arinsal_term::heap_bits_size(bytes.len() * 8),
        ControlReply::DriverBinary(binary) => {
            let len = binary.capacity().expect("driver binary size");
            if len > arinsal_drv::ERL_ONHEAP_BINARY_LIMIT {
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
            if len > arinsal_drv::ERL_ONHEAP_BINARY_LIMIT {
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
pub(super) fn call(
    process: &mut Process,
    ctx: &mut RunCtx<'_, Process>,
    handle: &PortHandle,
    drv: &DriverPort,
    op: u32,
    data: Term,
) -> Term {
    let badarg = Term::atom(arinsal_term::atoms::BADARG);
    let flags = drv.sched_flags();
    if flags & PTS_FLG_EXIT != 0 {
        return badarg;
    }
    let Ok(bytes) = arinsal_external::encode_term_to_binary(data) else {
        return badarg;
    };
    let caller = ctx.pid();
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
    let (reply, reference) = prepare_port_reply(process, ctx, handle);
    schedule(drv, caller, move |port, _| {
        // Port of erts/emulator/beam/io.c:4537 (port_sig_call), OTP-29.1.1.
        if let Some(port) = port
            && let Some(bytes) = call_driver_call(raw::port_handle(port), port, caller, op, &bytes)
        {
            let sent = reply.scheduler.with_proc_lookup_raw(reply.to, |receiver| {
                let Some((words, body)) = erts_decode_ext_size(&bytes) else {
                    return false;
                };
                reply.build(receiver, words + 3, |heap| {
                    decode_port_call_result(heap, words, body)
                })
            });
            if sent != Some(false) {
                return REDS_CALL;
            }
        }
        reply.atom(atoms::BADARG);
        REDS_CALL
    });
    reference_term(process, reference)
}

// Port of erts/emulator/beam/io.c:4460 (call_driver_call), OTP-29.1.1.
fn call_driver_call(
    handle: &PortHandle,
    drv: &DriverPort,
    caller: Pid,
    op: u32,
    bytes: &[u8],
) -> Option<Vec<u8>> {
    trace_port_receive_indexed_rt(handle.runtime, caller, handle.id, "call", op, bytes);
    let reply = drv.call(op, bytes, caller_data(caller))?;
    if crate::trace::is_port_handle_traced_fl(handle, crate::trace::SEND) {
        let mut heap = VecHeap::new();
        let mut builder = TermBuilder::new(&mut heap);
        let binary = builder.new_binary_from_data(&reply);
        let call = builder.tuple2(Term::atom(arinsal_term::atoms::CALL), binary);
        trace_port_send(
            &handle.scheduler,
            handle,
            caller,
            builder.tuple2(handle.id, call),
            true,
        );
    }
    Some(reply)
}

// Port of erts/emulator/beam/io.c (port_sig_call and erts_port_call), OTP-29.1.1.
fn decode_port_call_result(
    heap: &mut MessageHeapBuilder<'_>,
    words: usize,
    body: crate::natives::external_dec_size::ValidatedBytes<'_>,
) -> Option<Term> {
    let term = erts_decode_ext(&mut HeapReservation::new(heap, words), body)?;
    Some(TermBuilder::new(heap).tuple2(Term::atom(arinsal_term::atoms::OK), term))
}

// Port of erts/emulator/beam/io.c:4872 (erts_port_info) and :4826 (port_sig_info), OTP-29.1.1.
pub(super) fn info(
    process: &mut Process,
    ctx: &mut RunCtx<'_, Process>,
    handle: &PortHandle,
    item: Option<Term>,
) -> Result<Term, VmError> {
    let drv = handle
        .drv_port_state()
        .expect("info signal to a driver port");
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
    let caller = ctx.pid();
    let (reply, reference) = prepare_port_reply(process, ctx, handle);
    schedule(drv, caller, move |port, _| {
        let Some(port) = port else {
            reply.atom(atoms::UNDEFINED);
            return REDS_INFO;
        };
        let handle = raw::port_handle(port);
        reply.scheduler.with_proc_lookup_raw(reply.to, |receiver| {
            let registered_name = handle.registered_atom();
            let mut words = REPLY_WORDS;
            if make_port_info_term::<MessageHeapBuilder<'_>>(
                None,
                &mut words,
                handle,
                item,
                registered_name,
            )
            .is_err()
            {
                return;
            }
            // port_sig_info attaches the sized buffer to a separate message reference.
            let mut node = Message::alloc_message_fragment(reply.from, words, false, |fragment| {
                fragment.build_message_heap(|heap| {
                    let value =
                        make_port_info_term(Some(heap), &mut 0, handle, item, registered_name)
                            .expect("sized port info item");
                    wrap_port_reply(heap, reply.reference, value)
                })
            });
            Message::factory_trim_and_close(&mut node);
            let _ = reply.scheduler.erts_queue_message(receiver, node);
        });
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
    handle: &PortHandle,
    drv: &DriverPort,
    bang: bool,
    from: Pid,
    reason: OwnedTerm,
    want_ref: bool,
) -> Result<PortOp, VmError> {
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
            let done = deliver_exit(handle, bang, from, reason, false, true);
            drop(imm);
            if done {
                crate::natives::bif::bump_reds(
                    &mut process.heap.abi.fcalls,
                    &process.psd,
                    REDS_EXIT,
                );
            }
            return Ok(if done { PortOp::Done } else { PortOp::Badarg });
        }
        Err(ImmFail::InvalidPort) => return Ok(PortOp::Dropped),
        Err(_) => {}
    }
    let (reply, reference) = if want_ref {
        let ctx =
            ctx.ok_or_else(|| VmError::Unsupported("close needs the scheduler context".into()))?;
        let (reply, reference) = prepare_port_reply(process, ctx, handle);
        (Some(reply), Some(reference))
    } else {
        (None, None)
    };
    schedule(drv, caller, move |port, _| {
        // Port of erts/emulator/beam/io.c:2212 (port_sig_exit), OTP-29.1.1.
        let mut heap = ProcessHeap::with_words(64);
        let reason = from_owned(&reason, &mut heap)
            .unwrap_or_else(|_| Term::atom(arinsal_term::atoms::NORMAL));
        let ok = port.is_some_and(|port| {
            deliver_exit(raw::port_handle(port), bang, from, reason, false, true)
        });
        if let Some(reply) = reply {
            reply.atom(if ok { atoms::TRUE } else { atoms::BADARG });
        }
        REDS_EXIT
    });
    Ok(PortOp::Scheduled(reference))
}

/// Deliver the system's halt exit to a loaded driver, scheduling the callback if busy.
///
/// Port of erts/emulator/beam/erl_process.c:2570-2576 and io.c:2164-2198, OTP-29.1.1.
pub(crate) fn exit_for_halt(handle: &PortHandle, from: Pid, reason: OwnedTerm) {
    let Some(drv) = handle.drv_port_state() else {
        return;
    };
    match drv.try_imm_call(SFLGS_INVALID_LOOKUP, 0, true, "close", REDS_EXIT as u32) {
        Ok(imm) => {
            let mut heap = ProcessHeap::with_words(64);
            let reason = from_owned(&reason, &mut heap)
                .unwrap_or_else(|_| Term::atom(arinsal_term::atoms::KILLED));
            deliver_exit(handle, false, from, reason, false, false);
            drop(imm);
        }
        Err(ImmFail::InvalidPort) => {}
        Err(_) => {
            schedule(drv, from, move |port, _| {
                if let Some(port) = port {
                    let mut heap = ProcessHeap::with_words(64);
                    let reason = from_owned(&reason, &mut heap)
                        .unwrap_or_else(|_| Term::atom(arinsal_term::atoms::KILLED));
                    deliver_exit(raw::port_handle(port), false, from, reason, false, false);
                }
                REDS_EXIT
            });
        }
    }
}

/// Queue the forced port exit used when a process exits while linked to a driver port.
/// Port of erts/emulator/beam/erl_process.c:14068 (`erts_proc_exit_handle_link`) and
/// erts/emulator/beam/io.c:2212 (`port_sig_exit`), OTP-29.1.1.
pub(crate) fn exit_for_process_termination(drv: &DriverPort, from: Pid, reason: OwnedTerm) {
    schedule(drv, from, move |port, _| {
        if let Some(port) = port {
            // Port of erts/emulator/beam/io.c:2187 (`call_deliver_port_exit`),
            // OTP-29.1.1: the forced exit breaks the exiting process's port link.
            let mut heap = ProcessHeap::with_words(64);
            let reason = from_owned(&reason, &mut heap)
                .unwrap_or_else(|_| Term::atom(arinsal_term::atoms::NORMAL));
            deliver_exit(raw::port_handle(port), false, from, reason, true, false);
        }
        REDS_EXIT
    });
}

/// Port of erts/emulator/beam/io.c (erts_port_connect, set_port_connected), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
pub(crate) fn connect(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    handle: &PortHandle,
    drv: &DriverPort,
    bang: bool,
    from: Pid,
    to: Option<Pid>,
    want_ref: bool,
) -> PortOp {
    let caller = ctx.pid();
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
    let reply = want_ref.then(|| prepare_port_reply(process, ctx, handle));
    let reference = reply.as_ref().map(|(_, reference)| *reference);
    schedule(drv, caller, move |port, _| {
        let done =
            port.is_some_and(|port| set_port_connected(raw::port_handle(port), bang, from, to));
        if let Some((reply, _)) = reply {
            reply.atom(if done { atoms::TRUE } else { atoms::BADARG });
        }
        REDS_CONNECT
    });
    PortOp::Scheduled(reference)
}

/// `erts_schedule_proc2port_signal` prepares the reply before scheduling the port task.
// Port of erts/emulator/beam/io.c (erts_schedule_proc2port_signal), OTP-29.1.1.
fn prepare_port_reply(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    handle: &PortHandle,
) -> (Reply, u64) {
    let reply = Reply::new(process, ctx.pid(), handle.id, Arc::clone(&handle.scheduler));
    set_save_end(process);
    reply
}

/// Queue `badsig` in port-operation order when the port lock is unavailable.
// Port of erts/emulator/beam/io.c (bad_port_signal, port_badsig), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
pub(super) fn bad_port_signal(
    process: &mut Process,
    ctx: Option<&mut RunCtx<'_, crate::Process>>,
    handle: &PortHandle,
    drv: &DriverPort,
    bang: bool,
    bad_output: bool,
    want_ref: bool,
) -> PortOp {
    let caller = process.self_pid().expect("port operation has a caller");
    let badsig_received = move |handle: &PortHandle, current_pid| {
        if bad_output {
            crate::utils::send_error_to_logger_nogl(
                handle.runtime,
                current_pid,
                &format!("Bad value on output port '{}'\n", handle.port_name()),
            );
        }
        if bang {
            signal_badsig(handle, handle.id);
        }
    };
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
            badsig_received(handle, Some(caller));
            drop(imm);
            crate::natives::bif::bump_reds(&mut process.heap.abi.fcalls, &process.psd, REDS_BADSIG);
            return PortOp::Badarg;
        }
        Err(ImmFail::InvalidPort) => return PortOp::Dropped,
        Err(_) => {}
    }
    let reply = want_ref.then(|| {
        let ctx = ctx.expect("synchronous badsig has a scheduler context");
        prepare_port_reply(process, ctx, handle)
    });
    let reference = reply.as_ref().map(|(_, reference)| *reference);
    schedule(drv, caller, move |port, _| {
        if let Some(handle) = port
            .map(raw::port_handle)
            .filter(|handle| handle.is_alive())
        {
            badsig_received(handle, None);
        }
        if let Some((reply, _)) = reply {
            reply.atom(atoms::BADARG);
        }
        REDS_BADSIG
    });
    PortOp::Scheduled(reference)
}

/// Port of erts/emulator/beam/io.c (erts_port_link), OTP-29.1.1.
/// Returns `false` when the port is gone (`ERTS_PORT_OP_BADARG`).
pub(crate) fn link(runtime: &'static crate::process::Runtime, drv: &DriverPort, pid: Pid) -> bool {
    let id = drv.id();
    let scheduler = runtime.scheduler().expect("ports have a scheduler");
    imm_or_schedule(drv, pid, true, "link", move |port, _| {
        // Port of erts/emulator/beam/io.c (port_sig_link), OTP-29.1.1.
        if let Some(handle) = port
            .map(raw::port_handle)
            .filter(|handle| handle.is_alive())
        {
            let _ = handle
                .links
                .lock()
                .lookup_insert(crate::proc_create::port_peer_link(pid));
            trace_link(runtime, id, pid, "getting_linked");
        } else {
            let node = Message::link_exit_signal(
                id,
                id,
                Term::atom(arinsal_term::atoms::NOPROC),
                None,
                Term::NIL,
            );
            scheduler.proc_queue_signal(id, pid, node);
        }
        REDS_LINK
    })
    .is_ok()
}

/// Execute or schedule a process-to-port unlink with ownership of the operation.
// Port of erts/emulator/beam/io.c (erts_port_unlink, port_sig_unlink), OTP-29.1.1.
pub(super) fn unlink(
    process: &mut Process,
    handle: &PortHandle,
    drv: &DriverPort,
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
            send_unlink_ack(&handle.scheduler, handle.id, operation);
            return Ok(None);
        }
        Err(_) => {}
    }
    let (caller, _) = operation.fields();
    let caller = Pid::from_internal(caller);
    let (reply, reference) = if synchronous {
        let (reply, reference) =
            Reply::new(process, caller, handle.id, Arc::clone(&handle.scheduler));
        let reference = reference_term(process, reference);
        set_save_end(process);
        (Some(reply), Some(reference))
    } else {
        (None, None)
    };
    // erl_port_task.c erts_port_task_schedule: the raw port lookup may fail between
    // the initial lookup and submission. A missing port still invokes port_sig_unlink.
    let id = handle.id;
    let scheduler = handle.runtime.scheduler().expect("ports have a scheduler");
    handle.runtime.ports.with_lookup(id, |task_port| {
        let from = task_port.map_or(Term::atom(atoms::UNDEFINED), |port| port.id);
        let callback = move |port: Option<&DriverPort>, _| {
            if let Some(port) = port {
                port_unlink(raw::port_handle(port), operation);
            } else {
                send_unlink_ack(scheduler, id, operation);
            }
            if let Some(mut reply) = reply {
                reply.from = from;
                reply.atom(atoms::TRUE);
            }
            REDS_UNLINK
        };
        if let Some(task_driver) = task_port.and_then(PortHandle::drv_port_state) {
            schedule(task_driver, caller, callback);
        } else {
            callback(None, SigOp::Abort);
        }
    });
    Ok(reference)
}

/// Complete a port-originated unlink, immediately or from the port task queue.
// Port of erts/emulator/beam/io.c (erts_port_unlink_ack, port_sig_unlink_ack), OTP-29.1.1.
pub(super) fn unlink_ack(
    psd: &std::sync::atomic::AtomicPtr<crate::proc_create::raw::ErtsPSD>,
    fcalls: &mut i32,
    handle: &PortHandle,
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
            schedule(drv, Pid::from_internal(caller), move |port, _| {
                if let Some(port) = port {
                    port_unlink_ack(raw::port_handle(port), operation);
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
    handle: &PortHandle,
    drv: &DriverPort,
    caller: Pid,
    origin: crate::proc_create::ProcessMonitor,
) {
    if demonitor_now(handle, drv, &origin) {
        return;
    }
    schedule(drv, caller, move |port, _| {
        if let Some(port) = port {
            let _ = raw::port_handle(port)
                .lt_monitors
                .lock()
                .remove_target_of(&origin);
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
