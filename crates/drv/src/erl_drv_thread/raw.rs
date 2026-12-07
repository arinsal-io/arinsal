//! The pointer side of [`super`]: the `ErlDrv*` objects in their erts allocations, the TSD key
//! table and the per-thread `ErlDrvTid`.
// Port of erts/emulator/beam/erl_drv_thread.c, OTP-29.1.1.

use super::{ErlDrvTSDKey, ErlDrvThreadFunc, ErlDrvThreadOpts, ErlDrvTid};
use arinsal_alloc::ethread::{
    ErtsMtx, EthrCond, EthrMutex, EthrRwMutex, EthrRwMutexOptions, EthrThrOpts, ethr_cond_destroy,
    ethr_cond_wait, ethr_install_exit_handler, ethr_mutex_destroy, ethr_rwmutex_destroy,
    ethr_rwmutex_runlock, ethr_rwmutex_rwunlock, ethr_thr_create, ethr_thr_exit, ethr_thr_join,
    ethr_tsd_get, ethr_tsd_key_create, ethr_tsd_set,
};
use arinsal_alloc::typed::{
    ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free, erts_realloc,
};
use std::cell::{Cell, UnsafeCell};
use std::ffi::{CStr, c_char, c_int, c_void};
use std::pin::Pin;
use std::ptr::{self, NonNull};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, AtomicPtr, Ordering::*};

const ERL_DRV_TSD_KEYS_INC: c_int = 10;
const ERL_DRV_TSD_EXTRA: c_int = 10;
/// `ETHR_THR_NAME_MAX`.
const ETHR_THR_NAME_MAX: usize = 15;

/// `struct ErlDrvMutex_`.
#[repr(C)]
pub struct ErlDrvMutex {
    mtx: EthrMutex,
    name: *mut c_char,
}

/// `struct ErlDrvCond_`.
#[repr(C)]
pub struct ErlDrvCond {
    cnd: EthrCond,
    name: *mut c_char,
}

/// `struct ErlDrvRWLock_`.
#[repr(C)]
pub struct ErlDrvRWLock {
    rwmtx: EthrRwMutex,
    name: *mut c_char,
}

/// `struct ErlDrvTid_`. `tsd_len` and `tsd` belong to the thread the object describes.
#[repr(C)]
pub struct ErlDrvTid_ {
    tid: UnsafeCell<libc::pthread_t>,
    func: Option<ErlDrvThreadFunc>,
    arg: *mut c_void,
    drv_thr: c_int,
    tsd_len: Cell<c_int>,
    tsd: Cell<*mut *mut c_void>,
    name: *mut c_char,
}

static NO_NAME: &CStr = c"unknown";

fn no_name() -> *mut c_char {
    NO_NAME.as_ptr().cast_mut()
}

pub(super) fn strerror(err: c_int) -> String {
    // SAFETY: `strerror` returns a NUL-terminated message for any value.
    unsafe { CStr::from_ptr(libc::strerror(err)) }
        .to_string_lossy()
        .into_owned()
}

fn cstr<'a>(name: *const c_char) -> Option<&'a CStr> {
    // SAFETY: a name argument is null or a NUL-terminated string valid for the call.
    (!name.is_null()).then(|| unsafe { CStr::from_ptr(name) })
}

/// `erts_alloc_fnf(type, sizeof(T) + strlen(name) + 1)` initialised from `init`, which gets the
/// name pointer: the copy behind the object, or `no_name`.
fn alloc_named<T>(
    kind: ErtsAlcType,
    name: Option<&CStr>,
    init: impl FnOnce(*mut c_char) -> T,
) -> *mut T {
    let size = size_of::<T>() + name.map_or(0, |name| name.to_bytes_with_nul().len());
    let Ok(block) = erts_alloc_fnf(kind, size) else {
        return ptr::null_mut();
    };
    let object = block.cast::<T>().as_ptr();
    let copy = match name {
        Some(name) => {
            let bytes = name.to_bytes_with_nul();
            // SAFETY: the block has `bytes.len()` bytes behind the object.
            unsafe {
                let copy = block.as_ptr().add(size_of::<T>());
                ptr::copy_nonoverlapping(bytes.as_ptr(), copy, bytes.len());
                copy.cast()
            }
        }
        None => no_name(),
    };
    // SAFETY: the block is fresh, erts-aligned and at least `size_of::<T>()` bytes.
    unsafe { object.write(init(copy)) };
    object
}

