//! Port of erts/lib_src/common/ethr_mutex.c and ethr_aux.c, OTP-29.1.1.

use crate::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use std::cell::UnsafeCell;
use std::marker::PhantomData;
use std::pin::Pin;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicI32, AtomicPtr, AtomicU32, Ordering::*, fence};

#[path = "cond/raw.rs"]
mod cond;
#[path = "thread/raw.rs"]
mod thread;

pub use arinsal_thr_progress::ethread::{
    erts_mtx_lock, erts_mtx_unlock, ethr_tsd_get, ethr_tsd_key_create, ethr_tsd_set,
};
pub use cond::{EthrCond, ethr_cond_destroy, ethr_cond_wait};
pub use thread::{
    ETHR_THR_NAME_MAX, EthrInitData, EthrThrOpts, ThrFunc, ethr_install_exit_handler,
    ethr_run_exit_handlers__, ethr_sigmask, ethr_thr_create, ethr_thr_exit, ethr_thr_join,
};

use arinsal_thr_progress::InitOnceStatic;
pub use arinsal_thr_progress::ethread::{
    CACHE_LINE, ETHR_TS_EV_BUSY as BUSY, ETHR_TS_EV_ETHREAD as ETHREAD,
    ETHR_TS_EV_INITED as INITED, ETHR_TS_EV_MAIN_THR as MAIN_THR, ETHR_TS_EV_TMP as TMP, EthrMutex,
    EthrMutexGuard, EthrTsEvent as TsEvent, ethr_mutex_destroy, ethr_no_used_tse,
};
pub use arinsal_thr_progress::ethread::{EthrMemoryAllocator, EthrMemoryAllocators};
use arinsal_thr_progress::ethread::{
    ethr_get_ts_event, ethr_get_tse__, ethr_late_init_ts_events, ethr_leave_ts_event,
    ethr_lookup_ts_event__, ethr_peek_ts_event, ethr_ts_event_key_create, ethr_unpeek_ts_event,
    ethr_use_ts_event, tse_load as event_load, tse_store as event_store,
};

const W: u32 = 1 << 31;
/// `ETHR_RWMTX_W_WAIT_FLG__` (ethr_mutex.h): a writer waits in the queue.
pub const W_WAIT: u32 = 1 << 30;
/// `ETHR_RWMTX_R_WAIT_FLG__` (ethr_mutex.h): a reader waits in the queue.
pub const R_WAIT: u32 = 1 << 29;
const R: u32 = 1 << 28;
const R_ABORT: u32 = 1 << 27;
const R_PENDING: u32 = R_ABORT - 1;
const WAITERS: u32 = W_WAIT | R_WAIT;
const MAX_FLAGS_SPIN: i32 = 10;
const YIELD_AFTER_BUSY_LOOPS: i32 = 50;

pub(super) fn erts_cnd(condition: Pin<&super::ErtsCnd>) -> Pin<&EthrCond> {
    // SAFETY: the wrapper has one field and never moves it after pinning.
    unsafe { condition.map_unchecked(|condition| &condition.0) }
}

pub(super) fn erts_rwmtx(lock: Pin<&super::ErtsRwMtx>) -> Pin<&EthrRwMutex> {
    // SAFETY: the wrapper has one field and never moves it after pinning.
    unsafe { lock.map_unchecked(|lock| &lock.0) }
}

/// `static erts_rwmtx_t x;`: the storage of a file's rwmutex, set up in place by the file's init
/// function (`erts_rwmtx_init_opt(&x, ..)`) during `erl_init` and used directly afterwards.
// Port of erts/emulator/beam/erl_threads.h (erts_rwmtx_t, erts_rwmtx_init_opt), OTP-29.1.1.
pub struct ErtsRwMtxStatic(UnsafeCell<std::mem::MaybeUninit<super::ErtsRwMtx>>);

// SAFETY: `init` writes the storage once on the main thread during `erl_init` before any other
// emulator thread exists; afterwards the lock is only used through `&ErtsRwMtx`, which is `Sync`.
unsafe impl Sync for ErtsRwMtxStatic {}

impl ErtsRwMtxStatic {
    /// Uninitialized storage, as a C static.
    pub const fn new() -> Self {
        Self(UnsafeCell::new(std::mem::MaybeUninit::uninit()))
    }

