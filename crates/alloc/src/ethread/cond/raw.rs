//! Port of erts/lib_src/common/ethr_mutex.c (pthread condition variables), OTP-29.1.1.

use super::{EthrMutex, EthrMutexGuard};
use arinsal_thr_progress::ethread::CondWord;
use std::marker::PhantomPinned;
use std::pin::Pin;

/// An `ethr_cond` paired with an `ethr_mutex` at each wait.
#[repr(transparent)]
pub struct EthrCond {
    word: CondWord,
    pinned: PhantomPinned,
}

impl Default for EthrCond {
    fn default() -> Self {
        Self::new()
    }
}

impl EthrCond {
    /// Port of `ethr_cond_init` (pthread condition variables).
    pub const fn new() -> Self {
        Self {
            word: CondWord::new(),
            pinned: PhantomPinned,
        }
    }

    fn word(self: Pin<&Self>) -> Pin<&CondWord> {
        // SAFETY: the wrapper never moves its word after pinning.
        unsafe { self.map_unchecked(|cond| &cond.word) }
    }

    // Port of ethr_mutex.c (ethr_cond_wait), OTP-29.1.1.
    pub(in crate::ethread) fn wait(self: Pin<&Self>, mutex: &mut EthrMutexGuard<'_>) {
        mutex.cond_wait(self.word());
    }

    /// `ethr_cond_signal`.
    // Port of ethr_mutex.c (ethr_cond_signal), OTP-29.1.1.
    pub fn signal(self: Pin<&Self>) {
        self.word.signal(false);
    }

    /// `ethr_cond_broadcast`.
    // Port of ethr_mutex.c (ethr_cond_broadcast), OTP-29.1.1.
    pub fn broadcast(self: Pin<&Self>) {
        self.word.signal(true);
    }
}

/// `ethr_cond_wait` with a mutex locked without a guard; returns the pthread result.
///
/// # Safety
/// The calling thread owns `mutex`.
// Port of ethr_mutex.c (ethr_cond_wait), OTP-29.1.1.
pub unsafe fn ethr_cond_wait(cond: Pin<&EthrCond>, mutex: Pin<&EthrMutex>) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe { mutex.cond_wait(cond.word()) };
    0
}

/// `ethr_cond_destroy`; returns the pthread result.
///
/// # Safety
/// `cond` points to an initialized condition variable which is not used or dropped afterwards.
// Port of ethr_mutex.c (ethr_cond_destroy), OTP-29.1.1.
pub unsafe fn ethr_cond_destroy(cond: *mut EthrCond) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe { (*cond).word.destroy() };
    0
}

impl Drop for EthrCond {
    fn drop(&mut self) {
        self.word.destroy();
    }
}
