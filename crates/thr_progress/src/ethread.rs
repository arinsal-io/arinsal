//! The thread-specific events of the ethread library and the `erts_tse_*` API over them.
//!
//! Every `erts_tse_t` is an `ethr_ts_event` from one global pool. A thread is bound to its
//! event through the `ethr_ts_event_key__` TSD key; the event goes back to the pool when the
//! thread exits (the key destructor) or, for a temporary duplicate, when it is left. Pool
//! blocks are never freed, so a waker that still holds an event pointer after its owner
//! returned it only sets an event of the pool (a spurious wake of its next user).
// Port of erts/include/internal/ethread.h (ethr_ts_event, ETHR_TS_EV_*, ethr_get_ts_event,
// ethr_use_ts_event, ethr_leave_ts_event, ethr_peek_ts_event, ethr_unpeek_ts_event),
// erts/lib_src/common/ethr_aux.c (ts_event_pool, init_ts_event_alloc, ts_event_alloc,
// ts_event_free, ethr_make_ts_event__, ethr_free_ts_event__, ethr_ts_event_destructor__,
// ethr_no_used_tse), erts/lib_src/pthread/ethread.c (ethr_ts_event_key__, ethr_set_tse__,
// ethr_get_tse__) and erts/emulator/beam/erl_threads.h (erts_tse_t, erts_tse_fetch,
// erts_tse_use, erts_tse_return, erts_tse_prepare_timed, erts_tse_set, erts_tse_reset,
// erts_tse_wait, erts_tse_swait, erts_tse_twait, erts_tse_is_tmp), OTP-29.1.1.

use crate::erts_cache_aligned;
use std::ffi::c_void;
use std::pin::Pin;
use std::sync::atomic::Ordering::{Relaxed, SeqCst};
use std::sync::atomic::{AtomicI64, AtomicPtr, AtomicU16, AtomicU32};

use crate::{EthrEvent, InitOnceStatic, WaitResult};

mod raw;

/// The ethread rwmutex port shared by the runtime and allocator.
pub mod rwmutex;

pub use raw::{
    CondWord, ErtsMtx, EthrMutex, EthrMutexGuard, erts_mtx_lock, erts_mtx_unlock,
    ethr_mutex_destroy, ethr_tsd_get, ethr_tsd_key_create, ethr_tsd_set,
};

/// `ETHR_CACHE_LINE_SIZE` (ethread.h).
pub const CACHE_LINE: usize = 64;

/// `ETHR_TS_EV_ETHREAD` (ethread.h).
pub const ETHR_TS_EV_ETHREAD: u32 = 1;
/// `ETHR_TS_EV_INITED` (ethread.h).
pub const ETHR_TS_EV_INITED: u32 = 1 << 1;
/// `ETHR_TS_EV_TMP` (ethread.h).
pub const ETHR_TS_EV_TMP: u32 = 1 << 2;
/// `ETHR_TS_EV_MAIN_THR` (ethread.h).
pub const ETHR_TS_EV_MAIN_THR: u32 = 1 << 3;
/// `ETHR_TS_EV_BUSY` (ethread.h).
pub const ETHR_TS_EV_BUSY: u32 = 1 << 4;
/// `ETHR_TS_EV_PEEK` (ethread.h).
pub const ETHR_TS_EV_PEEK: u32 = 1 << 5;

/// `ERTS_TS_EV_ALLOC_DEFAULT_POOL_SIZE` (ethr_aux.c).
const ERTS_TS_EV_ALLOC_DEFAULT_POOL_SIZE: usize = 2048;
/// `ERTS_TS_EV_ALLOC_POOL_SIZE` (ethr_aux.c).
const ERTS_TS_EV_ALLOC_POOL_SIZE: usize = 32;

