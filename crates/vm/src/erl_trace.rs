//! The system message dispatcher.
//!
//! Port of erts/emulator/beam/erl_trace.c (`enqueue_sys_msg`, `sys_msg_dispatcher_func`,
//! `sys_msg_disp_failure`, `erts_queue_error_logger_message`), OTP-29.1.1. Producers queue
//! system messages (`system_monitor`, `system_profile` and logger events); one dispatcher
//! thread delivers them in order. `SYS_MSG_TYPE_PROC_MSG` is sent by `erts_send_sys_msg_proc`.

use crate::erl_printf::{printf_t, write_f_add_cr};
use crate::erl_process::proc_ref;
use crate::process::Message;
use crate::trace::ErtsTracer;
use crate::{MessageNode, Pid, ProcRef, Process, erts_thr_progress_unmanaged_delay, psflg};
use arinsal_term::raw::{Cons, Tuple};
use arinsal_term::{Term, atoms};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

mod raw;
pub(crate) mod system_monitor;

use raw::{SYS_MESSAGE_QUEUE, SysMessageQueue};

/// `SYS_MSG_TYPE_*`, used by the system message dispatcher.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub(crate) enum SysMsgType {
    ProcMsg,
    Sysmon,
    Sysprof,
    Errlgr,
}

#[repr(C)]
struct SysMsgQ {
    ty: SysMsgType,
    session: Option<crate::trace::raw::SessionRef>,
    from: Term,
    to: Term,
    term: Term,
    heap: Option<arinsal_term::message::MessageHeap>,
}

static SYSTEM_LOGGER: AtomicU64 = AtomicU64::new(Term::atom(atoms::LOGGER).word());

/// Read the default error logger destination.
// Port of erl_trace.c (erts_get_system_logger), OTP-29.1.1.
pub(crate) fn erts_get_system_logger() -> Term {
    Term::from_immed_word(SYSTEM_LOGGER.load(Ordering::Relaxed))
        .expect("system_logger is an atom or pid")
}

/// Replace the default error logger destination.
// Port of erl_trace.c (erts_set_system_logger), OTP-29.1.1.
pub(crate) fn erts_set_system_logger(logger: Term) -> Term {
    if logger != Term::atom(arinsal_term::atoms::LOGGER)
        && logger != Term::atom(arinsal_term::atoms::UNDEFINED)
        && logger.as_pid().is_none()
    {
        return Term::NON_VALUE;
    }
    Term::from_immed_word(SYSTEM_LOGGER.swap(logger.word(), Ordering::Relaxed))
        .expect("system_logger is an atom or pid")
}

/// `erts_cpu_timestamp`: set by `trace(all, true, [cpu_timestamp])`; a `timestamp` of a trace
/// or profile message is then the CPU time.
// Port of erts/emulator/beam/erl_trace.c (erts_cpu_timestamp), OTP-29.1.1.
pub(crate) static ERTS_CPU_TIMESTAMP: AtomicBool = AtomicBool::new(false);

/// `system_seq_tracer` and `system_profile`, protected by `sys_trace_rwmtx`.
struct SystemTraceGlobals {
    system_seq_tracer: ErtsTracer,
    /// `NIL`, or the internal pid or port of the system profiler.
    system_profile: Term,
}

use raw::{with_system_trace_read, with_system_trace_write};

/// Run `f` with `sys_trace_rwmtx` held for read: it also guards the `new_procs_*` and
/// `new_ports_*` fields of every trace session.
pub(crate) fn with_sys_trace_rlock<R>(f: impl FnOnce() -> R) -> R {
    with_system_trace_read(|_| f())
}

/// Run `f` with `sys_trace_rwmtx` held for write.
pub(crate) fn with_sys_trace_rwlock<R>(f: impl FnOnce() -> R) -> R {
    with_system_trace_write(|_| f())
}

/// Install `new` as the system sequential tracer and return the old one; `None`
/// (`THE_NON_VALUE`) when `new` is not enabled.
// Port of erts/emulator/beam/erl_trace.c (erts_set_system_seq_tracer), OTP-29.1.1.
pub(crate) fn erts_set_system_seq_tracer(new: ErtsTracer) -> Option<ErtsTracer> {
    if !new.is_nil() && seq_tracer_status(new.word()) != Term::atom(atoms::TRACE) {
        return None;
    }
    Some(with_system_trace_write(|globals| {
        std::mem::replace(&mut globals.system_seq_tracer, new)
    }))
}

