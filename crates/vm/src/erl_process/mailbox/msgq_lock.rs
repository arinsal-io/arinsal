//! The msgq lock held across native calls: a receive that found every queue empty returns to
//! generated code with `ERTS_PROC_LOCKS_MSG_RECEIVE` held, and the wait instruction it reaches
//! releases it from another runtime call. No guard can live across that boundary, so the lock
//! is kept by forgetting its guard and released through the lock word.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:7782-7795 (erts_proc_sig_receive_helper
// returns with the message queue locked) and jit/beam_jit_common.cpp:1188-1256
// (beam_jit_take_receive_lock / beam_jit_wait_locked unlock), OTP-29.1.1.

use crate::proc_ref::raw::{ProcLock, ProcLockGuard};
use crate::process_lock::ERTS_PROC_LOCK_MSGQ;
use crate::process_lock::flags::ErtsProcLock;
use crate::sig_queue::{SignalHost, SignalQueue};

/// Keep the msgq lock of `guard` held after the guard ends.
pub(super) fn keep_locked<T: SignalHost>(guard: ProcLockGuard<'_, SignalQueue<T>>) {
    let _ = guard.keep_locked();
}

/// Release a msgq lock kept by [`keep_locked`].
pub(super) fn release_kept<T: SignalHost>(msgq: &ProcLock<SignalQueue<T>>, lock: &ErtsProcLock) {
    assert!(
        lock.flags_read() & ERTS_PROC_LOCK_MSGQ != 0,
        "the receive holds the msgq lock it releases"
    );
    // The receive protocol: the helper or beam_jit_take_receive_lock took it on this thread
    // and kept it, and exactly one of the wait / timeout runtime calls releases it.
    msgq.unlock_kept(lock, ERTS_PROC_LOCK_MSGQ);
}