/// `ethr_ts_event` (ethread.h): the thread-specific event of a thread. Only the pool creates
/// one, so every reference points into a pool block that lives until the OS process exits.
#[repr(C)]
#[derive(Debug)]
pub struct EthrTsEvent {
    /// `next`: the free list link in the pool, a waiter queue link for its user.
    pub next: AtomicPtr<Self>,
    /// `prev`: a waiter queue link for its user.
    pub prev: AtomicPtr<Self>,
    /// `event`.
    pub event: EthrEvent,
    /// `udata`.
    pub udata: AtomicPtr<c_void>,
    /// `uaflgs`.
    pub uaflgs: AtomicU32,
    /// `uflgs`.
    pub uflgs: AtomicU32,
    /// `iflgs`: the `ETHR_TS_EV_*` flags, for the ethread library only.
    pub iflgs: AtomicU32,
    /// `rgix`: the reader group index, for the ethread library only.
    pub rgix: AtomicU16,
    /// `mtix`: the main thread index, for the ethread library only.
    pub mtix: AtomicU16,
}

/// `erts_tse_t` (erl_threads.h): `typedef ethr_ts_event erts_tse_t`.
pub type ErtsTse = EthrTsEvent;

impl EthrTsEvent {
    /// A pool slot as `ts_event_pool` leaves it: unlinked, flags clear, event off.
    const fn new() -> Self {
        Self {
            next: AtomicPtr::new(std::ptr::null_mut()),
            prev: AtomicPtr::new(std::ptr::null_mut()),
            event: EthrEvent::new(),
            udata: AtomicPtr::new(std::ptr::null_mut()),
            uaflgs: AtomicU32::new(0),
            uflgs: AtomicU32::new(0),
            iflgs: AtomicU32::new(0),
            rgix: AtomicU16::new(0),
            mtix: AtomicU16::new(0),
        }
    }

    /// `iflgs |= flags`. The flags belong to the thread that owns the event and C updates them
    /// with plain stores, so no read-modify-write is needed.
    // Port of erts/include/internal/ethread.h (ethr_ts_event.iflgs updates), OTP-29.1.1.
    #[inline(always)]
    pub fn iflgs_or(&self, flags: u32) -> u32 {
        let old = self.iflgs.load(Relaxed);
        self.iflgs.store(old | flags, Relaxed);
        old
    }

    /// `iflgs &= !flags`, as [`Self::iflgs_or`]; the flags before the update.
    #[inline(always)]
    pub fn iflgs_clear(&self, flags: u32) -> u32 {
        let old = self.iflgs.load(Relaxed);
        self.iflgs.store(old & !flags, Relaxed);
        old
    }

    /// The event `next` links to.
    pub fn next(&self) -> Option<&'static Self> {
        tse_load(&self.next)
    }

    /// The event `prev` links to.
    pub fn prev(&self) -> Option<&'static Self> {
        tse_load(&self.prev)
    }
}

/// `ethr_aligned_ts_event` (ethr_aux.c).
#[repr(C, align(64))]
struct AlignedTsEvent(EthrTsEvent);

/// Load a possibly-null event link.
pub fn tse_load(link: &AtomicPtr<EthrTsEvent>) -> Option<&'static EthrTsEvent> {
    raw::tse_from_ptr(link.load(Relaxed))
}

/// Store a possibly-null event link.
pub fn tse_store(link: &AtomicPtr<EthrTsEvent>, event: Option<&'static EthrTsEvent>) {
    link.store(
        event.map_or(std::ptr::null_mut(), |event| {
            std::ptr::from_ref(event).cast_mut()
        }),
        Relaxed,
    );
}

/// Link `event` in front of the list `head` (`event->next = head; head = event`, as a CAS
/// loop): any thread may push, and [`tse_take`] only takes the whole list.
pub fn tse_push(head: &AtomicPtr<EthrTsEvent>, event: &'static EthrTsEvent) {
    let event_ptr = std::ptr::from_ref(event).cast_mut();
    let mut first = head.load(Relaxed);
    loop {
        event.next.store(first, Relaxed);
        match head.compare_exchange_weak(first, event_ptr, SeqCst, Relaxed) {
            Ok(_) => return,
            Err(current) => first = current,
        }
    }
}