/// `erts_free` of an object of this module.
pub(super) fn free<T>(kind: ErtsAlcType, object: *mut T) {
    if let Some(block) = NonNull::new(object) {
        erts_free(kind, block.cast());
    }
}

fn object<'a, T>(handle: *mut T) -> &'a T {
    // SAFETY: the caller passes a live handle of this module (the `erl_driver.h` contract).
    unsafe { &*handle }
}

fn mtx<'a>(dmtx: *mut ErlDrvMutex) -> Pin<&'a EthrMutex> {
    // SAFETY: the object stays at its address until it is destroyed.
    unsafe { Pin::new_unchecked(&object(dmtx).mtx) }
}

fn cnd<'a>(dcnd: *mut ErlDrvCond) -> Pin<&'a EthrCond> {
    // SAFETY: as for `mtx`.
    unsafe { Pin::new_unchecked(&object(dcnd).cnd) }
}

fn rwmtx<'a>(drwlck: *mut ErlDrvRWLock) -> Pin<&'a EthrRwMutex> {
    // SAFETY: as for `mtx`.
    unsafe { Pin::new_unchecked(&object(drwlck).rwmtx) }
}

pub(super) fn mutex_create(name: *mut c_char) -> *mut ErlDrvMutex {
    alloc_named(ErtsAlcType::DRV_MTX, cstr(name), |name| ErlDrvMutex {
        mtx: EthrMutex::new(),
        name,
    })
}

pub(super) fn mutex_destroy(dmtx: *mut ErlDrvMutex) -> c_int {
    // SAFETY: a live handle the caller destroys; the block is freed without another drop.
    unsafe { ethr_mutex_destroy(&raw mut (*dmtx).mtx) }
}

pub(super) fn mutex_name(dmtx: *mut ErlDrvMutex) -> *mut c_char {
    if dmtx.is_null() {
        ptr::null_mut()
    } else {
        object(dmtx).name
    }
}

pub(super) fn mutex_trylock(dmtx: *mut ErlDrvMutex) -> c_int {
    match mtx(dmtx).try_lock() {
        Some(guard) => {
            // The C caller releases it with `erl_drv_mutex_unlock`.
            std::mem::forget(guard);
            0
        }
        None => libc::EBUSY,
    }
}

pub(super) fn mutex_lock(dmtx: *mut ErlDrvMutex) {
    std::mem::forget(mtx(dmtx).lock());
}

pub(super) fn mutex_unlock(dmtx: *mut ErlDrvMutex) {
    // SAFETY: the `erl_drv_mutex_unlock` contract: the calling thread holds the mutex, whose
    // guard was forgotten when it was taken.
    unsafe { mtx(dmtx).unlock() };
}

pub(super) fn cond_create(name: *mut c_char) -> *mut ErlDrvCond {
    alloc_named(ErtsAlcType::DRV_CND, cstr(name), |name| ErlDrvCond {
        cnd: EthrCond::new(),
        name,
    })
}

pub(super) fn cond_destroy(dcnd: *mut ErlDrvCond) -> c_int {
    // SAFETY: as for `mutex_destroy`.
    unsafe { ethr_cond_destroy(&raw mut (*dcnd).cnd) }
}

pub(super) fn cond_name(dcnd: *mut ErlDrvCond) -> *mut c_char {
    if dcnd.is_null() {
        ptr::null_mut()
    } else {
        object(dcnd).name
    }
}

pub(super) fn cond_signal(dcnd: *mut ErlDrvCond) {
    cnd(dcnd).signal();
}

