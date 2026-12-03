//! The system message dispatcher.
//!
//! Port of erts/emulator/beam/erl_trace.c (`enqueue_sys_msg`, `sys_msg_dispatcher_func`,
//! `sys_msg_disp_failure`, `erts_queue_error_logger_message`), OTP-29.1.1. Producers queue
//! system messages (`system_monitor`, `system_profile` and logger events); one dispatcher
//! thread delivers them in order. `SYS_MSG_TYPE_PROC_MSG` is sent by `erts_send_sys_msg_proc`.

use crate::Process;
use crate::natives::sys::{printf_t, reset_system_logger};
use crate::process::{Message, Runtime};
use arinsal_drv::erl_trace::{SYS_MESSAGE_QUEUE, SysMessageQueue, SysMsgQ};
use arinsal_etf::OwnedTerm;
use arinsal_sched::{Pid, Scheduler};
use arinsal_term::raw::{Cons, Tuple};
use arinsal_term::{Term, atoms};
use std::io::Write as _;
use std::sync::{Arc, RwLock};

mod raw;

pub(crate) use arinsal_drv::erl_trace::SysMsgType;

struct NodeHandle {
    scheduler: Arc<Scheduler<Process>>,
    runtime: &'static Runtime,
}

/// `system_seq_tracer` and `system_profile`, protected by `sys_trace_rwmtx`.
struct SystemTraceGlobals {
    system_seq_tracer: Option<Arc<OwnedTerm>>,
    system_profile: Option<OwnedTerm>,
}

static SYSTEM_TRACE_GLOBALS: RwLock<SystemTraceGlobals> = RwLock::new(SystemTraceGlobals {
    system_seq_tracer: None,
    system_profile: None,
});

/// Replace the system sequential tracer and return its previous value.
// Port of erts/emulator/beam/erl_trace.c (`erts_set_system_seq_tracer`), OTP-29.1.1.
pub(crate) fn set_system_seq_tracer(tracer: Option<Arc<OwnedTerm>>) -> Option<Arc<OwnedTerm>> {
    let mut globals = SYSTEM_TRACE_GLOBALS.write().unwrap();
    std::mem::replace(&mut globals.system_seq_tracer, tracer)
}

/// Read a reference-counted system sequential tracer.
// Port of erts/emulator/beam/erl_trace.c (`erts_get_system_seq_tracer`), OTP-29.1.1.
pub(crate) fn get_system_seq_tracer() -> Option<Arc<OwnedTerm>> {
    SYSTEM_TRACE_GLOBALS
        .read()
        .unwrap()
        .system_seq_tracer
        .clone()
}

/// Replace the process-wide system profiler destination.
// Port of erts/emulator/beam/erl_trace.c (`erts_set_system_profile`), OTP-29.1.1.
pub(crate) fn set_system_profile(profile: Option<OwnedTerm>) {
    SYSTEM_TRACE_GLOBALS.write().unwrap().system_profile = profile;
}

/// Read the process-wide system profiler destination.
// Port of erts/emulator/beam/erl_trace.c (`erts_get_system_profile`), OTP-29.1.1.
pub(crate) fn get_system_profile() -> Option<OwnedTerm> {
    SYSTEM_TRACE_GLOBALS.read().unwrap().system_profile.clone()
}

/// Port of erl_trace.c `init_sys_msg_dispatcher`, called from `erts_init_trace` at node start.
/// The queue and its thread are process-wide, as in erts.
pub(crate) fn init_sys_msg_dispatcher(runtime: &'static Runtime) -> Result<(), crate::VmError> {
    let node = NodeHandle {
        scheduler: runtime.scheduler()?.clone(),
        runtime,
    };
    std::thread::Builder::new()
        .name("erts_smsg_disp".into())
        .spawn(move || sys_msg_dispatcher_func(&SYS_MESSAGE_QUEUE, node))
        .expect("system message dispatcher thread");
    Ok(())
}

/// `msg` and `bp` of an `ErtsSysMsgQ`: the term and the message buffer it was built in.
pub(crate) type SysMsg = (Term, Option<arinsal_term::message::MessageHeap>);

/// Port of erl_trace.c `enqueue_sys_msg`: append to the queue and wake the dispatcher.
pub(crate) fn enqueue_sys_msg(ty: SysMsgType, from: Option<Pid>, to: Term, (term, heap): SysMsg) {
    arinsal_drv::erl_trace::enqueue_sys_msg(SysMsgQ {
        ty,
        from: from.and_then(Pid::to_term).unwrap_or(Term::NIL),
        to,
        term,
        heap,
    });
}

/// Port of erl_trace.c `erts_send_sys_msg_proc`: `SYS_MSG_TYPE_PROC_MSG` to a pid, delivered by
/// the dispatcher thread.
pub(crate) fn send_sys_msg_proc(from: Pid, to: Pid, msg: SysMsg) {
    let Some(to) = to.to_term() else {
        return;
    };
    enqueue_sys_msg(SysMsgType::ProcMsg, Some(from), to, msg);
}