/// Take the whole list `head` (its first event; the rest is linked through `next`).
pub fn tse_take(head: &AtomicPtr<EthrTsEvent>) -> Option<&'static EthrTsEvent> {
    raw::tse_from_ptr(head.swap(std::ptr::null_mut(), SeqCst))
}

// Port of erts/lib_src/common/ethr_aux.c (ts_ev_alloc_lock, free_ts_ev, used_events),
// OTP-29.1.1.
erts_cache_aligned! {
    static TS_EV_ALLOC_LOCK: EthrMutex = EthrMutex::new();
}
erts_cache_aligned! {
    static FREE_TS_EV: AtomicPtr<EthrTsEvent> = AtomicPtr::new(std::ptr::null_mut());
}
erts_cache_aligned! {
    static USED_EVENTS: AtomicI64 = AtomicI64::new(0);
}

fn ts_ev_alloc_lock() -> EthrMutexGuard<'static> {
    Pin::static_ref(&*TS_EV_ALLOC_LOCK).lock()
}

/// `ethr_memory_allocator` (ethread.h): the functions ethread takes its memory from.
///
/// erts' `realloc` and `free` members are absent: the ethread code that uses `ethr_mem__` here,
/// `ts_event_pool`, never frees or reallocates its blocks (ethr_aux.c), and erts_alloc here
/// reallocates only with the old size, which `realloc(void *, size_t)` lacks.
#[derive(Clone, Copy)]
pub struct EthrMemoryAllocator {
    /// `void *(*alloc)(size_t)`: null on failure.
    pub alloc: fn(usize) -> *mut c_void,
}

/// `ethr_memory_allocators` (ethread.h): `std`, the one ethread's ts events use.
///
/// erts' `sl` and `ll` members are absent: their only users, the rwmutex reader arrays of
/// ethr_mutex.c, live in `arinsal_alloc` and call `erts_alloc(ERTS_ALC_T_ETHR_SL / _LL)`
/// directly, what erl_init.c's `ethr_sl_alloc` / `ethr_ll_alloc` hooks do.
#[derive(Clone, Copy)]
pub struct EthrMemoryAllocators {
    /// `ethr_mem__.std`.
    pub std: EthrMemoryAllocator,
}

/// `ethr_mem__` as `ethr_late_init_common__` defaults it: `malloc`.
const ETHR_MEM_DEFAULT: EthrMemoryAllocators = EthrMemoryAllocators {
    std: EthrMemoryAllocator {
        alloc: raw::ethr_std_malloc,
    },
};

// Port of erts/lib_src/common/ethr_aux.c (ethr_mem__), OTP-29.1.1: `malloc` until
// `ethr_late_init_common__` stores the late-init allocators.
static ETHR_MEM: InitOnceStatic<EthrMemoryAllocators> =
    InitOnceStatic::with_value(ETHR_MEM_DEFAULT);

/// `ethr_mem__`.
fn ethr_mem__() -> &'static EthrMemoryAllocators {
    ETHR_MEM.get()
}

/// The `ethr_mem__ = lid->mem` step of `ethr_late_init_common__`, then the ts event pool
/// (`init_ts_event_alloc`), which takes its first block from the installed `std` allocator.
// Port of erts/lib_src/common/ethr_aux.c (ethr_late_init_common__), OTP-29.1.1.
pub fn ethr_late_init_ts_events(mem: Option<EthrMemoryAllocators>) {
    if let Some(mem) = mem {
        ETHR_MEM.init(mem);
    }
    init_ts_event_alloc();
}

/// Create the free list; called from `ethr_late_init_common__`.
// Port of erts/lib_src/common/ethr_aux.c (init_ts_event_alloc), OTP-29.1.1.
pub fn init_ts_event_alloc() {
    let (first, _) = raw::ts_event_pool(ERTS_TS_EV_ALLOC_DEFAULT_POOL_SIZE);
    let _guard = ts_ev_alloc_lock();
    USED_EVENTS.store(0, Relaxed);
    tse_store(&FREE_TS_EV, Some(first));
}