    /// `erts_rwmtx_init_opt(&x, options)`.
    pub fn init(&self, options: super::EthrRwMutexOptions) {
        // SAFETY: the single init call precedes every user (see the `Sync` impl).
        unsafe {
            self.0
                .get()
                .write(std::mem::MaybeUninit::new(super::ErtsRwMtx::with_options(
                    options,
                )));
        }
    }

    /// The initialized lock, at the same address for the emulator lifetime.
    #[inline(always)]
    pub fn get(&'static self) -> Pin<&'static super::ErtsRwMtx> {
        // SAFETY: `init` ran during `erl_init` before any user of the lock.
        Pin::static_ref(unsafe { (*self.0.get()).assume_init_ref() })
    }
}

impl Default for ErtsRwMtxStatic {
    fn default() -> Self {
        Self::new()
    }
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
// `static int no_spin;` and the `rwmtx_default_*` / array-size statics, zeroed until their init
// functions run.
static NO_SPIN: InitOnceStatic<bool> = InitOnceStatic::with_value(false);
static RWMTX_CONFIG: InitOnceStatic<RwMutexConfig> = InitOnceStatic::with_value(RwMutexConfig {
    reader_groups_array_size: 0,
    main_threads_array_size: 0,
    main_threads: 0,
    main_spincount: 0,
});

struct RwMutexConfig {
    reader_groups_array_size: usize,
    main_threads_array_size: usize,
    main_threads: u16,
    main_spincount: i32,
}

/// Initialize ethread before late initialization: install the thread-create functions of `id`
/// and turn off the child-wait spin on a one-CPU machine.
// Port of erts/lib_src/pthread/ethread.c (ethr_init) and common/ethr_aux.c
// (ethr_init_common__), OTP-29.1.1.
pub fn ethr_init(id: Option<&EthrInitData>) {
    if let Some(id) = id {
        thread::ETHR_THR_CREATE_FUNCS.init(*id);
    }
    // ethr_aux.c (ethr_init_common__): `x86_init()`.
    #[cfg(target_arch = "x86_64")]
    arinsal_erts_process::raw::sys_time::ethr_x86_init();
    // ethr_aux.c (ethr_init_common__): `ethr_cpu_info__ = erts_cpu_info_create()`; only
    // ethr_init reads it on unix.
    let cpu_conf = crate::cpuinfo::ErtsCpuInfo::erts_cpu_info_create().erts_get_cpu_configured();
    // ethr_mutex.c (ethr_mutex_lib_init): `no_spin = cpu_conf == 1;`.
    NO_SPIN.init(cpu_conf == 1);
    ethr_ts_event_key_create();
}

/// `ethr_late_init_data` (ethread.h): the memory allocators ethread takes its memory from
/// (`None`: `malloc` / `free`) and the topology computed at boot.
#[derive(Clone, Copy)]
pub struct EthrLateInitData {
    /// `mem`.
    pub mem: Option<EthrMemoryAllocators>,
    /// `reader_groups`.
    pub reader_groups: u16,
    /// `main_threads`.
    pub main_threads: u16,
}

/// Install the memory allocators, then set up the event pool and lock defaults from the
/// topology computed at boot.
// Port of erts/lib_src/pthread/ethread.c (ethr_late_init) and common/ethr_aux.c
// (ethr_late_init_common__), OTP-29.1.1.
pub fn ethr_late_init(id: &EthrLateInitData) {
    let EthrLateInitData {
        mem,
        reader_groups,
        main_threads,
    } = *id;
    let array_size = |count: u16| {
        if count <= 1 {
            1
        } else {
            usize::from(count) + 1
        }
    };
    ethr_late_init_ts_events(mem);
    ethr_lookup_ts_event__(false)
        .iflgs
        .fetch_or(ETHREAD, Relaxed);
    // ethr_mutex.c (ethr_mutex_lib_late_init).
    RWMTX_CONFIG.init(RwMutexConfig {
        reader_groups_array_size: array_size(reader_groups),
        main_threads_array_size: array_size(main_threads),
        main_threads,
        main_spincount: (800 + i32::from(main_threads) * 50).min(2000),
    });
    thread::ethr_xhndl_rwmtx_init();
}

fn configuration() -> &'static RwMutexConfig {
    RWMTX_CONFIG.get()
}

/// Mark the calling thread as an ethread thread after late initialization, as
/// `ethr_thr_create` does at entry.
pub fn ethr_register_thread() {
    ethr_lookup_ts_event__(false)
        .iflgs
        .fetch_or(ETHREAD, Relaxed);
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
    let tse = ethr_get_tse__().ok_or(libc::EINVAL)?;
    if on {
        if no == 0 || no > configuration().main_threads {
            return Err(libc::EINVAL);
        }
        tse.mtix.store(no, Relaxed);
        tse.iflgs_or(MAIN_THR);
    } else {
        tse.iflgs_clear(MAIN_THR);
        tse.mtix.store(0, Relaxed);
    }
    Ok(())
}

/// Port of `erts_thr_get_main_status` in erl_threads.h, OTP-29.1.1.
pub fn erts_thr_get_main_status() -> bool {
    ethr_get_tse__().is_some_and(|tse| tse.iflgs.load(Relaxed) & MAIN_THR != 0)
}

// Port of ethread.h:ethr_peek_ts_event/ethr_unpeek_ts_event and
// ethr_get_ts_event/ethr_leave_ts_event, each pair bound to the scope that uses the event.
/// The event `ethr_peek_ts_event` returned; dropping it is `ethr_unpeek_ts_event`.
pub struct PeekTsEvent(pub &'static TsEvent);
/// The event `ethr_get_ts_event` returned; dropping it is `ethr_leave_ts_event`.
pub struct UseTsEvent(pub &'static TsEvent);

/// `ethr_peek_ts_event` (ethread.h).
pub fn peek_ts_event() -> PeekTsEvent {
    PeekTsEvent(ethr_peek_ts_event())
}

/// `ethr_get_ts_event` (ethread.h): the thread's event, or a temporary one when it is busy.
pub fn get_ts_event() -> UseTsEvent {
    UseTsEvent(ethr_get_ts_event())
}

/// `ethr_use_ts_event` (ethread.h).
fn use_ts_event(tsep: &'static TsEvent) -> UseTsEvent {
    UseTsEvent(ethr_use_ts_event(tsep))
}

/// Grant a queued waiter its lock: clear `uaflgs`, then set its event.
// Port of ethr_mutex.c (rwmutex_transfer_write_lock / rwmutex_unlock_wake: `ethr_atomic32_set_relb
// (&tse->uaflgs, 0); ethr_event_set(&tse->event)`), OTP-29.1.1.
fn signal_grant(tse: &TsEvent) {
    tse.uaflgs.store(0, Release);
    tse.event.signal();
}

impl Drop for PeekTsEvent {
    fn drop(&mut self) {
        ethr_unpeek_ts_event(self.0);
    }
}

impl Drop for UseTsEvent {
    fn drop(&mut self) {
        ethr_leave_ts_event(self.0);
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
/// One cache line of `ethr_rwmtx_readers_array__` (ethr_mutex.h).
#[repr(C, align(64))]
pub struct ReaderSlot {
    /// `data.readers`: readers holding the lock through this slot.
    pub readers: AtomicI32,
    /// `data.waiting_readers`: readers of this slot queued on the lock.
    pub waiting_readers: AtomicI32,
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
        if !*NO_SPIN.get() {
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

    /// Lock `mtxb.qlck` (ethr_mutex.h), the mutex of the wait queue.
    pub fn qlock(self: Pin<&Self>) -> EthrMutexGuard<'_> {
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

    /// `tdata.ra[ix]` (ethr_mutex.h) of a frequent-read lock: an unchecked array index, as C
    /// (`ETHR_ASSERT` only in debug builds).
    ///
    /// # Safety
    /// `ix` is below the reader array length of this lock's kind.
    pub unsafe fn readers(&self, ix: usize) -> &ReaderSlot {
        debug_assert!(ix < Self::array_length(self.kind));
        // SAFETY: the caller keeps `ix` inside the array the lock initialized.
        unsafe { &*self.array().as_ptr().add(ix) }
    }

    /// `tdata.ra[ix]` for an `ix` the lock read from the thread's event (`rgix`, `mtix`). Both
    /// are set only through `ethr_rwmutex_set_reader_group` and `ethr_set_main_thread_status`,
    /// which reject an index outside the array sizes every lock of that kind is built with.
    fn slot(&self, ix: usize) -> &ReaderSlot {
        // SAFETY: see above; the loops over the whole array stay below `array_length`.
        unsafe { self.readers(ix) }
    }

    /// `mtxb.flgs` (ethr_mutex.h).
    pub fn flags(&self) -> u32 {
        self.base.flags()
    }

    /// `mtxb.q` (ethr_mutex.h): the first waiter of the queue.
    pub fn queue_head(&self) -> Option<&'static TsEvent> {
        self.base.head()
    }

    /// `rq_end` (ethr_mutex.h): the last queued reader of the first reader batch.
    pub fn rq_end(&self) -> Option<&'static TsEvent> {
        event_load(&self.rq_end)
    }

    /// `tdata.rs.waiting_readers` (ethr_mutex.h) of a normal lock, read under its queue lock.
    pub fn normal_waiting_readers(&self, _queue: &EthrMutexGuard<'_>) -> i32 {
        assert_eq!(self.kind, EthrRwMutexType::Normal);
        // SAFETY: a normal lock's union holds the waiting count, which only changes under the
        // queue mutex the caller holds.
        unsafe { (*self.tdata.get()).waiting_readers }
    }

    fn add_waiting_reader(&self, tse: &TsEvent, _queue: &EthrMutexGuard<'_>) {
        if self.kind == EthrRwMutexType::Normal {
            // SAFETY: the normal waiting count is only modified under the queue mutex.
            unsafe { (*self.tdata.get()).waiting_readers += 1 };
        } else {
            self.slot(self.reader_index(tse))
                .waiting_readers
                .fetch_add(1, Relaxed);
        }
    }

    fn add_readers(&self, ix: usize, inc: i32) {
        let readers = &self.slot(ix).readers;
        if self.kind == EthrRwMutexType::FrequentRead || ix == 0 {
            readers.fetch_add(inc, Relaxed);
        } else {
            // `ETHR_ASSERT`s of rwmutex_freqread_rdrs_add: debug builds only.
            debug_assert_eq!(inc, 1);
            debug_assert_eq!(readers.load(Relaxed), 0);
            readers.store(1, Relaxed);
        }
    }

    fn dec_readers(&self, tse: &TsEvent, ordering: std::sync::atomic::Ordering) -> i32 {
        let ix = self.reader_index(tse);
        let readers = &self.slot(ix).readers;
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
            .all(|ix| self.slot(ix).readers.load(Relaxed) == 0)
    }
}

// Port of ethr_mutex.c:enqueue, dequeue and insert; the caller owns qlck.
fn enqueue(queue: &AtomicPtr<TsEvent>, tse: &'static TsEvent) {
    if let Some(head) = event_load(queue) {
        let previous = head.prev().unwrap();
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
    let prev = start.prev().unwrap();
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
            tse.event.reset();
            if tse.uaflgs.load(Acquire) == 0 {
                return;
            }
            tse.event.swait(spincount);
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

    // Port of ethr_mutex.c:rwmutex_freqread_restore_failed_tryrlock, a function of its own there.
    #[inline(never)]
    fn freqread_restore_failed_tryrlock(self: Pin<&Self>, tse: &TsEvent) {
        let readers = self.dec_readers(tse, Relaxed);
        fence(SeqCst);
        if readers == 0 {
            self.freqread_dec_check_wakeup(tse, self.base.flags());
        }
    }

    // Port of ethr_mutex.c:rwmutex_freqread_rlock.
    fn freqread_rlock(self: Pin<&Self>, tse: &'static TsEvent, trylock: bool) -> bool {
        self.add_readers(self.reader_index(tse), 1);
        fence(SeqCst);
        let mut act = self.base.flags.load(Acquire);
        if act == R {
            return true;
        }
        let wake_readers = loop {
            let new = if act == 0 {
                R
            } else if act == R {
                break false;
            } else if act & (W | W_WAIT) != 0 {
                self.freqread_restore_failed_tryrlock(tse);
                if trylock {
                    return false;
                }
                self.freqread_rlock_wait(tse);
                return true;
            } else if act & R_ABORT != 0 {
                assert_ne!(
                    act & R,
                    0,
                    "aborted rwmutex read unlock without a reader flag"
                );
                break act & R_WAIT != 0;
            } else if act & R_PENDING != 0 {
                act | R | R_ABORT
            } else {
                act | R
            };
            let expected = act;
            act = self.base.cmpxchg(new, expected, Acquire);
            if act == expected {
                break expected & R_WAIT != 0;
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
            signal_grant(head);
        } else {
            let mut new = if self.kind == EthrRwMutexType::Normal {
                // SAFETY: this normal mutex's waiting count is protected by `queue`.
                let count =
                    unsafe { std::mem::replace(&mut (*self.tdata.get()).waiting_readers, 0) };
                count as u32
            } else {
                for ix in 0..Self::array_length(self.kind) {
                    let waiting = self.slot(ix).waiting_readers.swap(0, Relaxed);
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
                signal_grant(tse);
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
