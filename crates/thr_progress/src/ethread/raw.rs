//! Raw pthread and pool-memory operations of the ethread thread-specific events.
// Port of erts/lib_src/pthread/ethr_mutex.c and erts/include/internal/pthread/ethr_mutex.h
// (pthread ethr_mutex), erts/lib_src/common/ethr_aux.c (ts_event_pool) and
// erts/lib_src/pthread/ethread.c (ethr_ts_event_key__, ethr_set_tse__, ethr_get_tse__),
// OTP-29.1.1.

use std::alloc::{Layout, handle_alloc_error};
use std::cell::{Cell, UnsafeCell};
use std::ffi::{c_int, c_void};
use std::marker::{PhantomData, PhantomPinned};
use std::mem::MaybeUninit;
use std::pin::Pin;
use std::sync::Once;
use std::sync::atomic::Ordering::Relaxed;

use super::{AlignedTsEvent, EthrTsEvent};

// Port of ethr_mutex.c, pthread ethr_mutex_init, and ethr_mutex.h, pthread
// ethr_mutex_lock/trylock/unlock. ethread.h disables the custom mutex on pthread builds.
/// The pthread implementation of `ethr_mutex`.
#[repr(transparent)]
pub struct EthrMutex {
    pt_mtx: UnsafeCell<libc::pthread_mutex_t>,
    pinned: PhantomPinned,
}

// SAFETY: pthread serializes access, and acquisition requires a stable address.
unsafe impl Sync for EthrMutex {}

impl Default for EthrMutex {
    fn default() -> Self {
        Self::new()
    }
}

impl EthrMutex {
    /// Initialize an unlocked pthread mutex with default attributes.
    pub const fn new() -> Self {
        Self {
            pt_mtx: UnsafeCell::new(libc::PTHREAD_MUTEX_INITIALIZER),
            pinned: PhantomPinned,
        }
    }

    /// Acquire the mutex.
    #[inline]
    pub fn lock(self: Pin<&Self>) -> EthrMutexGuard<'_> {
        // SAFETY: the initialized pthread object is pinned until the guard is dropped.
        assert_eq!(unsafe { libc::pthread_mutex_lock(self.pt_mtx.get()) }, 0);
        EthrMutexGuard(self.get_ref(), PhantomData)
    }

    /// Try to acquire the mutex, returning `None` when it is busy.
    #[inline(always)]
    pub fn try_lock(self: Pin<&Self>) -> Option<EthrMutexGuard<'_>> {
        // SAFETY: as for lock; failure leaves the mutex unowned by the caller.
        match unsafe { libc::pthread_mutex_trylock(self.pt_mtx.get()) } {
            0 => Some(EthrMutexGuard(self.get_ref(), PhantomData)),
            libc::EBUSY => None,
            error => panic!("ethr_mutex_trylock: {error}"),
        }
    }

    /// Release the mutex held by this thread whose guard was forgotten.
    ///
    /// # Safety
    /// The calling thread owns the mutex, and no guard of that acquisition is dropped later.
    #[inline]
    pub unsafe fn unlock(self: Pin<&Self>) {
        // SAFETY: the caller owns the lock; its guard was forgotten, so this is the release.
        assert_eq!(unsafe { libc::pthread_mutex_unlock(self.pt_mtx.get()) }, 0);
    }
}

impl Drop for EthrMutex {
    fn drop(&mut self) {
        // SAFETY: no guard can borrow this mutex while it is being destroyed.
        assert_eq!(unsafe { libc::pthread_mutex_destroy(self.pt_mtx.get()) }, 0);
    }
}

/// `ethr_mutex_destroy`; returns the pthread result (`EBUSY` for a locked mutex).
///
/// # Safety
/// `mutex` points to an initialized mutex which is not used or dropped after a zero result.
// Port of ethr_mutex.c (pthread ethr_mutex_destroy), OTP-29.1.1.
pub unsafe fn ethr_mutex_destroy(mutex: *mut EthrMutex) -> i32 {
    // SAFETY: forwarded from the caller; `pt_mtx` is the transparent field.
    unsafe { libc::pthread_mutex_destroy(mutex.cast::<libc::pthread_mutex_t>()) }
}

/// Ownership of a pthread mutex. It must be released by the acquiring thread.
#[must_use]
pub struct EthrMutexGuard<'a>(&'a EthrMutex, PhantomData<*mut ()>);

impl Drop for EthrMutexGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: only successful lock operations create this non-Send token.
        let result = unsafe { libc::pthread_mutex_unlock(self.0.pt_mtx.get()) };
        assert_eq!(result, 0);
    }
}

impl EthrMutexGuard<'_> {
    /// The mutex this guard holds.
    pub fn mutex(&self) -> &EthrMutex {
        self.0
    }
}

impl EthrMutex {
    /// The `pthread_mutex_t` that `pthread_cond_wait` releases and retakes.
    pub fn pthread_mutex(&self) -> *mut libc::pthread_mutex_t {
        self.pt_mtx.get()
    }
}

