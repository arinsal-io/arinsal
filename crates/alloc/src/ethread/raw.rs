//! Port of erts/lib_src/common/ethr_mutex.c and ethr_aux.c, OTP-29.1.1.

use crate::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::marker::{PhantomData, PhantomPinned};
use std::mem::MaybeUninit;
use std::pin::Pin;
use std::ptr::{self, NonNull};
use std::sync::OnceLock;
use std::sync::atomic::{
    AtomicI32, AtomicI64, AtomicPtr, AtomicU16, AtomicU32, Ordering::*, fence,
};

#[path = "cond/raw.rs"]
mod cond;
#[path = "thread/raw.rs"]
mod thread;

pub use cond::{EthrCond, ethr_cond_destroy, ethr_cond_wait};
pub use thread::{
    EthrThrOpts, ethr_install_exit_handler, ethr_run_exit_handlers__, ethr_thr_create,
    ethr_thr_exit, ethr_thr_join, ethr_tsd_get, ethr_tsd_key_create, ethr_tsd_set,
};

#[cfg(target_os = "macos")]
use arinsal_thr_progress::raw::DarwinEvent as PlatformEvent;
#[cfg(not(target_os = "macos"))]
use arinsal_thr_progress::raw::FutexEvent as PlatformEvent;

const CACHE_LINE: usize = 64;
const W: u32 = 1 << 31;
const W_WAIT: u32 = 1 << 30;
const R_WAIT: u32 = 1 << 29;
const R: u32 = 1 << 28;
const R_ABORT: u32 = 1 << 27;
const R_PENDING: u32 = R_ABORT - 1;
const WAITERS: u32 = W_WAIT | R_WAIT;
const MAX_FLAGS_SPIN: i32 = 10;
const YIELD_AFTER_BUSY_LOOPS: i32 = 50;

const ETHREAD: u32 = 1;
const INITED: u32 = 1 << 1;
const TMP: u32 = 1 << 2;
const MAIN_THR: u32 = 1 << 3;
const BUSY: u32 = 1 << 4;
const PEEK: u32 = 1 << 5;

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
    #[inline]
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

#[inline]
pub(super) fn erts_mtx(lock: Pin<&super::ErtsMtx>) -> Pin<&EthrMutex> {
    // SAFETY: the wrapper has one field and never moves it after pinning.
    unsafe { lock.map_unchecked(|lock| &lock.0) }
}

pub(super) fn erts_cnd(condition: Pin<&super::ErtsCnd>) -> Pin<&EthrCond> {
    // SAFETY: the wrapper has one field and never moves it after pinning.
    unsafe { condition.map_unchecked(|condition| &condition.0) }
}

/// Acquire a raw mutex lock, as `erts_mtx_lock` does.
///
/// The caller should pair this with `erts_mtx_unlock` on the same thread before destroying the
/// mutex.
// Port of erts/emulator/beam/erl_threads.h (erts_mtx_lock), OTP-29.1.1.
#[inline]
pub fn erts_mtx_lock(lock: Pin<&super::ErtsMtx>) {
    std::mem::forget(erts_mtx(lock).lock());
}

/// `erts_mtx_unlock` of an acquisition whose guard was forgotten.
///
/// # Safety
/// The calling thread owns the mutex, and no guard of that acquisition is dropped later.
// Port of erts/emulator/beam/erl_threads.h (erts_mtx_unlock), OTP-29.1.1.
#[inline]
pub unsafe fn erts_mtx_unlock(lock: Pin<&super::ErtsMtx>) {
    // SAFETY: forwarded from the caller.
    unsafe { erts_mtx(lock).unlock() }
}

pub(super) fn erts_rwmtx(lock: Pin<&super::ErtsRwMtx>) -> Pin<&EthrRwMutex> {
    // SAFETY: the wrapper has one field and never moves it after pinning.
    unsafe { lock.map_unchecked(|lock| &lock.0) }
}

/// Acquire a raw rwmutex read lock, as `erts_rwmtx_rlock` does.
///
/// # Safety
/// The caller must release the read lock on this thread before the mutex can be destroyed.
// Port of erts/emulator/beam/erl_threads.h (erts_rwmtx_rlock), OTP-29.1.1.
#[inline]
pub unsafe fn erts_rwmtx_rlock(lock: Pin<&super::ErtsRwMtx>) {
    erts_rwmtx(lock).rlock();
}

/// Try to acquire a raw rwmutex read lock, as `erts_rwmtx_tryrlock` does.
///
/// # Safety
/// The caller must release a successful read lock on this thread before destroying the mutex.
// Port of erts/emulator/beam/erl_threads.h (erts_rwmtx_tryrlock), OTP-29.1.1.
#[inline]
pub unsafe fn erts_rwmtx_tryrlock(lock: Pin<&super::ErtsRwMtx>) -> bool {
    erts_rwmtx(lock).try_rlock()
}

/// Release a raw rwmutex read lock, as `erts_rwmtx_runlock` does.
///
/// # Safety
/// The calling thread must own a read lock on this mutex.
// Port of erts/emulator/beam/erl_threads.h (erts_rwmtx_runlock), OTP-29.1.1.
#[inline]
pub unsafe fn erts_rwmtx_runlock(lock: Pin<&super::ErtsRwMtx>) {
    erts_rwmtx(lock).runlock();
}

/// Acquire a raw rwmutex write lock, as `erts_rwmtx_rwlock` does.
///
/// # Safety
/// The caller must release the write lock on this thread before the mutex can be destroyed.
// Port of erts/emulator/beam/erl_threads.h (erts_rwmtx_rwlock), OTP-29.1.1.
#[inline]
pub unsafe fn erts_rwmtx_rwlock(lock: Pin<&super::ErtsRwMtx>) {
    erts_rwmtx(lock).rwlock();
}

/// Try to acquire a raw rwmutex write lock, as `erts_rwmtx_tryrwlock` does.
///
/// # Safety
/// The caller must release a successful write lock on this thread before destroying the mutex.
// Port of erts/emulator/beam/erl_threads.h (erts_rwmtx_tryrwlock), OTP-29.1.1.
#[inline]
pub unsafe fn erts_rwmtx_tryrwlock(lock: Pin<&super::ErtsRwMtx>) -> bool {
    erts_rwmtx(lock).try_rwlock()
}

/// Release a raw rwmutex write lock, as `erts_rwmtx_rwunlock` does.
///
/// # Safety
/// The calling thread must own the write lock on this mutex.
// Port of erts/emulator/beam/erl_threads.h (erts_rwmtx_rwunlock), OTP-29.1.1.
#[inline]
pub unsafe fn erts_rwmtx_rwunlock(lock: Pin<&super::ErtsRwMtx>) {
    erts_rwmtx(lock).rwunlock();
}

// Port of ethr_aux.c:ethr_late_init_common__ and ethr_mutex.c:ethr_mutex_lib_init/late_init.
static NO_SPIN: OnceLock<bool> = OnceLock::new();
static RWMTX_CONFIG: OnceLock<RwMutexConfig> = OnceLock::new();

struct RwMutexConfig {
    reader_groups_array_size: usize,
    main_threads_array_size: usize,
    main_threads: u16,
    main_spincount: i32,
}

/// Initialize ethread for the configured CPU count before late initialization.
pub fn ethr_init(cpu_conf: usize) {
    assert!(NO_SPIN.set(cpu_conf == 1).is_ok(), "ethr_init called twice");
    TS_EV_KEY.get_or_init(|| {
        let mut key = MaybeUninit::uninit();
        // SAFETY: pthread initializes the key on success and calls the destructor with the
        // pointer registered by `set_current_ts_event`.
        unsafe {
            assert_eq!(
                libc::pthread_key_create(key.as_mut_ptr(), Some(ts_event_destructor)),
                0
            );
            key.assume_init()
        }
    });
}

/// Set up the event pool and lock defaults from the topology computed at boot.
pub fn ethr_late_init(reader_groups: u16, main_threads: u16) {
    assert!(
        NO_SPIN.get().is_some(),
        "ethr_init must precede ethr_late_init"
    );
    let mut initialized = false;
    let array_size = |count: u16| {
        if count <= 1 {
            1
        } else {
            usize::from(count) + 1
        }
    };
    RWMTX_CONFIG.get_or_init(|| {
        init_ts_event_alloc();
        lookup_ts_event().iflgs.fetch_or(ETHREAD, Relaxed);
        initialized = true;
        RwMutexConfig {
            reader_groups_array_size: array_size(reader_groups),
            main_threads_array_size: array_size(main_threads),
            main_threads,
            main_spincount: (800 + i32::from(main_threads) * 50).min(2000),
        }
    });
    assert!(initialized, "ethr_late_init called twice");
}

fn configuration() -> &'static RwMutexConfig {
    RWMTX_CONFIG
        .get()
        .expect("ethr_late_init must precede rwmutex initialization")
}

// Port of ethread.h:ethr_ts_event_ and ethr_aux.c:ts_event_pool.
#[repr(C)]
struct TsEvent {
    next: AtomicPtr<Self>,
    prev: AtomicPtr<Self>,
    event: UnsafeCell<MaybeUninit<PlatformEvent>>,
    udata: AtomicPtr<c_void>,
    uaflgs: AtomicU32,
    uflgs: AtomicU32,
    iflgs: AtomicU32,
    rgix: AtomicU16,
    mtix: AtomicU16,
}