/// The word of the system sequential tracer, which is removed first when it is gone. It is
/// valid until this thread's next thread progress.
// Port of erts/emulator/beam/erl_trace.c (erts_get_system_seq_tracer), OTP-29.1.1.
pub(crate) fn erts_get_system_seq_tracer() -> Term {
    let tracer = with_system_trace_read(|globals| globals.system_seq_tracer.word());
    if tracer != Term::NIL && seq_tracer_status(tracer) == Term::atom(atoms::REMOVE) {
        drop(erts_set_system_seq_tracer(ErtsTracer::nil()));
        return Term::NIL;
    }
    tracer
}

fn seq_tracer_status(tracer: Term) -> Term {
    crate::trace::call_enabled_tracer(
        tracer,
        None,
        crate::trace::ErtsTracerOpt::Enabled,
        Term::atom(atoms::TRACE_STATUS),
        Term::atom(atoms::UNDEFINED),
    )
}

/// Replace the process-wide system profiler destination.
// Port of erts/emulator/beam/erl_trace.c (`erts_set_system_profile`), OTP-29.1.1.
pub(crate) fn erts_set_system_profile(profile: Term) {
    debug_assert!(profile == Term::NIL || profile.is_pid() || profile.is_port());
    with_system_trace_write(|globals| globals.system_profile = profile);
}

/// Read the process-wide system profiler destination.
// Port of erts/emulator/beam/erl_trace.c (`erts_get_system_profile`), OTP-29.1.1.
pub(crate) fn erts_get_system_profile() -> Term {
    with_system_trace_read(|globals| globals.system_profile)
}

/// Reset system trace receivers that are exiting and leave cleanup to the dispatcher.
// Port of erl_trace.c (erts_trace_check_exiting, exiting_reset), OTP-29.1.1.
pub(crate) fn erts_trace_check_exiting(exiting: Pid) {
    use crate::natives::erl_bif_trace::{erts_trace_session_0, erts_trace_session_list_lock};

    let exiting = Term::from(exiting);
    let list = erts_trace_session_list_lock();
    let head = erts_trace_session_0();
    let reset = list.read_with(head, |mut sessions| {
        with_system_trace_read(|_| {
            sessions.any(|session| session.system_monitor.receiver_unlocked() == exiting)
        })
    });
    if reset {
        list.write_with(head, |sessions| {
            with_system_trace_write(|_| {
                for session in sessions {
                    if session.system_monitor.receiver_unlocked() == exiting {
                        session.system_monitor.reset_receiver_unlocked();
                    }
                }
            });
        });
    }
}

/// Initialize tracing once, from `erl_init`.
// Port of erts/emulator/beam/erl_trace.c (erts_init_trace), OTP-29.1.1. The static
// initializers of `system_profile`, `system_seq_tracer` and `system_logger` are their values.
pub(crate) fn erts_init_trace() {
    raw::init_system_trace_lock();
    crate::natives::erl_bif_trace::erts_bif_trace_init();
    init_sys_msg_dispatcher();
    crate::trace::init_tracer_nif();
}

/// The queue and its thread are process-wide, as in erts.
// Port of erts/emulator/beam/erl_trace.c (init_sys_msg_dispatcher), OTP-29.1.1.
fn init_sys_msg_dispatcher() {
    SYS_MESSAGE_QUEUE.init();
    let thr_opts = arinsal_alloc::ethread::EthrThrOpts {
        detached: true,
        name: Some(c"erts_smsg_disp"),
        ..Default::default()
    };
    let mut sys_msg_dispatcher_tid: arinsal_alloc::ethread::ErtsTid = 0;
    arinsal_alloc::ethread::erts_thr_create(
        &mut sys_msg_dispatcher_tid,
        sys_msg_dispatcher_func,
        std::ptr::null_mut(),
        Some(&thr_opts),
    );
}

/// `msg` and `bp` of an `ErtsSysMsgQ`: the term and the message buffer it was built in.
pub(crate) type SysMsg = (Term, Option<arinsal_term::message::MessageHeap>);