pub(super) fn cond_broadcast(dcnd: *mut ErlDrvCond) {
    cnd(dcnd).broadcast();
}

pub(super) fn cond_wait(dcnd: *mut ErlDrvCond, dmtx: *mut ErlDrvMutex) -> c_int {
    // SAFETY: the `erl_drv_cond_wait` contract: the calling thread holds the mutex.
    unsafe { ethr_cond_wait(cnd(dcnd), mtx(dmtx)) }
}

pub(super) fn rwlock_create(name: *mut c_char) -> *mut ErlDrvRWLock {
    alloc_named(ErtsAlcType::DRV_RWLCK, cstr(name), |name| ErlDrvRWLock {
        rwmtx: EthrRwMutex::with_options(EthrRwMutexOptions::default()),
        name,
    })
}

pub(super) fn rwlock_destroy(drwlck: *mut ErlDrvRWLock) -> c_int {
    // SAFETY: as for `mutex_destroy`.
    unsafe { ethr_rwmutex_destroy(&raw mut (*drwlck).rwmtx) }
}

pub(super) fn rwlock_name(drwlck: *mut ErlDrvRWLock) -> *mut c_char {
    if drwlck.is_null() {
        ptr::null_mut()
    } else {
        object(drwlck).name
    }
}

pub(super) fn rwlock_tryrlock(drwlck: *mut ErlDrvRWLock) -> c_int {
    match rwmtx(drwlck).try_read() {
        Some(guard) => {
            std::mem::forget(guard);
            0
        }
        None => libc::EBUSY,
    }
}

pub(super) fn rwlock_rlock(drwlck: *mut ErlDrvRWLock) {
    std::mem::forget(rwmtx(drwlck).read());
}

pub(super) fn rwlock_runlock(drwlck: *mut ErlDrvRWLock) {
    // SAFETY: the `erl_drv_rwlock_runlock` contract: the calling thread holds a read lock.
    unsafe { ethr_rwmutex_runlock(rwmtx(drwlck)) };
}

pub(super) fn rwlock_tryrwlock(drwlck: *mut ErlDrvRWLock) -> c_int {
    match rwmtx(drwlck).try_write() {
        Some(guard) => {
            std::mem::forget(guard);
            0
        }
        None => libc::EBUSY,
    }
}

pub(super) fn rwlock_rwlock(drwlck: *mut ErlDrvRWLock) {
    std::mem::forget(rwmtx(drwlck).write());
}

pub(super) fn rwlock_rwunlock(drwlck: *mut ErlDrvRWLock) {
    // SAFETY: the `erl_drv_rwlock_rwunlock` contract: the calling thread holds the write lock.
    unsafe { ethr_rwmutex_rwunlock(rwmtx(drwlck)) };
}

static TID_KEY: OnceLock<libc::pthread_key_t> = OnceLock::new();
static NEXT_TSD_KEY: AtomicI32 = AtomicI32::new(0);
static MAX_USED_TSD_KEY: AtomicI32 = AtomicI32::new(-1);
static USED_TSD_KEYS_LEN: AtomicI32 = AtomicI32::new(0);
static USED_TSD_KEYS: AtomicPtr<AtomicPtr<c_char>> = AtomicPtr::new(ptr::null_mut());
static TSD_MTX: ErtsMtx = ErtsMtx::new();

fn tid_key() -> libc::pthread_key_t {
    *TID_KEY.get().expect("erl_drv_thr_init has run")
}

fn tsd_alloc(size: usize) -> NonNull<u8> {
    erts_alloc_fnf(ErtsAlcType::DRV_TSD, size)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::DRV_TSD, size))
}

// Port of erl_drv_thread.c (thread_exit_handler).
fn thread_exit_handler() {
    let Some(&key) = TID_KEY.get() else { return };
    let dtid = ethr_tsd_get(key).cast::<ErlDrvTid_>();
    if dtid.is_null() {
        return;
    }
    free(ErtsAlcType::DRV_TSD, object(dtid).tsd.get());
    if object(dtid).drv_thr == 0 {
        free(ErtsAlcType::DRV_TID, dtid);
    }
}