#[repr(C, align(64))]
struct AlignedTsEvent(TsEvent);

// SAFETY: checkout initializes the platform event before publication and never moves or
// destroys it again. Its waits and sets have their own synchronization.
unsafe impl Sync for TsEvent {}

impl TsEvent {
    fn new() -> Self {
        Self {
            next: AtomicPtr::new(ptr::null_mut()),
            prev: AtomicPtr::new(ptr::null_mut()),
            event: UnsafeCell::new(MaybeUninit::uninit()),
            udata: AtomicPtr::new(ptr::null_mut()),
            uaflgs: AtomicU32::new(0),
            uflgs: AtomicU32::new(0),
            iflgs: AtomicU32::new(0),
            rgix: AtomicU16::new(0),
            mtix: AtomicU16::new(0),
        }
    }

    fn next(&self) -> Option<&'static Self> {
        event_load(&self.next)
    }

    fn prev(&self) -> &'static Self {
        event_load(&self.prev).expect("queued event has a predecessor")
    }

    fn initialized_event(&self) -> &PlatformEvent {
        // SAFETY: event references are only taken after a slot has been checked out and initialized.
        unsafe { (&*self.event.get()).assume_init_ref() }
    }

    #[cfg(target_os = "macos")]
    fn event(&'static self) -> Pin<&'static PlatformEvent> {
        Pin::static_ref(self.initialized_event())
    }

    #[cfg(not(target_os = "macos"))]
    fn event(&self) -> &PlatformEvent {
        self.initialized_event()
    }

    fn signal_grant(&'static self) {
        self.uaflgs.store(0, Release);
        self.event().signal();
    }
}

fn event_load(link: &AtomicPtr<TsEvent>) -> Option<&'static TsEvent> {
    // SAFETY: event links only hold addresses from permanently resident event pool blocks.
    unsafe { link.load(Relaxed).as_ref() }
}

fn event_store(link: &AtomicPtr<TsEvent>, event: Option<&'static TsEvent>) {
    link.store(
        event.map_or(ptr::null_mut(), |event| ptr::from_ref(event).cast_mut()),
        Relaxed,
    );
}

static TS_EV_ALLOC_LOCK: EthrMutex = EthrMutex::new();
static FREE_TS_EV: AtomicPtr<TsEvent> = AtomicPtr::new(ptr::null_mut());
static USED_EVENTS: AtomicI64 = AtomicI64::new(0);

fn ts_event_pool(size: usize) -> (&'static TsEvent, &'static TsEvent) {
    let bytes = size * size_of::<AlignedTsEvent>() + CACHE_LINE - 1;
    let block = ethr_alloc(ErtsAlcType::ETHR_STD, bytes).as_ptr();
    // SAFETY: the retained block has `size` whole cache-aligned slots after rounding up.
    // Initialize every object before publishing any links into it.
    unsafe {
        let first = block
            .add(block.align_offset(CACHE_LINE))
            .cast::<AlignedTsEvent>();
        for ix in 0..size {
            let entry = TsEvent::new();
            if ix + 1 < size {
                entry.next.store(first.add(ix + 1).cast(), Relaxed);
            }
            first.add(ix).write(AlignedTsEvent(entry));
        }
        (&(*first).0, &(*first.add(size - 1)).0)
    }
}

fn ts_event_alloc_lock() -> EthrMutexGuard<'static> {
    Pin::static_ref(&TS_EV_ALLOC_LOCK).lock()
}

fn init_ts_event_alloc() {
    let _guard = ts_event_alloc_lock();
    let (first, _) = ts_event_pool(2048);
    event_store(&FREE_TS_EV, Some(first));
}

fn ts_event_alloc() -> &'static TsEvent {
    let guard = ts_event_alloc_lock();
    let event = if let Some(first) = event_load(&FREE_TS_EV) {
        event_store(&FREE_TS_EV, first.next());
        first
    } else {
        drop(guard);
        let (first, last) = ts_event_pool(32);
        let _guard = ts_event_alloc_lock();
        event_store(&last.next, event_load(&FREE_TS_EV));
        event_store(&FREE_TS_EV, first.next());
        USED_EVENTS.fetch_add(1, Relaxed);
        return first;
    };
    USED_EVENTS.fetch_add(1, Relaxed);
    event
}

fn ts_event_free(event: &'static TsEvent) {
    debug_assert!(event.udata.load(Relaxed).is_null());
    let _guard = ts_event_alloc_lock();
    USED_EVENTS.fetch_sub(1, Relaxed);
    event_store(&event.next, event_load(&FREE_TS_EV));
    event_store(&FREE_TS_EV, Some(event));
}

/// `ethr_no_used_tse`, the count of checked-out thread-specific events.
pub fn ethr_no_used_tse() -> i64 {
    let _guard = ts_event_alloc_lock();
    USED_EVENTS.load(Relaxed)
}

// Port of pthread/ethread.c:ethr_set_tse__/ethr_get_tse__ and
// common/ethr_aux.c:ethr_ts_event_destructor__, OTP-29.1.1.
static TS_EV_KEY: OnceLock<libc::pthread_key_t> = OnceLock::new();

fn current_ts_event() -> Option<&'static TsEvent> {
    let key = *TS_EV_KEY
        .get()
        .expect("ethr_init must precede thread registration");
    // SAFETY: pthread TSD is empty or holds this thread's node in a resident pool block.
    unsafe { libc::pthread_getspecific(key).cast::<TsEvent>().as_ref() }
}

fn set_current_ts_event(event: Option<&'static TsEvent>) {
    let key = *TS_EV_KEY
        .get()
        .expect("ethr_init must precede thread registration");
    let event = event.map_or(ptr::null(), |event| ptr::from_ref(event).cast());
    // SAFETY: the key is initialized; the pointer, if present, refers to a resident pool node.
    let result = unsafe { libc::pthread_setspecific(key, event) };
    assert_eq!(result, 0);
}

unsafe extern "C" fn ts_event_destructor(event: *mut c_void) {
    // SAFETY: pthread supplies the value installed by `set_current_ts_event` on this key.
    if let Some(event) = unsafe { event.cast::<TsEvent>().as_ref() } {
        ts_event_free(event);
        set_current_ts_event(None);
    }
}

// Port of common/ethr_aux.c:ethr_make_ts_event__ and ethread.h:ethr_lookup_ts_event__.
fn make_ts_event(source: Option<&TsEvent>) -> &'static TsEvent {
    let event = ts_event_alloc();
    let already_initialized = event.iflgs.load(Relaxed) & INITED != 0;
    if let Some(source) = source {
        event.next.store(source.next.load(Relaxed), Relaxed);
        event.prev.store(source.prev.load(Relaxed), Relaxed);
        event.udata.store(source.udata.load(Relaxed), Relaxed);
        event.uaflgs.store(source.uaflgs.load(Relaxed), Relaxed);
        event.uflgs.store(source.uflgs.load(Relaxed), Relaxed);
        event
            .iflgs
            .store((source.iflgs.load(Relaxed) & !BUSY) | TMP, Relaxed);
        event.rgix.store(source.rgix.load(Relaxed), Relaxed);
        event.mtix.store(source.mtix.load(Relaxed), Relaxed);
    } else {
        event.iflgs.store(INITED, Relaxed);
        event.rgix.store(0, Relaxed);
        event.mtix.store(0, Relaxed);
        event.udata.store(ptr::null_mut(), Relaxed);
    }
    if already_initialized {
        // A grant can publish completion before setting the event. Keep the platform event
        // valid on a free node so a late set is a spurious wake of the next waiter.
        event.event().reset();
    } else {
        // SAFETY: the checkout owns this virgin slot, which has never been published to a waiter.
        unsafe { (*event.event.get()).write(PlatformEvent::new()) };
    }
    event
}

fn lookup_ts_event() -> &'static TsEvent {
    current_ts_event().unwrap_or_else(|| {
        let event = make_ts_event(None);
        set_current_ts_event(Some(event));
        event
    })
}

/// Mark the calling thread as an ethread thread after late initialization, as
/// `ethr_thr_create` does at entry.
pub fn ethr_register_thread() {
    configuration();
    lookup_ts_event().iflgs.fetch_or(ETHREAD, Relaxed);
}

/// Set the calling thread's topology reader group.
///
/// # Safety
/// The calling thread must not hold or be waiting on a frequent-read rwmutex.
pub unsafe fn ethr_rwmutex_set_reader_group(ix: u16) -> Result<(), i32> {
    if usize::from(ix) >= configuration().reader_groups_array_size {
        return Err(libc::EINVAL);
    }
    let tse = get_ts_event();
    if tse.0.iflgs.load(Relaxed) & (ETHREAD | TMP) == 0 {
        return Err(libc::EINVAL);
    }
    tse.0.rgix.store(ix, Relaxed);
    Ok(())
}