// Port of erts/lib_src/common/ethr_aux.c (ts_event_alloc), OTP-29.1.1.
fn ts_event_alloc() -> &'static EthrTsEvent {
    let guard = ts_ev_alloc_lock();
    if let Some(ts_ev) = tse_load(&FREE_TS_EV) {
        tse_store(&FREE_TS_EV, ts_ev.next());
        USED_EVENTS.fetch_add(1, Relaxed);
        return ts_ev;
    }
    drop(guard);
    let (ts_ev, ts_ev_pool_end) = raw::ts_event_pool(ERTS_TS_EV_ALLOC_POOL_SIZE);
    let _guard = ts_ev_alloc_lock();
    tse_store(&ts_ev_pool_end.next, tse_load(&FREE_TS_EV));
    tse_store(&FREE_TS_EV, ts_ev.next());
    USED_EVENTS.fetch_add(1, Relaxed);
    ts_ev
}

// Port of erts/lib_src/common/ethr_aux.c (ts_event_free), OTP-29.1.1.
fn ts_event_free(ts_ev: &'static EthrTsEvent) {
    let _guard = ts_ev_alloc_lock();
    tse_store(&ts_ev.next, tse_load(&FREE_TS_EV));
    tse_store(&FREE_TS_EV, Some(ts_ev));
    USED_EVENTS.fetch_sub(1, Relaxed);
}

/// `ethr_no_used_tse`: the number of events checked out of the pool.
// Port of erts/lib_src/common/ethr_aux.c (ethr_no_used_tse), OTP-29.1.1.
pub fn ethr_no_used_tse() -> i64 {
    let _guard = ts_ev_alloc_lock();
    USED_EVENTS.load(Relaxed)
}

/// Create `ethr_ts_event_key__` with `ethr_ts_event_destructor__`, the TSD step of
/// `ethr_init`.
// Port of erts/lib_src/pthread/ethread.c (ethr_init: pthread_key_create of
// ethr_ts_event_key__), OTP-29.1.1.
pub fn ethr_ts_event_key_create() {
    raw::ts_event_key_create();
}

/// `ethr_get_tse__`: the event bound to the calling thread, if any.
pub fn ethr_get_tse__() -> Option<&'static EthrTsEvent> {
    raw::ethr_get_tse__()
}

// Port of erts/lib_src/common/ethr_aux.c (ethr_ts_event_destructor__), OTP-29.1.1.
fn ethr_ts_event_destructor__(tsep: &'static EthrTsEvent) {
    ts_event_free(tsep);
    raw::ethr_set_tse__(None);
}

/// `ethr_make_ts_event__`: take a pool event. With `src`, a temporary copy of the caller's
/// busy event; else a fresh event, bound to the thread unless `tmp`.
// Port of erts/lib_src/common/ethr_aux.c (ethr_make_ts_event__, init_ts_event_flags),
// OTP-29.1.1.
fn ethr_make_ts_event__(src: Option<&EthrTsEvent>, tmp: bool) -> &'static EthrTsEvent {
    let tsep = ts_event_alloc();
    if let Some(src) = src {
        tsep.next.store(src.next.load(Relaxed), Relaxed);
        tsep.prev.store(src.prev.load(Relaxed), Relaxed);
        tsep.udata.store(src.udata.load(Relaxed), Relaxed);
        tsep.uaflgs.store(src.uaflgs.load(Relaxed), Relaxed);
        tsep.uflgs.store(src.uflgs.load(Relaxed), Relaxed);
        let iflgs = src.iflgs.load(Relaxed);
        debug_assert_ne!(iflgs & ETHR_TS_EV_BUSY, 0);
        tsep.iflgs
            .store((iflgs & !ETHR_TS_EV_BUSY) | ETHR_TS_EV_TMP, Relaxed);
        tsep.rgix.store(src.rgix.load(Relaxed), Relaxed);
        tsep.mtix.store(src.mtix.load(Relaxed), Relaxed);
    } else {
        tsep.iflgs.store(ETHR_TS_EV_INITED, Relaxed);
        tsep.udata.store(std::ptr::null_mut(), Relaxed);
        tsep.rgix.store(0, Relaxed);
        tsep.mtix.store(0, Relaxed);
        if tmp {
            tsep.iflgs_or(ETHR_TS_EV_TMP);
        } else {
            raw::ethr_set_tse__(Some(tsep));
        }
    }
    // `ethr_event_init`: the pool slot holds a valid event from `ts_event_pool` on, which
    // `ethr_free_ts_event__` never tears down (a late set from a waker that still holds the
    // pointer is a spurious wake of the next user), so initialization is the reset to off.
    tsep.event.reset();
    tsep
}

