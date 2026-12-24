//! Process to port signals of loaded-driver ports: an immediate driver call on the caller's
//! thread when the port is free, otherwise a port task. The signals are in `output`,
//! `control` (control, call, info) and `exit` (exit, connect, link, unlink, monitor).
//!
//! Port of erts/emulator/beam/io.c (try_imm_drv_call, erts_schedule_proc2port_signal,
//! port_sched_op_reply, erts_port_output, erts_port_exit, erts_port_connect,
//! erts_port_link, erts_port_unlink, erts_port_control), OTP-29.1.1.

use super::*;
use crate::ProcRef;
use crate::drv::port_task::{
    ErtsPortTaskHandle, INVALID_CALLER, ImmFail, OutputBuf, OutputvBuf, PT_FLG_ASYNC_NOSUSPEND,
    PT_FLG_NOSUSPEND, PT_FLG_WAIT_BUSY, PTS_FLG_BUSY_PORT, PTS_FLG_EXIT, PTS_FLG_PARALLELISM,
    PTS_FLGS_BUSY, PTS_FLGS_FORCE_SCHEDULE_OP, ScheduledOutput, ScheduledOutputv, SigCallback,
    SigOp, SmallWriteVec, erts_port_task_tmp_handle_detach,
};
use crate::drv::{ControlReply, ErlIOVec, Port, SFLGS_DEAD, SFLGS_INVALID_LOOKUP};
use arinsal_external::external_dec_size::erts_decode_ext_size;
use arinsal_external::external_dec_term::erts_decode_ext;
use arinsal_term::{Atom, HeapFactory, VecHeap, atoms, message::NodeFragment};
use std::cell::Cell;

mod control;
mod exit;
mod output;
pub(crate) use control::control;
pub(in crate::port) use control::{call, info};
pub(in crate::port) use exit::{bad_port_signal, unlink, unlink_ack};
pub(crate) use exit::{connect, demonitor, exit, exit_for_process_termination, link, monitor};
pub(crate) use output::{inet_send, keep_preloaded_port_command, output, output_async};

// Port of erts/emulator/beam/erl_port.h:362-381 (ERTS_PORT_REDS_*), OTP-29.1.1.
const CONTEXT_REDS: i32 = 4000;
const REDS_CMD_OUTPUTV: i32 = CONTEXT_REDS / 100;
const REDS_CMD_OUTPUT: i32 = CONTEXT_REDS / 100;
const REDS_EXIT: i32 = CONTEXT_REDS / 100;
const REDS_CONNECT: i32 = CONTEXT_REDS / 200;
const REDS_BADSIG: i32 = CONTEXT_REDS / 200;
const REDS_LINK: i32 = CONTEXT_REDS / 200;
pub(in crate::port) const REDS_UNLINK: i32 = CONTEXT_REDS / 200;
pub(in crate::port) const REDS_UNLINK_ACK: i32 = CONTEXT_REDS / 200;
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
    BusyScheduled(Option<[u32; 3]>),
    /// `ERTS_PORT_OP_SCHEDULED`, with the reply reference of a synchronous operation.
    Scheduled(Option<[u32; 3]>),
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
    reference: [u32; 3],
    pub(crate) payload: ProcSigPayload,
}

/// The operation-specific union of `ErtsProc2PortSigData`. The owner of the task state
/// consumes driver buffers and signal objects even when the operation aborts.
pub(crate) enum ProcSigPayload {
    Badsig,
    Output {
        from: Pid,
        size: usize,
        buf: ScheduledOutput,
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
        data: Cell<Option<control::ScheduledControl>>,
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
    fn new(caller: u64, flags: u32, reference: Option<[u32; 3]>, payload: ProcSigPayload) -> Self {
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

    fn reply_atom(&self, port: Option<Port>, atom: Atom) {
        if self.flags & SIG_REPLY != 0 && self.caller != INVALID_CALLER {
            // `prt ? prt->common.id : am_undefined`.
            let from = port.map_or(Term::atom(atoms::UNDEFINED), |port| port.id());
            port_sched_op_reply(
                Pid::from_data(self.caller),
                from,
                self.reference,
                Term::atom(atom),
            );
        }
    }
}

/// The reference term of a reply on the caller's heap (`erts_proc_store_ref`).
// Port of erts/emulator/beam/io.c:1188 (erts_schedule_proc2port_signal), OTP-29.1.1.
pub(crate) fn reference_term(p: &mut crate::CP<'_>, reference: [u32; 3]) -> Term {
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    Term::local_ref(&mut heap, reference)
}

// Port of erts/emulator/beam/io.c (port_sched_op_reply), OTP-29.1.1.
// Port of erts/emulator/beam/io.c:1132 (port_sched_op_reply), OTP-29.1.1.
pub(in crate::port) fn port_sched_op_reply(to: Pid, from: Term, reference: [u32; 3], value: Term) {
    // `rp = erts_proc_lookup_raw(to)`.
    crate::erl_process::proc_tab_lookup_raw(to, |receiver| {
        let words = if value.is_immed() {
            0
        } else {
            arinsal_term::size_object(value)
        };
        queue_port_sched_op_reply(receiver, from, reference, words, |heap| {
            if value.is_immed() {
                Some(value)
            } else {
                Some(arinsal_term::copy_struct(value, heap, words))
            }
        });
    });
}

// Port of erts/emulator/beam/io.c:1109 (queue_port_sched_op_reply), OTP-29.1.1.
fn queue_port_sched_op_reply(
    receiver: &ProcRef,
    from: Term,
    reference: [u32; 3],
    words: usize,
    build: impl FnOnce(&mut HeapFactory) -> Option<Term>,
) -> bool {
    let mut rp_locks = 0;
    let Some((mp, msg, hp)) = Message::erts_factory_message_create(
        Some(receiver),
        &mut rp_locks,
        REPLY_WORDS + words,
        |heap| build(heap).map(|value| wrap_port_reply(heap, reference, value)),
    ) else {
        return false;
    };
    crate::erts_queue_message(receiver, rp_locks, mp, msg, from, None);
    drop(hp);
    true
}

// Port of erts/emulator/beam/io.c:1109 (queue_port_sched_op_reply), OTP-29.1.1.
fn wrap_port_reply(heap: &mut HeapFactory, reference: [u32; 3], value: Term) -> Term {
    let mut builder = TermBuilder::new(heap);
    let reference = builder.local_ref(reference);
    builder.tuple2(reference, value)
}

fn caller_data(pid: Pid) -> u64 {
    pid.data()
}

/// `erts_schedule_proc2port_signal` prepares the reply before scheduling the port task.
// Port of erts/emulator/beam/io.c:1187 (erts_schedule_proc2port_signal, erts_make_ref_in_array),
// OTP-29.1.1.
fn prepare_port_reply(p: &mut crate::CP<'_>) -> [u32; 3] {
    let mut reference = [0; 3];
    crate::unique::erts_make_ref_in_array(&mut reference);
    set_save_end(p);
    reference
}

// Port of erts/emulator/beam/io.c (erts_schedule_proc2port_signal), OTP-29.1.1.
fn schedule(
    port: Port,
    caller: Pid,
    flags: u32,
    reference: Option<[u32; 3]>,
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