/// Set or clear the calling thread's one-based main-thread index.
///
/// # Safety
/// Each nonzero index must belong to at most one thread at a time. The calling
/// thread must not hold or be waiting on an extremely-frequent-read rwmutex.
pub unsafe fn ethr_set_main_thread_status(on: bool, no: u16) -> Result<(), i32> {
    let tse = current_ts_event().ok_or(libc::EINVAL)?;
    if on {
        if no == 0 || no > configuration().main_threads {
            return Err(libc::EINVAL);
        }
        tse.mtix.store(no, Relaxed);
        tse.iflgs.fetch_or(MAIN_THR, Relaxed);
    } else {
        tse.iflgs.fetch_and(!MAIN_THR, Relaxed);
        tse.mtix.store(0, Relaxed);
    }
    Ok(())
}

/// Port of `erts_thr_get_main_status` in erl_threads.h, OTP-29.1.1.
pub fn erts_thr_get_main_status() -> bool {
    TS_EV_KEY.get().is_some()
        && current_ts_event().is_some_and(|tse| tse.iflgs.load(Relaxed) & MAIN_THR != 0)
}

// Port of ethread.h:ethr_peek_ts_event, ethr_use_ts_event, ethr_get_ts_event and their returns.
struct PeekTsEvent(&'static TsEvent);
struct UseTsEvent(&'static TsEvent);

fn peek_ts_event() -> PeekTsEvent {
    let event = lookup_ts_event();
    debug_assert_eq!(event.iflgs.load(Relaxed) & PEEK, 0);
    event.iflgs.fetch_or(PEEK, Relaxed);
    PeekTsEvent(event)
}

fn use_ts_event(event: &'static TsEvent) -> UseTsEvent {
    let event = if event.iflgs.load(Relaxed) & BUSY != 0 {
        make_ts_event(Some(event))
    } else {
        event
    };
    event.iflgs.fetch_or(BUSY, Relaxed);
    UseTsEvent(event)
}

fn get_ts_event() -> UseTsEvent {
    use_ts_event(lookup_ts_event())
}

impl Drop for PeekTsEvent {
    fn drop(&mut self) {
        let flags = self.0.iflgs.fetch_and(!PEEK, Relaxed);
        if flags & (TMP | BUSY) == TMP {
            ts_event_free(self.0);
        }
    }
}

impl Drop for UseTsEvent {
    fn drop(&mut self) {
        let flags = self.0.iflgs.fetch_and(!BUSY, Relaxed);
        if flags & (TMP | PEEK) == TMP {
            ts_event_free(self.0);
        }
    }
}

/// The `ethr_rwmutex_type` options, in C discriminant order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub enum EthrRwMutexType {
    /// A shared reader count in the flags word.
    #[default]
    Normal,
    /// One reader count per topology reader group.
    FrequentRead,
    /// A private reader flag per main thread, and a shared count for auxiliary threads.
    ExtremelyFrequentRead,
}

/// The `ethr_rwmutex_lived` allocation classes.
#[derive(Clone, Copy, Debug, Default)]
#[repr(C)]
pub enum EthrRwMutexLived {
    /// Use the long-lived allocator class.
    Long,
    /// Use the short-lived allocator class.
    Short,
    /// Use the standard allocator class.
    #[default]
    Unknown,
}

/// Options for `ethr_rwmutex_init_opt`.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct EthrRwMutexOptions {
    /// Requested reader representation.
    pub kind: EthrRwMutexType,
    /// Lifetime of the reader-array allocation.
    pub lived: EthrRwMutexLived,
    /// Spin budget for a main thread. A negative value selects the default.
    pub main_spincount: i32,
    /// Spin budget for an auxiliary thread. A negative value selects the default.
    pub aux_spincount: i32,
}

impl Default for EthrRwMutexOptions {
    fn default() -> Self {
        Self {
            kind: EthrRwMutexType::Normal,
            lived: EthrRwMutexLived::Unknown,
            main_spincount: -1,
            aux_spincount: -1,
        }
    }
}

// Port of ethr_mutex.h:ethr_rwmtx_readers_array__ and ethr_mutex.c:alloc_readers_array.
#[repr(C, align(64))]
struct ReaderSlot {
    readers: AtomicI32,
    waiting_readers: AtomicI32,
    byte_offset: i32,
    lived: EthrRwMutexLived,
}

// Port of erts/emulator/beam/erl_init.c (ethr_std_alloc, ethr_sl_alloc, ethr_ll_alloc),
// OTP-29.1.1. Rust calls the ERTS allocator directly from the thread library.
fn ethr_alloc(kind: ErtsAlcType, size: usize) -> NonNull<u8> {
    erts_alloc_fnf(kind, size).unwrap_or_else(|_| erts_alloc_enomem(kind, size))
}

// Port of erts/lib_src/common/ethr_mutex.c (alloc_readers_array), OTP-29.1.1.
fn reader_alloc_type(lived: EthrRwMutexLived) -> ErtsAlcType {
    match lived {
        EthrRwMutexLived::Long => ErtsAlcType::ETHR_LL,
        EthrRwMutexLived::Short => ErtsAlcType::ETHR_SL,
        EthrRwMutexLived::Unknown => ErtsAlcType::ETHR_STD,
    }
}

fn alloc_readers_array(length: usize, lived: EthrRwMutexLived) -> NonNull<ReaderSlot> {
    let mem = ethr_alloc(reader_alloc_type(lived), CACHE_LINE * (length + 1)).as_ptr();
    let byte_offset = mem.align_offset(CACHE_LINE);
    // SAFETY: the extra cache line in the allocation covers the alignment adjustment.
    let array = unsafe { mem.add(byte_offset).cast::<ReaderSlot>() };
    for ix in 0..length {
        // SAFETY: the adjusted allocation contains `length` aligned, writable slots.
        unsafe {
            array.add(ix).write(ReaderSlot {
                readers: AtomicI32::new(0),
                waiting_readers: AtomicI32::new(0),
                byte_offset: if ix == 0 { byte_offset as i32 } else { 0 },
                lived,
            });
        }
    }
    NonNull::new(array).unwrap()
}

fn free_readers_array(array: NonNull<ReaderSlot>) {
    // SAFETY: the lock owns the allocation; its first slot stores the adjustment from alloc.
    unsafe {
        let ptr = array
            .as_ptr()
            .cast::<u8>()
            .sub(array.as_ref().byte_offset as usize);
        erts_free(
            reader_alloc_type(array.as_ref().lived),
            NonNull::new_unchecked(ptr),
        );
    }
}

// Port of ethr_mutex.h:ethr_mutex_base_ and ethr_mutex.c:mtxb_init/update_spincount.
#[repr(C)]
struct MutexBase {
    flags: AtomicU32,
    aux_scnt: i16,
    main_scnt: i16,
    qlck: EthrMutex,
    q: AtomicPtr<TsEvent>,
}

impl MutexBase {
    fn new(options: EthrRwMutexOptions) -> Self {
        let mut main = 0;
        let mut aux = 0;
        if !NO_SPIN.get().copied().unwrap() {
            let count = |count: i32, default: i32| {
                if count < 0 {
                    default as i16
                } else {
                    count.min(i16::MAX.into()) as i16
                }
            };
            aux = count(options.aux_spincount, 50);
            main = count(options.main_spincount, configuration().main_spincount).max(aux);
        }
        Self {
            flags: AtomicU32::new(0),
            aux_scnt: aux,
            main_scnt: main,
            qlck: EthrMutex::new(),
            q: AtomicPtr::new(ptr::null_mut()),
        }
    }

    fn initial_spincount(&self) -> i32 {
        i32::from(self.aux_scnt).min(MAX_FLAGS_SPIN)
    }

    fn update_spincount(&self, tse: &TsEvent, state: &mut i32, scnt: &mut i32) -> bool {
        if *state <= 0 {
            *scnt = -*state;
            return true;
        }
        *scnt = i32::from(if tse.iflgs.load(Relaxed) & MAIN_THR != 0 {
            self.main_scnt
        } else {
            self.aux_scnt
        });
        if *scnt <= *state {
            *scnt = 0;
        } else {
            let initial = *state;
            if *scnt <= MAX_FLAGS_SPIN {
                *state = 0;
            } else {
                *state = -(*scnt - MAX_FLAGS_SPIN);
                *scnt = MAX_FLAGS_SPIN;
            }
            *scnt -= initial;
        }
        false
    }

    fn flags(&self) -> u32 {
        self.flags.load(Relaxed)
    }

    fn cmpxchg(&self, new: u32, expected: u32, ordering: std::sync::atomic::Ordering) -> u32 {
        let failure = if ordering == Acquire {
            Acquire
        } else {
            Relaxed
        };
        match self
            .flags
            .compare_exchange(expected, new, ordering, failure)
        {
            Ok(old) | Err(old) => old,
        }
    }

    fn head(&self) -> Option<&'static TsEvent> {
        event_load(&self.q)
    }
}

#[repr(C)]
union ReaderData {
    array: NonNull<ReaderSlot>,
    waiting_readers: i32,
}

/// The `ethr_rwmutex` with an embedded queue mutex and OTP reader representations.
#[repr(C)]
pub struct EthrRwMutex {
    base: MutexBase,
    kind: EthrRwMutexType,
    rq_end: AtomicPtr<TsEvent>,
    tdata: UnsafeCell<ReaderData>,
}

