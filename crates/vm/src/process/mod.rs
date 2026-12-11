//! Scheduler adapter and message envelopes for BEAM processes.

use crate::{Config, Event, Pid, Scheduler};
use crate::{Process, Vm};

/// erts' `Process *c_p`: the running VM process, with whole-struct provenance.
// Port of erts/emulator/beam/erl_process.h (`Process *c_p`), OTP-29.1.1.
pub(crate) type CP<'a> = crate::CP<'a>;
/// erts' `ErtsSchedulerData *esdp` of the VM: monomorphic over the VM process, as erts' is.
// Port of erts/emulator/beam/erl_process.h:687 (struct ErtsSchedulerData_), OTP-29.1.1.
pub(crate) type ErtsSchedulerData = crate::ErtsSchedulerData;
use arinsal_term::{ProcessHeap, Term, TermBuilder, size_object};
use std::sync::atomic::Ordering;

mod executor;
pub(crate) mod executor_run;
mod exit;
mod gc;
mod gc_roots;
#[cfg(test)]
mod layout_tests;
use crate::erl_proc_sig_queue::links;
pub(crate) use links::{erts_proc_sig_send_unlink, erts_proc_sig_send_unlink_ack};
pub(crate) mod max_heap;
use crate::erl_message as message;
mod message_queue;
use crate::erl_proc_sig_queue::receive;
mod registers;
mod runtime;
pub(crate) mod schedule;
mod send;
pub(crate) use self::send::erts_enif_send_copy;
use crate::erl_proc_sig_queue::handle as sig_queue;
pub(crate) use sig_queue::{
    FlushSignals, RpcArg, erts_proc_sig_new_unlink_id, erts_proc_sig_send_rpc_request,
    erts_proc_sig_send_rpc_request_prio,
};
mod spawn_eval;
pub(crate) use self::spawn_eval::{
    erl_init_tables, erts_init_scheduling, erts_start_schedulers, schedule_spawn,
    spawn_mfa_unscheduled,
};

pub(crate) use self::executor::*;
use self::gc::*;
pub(crate) use self::max_heap::*;
pub(crate) use self::message::*;
pub(crate) use self::message_queue::*;
pub(crate) use self::receive::*;
pub(crate) use self::runtime::*;
pub(crate) use self::sig_queue::*;

/// Offset of the process state word (`c_p->state`, [`crate::psflg`]) from `c_p`, the
/// native prefix at the start of a process. Generated code tests `ERTS_PSFLG_*` bits at this
/// offset, as erts code reads `offsetof(Process, state)`.
// Port of erts/emulator/beam/erl_process.h (`erts_atomic32_t state` in `struct process`),
// OTP-29.1.1.
pub const PROCESS_STATE_OFFSET: usize = crate::process_state_offset();
/// Offset of `c_p->def_arg_reg[5]` from `c_p`: the slot process_main keeps `REDS_IN` in
/// ([`crate::Process::reds_in`]).
// Port of erts/emulator/beam/erl_process.h (`Eterm def_arg_reg[6]` in `struct process`),
// OTP-29.1.1.
pub const PROCESS_DEF_ARG_REG5_OFFSET: usize = arinsal_term::ProcessHeap::DEF_ARG_REG5_OFFSET;
/// Offset of `c_p->flags` ([`arinsal_term::pflags`]) from `c_p`.
// Port of erts/emulator/beam/erl_process.h (`Uint32 flags` in `struct process`), OTP-29.1.1.
pub const PROCESS_FLAGS_OFFSET: usize =
    std::mem::offset_of!(crate::Process, heap) + arinsal_term::ProcessHeap::FLAGS_OFFSET;
// x86-64 Linux offsets, one word lower after `frame_pointer` elsewhere.
const _: () = assert!(PROCESS_FLAGS_OFFSET == 124 - arinsal_term::NO_FRAME_POINTER_SHIFT);
/// Offset of `c_p->mbuf` (the heap fragment list head) from `c_p`. Generated code compares it
/// with null after a light BIF, as erts does.
// Port of erts/emulator/beam/erl_process.h (`ErlHeapFragment* mbuf` in `struct process`),
// OTP-29.1.1.
pub const PROCESS_MBUF_OFFSET: usize =
    std::mem::offset_of!(crate::Process, heap) + arinsal_term::ProcessHeap::MBUF_OFFSET;
