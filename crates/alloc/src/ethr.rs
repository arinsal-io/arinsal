//! Thread stack sizes and the per-thread stack limit.
//!
//! Port of erts/lib_src/pthread/ethread.c (`ethr_thr_create` stack size) and
//! erts/lib_src/common/ethr_aux.c (`ethr_set_stacklimit__`, `ethr_get_stacklimit`),
//! OTP-29.1.1. Recursive erts code (the match-spec compiler, PCRE compile) bounds its
//! recursion by this limit instead of a fixed depth.

use arinsal_thr_progress::InitOnceStatic;
use arinsal_thr_progress::ethread::{ErtsTsdKey, erts_tsd_key_create, ethr_tsd_get, ethr_tsd_set};
use std::hint::spin_loop;
use std::sync::atomic::{AtomicU32, Ordering, compiler_fence};

/// Result of destroying a spinlock that is still held.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SpinlockBusy;

/// An ethr spinlock using OTP's macOS arm64 native-atomics implementation.
///
/// Port of erts/include/internal/ethr_optimized_fallbacks.h
/// (`ethr_native_spinlock_*`) and erts/include/internal/ethread.h
/// (`ethr_spinlock_*`), OTP-29.1.1. The configured macOS arm64 build has no
/// `pthread_spin_lock`, so ethr uses an atomic 32-bit word.
#[repr(transparent)]
pub struct EthrSpinlock {
    state: AtomicU32,
}

impl EthrSpinlock {
    /// Initialize an unlocked spinlock.
    // Port of erts/include/internal/ethr_optimized_fallbacks.h (ethr_native_spinlock_init), OTP-29.1.1.
    pub const fn new() -> Self {
        Self {
            state: AtomicU32::new(0),
        }
    }

    /// Acquire the spinlock, polling its state while another thread holds it.
    // Port of erts/include/internal/ethr_optimized_fallbacks.h (ethr_native_spin_lock), OTP-29.1.1.
    #[inline]
    pub fn lock(&self) {
        while self
            .state
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            while self.state.load(Ordering::Relaxed) != 0 {
                spin_loop();
            }
        }
        compiler_fence(Ordering::SeqCst);
    }

    /// Release the spinlock.
    // Port of erts/include/internal/ethr_optimized_fallbacks.h (ethr_native_spin_unlock), OTP-29.1.1.
    #[inline]
    pub fn unlock(&self) {
        debug_assert_eq!(self.state.load(Ordering::Relaxed), 1);
        self.state.store(0, Ordering::Release);
    }

    /// Destroy the spinlock, returning [`SpinlockBusy`] if it remains locked.
    // Port of erts/include/internal/ethr_optimized_fallbacks.h (ethr_native_spinlock_destroy), OTP-29.1.1.
    pub fn destroy(&self) -> Result<(), SpinlockBusy> {
        if self.state.load(Ordering::Relaxed) == 0 {
            Ok(())
        } else {
            Err(SpinlockBusy)
        }
    }
}

impl Default for EthrSpinlock {
    fn default() -> Self {
        Self::new()
    }
}

/// The ERTS spinlock wrapper without lock-checking or lock-counting metadata.
///
/// Port of erts/emulator/beam/erl_threads.h (`erts_spinlock_t`), OTP-29.1.1.
#[repr(transparent)]
pub struct ErtsSpinlock {
    ethr: EthrSpinlock,
}

impl ErtsSpinlock {
    /// Create an initialized ERTS spinlock.
    // Port of erts/emulator/beam/erl_threads.h (erts_spinlock_init), OTP-29.1.1.
    pub const fn new() -> Self {
        Self {
            ethr: EthrSpinlock::new(),
        }
    }

    /// Acquire the underlying ethr spinlock.
    // Port of erts/emulator/beam/erl_threads.h (erts_spin_lock), OTP-29.1.1.
    #[inline]
    pub fn lock(&self) {
        self.ethr.lock();
    }