// SAFETY: the reader array is owned by the mutex and the queue is empty before pinning.
unsafe impl Send for EthrRwMutex {}
// SAFETY: the kind and reader pointer are immutable; the queue mutex protects waiting counts and links.
unsafe impl Sync for EthrRwMutex {}

impl Default for EthrRwMutex {
    fn default() -> Self {
        Self::with_options(EthrRwMutexOptions::default())
    }
}

impl EthrRwMutex {
    /// Port of `ethr_rwmutex_init_opt`, including the topology-dependent type selection.
    pub fn with_options(options: EthrRwMutexOptions) -> Self {
        let kind = Self::effective_kind(options.kind);
        let length = Self::array_length(kind);
        let tdata = if kind == EthrRwMutexType::Normal {
            ReaderData { waiting_readers: 0 }
        } else {
            ReaderData {
                array: alloc_readers_array(length, options.lived),
            }
        };
        Self {
            base: MutexBase::new(options),
            kind,
            rq_end: AtomicPtr::new(ptr::null_mut()),
            tdata: UnsafeCell::new(tdata),
        }
    }

    /// The type `ethr_rwmutex_init_opt` gives a lock asked for as `kind`: a frequent-read lock is an
    /// extremely-frequent-read one when there are no more main threads than reader groups, and a
    /// normal one when its reader array would have a single entry.
    fn effective_kind(kind: EthrRwMutexType) -> EthrRwMutexType {
        let config = configuration();
        let kind = if kind == EthrRwMutexType::FrequentRead
            && config.main_threads_array_size <= config.reader_groups_array_size
        {
            EthrRwMutexType::ExtremelyFrequentRead
        } else {
            kind
        };
        if Self::array_length(kind) <= 1 {
            EthrRwMutexType::Normal
        } else {
            kind
        }
    }

    /// `ethr_rwmutex_size` of a lock `ethr_rwmutex_init_opt` makes for `kind`.
    pub fn size_for(kind: EthrRwMutexType) -> usize {
        match Self::effective_kind(kind) {
            EthrRwMutexType::Normal => 0,
            kind => CACHE_LINE * (Self::array_length(kind) + 1),
        }
    }

    fn array_length(kind: EthrRwMutexType) -> usize {
        let config = configuration();
        match kind {
            EthrRwMutexType::Normal => 0,
            EthrRwMutexType::FrequentRead => config.reader_groups_array_size,
            EthrRwMutexType::ExtremelyFrequentRead => config.main_threads_array_size,
        }
    }

    /// The effective type after applying `ethr_rwmutex_init_opt`'s topology rules.
    pub fn kind(&self) -> EthrRwMutexType {
        self.kind
    }

    /// `ethr_rwmutex_size`: bytes in the separate reader array allocation.
    pub fn reader_array_size(&self) -> usize {
        Self::size_for(self.kind)
    }

    fn qlock(self: Pin<&Self>) -> EthrMutexGuard<'_> {
        // SAFETY: the queue mutex is an embedded field that stays pinned with its owner.
        unsafe { self.map_unchecked(|lock| &lock.base.qlck) }.lock()
    }

    fn reader_index(&self, tse: &TsEvent) -> usize {
        usize::from(if self.kind == EthrRwMutexType::FrequentRead {
            tse.rgix.load(Relaxed)
        } else {
            tse.mtix.load(Relaxed)
        })
    }

    fn array(&self) -> NonNull<ReaderSlot> {
        debug_assert_ne!(self.kind, EthrRwMutexType::Normal);
        // SAFETY: for either frequent type the union's immutable field is the array pointer.
        unsafe { (*self.tdata.get()).array }
    }

    fn readers(&self, ix: usize) -> &ReaderSlot {
        assert!(ix < Self::array_length(self.kind));
        // SAFETY: the frequent-read mutex owns at least this many initialized slots.
        unsafe { &*self.array().as_ptr().add(ix) }
    }

    fn add_waiting_reader(&self, tse: &TsEvent, _queue: &EthrMutexGuard<'_>) {
        if self.kind == EthrRwMutexType::Normal {
            // SAFETY: the normal waiting count is only modified under the queue mutex.
            unsafe { (*self.tdata.get()).waiting_readers += 1 };
        } else {
            self.readers(self.reader_index(tse))
                .waiting_readers
                .fetch_add(1, Relaxed);
        }
    }

    fn add_readers(&self, ix: usize, inc: i32) {
        let readers = &self.readers(ix).readers;
        if self.kind == EthrRwMutexType::FrequentRead || ix == 0 {
            readers.fetch_add(inc, Relaxed);
        } else {
            assert_eq!(inc, 1);
            assert_eq!(readers.load(Relaxed), 0);
            readers.store(1, Relaxed);
        }
    }

    fn dec_readers(&self, tse: &TsEvent, ordering: std::sync::atomic::Ordering) -> i32 {
        let ix = self.reader_index(tse);
        let readers = &self.readers(ix).readers;
        if self.kind == EthrRwMutexType::FrequentRead || ix == 0 {
            readers.fetch_sub(1, ordering) - 1
        } else {
            debug_assert_eq!(readers.load(Relaxed), 1);
            readers.store(0, ordering);
            0
        }
    }

    // Port of ethr_mutex.c:check_readers_array.
    fn check_readers_array(&self, start: usize, length: usize) -> bool {
        fence(SeqCst);
        (start..length)
            .chain(0..start)
            .all(|ix| self.readers(ix).readers.load(Relaxed) == 0)
    }
}

// Port of ethr_mutex.c:enqueue, dequeue and insert; the caller owns qlck.
fn enqueue(queue: &AtomicPtr<TsEvent>, tse: &'static TsEvent) {
    if let Some(head) = event_load(queue) {
        let previous = head.prev();
        event_store(&tse.next, Some(head));
        event_store(&tse.prev, Some(previous));
        event_store(&previous.next, Some(tse));
        event_store(&head.prev, Some(tse));
    } else {
        event_store(queue, Some(tse));
        event_store(&tse.prev, Some(tse));
        event_store(&tse.next, Some(tse));
    }
}

fn dequeue(queue: &AtomicPtr<TsEvent>, start: &'static TsEvent, end: &'static TsEvent) {
    let prev = start.prev();
    if ptr::eq(prev, end) {
        event_store(queue, None);
    } else {
        let next = end.next().unwrap();
        if event_load(queue).is_some_and(|head| ptr::eq(head, start)) {
            event_store(queue, Some(next));
        }
        event_store(&next.prev, Some(prev));
        event_store(&prev.next, Some(next));
    }
}

fn insert(pred: &'static TsEvent, tse: &'static TsEvent) {
    let next = pred.next().unwrap();
    event_store(&tse.next, Some(next));
    event_store(&tse.prev, Some(pred));
    event_store(&next.prev, Some(tse));
    event_store(&pred.next, Some(tse));
}

fn spin_body(until_yield: &mut i32) {
    std::hint::spin_loop();
    *until_yield -= 1;
    if *until_yield == 0 {
        *until_yield = YIELD_AFTER_BUSY_LOOPS;
        std::thread::yield_now();
    }
}

impl EthrRwMutex {
    // Port of ethr_mutex.c:event_wait.
    fn event_wait(self: Pin<&Self>, tse: &'static TsEvent, spincount: i32, wait_type: u32) {
        let frequent = self.kind != EthrRwMutexType::Normal;
        tse.uflgs.store(wait_type, Relaxed);
        tse.uaflgs.store(wait_type, Relaxed);

        let queue = self.qlock();
        let mut act = self.base.flags();
        let mut complete_runlock = false;
        let mut transfer_read_lock = false;
        if act & wait_type != 0 {
            if wait_type == W_WAIT {
                enqueue(&self.base.q, tse);
            } else {
                insert(event_load(&self.rq_end).unwrap(), tse);
                event_store(&self.rq_end, Some(tse));
                self.add_waiting_reader(tse, &queue);
            }
        } else {
            loop {
                let expected = act;
                complete_runlock = wait_type == W_WAIT && frequent && act == R;
                transfer_read_lock = wait_type == R_WAIT && frequent && act & (W | W_WAIT) == 0;
                let new = if wait_type == W_WAIT {
                    if act == 0 { W } else { act | W_WAIT }
                } else if frequent || act & (W | W_WAIT) != 0 {
                    act | R_WAIT
                } else {
                    act + 1
                };
                act = self.base.cmpxchg(new, expected, Acquire);
                if act == expected {
                    if new & wait_type == 0 {
                        return;
                    }
                    act = new;
                    break;
                }
            }
            if wait_type == R_WAIT {
                event_store(&self.rq_end, Some(tse));
                self.add_waiting_reader(tse, &queue);
            }
            enqueue(&self.base.q, tse);
        }

        if transfer_read_lock {
            self.transfer_read_lock(act, Some(queue));
        } else {
            drop(queue);
            if complete_runlock {
                self.try_complete_runlock(act, Some(tse), false, true, false);
            }
        }

        loop {
            tse.event().reset();
            if tse.uaflgs.load(Acquire) == 0 {
                return;
            }
            tse.event().swait(spincount);
            if tse.uaflgs.load(Acquire) == 0 {
                return;
            }
        }
    }