/// Port of erl_trace.c `enqueue_sys_msg`: append to the queue and wake the dispatcher.
pub(crate) fn enqueue_sys_msg(ty: SysMsgType, from: Term, to: Term, (term, heap): SysMsg) {
    SYS_MESSAGE_QUEUE.lock().push(
        SysMsgQ {
            ty,
            session: None,
            from,
            to,
            term,
            heap,
        },
        None,
    );
}

/// Snapshot the current active scheduler count under `smq_mtx` while thread progress is blocked.
// Port of erts/emulator/beam/erl_trace.c:399 (erts_system_profile_setup_active_schedulers),
// OTP-29.1.1.
pub(crate) fn erts_system_profile_setup_active_schedulers() {
    let active = crate::erl_process::erts_active_schedulers();
    SYS_MESSAGE_QUEUE.lock().set_active_sched(active);
}

/// Update `active_sched`, build the `{profile, scheduler, ...}` tuple, and enqueue it under one
/// `smq_mtx` critical section so active counts stay strictly ordered in the profiler mailbox.
// Port of erts/emulator/beam/erl_trace.c (profile_scheduler), OTP-29.1.1.
pub(crate) fn enqueue_profile_scheduler(active: bool, build: impl FnOnce(usize) -> SysMsg) {
    let mut locked = SYS_MESSAGE_QUEUE.lock();
    let count = locked.update_active_sched(active);
    let (term, heap) = build(count);
    locked.push(sysprof(Term::NIL, term, heap), None);
}

/// Finish a `{profile, ...}` message of the port or process `from` and enqueue it under
/// `smq_mtx`, so the timestamps `build` takes are in queue order.
// Port of erts/emulator/beam/erl_trace.c (profile_runnable_port, profile_runnable_proc),
// OTP-29.1.1.
pub(crate) fn enqueue_sysprof(from: Term, build: impl FnOnce() -> SysMsg) {
    let mut locked = SYS_MESSAGE_QUEUE.lock();
    let (term, heap) = build();
    locked.push(sysprof(from, term, heap), None);
}

/// A `SYS_MSG_TYPE_SYSPROF` entry: the dispatcher reads the receiver when it delivers.
fn sysprof(from: Term, term: Term, heap: Option<arinsal_term::message::MessageHeap>) -> SysMsgQ {
    SysMsgQ {
        ty: SysMsgType::Sysprof,
        session: None,
        from,
        to: Term::NIL,
        term,
        heap,
    }
}

/// Queue a monitor event under the trace-session list read lock.
// Port of erl_trace.c (monitor_generic, enqueue_sys_msg), OTP-29.1.1.
pub(crate) fn enqueue_sysmon(
    from: Term,
    session: &crate::trace::ErtsTraceSession,
    (term, heap): SysMsg,
) {
    SYS_MESSAGE_QUEUE.lock().push(
        SysMsgQ {
            ty: SysMsgType::Sysmon,
            session: None,
            from,
            to: session.system_monitor.receiver_unlocked(),
            term,
            heap,
        },
        Some(session),
    );
}

/// Queue one error logger message with the current destination.
// Port of erl_trace.c (erts_queue_error_logger_message), OTP-29.1.1.
pub(crate) fn erts_queue_error_logger_message(from: Term, (term, heap): SysMsg) {
    SYS_MESSAGE_QUEUE.lock().push(
        SysMsgQ {
            ty: SysMsgType::Errlgr,
            session: None,
            from,
            to: erts_get_system_logger(),
            term,
            heap,
        },
        None,
    );
}

/// `func(from, to, msg, bp)` of each system message the dispatcher has not delivered yet: those
/// still queued and those left of the batch it delivers. `to` is the receiver the dispatcher
/// reads, `NIL` for a `SYS_MSG_TYPE_PROC_MSG`. The caller blocks thread progress.
// Port of erts/emulator/beam/erl_trace.c:2866 (erts_debug_foreach_sys_msg_in_q), OTP-29.1.1.
pub(crate) fn erts_debug_foreach_sys_msg_in_q(
    mut func: impl FnMut(Term, Term, Term, Option<&arinsal_term::message::MessageHeap>),
) {
    raw::erts_debug_foreach_sys_msg_in_q(&SYS_MESSAGE_QUEUE, |sm| {
        let to = match sm.ty {
            SysMsgType::Sysmon => sm
                .session
                .as_ref()
                .expect("system monitor queue session")
                .get()
                .system_monitor
                .receiver_unlocked(),
            SysMsgType::Sysprof => erts_get_system_profile(),
            SysMsgType::Errlgr => erts_get_system_logger(),
            SysMsgType::ProcMsg => Term::NIL,
        };
        if !sm.term.is_non_value() {
            func(sm.from, to, sm.term, sm.heap.as_ref());
        }
    });
}

