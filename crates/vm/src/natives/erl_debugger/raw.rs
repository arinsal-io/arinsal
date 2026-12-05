//! Port of erts/emulator/beam/erl_debugger.c, OTP-29.1.1.

use crate::Pid;
use crate::code_ix::ErtsCodeBarrier;
use arinsal_alloc::ethread::{ErtsRwMtx, EthrRwMutexReadGuard, EthrRwMutexWriteGuard};
use arinsal_term::Term;
use std::cell::UnsafeCell;
use std::pin::Pin;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

static DEBUGGER_RWMTX: OnceLock<ErtsRwMtx> = OnceLock::new();
// erl_debugger_whereis_0 and erts_internal_notify_breakpoint_hit_3 read this tagged word
// outside the lock. A relaxed atomic preserves that access in Rust.
static DEBUGGER_PID: AtomicU64 = AtomicU64::new(Term::NIL.word());
static DEBUGGER_REF: AtomicU32 = AtomicU32::new(0);

/// Initializes the lock protecting the debugger PID and reference.
// Port of erts/emulator/beam/erl_debugger.c (erts_init_debugger), OTP-29.1.1.
pub(crate) fn erts_init_debugger() {
    assert!(DEBUGGER_RWMTX.set(ErtsRwMtx::new()).is_ok());
}

fn debugger_rwmtx() -> Pin<&'static ErtsRwMtx> {
    let lock = DEBUGGER_RWMTX.get().expect("erts_init_debugger has run");
    // SAFETY: the initialized lock lives at the same address for the emulator lifetime.
    unsafe { Pin::new_unchecked(lock) }
}

pub(super) fn debugger_rlock() -> EthrRwMutexReadGuard<'static> {
    debugger_rwmtx().read()
}

pub(super) fn debugger_rwlock() -> EthrRwMutexWriteGuard<'static> {
    debugger_rwmtx().write()
}

pub(super) fn debugger_pid() -> Option<Pid> {
    let word = DEBUGGER_PID.load(Relaxed);
    // SAFETY: the only stored words are NIL and tagged local pids.
    Pid::from_term(unsafe { Term::from_raw_bits(word) })
}

pub(super) fn set_debugger_pid(_held: &EthrRwMutexWriteGuard<'static>, pid: Option<Pid>) {
    DEBUGGER_PID.store(pid.map_or(Term::NIL.word(), Pid::word), Relaxed);
}

pub(super) fn debugger_ref() -> u32 {
    DEBUGGER_REF.load(Relaxed)
}

pub(super) fn advance_debugger_ref(_held: &EthrRwMutexWriteGuard<'static>) -> u32 {
    let reference = crate::erts_sched_local_random(u64::from(debugger_ref()));
    DEBUGGER_REF.store(reference, Relaxed);
    reference
}

/// The static `finish_line_bp` / `finish_debug_bp` state with the code barrier that
/// hands it from one finisher stage to the next.
// Port of erts/emulator/beam/erl_debugger.c:256-274 (finish_line_bp) and
// beam_debug.c:197-204 (finish_debug_bp), OTP-29.1.1.
pub(super) struct FinishBpState<T> {
    pending: UnsafeCell<T>,
    pub(super) barrier: ErtsCodeBarrier,
}

// SAFETY: the BIF stages the state while holding code modification permission, and each code
// barrier publishes it to exactly one finisher until the last one releases the permission.
unsafe impl<T: Send> Sync for FinishBpState<T> {}

impl<T> FinishBpState<T> {
    pub(super) const fn new(pending: T) -> Self {
        Self {
            pending: UnsafeCell::new(pending),
            barrier: ErtsCodeBarrier::new(),
        }
    }

    pub(super) fn with_pending<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        // SAFETY: the BIF and the barrier callbacks access the state in succession while
        // code modification permission is held. No caller releases it inside the borrow.
        f(unsafe { &mut *self.pending.get() })
    }
}
