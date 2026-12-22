//! `ethr_mutex` and `ethr_cond` of the C library, for macOS, which has no futex.
// Port of erts/lib_src/pthread/ethr_mutex.c and erts/include/internal/pthread/ethr_mutex.h
// (pthread ethr_mutex, ethr_cond), OTP-29.1.1.

use std::cell::UnsafeCell;

/// The state of an `ethr_mutex`.
pub struct MutexWord(UnsafeCell<libc::pthread_mutex_t>);

// SAFETY: pthread serializes access, and `EthrMutex` acquires only a pinned mutex.
unsafe impl Sync for MutexWord {}

impl MutexWord {
    pub(super) const fn new() -> Self {
        Self(UnsafeCell::new(libc::PTHREAD_MUTEX_INITIALIZER))
    }

    #[inline]
    pub(super) fn lock(&self) {
        // SAFETY: the mutex is initialized and pinned (`EthrMutex::lock`).
        assert_eq!(unsafe { libc::pthread_mutex_lock(self.0.get()) }, 0);
    }

    #[inline]
    pub(super) fn try_lock(&self) -> bool {
        // SAFETY: as for lock; failure leaves the mutex unowned by the caller.
        match unsafe { libc::pthread_mutex_trylock(self.0.get()) } {
            0 => true,
            libc::EBUSY => false,
            error => panic!("ethr_mutex_trylock: {error}"),
        }
    }

    #[inline]
    pub(super) fn unlock(&self) {
        // SAFETY: `EthrMutex` calls it only for the thread that holds the mutex.
        assert_eq!(unsafe { libc::pthread_mutex_unlock(self.0.get()) }, 0);
    }

    /// `ethr_mutex_destroy`: `EBUSY` for a held mutex.
    pub(super) fn destroy(&self) -> i32 {
        // SAFETY: the owner of the mutex destroys it once, when nobody uses it any longer.
        unsafe { libc::pthread_mutex_destroy(self.0.get()) }
    }
}

/// The state of an `ethr_cond`.
pub struct CondWord(UnsafeCell<libc::pthread_cond_t>);

// SAFETY: pthread synchronizes wait and signal on the initialized, pinned condition variable.
unsafe impl Sync for CondWord {}

impl CondWord {
    /// `ethr_cond_init`.
    pub const fn new() -> Self {
        Self(UnsafeCell::new(libc::PTHREAD_COND_INITIALIZER))
    }

    /// `ethr_cond_wait`: the calling thread holds `mutex` before and after.
    pub(super) fn wait(&self, mutex: &MutexWord) {
        // SAFETY: both objects are initialized and pinned, and the caller holds the mutex.
        let error = unsafe { libc::pthread_cond_wait(self.0.get(), mutex.0.get()) };
        assert_eq!(error, 0);
    }

    /// Wakes one waiter (`ethr_cond_signal`) or all of them (`ethr_cond_broadcast`).
    pub fn signal(&self, all: bool) {
        // SAFETY: the condition variable is initialized and pinned.
        let error = unsafe {
            if all {
                libc::pthread_cond_broadcast(self.0.get())
            } else {
                libc::pthread_cond_signal(self.0.get())
            }
        };
        assert_eq!(error, 0);
    }

    /// `ethr_cond_destroy`.
    pub fn destroy(&self) {
        // SAFETY: the owner destroys it once, when nobody waits any longer.
        assert_eq!(unsafe { libc::pthread_cond_destroy(self.0.get()) }, 0);
    }
}

impl Default for CondWord {
    fn default() -> Self {
        Self::new()
    }
}