/// `erts_mtx_t` (erl_threads.h) without lock instrumentation: an [`EthrMutex`].
// Port of erts/emulator/beam/erl_threads.h (erts_mtx_t, erts_mtx_init, erts_mtx_lock,
// erts_mtx_trylock, erts_mtx_unlock), OTP-29.1.1.
#[repr(transparent)]
pub struct ErtsMtx(EthrMutex);

impl Default for ErtsMtx {
    fn default() -> Self {
        Self::new()
    }
}

impl ErtsMtx {
    /// `erts_mtx_init`.
    pub const fn new() -> Self {
        Self(EthrMutex::new())
    }

    #[inline(always)]
    fn ethr(self: Pin<&Self>) -> Pin<&EthrMutex> {
        // SAFETY: the wrapper has one field and never moves it after pinning.
        unsafe { self.map_unchecked(|lock| &lock.0) }
    }

    /// `erts_mtx_lock`. Dropping the guard calls `ethr_mutex_unlock`.
    #[inline]
    pub fn lock(self: Pin<&Self>) -> EthrMutexGuard<'_> {
        self.ethr().lock()
    }

    /// `erts_mtx_trylock`: `None` is `EBUSY`.
    #[inline(always)]
    pub fn try_lock(self: Pin<&Self>) -> Option<EthrMutexGuard<'_>> {
        self.ethr().try_lock()
    }
}

/// `erts_mtx_lock` without a guard; pair it with [`erts_mtx_unlock`] on the same thread.
// Port of erts/emulator/beam/erl_threads.h (erts_mtx_lock), OTP-29.1.1.
#[inline]
pub fn erts_mtx_lock(lock: Pin<&ErtsMtx>) {
    std::mem::forget(lock.lock());
}

/// `erts_mtx_unlock` of an acquisition whose guard was forgotten.
///
/// # Safety
/// The calling thread owns the mutex, and no guard of that acquisition is dropped later.
// Port of erts/emulator/beam/erl_threads.h (erts_mtx_unlock), OTP-29.1.1.
#[inline]
pub unsafe fn erts_mtx_unlock(lock: Pin<&ErtsMtx>) {
    // SAFETY: forwarded from the caller.
    unsafe { lock.ethr().unlock() }
}

/// An event link: null or an event in a pool block.
pub(super) fn tse_from_ptr(event: *mut EthrTsEvent) -> Option<&'static EthrTsEvent> {
    // SAFETY: `EthrTsEvent` has no public constructor; every one lives in a block from
    // `ts_event_pool`, which is never freed, so a non-null link is a live `'static` event.
    unsafe { event.as_ref() }
}

/// Allocate a pool block of `size` cache-aligned events linked through `next`, returning the
/// first and the last. The block comes from `ethr_mem__.std` (`ERTS_ALC_T_ETHR_STD` once
/// `erts_thr_late_init` installed erl_init.c's `ethr_std_alloc`) and is never freed.
// Port of erts/lib_src/common/ethr_aux.c (ts_event_pool), OTP-29.1.1.
pub(super) fn ts_event_pool(size: usize) -> (&'static EthrTsEvent, &'static EthrTsEvent) {
    debug_assert!(size > 0);
    let bytes = size_of::<AlignedTsEvent>() * size + ETHR_CACHE_LINE_SIZE - 1;
    // `ethr_mem__.std.alloc` is erl_init.c's `ethr_std_alloc` or `malloc`: null or a block of
    // at least `bytes` bytes.
    let block = (super::ethr_mem__().std.alloc)(bytes);
    if block.is_null() {
        handle_alloc_error(Layout::array::<AlignedTsEvent>(size).unwrap());
    }
    // `ETHR_CACHE_LINE_ALIGN`: the `ETHR_CACHE_LINE_SIZE - 1` extra bytes hold the shift.
    let atsev = block
        .cast::<u8>()
        .wrapping_add(block.cast::<u8>().align_offset(ETHR_CACHE_LINE_SIZE))
        .cast::<AlignedTsEvent>();
    // SAFETY: `atsev` is cache-line aligned and `size` events fit the block after the shift;
    // the block is written before any link is published and is never freed, so the slots
    // are `'static`.
    unsafe {
        for i in 0..size {
            atsev.add(i).write(AlignedTsEvent(EthrTsEvent::new()));
        }
        for i in 1..size {
            (*atsev.add(i - 1))
                .0
                .next
                .store(&raw mut (*atsev.add(i)).0, Relaxed);
        }
        (&(*atsev).0, &(*atsev.add(size - 1)).0)
    }
}

/// `ETHR_CACHE_LINE_SIZE` (ethread.h).
const ETHR_CACHE_LINE_SIZE: usize = 64;