// Port of erts/lib_src/common/ethr_aux.c (ethr_free_ts_event__), OTP-29.1.1. A call into the
// library in erts, never inlined into the lock paths that reach it through ethr_unpeek_ts_event.
#[inline(never)]
fn ethr_free_ts_event__(tsep: &'static EthrTsEvent) {
    ts_event_free(tsep);
}

/// `ethr_lookup_ts_event__`: the thread's event, made and bound on first use; with
/// `busy_dup`, a temporary copy when the thread's event is busy.
// Port of erts/include/internal/ethread.h (pthread ethr_lookup_ts_event__), OTP-29.1.1.
#[inline]
pub fn ethr_lookup_ts_event__(busy_dup: bool) -> &'static EthrTsEvent {
    match raw::ethr_get_tse__() {
        Some(tsep) if !(busy_dup && tsep.iflgs.load(Relaxed) & ETHR_TS_EV_BUSY != 0) => tsep,
        tsep => {
            std::hint::cold_path();
            ethr_make_ts_event__(tsep, false)
        }
    }
}

/// `ethr_get_ts_event`: the thread's event marked busy, or a temporary copy when it is busy.
// Port of erts/include/internal/ethread.h (ethr_get_ts_event), OTP-29.1.1.
#[inline]
pub fn ethr_get_ts_event() -> &'static EthrTsEvent {
    let tsep = ethr_lookup_ts_event__(true);
    debug_assert_eq!(tsep.iflgs.load(Relaxed) & ETHR_TS_EV_BUSY, 0);
    tsep.iflgs_or(ETHR_TS_EV_BUSY);
    tsep
}

/// `ethr_peek_ts_event`: the thread's event without taking it.
// Port of erts/include/internal/ethread.h (ethr_peek_ts_event), OTP-29.1.1.
#[inline]
pub fn ethr_peek_ts_event() -> &'static EthrTsEvent {
    let tsep = ethr_lookup_ts_event__(false);
    debug_assert_eq!(tsep.iflgs.load(Relaxed) & ETHR_TS_EV_PEEK, 0);
    tsep.iflgs_or(ETHR_TS_EV_PEEK);
    tsep
}

/// `ethr_unpeek_ts_event`.
// Port of erts/include/internal/ethread.h (ethr_unpeek_ts_event), OTP-29.1.1.
#[inline]
pub fn ethr_unpeek_ts_event(tsep: &'static EthrTsEvent) {
    let iflgs = tsep.iflgs_clear(ETHR_TS_EV_PEEK);
    debug_assert_ne!(iflgs & ETHR_TS_EV_PEEK, 0);
    if iflgs & (ETHR_TS_EV_TMP | ETHR_TS_EV_BUSY) == ETHR_TS_EV_TMP {
        std::hint::cold_path();
        ethr_free_ts_event__(tsep);
    }
}