    // Port of ethr_mutex.c:write_lock_wait (the normal and frequent rwmutex paths).
    #[inline(never)]
    fn write_lock_wait(self: Pin<&Self>, mut act: u32) {
        let mut start = self.base.initial_spincount();
        let mut scnt = start;
        let mut until_yield = YIELD_AFTER_BUSY_LOOPS;
        let mut tse = None;
        loop {
            while act != 0 {
                if self.kind != EthrRwMutexType::Normal && act == R {
                    scnt -= 1;
                    let event = tse.get_or_insert_with(peek_ts_event).0;
                    if self.try_complete_runlock(act, Some(event), false, false, true) {
                        return;
                    }
                    if scnt > 0 {
                        until_yield -= 1;
                        if until_yield == 0 {
                            until_yield = YIELD_AFTER_BUSY_LOOPS;
                            std::thread::yield_now();
                        }
                    }
                }
                if scnt <= 0 {
                    let event = tse.get_or_insert_with(peek_ts_event).0;
                    if self.base.update_spincount(event, &mut start, &mut scnt) {
                        let wait = use_ts_event(event);
                        self.event_wait(wait.0, scnt, W_WAIT);
                        return;
                    }
                }
                spin_body(&mut until_yield);
                act = self.base.flags();
                scnt -= 1;
            }
            act = self.base.cmpxchg(W, 0, Acquire);
            if act == 0 {
                return;
            }
        }
    }

    // Port of ethr_mutex.c:rwmutex_normal_rlock_wait.
    #[inline(never)]
    fn normal_rlock_wait(self: Pin<&Self>, mut act: u32) {
        let tse = get_ts_event();
        let mut start = self.base.initial_spincount();
        let mut scnt = start;
        let mut until_yield = YIELD_AFTER_BUSY_LOOPS;
        loop {
            while act & (W | W_WAIT) != 0 {
                if scnt <= 0 && self.base.update_spincount(tse.0, &mut start, &mut scnt) {
                    self.event_wait(tse.0, scnt, R_WAIT);
                    return;
                }
                spin_body(&mut until_yield);
                act = self.base.flags();
                scnt -= 1;
            }
            let expected = act;
            act = self.base.cmpxchg(expected + 1, expected, Acquire);
            if act == expected {
                return;
            }
        }
    }

    // Port of ethr_mutex.c:rwmutex_freqread_rlock and rwmutex_freqread_restore_failed_tryrlock.
    fn freqread_rlock(self: Pin<&Self>, tse: &'static TsEvent, trylock: bool) -> bool {
        self.add_readers(self.reader_index(tse), 1);
        fence(SeqCst);
        let mut act = self.base.flags.load(Acquire);
        if act == R {
            return true;
        }
        let wake_readers = loop {
            if act == R {
                break false;
            }
            if act & (W | W_WAIT) != 0 {
                let readers = self.dec_readers(tse, Relaxed);
                fence(SeqCst);
                if readers == 0 {
                    self.freqread_dec_check_wakeup(tse, self.base.flags());
                }
                if trylock {
                    return false;
                }
                self.freqread_rlock_wait(tse);
                return true;
            }
            if act & R_ABORT != 0 {
                assert_ne!(
                    act & R,
                    0,
                    "aborted rwmutex read unlock without a reader flag"
                );
                break act & R_WAIT != 0;
            }
            let mut new = act | R;
            if act & R_PENDING != 0 {
                new |= R_ABORT;
            }
            let expected = act;
            act = self.base.cmpxchg(new, expected, Acquire);
            if act == expected {
                break act & R_WAIT != 0;
            }
        };
        if wake_readers {
            self.transfer_read_lock(act, None);
        }
        true
    }

    // Port of ethr_mutex.c:rwmutex_freqread_rlock_wait.
    fn freqread_rlock_wait(self: Pin<&Self>, tse: &'static TsEvent) {
        let mut start = self.base.initial_spincount();
        let mut scnt = start;
        let mut until_yield = YIELD_AFTER_BUSY_LOOPS;
        loop {
            let mut act = self.base.flags();
            while act & (W | W_WAIT) != 0 {
                if scnt <= 0 && self.base.update_spincount(tse, &mut start, &mut scnt) {
                    let wait = use_ts_event(tse);
                    self.event_wait(wait.0, scnt, R_WAIT);
                    return;
                }
                spin_body(&mut until_yield);
                act = self.base.flags();
                scnt -= 1;
            }
            if self.freqread_rlock(tse, true) {
                return;
            }
        }
    }

    // Port of ethr_mutex.c:rwmutex_freqread_rdrs_dec_chk_wakeup.
    fn freqread_dec_check_wakeup(self: Pin<&Self>, tse: &TsEvent, mut act: u32) {
        if act & (W | R_ABORT) != 0 {
            return;
        }
        match act & WAITERS {
            0 => {
                if act & R_PENDING != 0 {
                    self.try_complete_runlock(act, Some(tse), true, false, false);
                }
            }
            R_WAIT => self.transfer_read_lock(act, None),
            W_WAIT => {
                self.try_complete_runlock(act, Some(tse), true, false, false);
            }
            _ => {
                let queue = self.qlock();
                if let Some(head) = self.base.head() {
                    act = self.base.flags();
                    if is_w_waiter(head) {
                        drop(queue);
                        if act & W == 0 {
                            self.try_complete_runlock(act, Some(tse), true, false, false);
                        }
                    } else if act & W == 0 {
                        self.transfer_read_lock(act, Some(queue));
                    }
                }
            }
        }
    }

    // Port of ethr_mutex.c:rwmutex_try_complete_runlock. The two CAS loops publish and
    // retire a pending unlock around the cache-line scan. A new reader can abort the scan.
    fn try_complete_runlock(
        self: Pin<&Self>,
        mut act: u32,
        tse: Option<&TsEvent>,
        start_next_ix: bool,
        check_before_try: bool,
        try_write: bool,
    ) -> bool {
        debug_assert_eq!(act & W, 0);
        if act & R_ABORT != 0 {
            return false;
        }
        if act & WAITERS != 0 && act & !WAITERS == 0 {
            self.unlock_wake(false, act, None);
            return false;
        }

        let length = Self::array_length(self.kind);
        let mut start = if let Some(tse) = tse {
            self.reader_index(tse)
        } else {
            self.reader_index(peek_ts_event().0)
        };
        if start_next_ix {
            start = (start + 1) % length;
        }
        if check_before_try {
            let empty = self.check_readers_array(start, length);
            fence(SeqCst);
            if !empty {
                return false;
            }
        }

        'restart: loop {
            loop {
                let expected = act;
                let new = act + 1;
                act = self.base.cmpxchg(new, expected, Relaxed);
                if act == expected {
                    act = new;
                    break;
                }
                if try_write {
                    if act == 0 {
                        return self.base.cmpxchg(W, 0, Acquire) == 0;
                    }
                    if act & (W | R_ABORT) != 0 {
                        return false;
                    }
                } else if act == 0 || act & (W | R_ABORT) != 0 {
                    return false;
                } else if act & R == 0 {
                    if act & WAITERS != 0 && act & R_PENDING == 0 {
                        self.unlock_wake(false, act, None);
                    }
                    return false;
                }
            }

            let empty = self.check_readers_array(start, length);
            fence(SeqCst);

            loop {
                let expected = act;
                let mut new = act - 1;
                let finished_abort = act & R_ABORT != 0 && new & R_PENDING == 0;
                if finished_abort {
                    new &= !R_ABORT;
                } else if act & R_ABORT == 0 && empty {
                    new &= !R;
                }

                act = self.base.cmpxchg(new, expected, Relaxed);
                if act == expected {
                    act = new;
                    if act & W != 0 {
                        return false;
                    }
                    if finished_abort && act & WAITERS != 0 {
                        continue 'restart;
                    }
                    if act & (R | R_ABORT | R_PENDING) != 0 {
                        return false;
                    }
                    break 'restart;
                }
            }
        }

        if act & WAITERS != 0 {
            self.unlock_wake(false, act, None);
            return false;
        }
        try_write && self.base.cmpxchg(W, 0, Acquire) == 0
    }
}

fn is_w_waiter(tse: &TsEvent) -> bool {
    tse.uflgs.load(Relaxed) == W_WAIT
}