/// `malloc`: the `ethr_mem__.std.alloc` default (ethr_late_init_common__).
pub(super) fn ethr_std_malloc(size: usize) -> *mut c_void {
    // SAFETY: `malloc` accepts any size and returns null or a fresh block.
    unsafe { libc::malloc(size) }
}

// Port of erts/lib_src/pthread/ethread.c (ethr_ts_event_key__), OTP-29.1.1: a plain global
// written once by ethr_init and read with no check by ethr_lookup_ts_event__.
// `pthread_key_t` is `unsigned int` on Linux and `unsigned long` on Darwin, so the global holds
// the OS type itself, as erts' `ethr_tsd_key`.
struct TsEventKey(UnsafeCell<libc::pthread_key_t>);

// SAFETY: written once by `ts_event_key_create` (ethr_init) before any thread that reads it
// runs, read-only afterwards.
unsafe impl Sync for TsEventKey {}

static ETHR_TS_EVENT_KEY: TsEventKey = TsEventKey(UnsafeCell::new(0));
static ETHR_TS_EVENT_KEY_CREATE: Once = Once::new();

#[inline(always)]
fn ethr_ts_event_key() -> libc::pthread_key_t {
    // SAFETY: see `TsEventKey`; no writer runs concurrently with a reader.
    unsafe { *ETHR_TS_EVENT_KEY.0.get() }
}

/// `pthread_key_create(&ethr_ts_event_key__, ethr_ts_event_destructor__)`.
pub(super) fn ts_event_key_create() {
    ETHR_TS_EVENT_KEY_CREATE.call_once(|| {
        let mut key = MaybeUninit::uninit();
        // SAFETY: pthread initializes the key on success.
        let key = unsafe {
            assert_eq!(
                libc::pthread_key_create(key.as_mut_ptr(), Some(ts_event_destructor)),
                0
            );
            key.assume_init()
        };
        // SAFETY: `call_once` is the only writer; readers run after ethr_init.
        unsafe { *ETHR_TS_EVENT_KEY.0.get() = key };
    });
}

unsafe extern "C" fn ts_event_destructor(vtsep: *mut c_void) {
    if let Some(tsep) = tse_from_ptr(vtsep.cast()) {
        super::ethr_ts_event_destructor__(tsep);
    }
}

thread_local! {
    /// The value of `ethr_ts_event_key__` for its readers: a word of the thread's static TLS,
    /// read with one load (docs/runtime/thread-local-words.md). The key holds the same value,
    /// for its destructor.
    static ETHR_TS_EVENT: Cell<Option<&'static EthrTsEvent>> = const { Cell::new(None) };
}

/// `ethr_set_tse__`.
// Port of erts/lib_src/pthread/ethread.c (ethr_set_tse__), OTP-29.1.1.
pub(super) fn ethr_set_tse__(tsep: Option<&'static EthrTsEvent>) {
    let value = tsep.map_or(std::ptr::null(), |tsep| std::ptr::from_ref(tsep).cast());
    // SAFETY: the key exists; the value is null or a pool event.
    let res = unsafe { libc::pthread_setspecific(ethr_ts_event_key(), value) };
    assert_eq!(res, 0);
    ETHR_TS_EVENT.set(tsep);
}

/// `ethr_get_tse__`.
// Port of erts/lib_src/pthread/ethread.c (ethr_get_tse__), OTP-29.1.1.
#[inline(always)]
pub(super) fn ethr_get_tse__() -> Option<&'static EthrTsEvent> {
    ETHR_TS_EVENT.get()
}

/// `ethr_tsd_key_create`.
// Port of erts/lib_src/pthread/ethread.c (ethr_tsd_key_create), OTP-29.1.1.
pub fn ethr_tsd_key_create() -> Result<libc::pthread_key_t, c_int> {
    let mut key = std::mem::MaybeUninit::<libc::pthread_key_t>::uninit();
    // SAFETY: `key` is out storage and the key has no destructor.
    match unsafe { libc::pthread_key_create(key.as_mut_ptr(), None) } {
        // SAFETY: success wrote the key.
        0 => Ok(unsafe { key.assume_init() }),
        error => Err(error),
    }
}

/// `ethr_tsd_set`.
// Port of erts/lib_src/pthread/ethread.c (ethr_tsd_set), OTP-29.1.1.
#[expect(
    clippy::not_unsafe_ptr_arg_deref,
    reason = "the pointer is only stored"
)]
pub fn ethr_tsd_set(key: libc::pthread_key_t, value: *mut c_void) -> c_int {
    // SAFETY: the system only stores the pointer value; an invalid key is reported.
    unsafe { libc::pthread_setspecific(key, value) }
}

/// `ethr_tsd_get`.
// Port of erts/lib_src/pthread/ethread.c (ethr_tsd_get), OTP-29.1.1.
pub fn ethr_tsd_get(key: libc::pthread_key_t) -> *mut c_void {
    // SAFETY: `key` comes from `ethr_tsd_key_create`, which are never deleted.
    unsafe { libc::pthread_getspecific(key) }
}
