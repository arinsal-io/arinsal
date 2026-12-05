//! Port of erts/lib_src/common/ethr_mutex.c (pthread condition variables), OTP-29.1.1.

use super::EthrMutexGuard;
use std::cell::UnsafeCell;
use std::marker::PhantomPinned;
use std::pin::Pin;

/// A pthread `ethr_cond` paired with an `ethr_mutex` at each wait.
#[repr(transparent)]
pub(in crate::ethread) struct EthrCond {
    pt_cond: UnsafeCell<libc::pthread_cond_t>,
    pinned: PhantomPinned,
}

// SAFETY: pthread synchronizes wait and signal on the initialized, pinned condition variable.
unsafe impl Sync for EthrCond {}

impl EthrCond {
    pub(in crate::ethread) const fn new() -> Self {
        Self {
            pt_cond: UnsafeCell::new(libc::PTHREAD_COND_INITIALIZER),
            pinned: PhantomPinned,
        }
    }

    // Port of ethr_mutex.c (ethr_cond_wait), OTP-29.1.1.
    pub(in crate::ethread) fn wait(self: Pin<&Self>, mutex: &mut EthrMutexGuard<'_>) {
        // SAFETY: the pinned condition is initialized and the non-Send token owns the
        // associated pthread mutex. The wait reacquires that same mutex before returning.
        let error = unsafe { libc::pthread_cond_wait(self.pt_cond.get(), mutex.0.pt_mtx.get()) };
        assert_eq!(error, 0);
    }

    // Port of ethr_mutex.c (ethr_cond_signal), OTP-29.1.1.
    pub(in crate::ethread) fn signal(self: Pin<&Self>) {
        // SAFETY: the initialized condition variable is pinned for the call.
        assert_eq!(unsafe { libc::pthread_cond_signal(self.pt_cond.get()) }, 0);
    }
}

impl Drop for EthrCond {
    fn drop(&mut self) {
        // SAFETY: a waiter borrows this condition for the duration of its wait.
        assert_eq!(unsafe { libc::pthread_cond_destroy(self.pt_cond.get()) }, 0);
    }
}