/// Port of erl_trace.c `erts_send_sys_msg_proc`: `SYS_MSG_TYPE_PROC_MSG` to a pid, delivered by
/// the dispatcher thread.
pub(crate) fn send_sys_msg_proc(from: Pid, to: Pid, msg: SysMsg) {
    let Some(to) = to.to_term() else {
        return;
    };
    enqueue_sys_msg(SysMsgType::ProcMsg, from.into(), to, msg);
}

// Port of erl_trace.c (sys_msg_dispatcher_func), OTP-29.1.1.
extern "C" fn sys_msg_dispatcher_func(_unused: *mut std::ffi::c_void) -> *mut std::ffi::c_void {
    let smq: &'static SysMessageQueue = &SYS_MESSAGE_QUEUE;
    use crate::{
        erts_thr_progress_active, erts_thr_progress_finalize_wait, erts_thr_progress_prepare_wait,
    };

    let tpd = raw::register_dispatcher(smq);
    loop {
        let mut state = smq.lock();
        state.free_previous();
        let end_wait = state.is_empty();
        if end_wait {
            state.set_waiting(true);
            drop(state);
            erts_thr_progress_active(tpd, false);
            erts_thr_progress_prepare_wait(tpd);
            state = smq.lock();
        }
        while state.is_empty() {
            if state.waiting() {
                state.wait();
            }
            if !state.is_empty() {
                break;
            }
            state.set_waiting(true);
            drop(state);
            erts_thr_progress_finalize_wait(tpd);
            erts_thr_progress_prepare_wait(tpd);
            state = smq.lock();
        }
        let batch = state.take_batch();
        drop(state);
        if end_wait {
            erts_thr_progress_finalize_wait(tpd);
            erts_thr_progress_active(tpd, true);
        }
        batch.for_each(
            || {
                if crate::thr_progress::erts_thr_progress_update(tpd) {
                    crate::thr_progress::erts_thr_progress_leader_update(tpd);
                }
            },
            |smqp| {
                debug_assert!(!smqp.term.is_non_value());
                dispatch(smqp);
                drop(smqp.heap.take());
                smqp.term = Term::NON_VALUE;
            },
        );
    }
}

// The per-message body of `sys_msg_dispatcher_func`.
fn dispatch(smqp: &mut SysMsgQ) {
    let mut receiver = if smqp.ty == SysMsgType::Sysprof {
        erts_get_system_profile()
    } else {
        smqp.to
    };
    // SYSMON and SYSPROF: `smqp->from == receiver` drops the message.
    if matches!(smqp.ty, SysMsgType::Sysmon | SysMsgType::Sysprof) && smqp.from == receiver {
        return;
    }
    if let Some(pid) = Pid::from_term(receiver) {
        let queued = crate::erl_process::erts_proc().erts_proc_lookup_raw(pid, |proc| {
            proc.queue_dispatched_system_message(|| {
                (Message::from_system_message(smqp.heap.take()), smqp.term)
            })
        });
        if queued == Some(true) {
            return;
        }
        if smqp.ty != SysMsgType::Errlgr {
            return disp_failure(smqp, receiver);
        }
        // Bad logger process: reset to the kernel `logger` process and retry.
        erts_set_system_logger(Term::atom(arinsal_term::atoms::LOGGER));
        receiver = Term::atom(atoms::LOGGER);
    }
    if receiver == Term::atom(atoms::LOGGER) {
        let queued = crate::register::erts_whereis_process(atoms::LOGGER, |proc| {
            smqp.from.word() == proc.pid().word()
                || proc.queue_dispatched_system_message(|| {
                    (Message::from_system_message(smqp.heap.take()), smqp.term)
                })
        });
        if queued != Some(true) {
            disp_failure(smqp, receiver);
        }
    } else if receiver == Term::atom(atoms::UNDEFINED) {
    } else if !receiver.is_port()
        || crate::port::erts_port()
            .id2port_sflgs(receiver, crate::drv::SFLGS_INVALID_TRACER_LOOKUP, |port| {
                write_sys_msg_to_port(&port, smqp.term);
            })
            .is_none()
    {
        disp_failure(smqp, receiver);
    }
}