    /// Release the underlying ethr spinlock.
    // Port of erts/emulator/beam/erl_threads.h (erts_spin_unlock), OTP-29.1.1.
    #[inline]
    pub fn unlock(&self) {
        self.ethr.unlock();
    }

    /// Destroy the underlying ethr spinlock.
    pub fn destroy(&self) -> Result<(), SpinlockBusy> {
        self.ethr.destroy()
    }
}

impl Default for ErtsSpinlock {
    fn default() -> Self {
        Self::new()
    }
}

/// Initialize an ethr spinlock, as `ethr_spinlock_init` does.
// Port of erts/include/internal/ethread.h (ethr_spinlock_init), OTP-29.1.1.
pub fn ethr_spinlock_init(lock: &mut EthrSpinlock) {
    *lock = EthrSpinlock::new();
}

/// Acquire an ethr spinlock, as `ethr_spin_lock` does.
// Port of erts/include/internal/ethread.h (ethr_spin_lock), OTP-29.1.1.
#[inline]
pub fn ethr_spin_lock(lock: &EthrSpinlock) {
    lock.lock();
}

/// Release an ethr spinlock, as `ethr_spin_unlock` does.
// Port of erts/include/internal/ethread.h (ethr_spin_unlock), OTP-29.1.1.
#[inline]
pub fn ethr_spin_unlock(lock: &EthrSpinlock) {
    lock.unlock();
}

/// Destroy an ethr spinlock, as `ethr_spinlock_destroy` does.
// Port of erts/include/internal/ethread.h (ethr_spinlock_destroy), OTP-29.1.1.
pub fn ethr_spinlock_destroy(lock: &EthrSpinlock) -> Result<(), SpinlockBusy> {
    lock.destroy()
}

/// Initialize an ERTS spinlock, as `erts_spinlock_init` does.
// Port of erts/emulator/beam/erl_threads.h (erts_spinlock_init), OTP-29.1.1.
pub fn erts_spinlock_init(lock: &mut ErtsSpinlock) {
    *lock = ErtsSpinlock::new();
}

/// Acquire an ERTS spinlock, as `erts_spin_lock` does.
// Port of erts/emulator/beam/erl_threads.h (erts_spin_lock), OTP-29.1.1.
#[inline]
pub fn erts_spin_lock(lock: &ErtsSpinlock) {
    lock.lock();
}

/// Release an ERTS spinlock, as `erts_spin_unlock` does.
// Port of erts/emulator/beam/erl_threads.h (erts_spin_unlock), OTP-29.1.1.
#[inline]
pub fn erts_spin_unlock(lock: &ErtsSpinlock) {
    lock.unlock();
}

static ETHR_STACKLIMIT_KEY: InitOnceStatic<ErtsTsdKey> = InitOnceStatic::new();

// Port of erts/lib_src/common/ethr_aux.c (ethr_init_common__), OTP-29.1.1.
pub(crate) fn init_stacklimit_key() {
    ETHR_STACKLIMIT_KEY.init(erts_tsd_key_create("stacklimit"));
}

/// Bytes per kilo word (`ETHR_KW2B(1)`).
const KW_BYTES: usize = std::mem::size_of::<usize>() * 1024;

pub(crate) struct StackBounds {
    pub(crate) page: usize,
    min: usize,
    max: usize,
}

static BOUNDS: InitOnceStatic<StackBounds> = InitOnceStatic::new();

fn page_align(size: usize, page: usize) -> usize {
    // Port of erts/include/internal/ethr_internal.h (ETHR_PAGE_ALIGN), OTP-29.1.1.
    (size.saturating_sub(1) / page + 1) * page
}

// Port of erts/lib_src/common/ethr_aux.c (ethr_init_common__ stack sizes), OTP-29.1.1.
pub(crate) fn init_stack_bounds() {
    let page = crate::raw::page_size();
    // At least 4 KB for the user, doubled on 64-bit, about 4 KB for the system, and room
    // for signal handlers.
    let mut min = 4 * 1024 * 2 + 4 * 1024 + libc::SIGSTKSZ;
    min = min.max(libc::PTHREAD_STACK_MIN);
    // ETHR_STACK_GUARD_SIZE: the guard page counts in the requested size.
    min += page;
    let min = page_align(min, page);
    let max = page_align(32 * 1024 * 1024 * 2, page);
    BOUNDS.init(StackBounds { page, min, max });
}