/// Offset of `c_p->mbuf_sz` from `c_p`.
// Port of erts/emulator/beam/erl_process.h (`Uint mbuf_sz` in `struct process`), OTP-29.1.1.
pub const PROCESS_MBUF_SZ_OFFSET: usize =
    std::mem::offset_of!(crate::Process, heap) + arinsal_term::ProcessHeap::MBUF_SZ_OFFSET;
const _: () = assert!(
    PROCESS_MBUF_OFFSET == 544 - arinsal_term::NO_FRAME_POINTER_SHIFT
        && PROCESS_MBUF_SZ_OFFSET == 568 - arinsal_term::NO_FRAME_POINTER_SHIFT
);
const _: () = assert!(std::mem::offset_of!(crate::Process, heap) == 0);

/// `sig_qs` of `struct process`: the message queue (`first`, `last`, `save`, `mq_len`) and the
/// middle queue (`cont`) at fixed offsets from `c_p`. Generated code loads `*sig_qs.save` to
/// peek the message a receive looks at, as erts reads `offsetof(Process, sig_qs.save)`.
// Port of erts/emulator/beam/erl_message.h (`ErtsSignalPrivQueues`) and erl_process.h
// (`ErtsSignalPrivQueues sig_qs` in `struct process`), OTP-29.1.1.
const PROCESS_SIGQ_OFFSET: usize = std::mem::offset_of!(arinsal_term::NativeAbi, sig_qs);
/// Offset of `c_p->sig_qs.first` from `c_p`.
pub const PROCESS_SIGQ_FIRST_OFFSET: usize =
    PROCESS_SIGQ_OFFSET + std::mem::offset_of!(arinsal_term::ErtsSignalPrivQueues, first);
/// Offset of `c_p->sig_qs.last` from `c_p`.
pub const PROCESS_SIGQ_LAST_OFFSET: usize =
    PROCESS_SIGQ_OFFSET + std::mem::offset_of!(arinsal_term::ErtsSignalPrivQueues, last);
/// Offset of `c_p->sig_qs.save` from `c_p`.
pub const PROCESS_SIGQ_SAVE_OFFSET: usize =
    PROCESS_SIGQ_OFFSET + std::mem::offset_of!(arinsal_term::ErtsSignalPrivQueues, save);
/// Offset of `c_p->sig_qs.mq_len` from `c_p`.
pub const PROCESS_SIGQ_MQ_LEN_OFFSET: usize =
    PROCESS_SIGQ_OFFSET + std::mem::offset_of!(arinsal_term::ErtsSignalPrivQueues, mq_len);
/// Offset of `c_p->sig_qs.cont` (the first signal of the middle queue) from `c_p`.
pub const PROCESS_SIGQ_CONT_OFFSET: usize =
    PROCESS_SIGQ_OFFSET + std::mem::offset_of!(arinsal_term::ErtsSignalPrivQueues, cont);
/// `offsetof(ErtsMessage, m[0])`: the term of a message in its queue node.
// Port of erts/emulator/beam/erl_message.h (`ErtsMessage.m[0]`), OTP-29.1.1.
pub const ERTS_MESSAGE_TERM_OFFSET: usize = MESSAGE_TERM_OFFSET;
const _: () = assert!(
    PROCESS_SIGQ_LAST_OFFSET == PROCESS_SIGQ_FIRST_OFFSET + 8
        && PROCESS_SIGQ_SAVE_OFFSET == PROCESS_SIGQ_FIRST_OFFSET + 16
        && PROCESS_SIGQ_MQ_LEN_OFFSET == PROCESS_SIGQ_FIRST_OFFSET + 24
        && PROCESS_SIGQ_SAVE_OFFSET == 328 - arinsal_term::NO_FRAME_POINTER_SHIFT
        && PROCESS_SIGQ_CONT_OFFSET == 344 - arinsal_term::NO_FRAME_POINTER_SHIFT
        && PROCESS_STATE_OFFSET == 624 - arinsal_term::NO_FRAME_POINTER_SHIFT
        && PROCESS_DEF_ARG_REG5_OFFSET == 184 - arinsal_term::NO_FRAME_POINTER_SHIFT
);

const _: () = assert!(std::mem::offset_of!(arinsal_term::ProcessHeap, abi) == 0);

/// Port of erts/emulator/beam/erl_vm.h:53 (CONTEXT_REDS), OTP-29.1.1.
pub(crate) const CONTEXT_REDS: i32 = 4000;