/// `ethr_use_ts_event`: mark `tsep` busy, or take a temporary copy when it is busy.
// Port of erts/include/internal/ethread.h (ethr_use_ts_event), OTP-29.1.1.
#[inline]
pub fn ethr_use_ts_event(tsep: &'static EthrTsEvent) -> &'static EthrTsEvent {
    let tmp_tsep = if tsep.iflgs.load(Relaxed) & ETHR_TS_EV_BUSY != 0 {
        ethr_make_ts_event__(Some(tsep), true)
    } else {
        tsep
    };
    debug_assert_eq!(tmp_tsep.iflgs.load(Relaxed) & ETHR_TS_EV_BUSY, 0);
    tmp_tsep.iflgs_or(ETHR_TS_EV_BUSY);
    tmp_tsep
}

/// `ethr_leave_ts_event`: clear busy; a temporary event goes back to the pool.
// Port of erts/include/internal/ethread.h (ethr_leave_ts_event), OTP-29.1.1.
#[inline]
pub fn ethr_leave_ts_event(tsep: &'static EthrTsEvent) {
    let iflgs = tsep.iflgs_clear(ETHR_TS_EV_BUSY);
    debug_assert_ne!(iflgs & ETHR_TS_EV_BUSY, 0);
    if iflgs & (ETHR_TS_EV_TMP | ETHR_TS_EV_PEEK) == ETHR_TS_EV_TMP {
        ethr_free_ts_event__(tsep);
    }
}

/// `erts_tse_fetch`: `ethr_get_ts_event`.
// Port of erts/emulator/beam/erl_threads.h (erts_tse_fetch), OTP-29.1.1.
#[inline]
pub fn erts_tse_fetch() -> &'static ErtsTse {
    ethr_get_ts_event()
}

/// `erts_tse_use`: take the event again after an `erts_tse_return`; it must not be in use.
// Port of erts/emulator/beam/erl_threads.h (erts_tse_use), OTP-29.1.1.
#[inline]
pub fn erts_tse_use(ep: &'static ErtsTse) {
    debug_assert_eq!(ep.iflgs.load(Relaxed) & ETHR_TS_EV_BUSY, 0);
    let tmp_ep = ethr_use_ts_event(ep);
    debug_assert!(std::ptr::eq(ep, tmp_ep));
}

/// `erts_tse_return`: `ethr_leave_ts_event`.
// Port of erts/emulator/beam/erl_threads.h (erts_tse_return), OTP-29.1.1.
#[inline]
pub fn erts_tse_return(ep: &'static ErtsTse) {
    ethr_leave_ts_event(ep);
}

/// `erts_tse_prepare_timed`: `ethr_event_prepare_timed`.
// Port of erts/emulator/beam/erl_threads.h (erts_tse_prepare_timed), OTP-29.1.1.
#[inline]
pub fn erts_tse_prepare_timed(ep: &ErtsTse) {
    debug_assert_ne!(ep.iflgs.load(Relaxed) & ETHR_TS_EV_BUSY, 0);
    #[cfg(target_os = "macos")]
    ep.event.prepare_timed();
}

/// `erts_tse_set`: `ethr_event_set`.
// Port of erts/emulator/beam/erl_threads.h (erts_tse_set), OTP-29.1.1.
#[inline]
pub fn erts_tse_set(ep: &ErtsTse) {
    ep.event.signal();
}

/// `erts_tse_reset`: `ethr_event_reset`.
// Port of erts/emulator/beam/erl_threads.h (erts_tse_reset), OTP-29.1.1.
#[inline]
pub fn erts_tse_reset(ep: &ErtsTse) {
    debug_assert_ne!(ep.iflgs.load(Relaxed) & ETHR_TS_EV_BUSY, 0);
    ep.event.reset();
}

/// `erts_tse_wait`: wait for the event to be set, returning zero or `EINTR`.
// Port of erts/emulator/beam/erl_threads.h (erts_tse_wait), OTP-29.1.1.
pub fn erts_tse_wait(ep: &ErtsTse) -> libc::c_int {
    debug_assert_ne!(ep.iflgs.load(Relaxed) & ETHR_TS_EV_BUSY, 0);
    #[cfg(target_os = "macos")]
    {
        ep.event.wait();
        0
    }
    #[cfg(not(target_os = "macos"))]
    {
        if ep.event.event().wait__(None) == WaitResult::Signaled {
            0
        } else {
            libc::EINTR
        }
    }
}