impl EthrRwMutex {
    // Port of ethr_mutex.c:rwmutex_transfer_read_lock.
    fn transfer_read_lock<'a>(self: Pin<&'a Self>, act: u32, queue: Option<EthrMutexGuard<'a>>) {
        let queue = if let Some(queue) = queue {
            queue
        } else {
            let queue = self.qlock();
            if self.base.flags() & W != 0 || self.base.head().is_none_or(is_w_waiter) {
                return;
            }
            queue
        };
        self.unlock_wake(false, act, Some(queue));
    }

    // Port of ethr_mutex.c:rwlock_wake_set_flags.
    fn wake_set_flags(&self, new_initial: u32, mut act: u32) {
        fence(SeqCst);
        if self.kind == EthrRwMutexType::Normal {
            self.base.flags.store(new_initial, Relaxed);
            return;
        }
        loop {
            let expected = act;
            let pending = act & R_PENDING;
            let mut new = new_initial + pending;
            if new_initial & R != 0 && pending != 0 {
                new |= R_ABORT;
            }
            act = self.base.cmpxchg(new, expected, Relaxed);
            if act == expected {
                return;
            }
        }
    }

    // Port of ethr_mutex.c:multiple_w_waiters.
    fn multiple_w_waiters(&self, head: &TsEvent) -> bool {
        let next = head.next().unwrap();
        if let Some(read_end) = event_load(&self.rq_end) {
            is_w_waiter(next) || !ptr::eq(read_end.next().unwrap(), head)
        } else {
            !ptr::eq(next, head)
        }
    }

    // Port of ethr_mutex.c:rwmutex_unlock_wake, wake_writer and wake_readers.
    fn unlock_wake<'a>(
        self: Pin<&'a Self>,
        have_w: bool,
        mut act: u32,
        transfer_read_lock: Option<EthrMutexGuard<'a>>,
    ) {
        let (queue, head) = if let Some(queue) = transfer_read_lock {
            (queue, self.base.head().unwrap())
        } else {
            while act & WAITERS == 0 {
                if !have_w {
                    return;
                }
                let expected = act;
                act = self.base.cmpxchg(expected & !W, expected, Release);
                if act == expected {
                    return;
                }
            }
            let queue = self.qlock();
            let head = if have_w {
                self.base.head().expect("write unlock with queued waiters")
            } else {
                let Some(head) = self.base.head() else {
                    return;
                };
                act = self.base.flags();
                if act != (R_WAIT | R) && act & !WAITERS != 0 {
                    return;
                }
                head
            };
            (queue, head)
        };

        if is_w_waiter(head) {
            if !have_w {
                act = self.base.flags.fetch_or(W, Relaxed) | W;
            }
            if !self.multiple_w_waiters(head) {
                let mut new = W;
                if !ptr::eq(head.next().unwrap(), head) {
                    new |= R_WAIT;
                }
                self.wake_set_flags(new, act);
            }
            dequeue(&self.base.q, head, head);
            drop(queue);
            head.signal_grant();
        } else {
            let mut new = if self.kind == EthrRwMutexType::Normal {
                // SAFETY: this normal mutex's waiting count is protected by `queue`.
                let count =
                    unsafe { std::mem::replace(&mut (*self.tdata.get()).waiting_readers, 0) };
                count as u32
            } else {
                for ix in 0..Self::array_length(self.kind) {
                    let waiting = self.readers(ix).waiting_readers.swap(0, Relaxed);
                    if waiting != 0 {
                        self.add_readers(ix, waiting);
                    }
                }
                R
            };
            let read_end = event_load(&self.rq_end).unwrap();
            if !ptr::eq(read_end.next().unwrap(), head) {
                new |= W_WAIT;
            }
            self.wake_set_flags(new, act);

            dequeue(&self.base.q, head, read_end);
            event_store(&read_end.next, None);
            event_store(&self.rq_end, None);
            drop(queue);

            let mut current = Some(head);
            while let Some(tse) = current {
                current = tse.next();
                tse.signal_grant();
            }
        }
    }

    /// Acquire a shared read lock. A main thread's private extreme-read slot is nonrecursive.
    pub fn read(self: Pin<&Self>) -> EthrRwMutexReadGuard<'_> {
        self.rlock();
        EthrRwMutexReadGuard(self, PhantomData)
    }

    // Port of ethr_mutex.c:ethr_rwmutex_rlock.
    #[inline]
    fn rlock(self: Pin<&Self>) {
        if self.kind == EthrRwMutexType::Normal {
            let mut expected = 0;
            loop {
                let act = self.base.cmpxchg(expected + 1, expected, Acquire);
                if act == expected {
                    break;
                }
                if act & (W | W_WAIT) != 0 {
                    self.normal_rlock_wait(act);
                    break;
                }
                expected = act;
            }
        } else {
            let tse = peek_ts_event();
            self.freqread_rlock(tse.0, false);
        }
    }

    /// Try to acquire a shared read lock. A main thread's private extreme-read slot is nonrecursive.
    pub fn try_read(self: Pin<&Self>) -> Option<EthrRwMutexReadGuard<'_>> {
        self.try_rlock()
            .then(|| EthrRwMutexReadGuard(self, PhantomData))
    }

    // Port of ethr_mutex.c:ethr_rwmutex_tryrlock.
    fn try_rlock(self: Pin<&Self>) -> bool {
        if self.kind == EthrRwMutexType::Normal {
            let mut expected = 0;
            let mut tries = 0;
            loop {
                let act = self.base.cmpxchg(expected + 1, expected, Acquire);
                if act == expected {
                    break;
                }
                if tries > 5 || act & (W | W_WAIT) != 0 {
                    return false;
                }
                tries += 1;
                expected = act;
            }
        } else {
            let tse = peek_ts_event();
            if !self.freqread_rlock(tse.0, true) {
                return false;
            }
        }
        true
    }

    // Port of ethr_mutex.c:ethr_rwmutex_runlock.
    #[inline]
    fn runlock(self: Pin<&Self>) {
        if self.kind == EthrRwMutexType::Normal {
            let act = self.base.flags.fetch_sub(1, Release) - 1;
            if act & WAITERS != 0 && act & !WAITERS == 0 {
                self.unlock_wake(false, act, None);
            }
        } else {
            let tse = peek_ts_event();
            let readers = self.dec_readers(tse.0, Release);
            fence(SeqCst);
            if readers == 0 {
                let act = self.base.flags();
                if act != R {
                    self.freqread_dec_check_wakeup(tse.0, act);
                }
            }
        }
    }

    /// Acquire the exclusive write lock.
    pub fn write(self: Pin<&Self>) -> EthrRwMutexWriteGuard<'_> {
        self.rwlock();
        EthrRwMutexWriteGuard(self, PhantomData)
    }

    // Port of ethr_mutex.c:ethr_rwmutex_rwlock.
    #[inline]
    fn rwlock(self: Pin<&Self>) {
        let act = if self.kind == EthrRwMutexType::Normal {
            self.base.cmpxchg(W, 0, Acquire)
        } else {
            let act = self.base.flags();
            if act == 0 {
                self.base.cmpxchg(W, 0, Acquire)
            } else {
                act
            }
        };
        if act != 0 {
            self.write_lock_wait(act);
        }
    }

    /// Try to acquire the exclusive write lock.
    pub fn try_write(self: Pin<&Self>) -> Option<EthrRwMutexWriteGuard<'_>> {
        self.try_rwlock()
            .then(|| EthrRwMutexWriteGuard(self, PhantomData))
    }

    // Port of ethr_mutex.c:ethr_rwmutex_tryrwlock.
    fn try_rwlock(self: Pin<&Self>) -> bool {
        if self.kind == EthrRwMutexType::Normal {
            self.base.cmpxchg(W, 0, Acquire) == 0
        } else {
            let mut act = self.base.flags();
            if act == 0 {
                act = self.base.cmpxchg(W, 0, Acquire);
                if act == 0 {
                    return true;
                }
            }
            act == R && self.try_complete_runlock(act, None, false, true, true)
        }
    }

    // Port of ethr_mutex.c:ethr_rwmutex_rwunlock.
    #[inline]
    fn rwunlock(self: Pin<&Self>) {
        let act = self.base.cmpxchg(0, W, Release);
        if act != W {
            self.unlock_wake(true, act, None);
        }
    }
}

impl EthrRwMutex {
    // Port of ethr_mutex.c:ethr_rwmutex_destroy and mtxb_destroy, up to the queue mutex.
    fn release_readers(&self) -> i32 {
        // SAFETY: the queue mutex cannot move while its owner is being destroyed.
        let lock = unsafe { Pin::new_unchecked(self) };
        if self.kind != EthrRwMutexType::Normal && self.base.flags() == R {
            lock.try_complete_runlock(R, None, false, false, false);
        }
        let queue = lock.qlock();
        if self.base.flags() != 0 {
            return libc::EBUSY;
        }
        drop(queue);
        if self.kind != EthrRwMutexType::Normal {
            free_readers_array(self.array());
        }
        0
    }
}

impl Drop for EthrRwMutex {
    fn drop(&mut self) {
        assert_eq!(
            self.release_readers(),
            0,
            "ethr_rwmutex_destroy on a locked mutex"
        );
    }
}

/// `ethr_rwmutex_destroy`: `EBUSY` for a locked mutex.
///
/// # Safety
/// `lock` points to an initialized rwmutex which is not used or dropped after a zero result.
// Port of ethr_mutex.c (ethr_rwmutex_destroy), OTP-29.1.1.
pub unsafe fn ethr_rwmutex_destroy(lock: *mut EthrRwMutex) -> i32 {
    // SAFETY: the caller passes an initialized rwmutex.
    let result = unsafe { &*lock }.release_readers();
    if result == 0 {
        // SAFETY: the readers are released; the queue mutex in `base` is the remaining owner
        // of a resource and is destroyed once.
        unsafe { ptr::drop_in_place(&raw mut (*lock).base) };
    }
    result
}

/// Release a read lock whose guard was forgotten (`ethr_rwmutex_runlock`).
///
/// # Safety
/// The calling thread owns a read lock on this mutex.
// Port of ethr_mutex.c (ethr_rwmutex_runlock), OTP-29.1.1.
#[inline]
pub unsafe fn ethr_rwmutex_runlock(lock: Pin<&EthrRwMutex>) {
    lock.runlock();
}