pub(super) fn thr_init() -> Result<(), c_int> {
    let key = ethr_tsd_key_create()?;
    assert!(TID_KEY.set(key).is_ok(), "erl_drv_thr_init runs once");
    ethr_install_exit_handler(thread_exit_handler);
    let len = ERL_DRV_TSD_KEYS_INC as usize;
    let keys = tsd_alloc(size_of::<AtomicPtr<c_char>>() * len).cast::<AtomicPtr<c_char>>();
    for i in 0..len {
        // SAFETY: the block holds `len` entries.
        unsafe { keys.as_ptr().add(i).write(AtomicPtr::new(ptr::null_mut())) };
    }
    USED_TSD_KEYS_LEN.store(ERL_DRV_TSD_KEYS_INC, Relaxed);
    USED_TSD_KEYS.store(keys.as_ptr(), Release);
    Ok(())
}

/// `used_tsd_keys[key]` of a key within the table.
fn used_key<'a>(key: c_int) -> &'a AtomicPtr<c_char> {
    // SAFETY: callers pass `0 <= key < used_tsd_keys_len`. Writers replace the array only under
    // `tsd_mtx`; `tsd_key_used` reads without it, as erts does.
    unsafe { &*USED_TSD_KEYS.load(Acquire).add(key as usize) }
}

/// `key >= 0 && key <= max_used_tsd_key && used_tsd_keys[key]`.
pub(super) fn tsd_key_used(key: ErlDrvTSDKey) -> bool {
    key >= 0 && MAX_USED_TSD_KEY.load(Acquire) >= key && !used_key(key).load(Relaxed).is_null()
}

// Port of erl_drv_thread.c (erl_drv_tsd_key_create).
pub(super) fn tsd_key_create(name: *mut c_char, key: *mut ErlDrvTSDKey) -> c_int {
    // SAFETY: the caller passes a writable key.
    let key = unsafe { &mut *key };
    let name_copy = match cstr(name) {
        None => no_name(),
        Some(name) => {
            let bytes = name.to_bytes_with_nul();
            let Ok(copy) = erts_alloc_fnf(ErtsAlcType::DRV_TSD, bytes.len()) else {
                *key = -1;
                return libc::ENOMEM;
            };
            // SAFETY: the block holds `bytes.len()` bytes.
            unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), copy.as_ptr(), bytes.len()) };
            copy.as_ptr().cast()
        }
    };

    let guard = Pin::static_ref(&TSD_MTX).lock();
    let mut next = NEXT_TSD_KEY.load(Relaxed);
    *key = next;
    let res = if next < 0 {
        libc::ENOMEM
    } else {
        used_key(next).store(name_copy, Release);
        if MAX_USED_TSD_KEY.load(Relaxed) < next {
            MAX_USED_TSD_KEY.store(next, Release);
        }
        let old_len = USED_TSD_KEYS_LEN.load(Relaxed);
        if MAX_USED_TSD_KEY.load(Relaxed) + 1 >= old_len {
            if old_len >= c_int::MAX - ERL_DRV_TSD_KEYS_INC {
                next = -1;
            } else {
                let len = old_len + ERL_DRV_TSD_KEYS_INC;
                USED_TSD_KEYS_LEN.store(len, Relaxed);
                let old = NonNull::new(USED_TSD_KEYS.load(Relaxed)).expect("erl_drv_thr_init");
                let entry = size_of::<AtomicPtr<c_char>>();
                match erts_realloc(
                    ErtsAlcType::DRV_TSD,
                    old.cast(),
                    entry * old_len as usize,
                    entry * len as usize,
                ) {
                    Err(_) => next = -1,
                    Ok(new) => {
                        let new = new.cast::<AtomicPtr<c_char>>().as_ptr();
                        for i in old_len..len {
                            // SAFETY: the new block holds `len` entries.
                            unsafe { new.add(i as usize).write(AtomicPtr::new(ptr::null_mut())) };
                        }
                        USED_TSD_KEYS.store(new, Release);
                    }
                }
            }
        }
        if next >= 0 {
            loop {
                next += 1;
                if used_key(next).load(Relaxed).is_null() {
                    break;
                }
            }
        }
        NEXT_TSD_KEY.store(next, Relaxed);
        0
    };
    drop(guard);
    res
}

