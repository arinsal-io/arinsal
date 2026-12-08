//! Port of erts/lib_src/common/ethr_mutex.c (pthread condition variables), OTP-29.1.1.

use super::{EthrMutex, EthrMutexGuard};
use std::cell::UnsafeCell;
use std::marker::PhantomPinned;
use std::pin::Pin;

/// A pthread `ethr_cond` paired with an `ethr_mutex` at each wait.
#[repr(transparent)]
pub struct EthrCond {
    pt_cond: UnsafeCell<libc::pthread_cond_t>,
    pinned: PhantomPinned,
}

// SAFETY: pthread synchronizes wait and signal on the initialized, pinned condition variable.
unsafe impl Sync for EthrCond {}

impl Default for EthrCond {
    fn default() -> Self {
        Self::new()
    }
}

impl EthrCond {
    /// Port of `ethr_cond_init` (pthread condition variables).
    pub const fn new() -> Self {
        Self {
            pt_cond: UnsafeCell::new(libc::PTHREAD_COND_INITIALIZER),
            pinned: PhantomPinned,
        }
    }

    // Port of ethr_mutex.c (ethr_cond_wait), OTP-29.1.1.
    pub(in crate::ethread) fn wait(self: Pin<&Self>, mutex: &mut EthrMutexGuard<'_>) {
        // SAFETY: the pinned condition is initialized and the non-Send token owns the
        // associated pthread mutex. The wait reacquires that same mutex before returning.
        let error =
            unsafe { libc::pthread_cond_wait(self.pt_cond.get(), mutex.mutex().pthread_mutex()) };
        assert_eq!(error, 0);
    }

    /// `ethr_cond_signal`.
    // Port of ethr_mutex.c (ethr_cond_signal), OTP-29.1.1.
    pub fn signal(self: Pin<&Self>) {
        // SAFETY: the initialized condition variable is pinned for the call.
        assert_eq!(unsafe { libc::pthread_cond_signal(self.pt_cond.get()) }, 0);
    }

    /// `ethr_cond_broadcast`.
    // Port of ethr_mutex.c (ethr_cond_broadcast), OTP-29.1.1.
    pub fn broadcast(self: Pin<&Self>) {
        // SAFETY: the initialized condition variable is pinned for the call.
        let error = unsafe { libc::pthread_cond_broadcast(self.pt_cond.get()) };
        assert_eq!(error, 0);
    }
}

/// `ethr_cond_wait` with a mutex locked without a guard; returns the pthread result.
///
/// # Safety
/// The calling thread owns `mutex`.
// Port of ethr_mutex.c (ethr_cond_wait), OTP-29.1.1.
pub unsafe fn ethr_cond_wait(cond: Pin<&EthrCond>, mutex: Pin<&EthrMutex>) -> i32 {
    // SAFETY: both objects are initialized and pinned, and the caller owns the mutex.
    unsafe { libc::pthread_cond_wait(cond.pt_cond.get(), mutex.pthread_mutex()) }
}

/// `ethr_cond_destroy`; returns the pthread result.
///
/// # Safety
/// `cond` points to an initialized condition variable which is not used or dropped afterwards.
// Port of ethr_mutex.c (ethr_cond_destroy), OTP-29.1.1.
pub unsafe fn ethr_cond_destroy(cond: *mut EthrCond) -> i32 {
    // SAFETY: forwarded from the caller; `pt_cond` is the transparent field.
    unsafe { libc::pthread_cond_destroy(cond.cast::<libc::pthread_cond_t>()) }
}

impl Drop for EthrCond {
    fn drop(&mut self) {
        // SAFETY: a waiter borrows this condition for the duration of its wait.
        assert_eq!(unsafe { libc::pthread_cond_destroy(self.pt_cond.get()) }, 0);
    }
}