/// Release the write lock whose guard was forgotten (`ethr_rwmutex_rwunlock`).
///
/// # Safety
/// The calling thread owns the write lock on this mutex.
// Port of ethr_mutex.c (ethr_rwmutex_rwunlock), OTP-29.1.1.
#[inline]
pub unsafe fn ethr_rwmutex_rwunlock(lock: Pin<&EthrRwMutex>) {
    lock.rwunlock();
}

/// The ethread read lock, released by its acquiring thread.
#[must_use]
pub struct EthrRwMutexReadGuard<'a>(Pin<&'a EthrRwMutex>, PhantomData<*mut ()>);

impl Drop for EthrRwMutexReadGuard<'_> {
    fn drop(&mut self) {
        self.0.runlock();
    }
}

/// The ethread write lock, released by its acquiring thread.
#[must_use]
pub struct EthrRwMutexWriteGuard<'a>(Pin<&'a EthrRwMutex>, PhantomData<*mut ()>);

impl Drop for EthrRwMutexWriteGuard<'_> {
    fn drop(&mut self) {
        self.0.rwunlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ethread::{ErtsMtx, ErtsRwMtx};
    use similar_asserts::assert_eq;
    use std::sync::{Barrier, Once, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    const TYPES: [EthrRwMutexType; 3] = [
        EthrRwMutexType::Normal,
        EthrRwMutexType::FrequentRead,
        EthrRwMutexType::ExtremelyFrequentRead,
    ];

    fn init() {
        static INIT: Once = Once::new();
        INIT.call_once(|| {
            ethr_init(8);
            crate::typed::start_test_allocators();
            ethr_late_init(3, 8);
        });
    }

    fn register(group: u16, main: u16) {
        ethr_register_thread();
        // SAFETY: tests assign distinct main IDs per live thread before acquiring any locks.
        unsafe {
            ethr_rwmutex_set_reader_group(group).unwrap();
            ethr_set_main_thread_status(main != 0, main).unwrap();
        }
    }

    #[test]
    fn main_status_is_per_thread() {
        init();
        thread::spawn(|| {
            assert!(!erts_thr_get_main_status());
            register(0, 3);
            assert!(erts_thr_get_main_status());
            thread::spawn(|| assert!(!erts_thr_get_main_status()))
                .join()
                .unwrap();
            register(0, 0);
            assert!(!erts_thr_get_main_status());
        })
        .join()
        .unwrap();
    }

    fn new_lock(kind: EthrRwMutexType) -> EthrRwMutex {
        EthrRwMutex::with_options(EthrRwMutexOptions {
            kind,
            main_spincount: 0,
            aux_spincount: 0,
            ..Default::default()
        })
    }

    fn wait_until(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !condition() {
            assert!(Instant::now() < deadline, "waiter did not enter the queue");
            thread::yield_now();
        }
    }

    #[test]
    fn pthread_mutex_trylock_and_contention() {
        let mutex = std::pin::pin!(ErtsMtx::new());
        let mutex = mutex.as_ref();
        let counter = AtomicI32::new(0);
        let (tx, rx) = mpsc::channel();
        thread::scope(|scope| {
            let guard = mutex.lock();
            let count = &counter;
            scope.spawn(move || {
                assert!(mutex.try_lock().is_none());
                tx.send(()).unwrap();
                for _ in 0..1_000 {
                    let _guard = mutex.lock();
                    count.store(count.load(Relaxed) + 1, Relaxed);
                }
            });
            rx.recv().unwrap();
            counter.store(1, Relaxed);
            drop(guard);
            for _ in 0..1_000 {
                let _guard = mutex.lock();
                counter.store(counter.load(Relaxed) + 1, Relaxed);
            }
        });
        assert_eq!(counter.load(Relaxed), 2_001);
        assert!(mutex.try_lock().is_some());
    }

    #[test]
    fn erts_mtx_raw_lock_and_unlock() {
        let mutex = std::pin::pin!(ErtsMtx::new());
        let mutex = mutex.as_ref();
        erts_mtx_lock(mutex);
        assert!(mutex.try_lock().is_none());
        // SAFETY: this thread holds `mutex` from `erts_mtx_lock` above.
        unsafe { erts_mtx_unlock(mutex) };
        assert!(mutex.try_lock().is_some());
    }

    #[test]
    fn ts_event_busy_duplication_and_thread_reuse() {
        init();
        let used = ethr_no_used_tse();
        for _ in 0..2 {
            thread::spawn(|| {
                register(2, 4);
                let tsa = get_ts_event();
                let tsb = get_ts_event();
                assert_ne!(ptr::from_ref(tsa.0), ptr::from_ref(tsb.0));
                assert_eq!(
                    tsb.0.iflgs.load(Relaxed),
                    INITED | ETHREAD | MAIN_THR | TMP | BUSY
                );
                assert_eq!(tsb.0.rgix.load(Relaxed), 2);
                assert_eq!(tsb.0.mtix.load(Relaxed), 4);
                assert_eq!(ptr::from_ref(peek_ts_event().0), ptr::from_ref(tsa.0));
                drop(tsb);
                let tsb = get_ts_event();
                assert_ne!(ptr::from_ref(tsa.0), ptr::from_ref(tsb.0));
            })
            .join()
            .unwrap();
        }
        // Nextest gives each test its own event pool and process.
        assert_eq!(ethr_no_used_tse(), used);
    }

    #[test]
    fn reader_groups_and_private_main_slots() {
        init();
        for kind in TYPES {
            let lock = std::pin::pin!(new_lock(kind));
            let lock = lock.as_ref();
            assert_eq!(lock.kind(), kind);
            let expected = match kind {
                EthrRwMutexType::Normal => 0,
                EthrRwMutexType::FrequentRead => 5 * CACHE_LINE,
                EthrRwMutexType::ExtremelyFrequentRead => 10 * CACHE_LINE,
            };
            assert_eq!(lock.reader_array_size(), expected);
            let entered = Barrier::new(4);
            let leave = Barrier::new(4);
            thread::scope(|scope| {
                for (group, main) in [(2, 5), (2, 0), (3, 7)] {
                    let entered = &entered;
                    let leave = &leave;
                    scope.spawn(move || {
                        register(group, main);
                        let _reader = lock.read();
                        entered.wait();
                        leave.wait();
                    });
                }
                entered.wait();
                assert!(lock.try_write().is_none());
                match kind {
                    EthrRwMutexType::Normal => assert_eq!(lock.base.flags(), 3),
                    EthrRwMutexType::FrequentRead => {
                        assert_eq!(lock.readers(2).readers.load(Relaxed), 2);
                        assert_eq!(lock.readers(3).readers.load(Relaxed), 1);
                    }
                    EthrRwMutexType::ExtremelyFrequentRead => {
                        for ix in [0, 5, 7] {
                            assert_eq!(lock.readers(ix).readers.load(Relaxed), 1);
                        }
                    }
                }
                leave.wait();
            });
            assert!(lock.try_write().is_some());
        }
    }

    #[test]
    fn rwmutex_hands_off_writers_and_batches_readers_in_queue_order() {
        init();
        for kind in TYPES {
            let lock = std::pin::pin!(new_lock(kind));
            let lock = lock.as_ref();
            let (tx, rx) = mpsc::channel();
            let readers_acquired = Barrier::new(3);
            thread::scope(|scope| {
                let initial = lock.write();
                let reader = |main, tx: mpsc::Sender<_>| {
                    let readers_acquired = &readers_acquired;
                    move || {
                        register(main % 3 + 1, main);
                        let _r = lock.read();
                        tx.send(main).unwrap();
                        readers_acquired.wait();
                    }
                };
                scope.spawn(reader(2, tx.clone()));
                wait_until(|| lock.base.flags() & R_WAIT != 0);
                scope.spawn(|| {
                    register(1, 1);
                    let _w = lock.write();
                    tx.send(1).unwrap();
                });
                wait_until(|| lock.base.flags() & W_WAIT != 0);
                scope.spawn(reader(3, tx.clone()));
                wait_until(|| {
                    let _queue = lock.qlock();
                    // The initial writer is still held; both readers must now be queued.
                    let head = lock.base.head().unwrap();
                    !ptr::eq(head, event_load(&lock.rq_end).unwrap())
                });
                assert!(lock.try_read().is_none());
                drop(initial);
                let a = rx.recv().unwrap();
                let b = rx.recv().unwrap();
                assert_eq!((a.min(b), a.max(b)), (2, 3));
                assert!(lock.try_read().is_none());
                readers_acquired.wait();
                assert_eq!(rx.recv().unwrap(), 1);
            });
            assert!(lock.try_read().is_some());
            assert!(lock.try_write().is_some());
        }
    }

    #[test]
    fn mixed_contenders_for_all_rwmutex_types() {
        init();
        for kind in TYPES {
            let lock = std::pin::pin!(ErtsRwMtx::with_options(EthrRwMutexOptions {
                kind,
                ..Default::default()
            }));
            let lock = lock.as_ref();
            let value = AtomicI32::new(0);
            let active = AtomicI32::new(0);
            let start = Barrier::new(8);
            thread::scope(|scope| {
                for main in 1..=8 {
                    let (value, active, start) = (&value, &active, &start);
                    scope.spawn(move || {
                        register(main % 3 + 1, main);
                        start.wait();
                        for i in 0..3_000 {
                            if (i + main) % 4 == 0 {
                                let _write = lock.try_write().unwrap_or_else(|| lock.write());
                                assert_eq!(active.swap(-1, Relaxed), 0);
                                value.store(value.load(Relaxed) + 1, Relaxed);
                                assert_eq!(active.swap(0, Relaxed), -1);
                            } else {
                                let _read = lock.try_read().unwrap_or_else(|| lock.read());
                                assert!(active.fetch_add(1, Relaxed) >= 0);
                                let previous = value.load(Relaxed);
                                std::hint::spin_loop();
                                assert_eq!(value.load(Relaxed), previous);
                                assert!(active.fetch_sub(1, Relaxed) > 0);
                            }
                        }
                    });
                }
            });
            assert_eq!(value.load(Relaxed), 6_000);
        }
    }

    fn reference_trace(groups: u16, main_threads: u16) {
        use std::fmt::Write;
        use std::path::Path;

        let output = arinsal_test_child::timeout()
            .args([
                "60", "erl", "+S", "1:1", "-noshell", "-eval",
                "io:format(\"~s/erts-~s\", [code:root_dir(), erlang:system_info(version)]), halt().",
            ])
            .output()
            .unwrap();
        if output.status.code() == Some(127) {
            eprintln!("skipping libethread differential: erl is unavailable");
            return;
        }
        assert!(
            output.status.success(),
            "erl: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let expected_otp_version =
            std::fs::read_to_string(crate_dir.join("../../third_party/otp/OTP_VERSION"))
                .unwrap()
                .trim()
                .to_owned();
        let expected_otp_major = expected_otp_version.split('.').next().unwrap();
        let expected_erts_vsn =
            std::fs::read_to_string(crate_dir.join("../../third_party/otp/erts/vsn.mk"))
                .unwrap()
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once('=')?;
                    (k.trim() == "VSN").then(|| v.trim().to_owned())
                })
                .unwrap();
        let otp_dir = String::from_utf8(output.stdout).unwrap();
        let host_otp = Path::new(otp_dir.trim());
        let version = host_otp.file_name().unwrap();
        assert_eq!(version, format!("erts-{expected_erts_vsn}").as_str());
        let otp_dir = std::env::var_os("ARINSAL_OTP_ROOT").map_or_else(
            || host_otp.to_path_buf(),
            |root| Path::new(&root).join(version),
        );
        let otp_version = std::fs::read_to_string(
            otp_dir
                .parent()
                .unwrap()
                .join(format!("releases/{expected_otp_major}/OTP_VERSION")),
        )
        .unwrap();
        assert_eq!(otp_version.trim(), expected_otp_version);
        let scratch = crate_dir.join("../../tmp");
        std::fs::create_dir_all(&scratch).unwrap();
        let probe = scratch.join(format!("ethread-probe-{}", std::process::id()));
        let cc = std::env::var_os("CC").unwrap_or_else(|| "cc".into());
        let lib_flags =
            std::fs::read_to_string(otp_dir.join("include/internal/ethread.mk")).unwrap();
        let flags = |key| {
            lib_flags
                .lines()
                .find_map(|line| line.strip_prefix(key))
                .unwrap()
                .split_whitespace()
        };
        let build = arinsal_test_child::timeout()
            .arg("60")
            .arg(cc)
            .args(flags("ETHR_DEFS="))
            .arg("-I")
            .arg(otp_dir.join("include"))
            .arg("-I")
            .arg(otp_dir.join("include/internal"))
            .arg(crate_dir.join("tests/fixtures/ethread_probe.c"))
            .arg("-L")
            .arg(otp_dir.join("lib/internal"))
            .args(flags("ETHR_LIBS="))
            .arg("-o")
            .arg(&probe)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "cc: {}",
            String::from_utf8_lossy(&build.stderr)
        );
        let mut run = arinsal_test_child::timeout();
        run.arg("60");
        if let Some(runner) = std::env::var_os("ARINSAL_ETHREAD_PROBE_RUNNER") {
            run.arg(runner);
        }
        let output = run
            .arg(&probe)
            .args([groups.to_string(), main_threads.to_string()])
            .output()
            .unwrap();
        std::fs::remove_file(probe).unwrap();
        assert!(
            output.status.success(),
            "probe: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        ethr_init(8);
        crate::typed::start_test_allocators();
        ethr_late_init(groups, main_threads);
        let plain = std::pin::pin!(ErtsMtx::new());
        let plain = plain.as_ref();
        let mut rust = format!(
            "layout {} {} {}\n",
            size_of::<ErtsMtx>(),
            size_of::<ErtsRwMtx>(),
            size_of::<TsEvent>()
        );
        for kind in TYPES {
            let lock = std::pin::pin!(new_lock(kind));
            let lock = lock.as_ref();
            let reader = lock.try_read();
            let blocked = lock.try_write().is_none();
            let read = reader.is_some();
            drop(reader);
            let write = lock.try_write();
            writeln!(
                rust,
                "rw {} {} {} {} {}",
                lock.kind() as u32,
                lock.reader_array_size(),
                i32::from(read),
                i32::from(blocked),
                i32::from(write.is_some())
            )
            .unwrap();
            if kind == EthrRwMutexType::ExtremelyFrequentRead && groups >= 2 && main_threads >= 5 {
                let _guard = plain.lock();
                thread::scope(|scope| {
                    scope.spawn(|| {
                        register(2, 5);
                        let first = get_ts_event();
                        let second = get_ts_event();
                        let peek = peek_ts_event();
                        writeln!(
                            rust,
                            "event {} {} {} {} {}",
                            i32::from(!ptr::eq(first.0, second.0)),
                            i32::from(ptr::eq(first.0, peek.0)),
                            second.0.rgix.load(Relaxed),
                            second.0.mtix.load(Relaxed),
                            i32::from(second.0.iflgs.load(Relaxed) & TMP != 0)
                        )
                        .unwrap();
                        drop(peek);
                        drop(second);
                        drop(first);
                        writeln!(
                            rust,
                            "busy {} {} {}",
                            i32::from(plain.try_lock().is_none()),
                            i32::from(lock.try_read().is_none()),
                            i32::from(lock.try_write().is_none())
                        )
                        .unwrap();
                    });
                });
            }
            drop(write);
            if groups >= 2 && main_threads >= 7 {
                reference_queue_trace(lock, &mut rust);
            }
        }
        assert_eq!(rust, String::from_utf8(output.stdout).unwrap());
    }

    fn reference_queue_trace(lock: Pin<&EthrRwMutex>, trace: &mut String) {
        use std::fmt::Write;

        let reader_entered = Barrier::new(3);
        let release_readers = Barrier::new(3);
        let writer_entered = AtomicI32::new(0);
        thread::scope(|scope| {
            let initial = lock.write();
            for main in [5, 7] {
                let reader_entered = &reader_entered;
                let release_readers = &release_readers;
                scope.spawn(move || {
                    register(2, main);
                    let _read = lock.read();
                    reader_entered.wait();
                    release_readers.wait();
                });
            }
            wait_until(|| {
                let _queue = lock.qlock();
                let waiting = |ix| lock.readers(ix).waiting_readers.load(Relaxed);
                let readers = match lock.kind() {
                    EthrRwMutexType::Normal => {
                        // SAFETY: this normal mutex's waiting count is protected by `_queue`.
                        unsafe { (*lock.tdata.get()).waiting_readers }
                    }
                    EthrRwMutexType::FrequentRead => waiting(2),
                    EthrRwMutexType::ExtremelyFrequentRead => waiting(5) + waiting(7),
                };
                readers == 2
            });
            scope.spawn(|| {
                let _write = lock.write();
                writer_entered.store(1, Relaxed);
            });
            wait_until(|| lock.base.flags() & W_WAIT != 0);
            drop(initial);
            reader_entered.wait();

            let readers = |ix| lock.readers(ix).readers.load(Relaxed);
            let (group, last) = match lock.kind() {
                EthrRwMutexType::Normal => ((lock.base.flags() & (R_WAIT - 1)) as i32, 0),
                EthrRwMutexType::FrequentRead => (readers(2), readers(0)),
                EthrRwMutexType::ExtremelyFrequentRead => (readers(5), readers(7)),
            };
            write!(
                trace,
                "queued {group} {last} {} {} ",
                i32::from(lock.try_read().is_none()),
                writer_entered.load(Relaxed)
            )
            .unwrap();
            release_readers.wait();
        });
        writeln!(trace, "{}", writer_entered.load(Relaxed)).unwrap();
    }

    #[test]
    fn ethread_matches_installed_otp_with_reader_groups() {
        reference_trace(3, 8);
    }

    #[test]
    fn ethread_matches_installed_otp_when_groups_cover_main_threads() {
        reference_trace(4, 4);
    }

    #[test]
    fn ethread_matches_installed_otp_on_single_main_thread() {
        reference_trace(0, 1);
    }
}