pub(crate) fn stack_bounds() -> &'static StackBounds {
    BOUNDS.get()
}

/// Stack size in bytes requested for a thread suggested `suggested_kw` kilo words, and the
/// usable part of it that becomes the thread's stack limit.
// Port of erts/lib_src/pthread/ethread.c (ethr_thr_create stack size), OTP-29.1.1.
pub(crate) fn thread_stack_size(suggested_kw: usize) -> (usize, usize) {
    let bounds = stack_bounds();
    let mut stack_size = page_align(suggested_kw * KW_BYTES, bounds.page);
    // One page for possible system usage and one for the guard (ETHR_STACK_GUARD_SIZE).
    stack_size += 2 * bounds.page;
    stack_size = stack_size.clamp(bounds.min, bounds.max);
    (stack_size, stack_size - 2 * bounds.page)
}

/// Record the stack limit of the current thread from an address near its stack start.
// Port of erts/lib_src/common/ethr_aux.c (ethr_set_stacklimit__), OTP-29.1.1.
#[inline(never)]
pub(crate) fn ethr_set_stacklimit__(prev_c: usize, stacksize: usize) {
    let c = 0u8;
    let here = std::hint::black_box(std::ptr::addr_of!(c)) as usize;
    let mut limit = 0;
    if stacksize != 0 {
        let page = stack_bounds().page;
        if here > prev_c {
            limit = (prev_c / page) * page + stacksize;
        } else {
            limit = ((prev_c - 1) / page + 1) * page - stacksize;
        }
    }
    if ethr_tsd_set(
        *ETHR_STACKLIMIT_KEY.get(),
        std::ptr::without_provenance_mut(limit),
    ) != 0
    {
        std::process::abort();
    }
}

/// The stack limit of the current thread, or 0 when it was not created by
/// [`crate::ethread::ethr_thr_create`] with a stack size.
// Port of erts/lib_src/common/ethr_aux.c (ethr_get_stacklimit), OTP-29.1.1.
pub fn ethr_get_stacklimit() -> usize {
    ethr_tsd_get(*ETHR_STACKLIMIT_KEY.get()).addr()
}

/// `erts_get_stacklimit`.
// Port of erts/emulator/beam/utils.c (erts_get_stacklimit), OTP-29.1.1.
pub fn erts_get_stacklimit() -> usize {
    ethr_get_stacklimit()
}

/// Whether `ptr` lies below `limit`; kept out of line so the caller's frame is real.
// Port of erts/emulator/beam/utils.c (erts_check_below_limit), OTP-29.1.1.
#[inline(never)]
pub fn erts_check_below_limit(ptr: usize, limit: usize) -> bool {
    ptr < limit
}

/// Whether `ptr` lies above `limit`; kept out of line so the caller's frame is real.
// Port of erts/emulator/beam/utils.c (erts_check_above_limit), OTP-29.1.1.
#[inline(never)]
pub fn erts_check_above_limit(ptr: usize, limit: usize) -> bool {
    ptr > limit
}

/// Whether the stack grows towards lower addresses, judged from a caller's local `ptr`.
// Port of erts/emulator/beam/utils.c (erts_check_if_stack_grows_downwards), OTP-29.1.1.
#[inline(never)]
pub fn erts_check_if_stack_grows_downwards(ptr: usize) -> bool {
    let c = 0u8;
    erts_check_below_limit(std::hint::black_box(std::ptr::addr_of!(c)) as usize, ptr)
}

/// Address of a local in the caller's frame, for the stack guards.
#[inline(always)]
pub fn stack_marker() -> usize {
    let c = 0u8;
    std::hint::black_box(std::ptr::addr_of!(c)) as usize
}