// Port of erl_trace.c (sys_msg_dispatcher_func), OTP-29.1.1.
fn sys_msg_dispatcher_func(smq: &'static SysMessageQueue, node: NodeHandle) {
    use arinsal_sched::{
        erts_thr_progress_active, erts_thr_progress_finalize_wait, erts_thr_progress_prepare_wait,
        erts_thr_progress_update,
    };

    raw::register_dispatcher(smq);
    loop {
        let mut state = smq.state.lock().unwrap();
        let end_wait = state.queue.is_empty();
        if end_wait {
            state.wait = true;
            drop(state);
            erts_thr_progress_active(false);
            erts_thr_progress_prepare_wait();
            state = smq.state.lock().unwrap();
        }
        while state.queue.is_empty() {
            if state.wait {
                state = smq.cnd.wait(state).unwrap();
            }
            if !state.queue.is_empty() {
                break;
            }
            state.wait = true;
            drop(state);
            erts_thr_progress_finalize_wait();
            erts_thr_progress_prepare_wait();
            state = smq.state.lock().unwrap();
        }
        let batch = std::mem::take(&mut state.queue);
        drop(state);
        if end_wait {
            erts_thr_progress_finalize_wait();
            erts_thr_progress_active(true);
        }
        for smqp in batch {
            erts_thr_progress_update();
            dispatch(smqp, &node);
        }
    }
}

// The per-message body of `sys_msg_dispatcher_func`.
fn dispatch(smqp: SysMsgQ, node: &NodeHandle) {
    let mut receiver = smqp.to;
    let from = Pid::from_term(smqp.from);
    // SYSMON and SYSPROF: `smqp->from == receiver` drops the message.
    if matches!(smqp.ty, SysMsgType::Sysmon | SysMsgType::Sysprof)
        && from.is_some()
        && from == Pid::from_term(receiver)
    {
        return;
    }
    if let Some(pid) = Pid::from_term(receiver) {
        if node.scheduler.lookup(pid) {
            let msg = Message::from_system_message(smqp.term, smqp.heap);
            let _ = node.scheduler.send(from.unwrap_or(pid), pid, msg);
            return;
        }
        if smqp.ty != SysMsgType::Errlgr {
            return disp_failure(&smqp, receiver, node);
        }
        // Bad logger process: reset to the kernel `logger` process and retry.
        reset_system_logger();
        receiver = Term::atom(atoms::LOGGER);
    }
    if receiver == Term::atom(atoms::LOGGER) {
        let Some(logger) = node.runtime.reg.whereis_proc_str("logger") else {
            return disp_failure(&smqp, receiver, node);
        };
        if from == Some(logger) {
            return;
        }
        let msg = Message::from_system_message(smqp.term, smqp.heap);
        let _ = node.scheduler.send(from.unwrap_or(logger), logger, msg);
    } else if receiver == Term::atom(atoms::UNDEFINED) {
        // dropped
    } else {
        disp_failure(&smqp, receiver, node);
    }
}

// Port of erl_trace.c `sys_msg_disp_failure`.
fn disp_failure(smqp: &SysMsgQ, receiver: Term, node: &NodeHandle) {
    match smqp.ty {
        // sys_msg_disp_failure has no PROC_MSG case: a dead receiver drops the message.
        SysMsgType::ProcMsg => {}
        SysMsgType::Sysmon => {
            if let Some(pid) = Pid::from_term(receiver) {
                crate::natives::erts_debug::system_monitor_clear_receiver(node.runtime, pid);
            }
        }
        SysMsgType::Sysprof => crate::natives::misc::system_profile_clear(),
        SysMsgType::Errlgr => {
            // erts_fprintf(stderr, ...) of an erl node ends the line with CR LF.
            const NO_LOGGER: &str = "(no logger present)";
            let msg = smqp.term;
            let tag_and_args = (|| {
                let outer = Tuple::try_from(msg).ok().filter(|t| t.arity() == 2)?;
                let inner = Tuple::try_from(outer.get(1)?)
                    .ok()
                    .filter(|t| t.arity() == 3)?;
                let third = Tuple::try_from(inner.get(2)?)
                    .ok()
                    .filter(|t| t.arity() == 3)?;
                let args = Cons::try_from(third.get(2)?).ok()?;
                Some((inner.get(0)?, args.head()))
            })();
            // erts_fprintf's `%T` has no precision: the default print budget.
            match tag_and_args {
                Some((tag, first)) => {
                    let mut line = format!("{NO_LOGGER} ").into_bytes();
                    line.extend(printf_t(tag, -1));
                    line.extend_from_slice(b": ");
                    line.extend(printf_t(first, -1));
                    line.extend_from_slice(b"\r\n");
                    let _ = std::io::stderr().write_all(&line);
                }
                None => {
                    let mut line = format!("{NO_LOGGER} unexpected logger message: ").into_bytes();
                    line.extend(printf_t(msg, -1));
                    line.extend_from_slice(b"\r\n");
                    let _ = std::io::stderr().write_all(&line);
                }
            }
        }
    }
}