/// `erts_tse_swait`: spin `spincount` rounds, then wait.
// Port of erts/emulator/beam/erl_threads.h (erts_tse_swait), OTP-29.1.1.
pub fn erts_tse_swait(ep: &ErtsTse, spincount: i32) {
    debug_assert_ne!(ep.iflgs.load(Relaxed) & ETHR_TS_EV_BUSY, 0);
    ep.event.swait(spincount);
}

/// `erts_tse_twait`: wait at most `timeout`.
// Port of erts/emulator/beam/erl_threads.h (erts_tse_twait), OTP-29.1.1.
pub fn erts_tse_twait(ep: &ErtsTse, timeout: std::time::Duration) -> WaitResult {
    debug_assert_ne!(ep.iflgs.load(Relaxed) & ETHR_TS_EV_BUSY, 0);
    ep.event.twait(timeout)
}

/// `erts_tse_is_tmp`.
// Port of erts/emulator/beam/erl_threads.h (erts_tse_is_tmp), OTP-29.1.1.
pub fn erts_tse_is_tmp(ep: &ErtsTse) -> bool {
    ep.iflgs.load(Relaxed) & ETHR_TS_EV_TMP == ETHR_TS_EV_TMP
}

/// `erts_tsd_key_t` (erl_threads.h): `ethr_tsd_key`, the pthread key.
pub type ErtsTsdKey = libc::pthread_key_t;

/// `erts_tsd_key_create`: [`ethr_tsd_key_create`], fatal on failure.
// Port of erts/emulator/beam/erl_threads.h (erts_tsd_key_create), OTP-29.1.1.
pub fn erts_tsd_key_create(_keyname: &str) -> ErtsTsdKey {
    ethr_tsd_key_create().unwrap_or_else(|res| {
        crate::erl_init::erts_thr_fatal_error(res, "create thread specific data key")
    })
}

/// `erts_tsd_set`: [`ethr_tsd_set`], fatal on failure.
// Port of erts/emulator/beam/erl_threads.h (erts_tsd_set), OTP-29.1.1.
pub fn erts_tsd_set(key: ErtsTsdKey, value: *mut c_void) {
    let res = ethr_tsd_set(key, value);
    if res != 0 {
        crate::erl_init::erts_thr_fatal_error(res, "set thread specific data");
    }
}

/// `erts_tsd_get`: [`ethr_tsd_get`].
// Port of erts/emulator/beam/erl_threads.h (erts_tsd_get), OTP-29.1.1.
#[inline]
pub fn erts_tsd_get(key: ErtsTsdKey) -> *mut c_void {
    ethr_tsd_get(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A nested fetch takes a temporary copy; a thread's own event goes back to the pool when
    /// the thread exits, and a waker holding its pointer only sets a pool event.
    #[test]
    fn tse_pool_fetch_use_return_and_thread_exit() {
        ethr_ts_event_key_create();
        init_ts_event_alloc();
        let used = ethr_no_used_tse();
        let (own, own_addr) = std::thread::spawn(|| {
            let tse = erts_tse_fetch();
            assert!(!erts_tse_is_tmp(tse));
            let nested = erts_tse_fetch();
            assert!(erts_tse_is_tmp(nested));
            assert!(!std::ptr::eq(tse, nested));
            erts_tse_return(nested);
            erts_tse_return(tse);
            erts_tse_use(tse);
            erts_tse_reset(tse);
            erts_tse_set(tse);
            assert_eq!(erts_tse_wait(tse), 0);
            erts_tse_return(tse);
            assert!(std::ptr::eq(ethr_get_tse__().unwrap(), tse));
            (tse, std::ptr::from_ref(tse).addr())
        })
        .join()
        .unwrap();
        assert_eq!(ethr_no_used_tse(), used);
        // The exited thread's event is a free pool slot: a late set is harmless.
        erts_tse_set(own);
        // The freed slot heads the free list: the next thread takes it.
        let next = std::thread::spawn(|| std::ptr::from_ref(erts_tse_fetch()).addr())
            .join()
            .unwrap();
        assert_eq!(next, own_addr);
        assert_eq!(ethr_no_used_tse(), used);
    }
}
