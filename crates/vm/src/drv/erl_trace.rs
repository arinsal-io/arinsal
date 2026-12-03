//! Port of erts/emulator/beam/erl_trace.c (ErtsSysMsgQ, enqueue_sys_msg,
//! erts_get_system_logger, erts_set_system_logger), OTP-29.1.1.

use arinsal_term::message::MessageHeap;
use arinsal_term::{Term, atoms};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};

/// `SYS_MSG_TYPE_*`, used by the system message dispatcher.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SysMsgType {
    /// Message to a process.
    ProcMsg,
    /// System monitor event.
    Sysmon,
    /// System profiler event.
    Sysprof,
    /// Error logger event.
    Errlgr,
}

/// The contents of an `ErtsSysMsgQ` entry.
pub struct SysMsgQ {
    /// The dispatch operation.
    pub ty: SysMsgType,
    /// Sending entity, or NIL when there is none.
    pub from: Term,
    /// Destination selected by the sender.
    pub to: Term,
    /// Term backed by the attached message heap or an immediate.
    pub term: Term,
    /// Message heap owned by the queue entry.
    pub heap: Option<MessageHeap>,
}

/// System message queue lock and condition variable (`smq_mtx` and `smq_cnd`).
pub struct SysMessageQueue {
    /// Queue and dispatcher thread-progress state serialized by `smq_mtx`.
    pub state: Mutex<SysMessageQueueState>,
    /// Signaled when a dispatch or thread-progress event is ready.
    pub cnd: Condvar,
}

/// State protected by the system message queue lock.
pub struct SysMessageQueueState {
    /// Pending messages in dispatch order.
    pub queue: VecDeque<SysMsgQ>,
    /// Whether the dispatcher may wait on the condition variable.
    pub wait: bool,
}

/// The system message queue.
pub static SYS_MESSAGE_QUEUE: SysMessageQueue = SysMessageQueue {
    state: Mutex::new(SysMessageQueueState {
        queue: VecDeque::new(),
        wait: false,
    }),
    cnd: Condvar::new(),
};

static SYSTEM_LOGGER: AtomicU64 = AtomicU64::new(Term::atom(atoms::LOGGER).word());

/// Read the default error logger destination.
pub fn erts_get_system_logger() -> Term {
    Term::from_immed_word(SYSTEM_LOGGER.load(Ordering::Relaxed))
        .expect("system_logger is an atom or pid")
}

/// Replace the default error logger destination.
pub fn erts_set_system_logger(logger: Term) -> Term {
    Term::from_immed_word(SYSTEM_LOGGER.swap(logger.word(), Ordering::Relaxed))
        .expect("system_logger is an atom or pid")
}

/// Append a system message and wake the dispatcher.
pub fn enqueue_sys_msg(message: SysMsgQ) {
    SYS_MESSAGE_QUEUE
        .state
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .queue
        .push_back(message);
    SYS_MESSAGE_QUEUE.cnd.notify_one();
}