// Port of erl_drv_thread.c (erl_drv_tsd_key_destroy).
pub(super) fn tsd_key_destroy(key: ErlDrvTSDKey) -> Result<(), ()> {
    let _guard = Pin::static_ref(&TSD_MTX).lock();
    if !tsd_key_used(key) {
        return Err(());
    }
    let name = used_key(key).swap(ptr::null_mut(), Release);
    if name != no_name() {
        free(ErtsAlcType::DRV_TSD, name);
    }
    let next = NEXT_TSD_KEY.load(Relaxed);
    if next < 0 || key < next {
        NEXT_TSD_KEY.store(key, Relaxed);
    }
    Ok(())
}

// Port of erl_drv_thread.c (erl_drv_tsd_set), after the key check. `dtid` is the calling
// thread's own.
pub(super) fn tsd_set(dtid: ErlDrvTid, key: ErlDrvTSDKey, data: *mut c_void) {
    let dtid = object(dtid);
    let entry = size_of::<*mut c_void>();
    let mut tsd = dtid.tsd.get();
    let old_len = dtid.tsd_len.get();
    if tsd.is_null() || old_len <= key {
        let len = key + ERL_DRV_TSD_EXTRA;
        let (block, from) = match NonNull::new(tsd) {
            None => (tsd_alloc(entry * len as usize), 0),
            Some(old) => (
                erts_realloc(
                    ErtsAlcType::DRV_TSD,
                    old.cast(),
                    entry * old_len as usize,
                    entry * len as usize,
                )
                .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::DRV_TSD, entry * len as usize)),
                old_len,
            ),
        };
        tsd = block.cast().as_ptr();
        for i in from..len {
            // SAFETY: the block holds `len` entries.
            unsafe { tsd.add(i as usize).write(ptr::null_mut()) };
        }
        dtid.tsd.set(tsd);
        dtid.tsd_len.set(len);
    }
    // SAFETY: `0 <= key < tsd_len`.
    unsafe { tsd.add(key as usize).write(data) };
}

// Port of erl_drv_thread.c (erl_drv_tsd_get), after the key check.
pub(super) fn tsd_get(dtid: ErlDrvTid, key: ErlDrvTSDKey) -> *mut c_void {
    if dtid.is_null() || object(dtid).tsd_len.get() <= key {
        return ptr::null_mut();
    }
    // SAFETY: `0 <= key < tsd_len` of the calling thread's array.
    unsafe { *object(dtid).tsd.get().add(key as usize) }
}

pub(super) fn thread_opts_create() -> *mut ErlDrvThreadOpts {
    let Ok(block) = erts_alloc_fnf(ErtsAlcType::DRV_THR_OPTS, size_of::<ErlDrvThreadOpts>()) else {
        return ptr::null_mut();
    };
    let opts = block.cast::<ErlDrvThreadOpts>().as_ptr();
    // SAFETY: a fresh block of the object's size.
    unsafe {
        opts.write(ErlDrvThreadOpts {
            suggested_stack_size: -1,
        });
    }
    opts
}

// Port of erl_drv_thread.c (erl_drv_thread_wrapper). A `pthread_exit` unwinds through this
// frame, so it holds nothing with a destructor.
extern "C" fn erl_drv_thread_wrapper(vdtid: *mut c_void) -> *mut c_void {
    let res = ethr_tsd_set(tid_key(), vdtid);
    if res != 0 {
        super::fatal_error(res, "erl_drv_thread_wrapper()");
    }
    let dtid = object(vdtid.cast::<ErlDrvTid_>());
    let func = dtid.func.expect("a driver thread has a function");
    func(dtid.arg)
}