// Port of erl_trace.c (write_sys_msg_to_port), OTP-29.1.1.
fn write_sys_msg_to_port(trace_port: &crate::port::Port, message: Term) {
    let mut buffer =
        arinsal_external::encode_term_to_binary(message).expect("Internal error: System limit");
    let size = buffer.len();
    buffer.push(0);
    trace_port.erts_raw_port_command(&mut buffer[..size]);
}

// Port of erl_trace.c `sys_msg_disp_failure`.
fn disp_failure(smqp: &SysMsgQ, receiver: Term) {
    match smqp.ty {
        // sys_msg_disp_failure has no PROC_MSG case: a dead receiver drops the message.
        SysMsgType::ProcMsg => {}
        SysMsgType::Sysmon => {
            let session = smqp
                .session
                .as_ref()
                .expect("system monitor queue session")
                .get();
            let monitor = &session.system_monitor;
            if receiver == Term::NIL && !monitor.settings().enabled() {
                return;
            }
            arinsal_thr_progress::erts_thr_progress_block();
            if receiver == monitor.receiver_unlocked() || receiver == Term::NIL {
                system_monitor::clear(session);
            }
            arinsal_thr_progress::erts_thr_progress_unblock();
        }
        SysMsgType::Sysprof => {
            if receiver == Term::NIL && !crate::natives::misc::profile_any_enabled() {
                return;
            }
            arinsal_thr_progress::erts_thr_progress_block();
            if receiver == erts_get_system_profile() || receiver == Term::NIL {
                crate::natives::misc::system_profile_clear();
            }
            arinsal_thr_progress::erts_thr_progress_unblock();
        }
        SysMsgType::Errlgr => {
            // erts_fprintf(stderr, ...): sys.c sets erts_printf_add_cr_to_stderr, so the
            // stream callback is write_f_add_cr.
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
                    line.push(b'\n');
                    write_f_add_cr(&mut std::io::stderr().lock(), &line);
                }
                None => {
                    let mut line = format!("{NO_LOGGER} unexpected logger message: ").into_bytes();
                    line.extend(printf_t(msg, -1));
                    line.push(b'\n');
                    write_f_add_cr(&mut std::io::stderr().lock(), &line);
                }
            }
        }
    }
}

impl ProcRef {
    /// Queue the dispatcher's `am_system` message while holding the receiver's MSGQ lock.
    // Port of erts/emulator/beam/erl_trace.c (sys_msg_dispatcher_func, queue_proc_msg) and
    // erl_message.c (erts_queue_message), OTP-29.1.1.
    pub(crate) fn queue_dispatched_system_message(
        &self,
        new_message: impl FnOnce() -> (MessageNode, Term),
    ) -> bool {
        // `erts_pid2proc(NULL, 0, receiver, ERTS_PROC_LOCKS_MSG_SEND)`.
        let mut msgq = self.lock_msgq();
        if self
            .proc_state()
            .read_nob()
            .intersects(psflg::FREE | psflg::EXITING)
        {
            return false;
        }
        let (mp, msg) = new_message();
        let from = Term::atom(atoms::SYSTEM);
        crate::erts_queue_message(self, 0, mp, msg, from, Some(&mut msgq));
        drop(msgq);
        true
    }
}

impl Process {
    /// `profile_runnable_proc(p, status)` of `process`: reads `p->current` and `p->i` without
    /// the main lock, as the callers hold at most `ERTS_PROC_LOCK_STATUS`.
    // Port of erts/emulator/beam/erl_trace.c:2357 (profile_runnable_proc), OTP-29.1.1.
    pub(crate) fn profile_runnable_proc(&self, active: bool) {
        let delay = erts_thr_progress_unmanaged_delay();
        let exiting = self.proc_state().read_nob().intersects(psflg::EXITING);
        let (current, i) = proc_ref::raw::code_location(self);
        crate::natives::misc::profile_runnable_proc(self.pid(), exiting, current, i, active, delay);
    }
}