// Port of erl_drv_thread.c (erl_drv_thread_create).
pub(super) fn thread_create(
    name: *mut c_char,
    tid: *mut ErlDrvTid,
    func: ErlDrvThreadFunc,
    arg: *mut c_void,
    opts: *mut ErlDrvThreadOpts,
) -> c_int {
    let name = cstr(name);
    let mut name_buff = [0u8; ETHR_THR_NAME_MAX + 1];
    let mut ethr_opts = EthrThrOpts::default();
    let use_opts = if opts.is_null() && name.is_none() {
        None
    } else {
        if !opts.is_null() {
            ethr_opts.suggested_stack_size = object(opts).suggested_stack_size;
        }
        if let Some(name) = name {
            let bytes = name.to_bytes();
            let len = bytes.len().min(ETHR_THR_NAME_MAX);
            name_buff[..len].copy_from_slice(&bytes[..len]);
            ethr_opts.name = CStr::from_bytes_until_nul(&name_buff).ok();
        }
        Some(&ethr_opts)
    };

    let dtid = alloc_named(ErtsAlcType::DRV_TID, name, |name| ErlDrvTid_ {
        // SAFETY: `pthread_t` is an integer or a pointer, for which zero is a value.
        tid: UnsafeCell::new(unsafe { std::mem::zeroed() }),
        func: Some(func),
        arg,
        drv_thr: 1,
        tsd_len: Cell::new(0),
        tsd: Cell::new(ptr::null_mut()),
        name,
    });
    if dtid.is_null() {
        return libc::ENOMEM;
    }
    // SAFETY: `tid` is the object's own field; the object lives until the thread is joined, and
    // the caller vouches for `func` and `arg`.
    let res = unsafe {
        ethr_thr_create(
            object(dtid).tid.get(),
            erl_drv_thread_wrapper,
            dtid.cast(),
            use_opts,
        )
    };
    if res != 0 {
        free(ErtsAlcType::DRV_TID, dtid);
        return res;
    }
    // SAFETY: the caller passes a writable thread id.
    unsafe { *tid = dtid };
    0
}

pub(super) fn thread_name(tid: ErlDrvTid) -> *mut c_char {
    if tid.is_null() {
        ptr::null_mut()
    } else {
        object(tid).name
    }
}

pub(super) fn current_tid() -> ErlDrvTid {
    ethr_tsd_get(tid_key()).cast()
}

/// The `ErlDrvTid` of a thread not created by `erl_drv_thread_create`; `thread_exit_handler`
/// frees it.
pub(super) fn foreign_tid() -> Result<ErlDrvTid, c_int> {
    let size = size_of::<ErlDrvTid_>();
    let dtid = alloc_named(ErtsAlcType::DRV_TID, None, |name| ErlDrvTid_ {
        // SAFETY: `pthread_self` has no preconditions.
        tid: UnsafeCell::new(unsafe { libc::pthread_self() }),
        func: None,
        arg: ptr::null_mut(),
        drv_thr: 0,
        tsd_len: Cell::new(0),
        tsd: Cell::new(ptr::null_mut()),
        name,
    });
    if dtid.is_null() {
        erts_alloc_enomem(ErtsAlcType::DRV_TID, size);
    }
    match ethr_tsd_set(tid_key(), dtid.cast()) {
        0 => Ok(dtid),
        res => Err(res),
    }
}

pub(super) fn is_drv_thread(tid: ErlDrvTid) -> bool {
    object(tid).drv_thr != 0
}

pub(super) fn thread_exit(res: *mut c_void) -> ! {
    // SAFETY: the calling thread has `drv_thr` set, so `ethr_thr_create` made it, and the
    // frames of this call chain hold nothing with a destructor.
    unsafe { ethr_thr_exit(res) }
}

pub(super) fn thread_join(tid: ErlDrvTid, respp: *mut *mut c_void) -> c_int {
    // SAFETY: a driver thread's object holds the id until the one successful join frees it; the
    // caller passes null or writable result storage.
    unsafe { ethr_thr_join(*object(tid).tid.get(), respp) }
}
