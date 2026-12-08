#![allow(unsafe_code)]
//! The raw addresses of `erts_alc_test`: the `char **` of `START_ALC` and the `ethr_mutex`,
//! `ethr_cond` and `ethr_tid` blocks the C test drivers hold.
//!
//! Port of erts/emulator/beam/erl_alloc.c (erts_alc_test ops 0xf03, 0xf08-0xf12, 0xf17),
//! OTP-29.1.1.

use crate::ethread::{EthrCond, EthrMutex, ThrFunc};
use std::ffi::{CStr, c_char, c_void};
use std::pin::Pin;

/// The NULL-terminated `char **argv` at `argv` (NULL is no arguments).
pub(super) fn c_argv(argv: usize) -> Vec<&'static CStr> {
    let mut args = Vec::new();
    if argv == 0 {
        return args;
    }
    let argv = std::ptr::with_exposed_provenance::<*const c_char>(argv);
    for i in 0.. {
        // SAFETY: the caller passes a NULL-terminated array of C strings that outlives the call.
        let arg = unsafe { *argv.add(i) };
        if arg.is_null() {
            break;
        }
        // SAFETY: as above, each element is a NUL-terminated string.
        args.push(unsafe { CStr::from_ptr(arg) });
    }
    args
}

/// `*(void **) addr` of op 0xf17 as a `creating_mbc`/`destroying_mbc` callback (NULL is none).
pub(super) fn read_mbc_hook(addr: usize) -> Option<crate::alloc_util::MbcHook> {
    // SAFETY: the caller passes a `void **` holding NULL or a `void (*)(Allctr_t *, Carrier_t *)`
    // (allocator_test.h `SET_TEST_MBC_USER_HEADER`), whose ABI is `extern "C" fn(usize, usize)`.
    unsafe {
        let ptr = std::ptr::with_exposed_provenance::<*const c_void>(addr).read();
        (!ptr.is_null())
            .then(|| std::mem::transmute::<*const c_void, crate::alloc_util::MbcHook>(ptr))
    }
}

/// `*(void **) addr = hook` of op 0xf17.
pub(super) fn write_mbc_hook(addr: usize, hook: Option<crate::alloc_util::MbcHook>) {
    let ptr = hook.map_or(std::ptr::null(), |hook| hook as *const c_void);
    // SAFETY: `addr` is the caller's `void **` in-out argument (see `read_mbc_hook`).
    unsafe { std::ptr::with_exposed_provenance_mut::<*const c_void>(addr).write(ptr) }
}

fn mutex(addr: usize) -> Pin<&'static EthrMutex> {
    // SAFETY: `addr` is a mutex op 0xf08 initialized in its `erts_alloc` block, which stays in
    // place until op 0xf09.
    unsafe { Pin::new_unchecked(&*std::ptr::with_exposed_provenance::<EthrMutex>(addr)) }
}

fn cond(addr: usize) -> Pin<&'static EthrCond> {
    // SAFETY: `addr` is a condition op 0xf0c initialized in its `erts_alloc` block, which stays
    // in place until op 0xf0d.
    unsafe { Pin::new_unchecked(&*std::ptr::with_exposed_provenance::<EthrCond>(addr)) }
}

/// `ethr_mutex_init` in the block at `addr`.
pub(super) fn mutex_init(addr: usize) {
    // SAFETY: `addr` is a fresh block of `sizeof(ethr_mutex)` bytes.
    unsafe { std::ptr::with_exposed_provenance_mut::<EthrMutex>(addr).write(EthrMutex::new()) }
}

/// `ethr_mutex_destroy`.
pub(super) fn mutex_destroy(addr: usize) -> i32 {
    // SAFETY: the test driver no longer uses the mutex.
    unsafe { crate::ethread::ethr_mutex_destroy(std::ptr::with_exposed_provenance_mut(addr)) }
}

/// `ethr_mutex_lock`: held past the call, released by op 0xf0b.
pub(super) fn mutex_lock(addr: usize) {
    std::mem::forget(mutex(addr).lock());
}

/// `ethr_mutex_unlock`.
pub(super) fn mutex_unlock(addr: usize) {
    // SAFETY: the C caller locked it with op 0xf0a, whose guard was forgotten.
    unsafe { mutex(addr).unlock() }
}

/// `ethr_cond_init` in the block at `addr`.
pub(super) fn cond_init(addr: usize) {
    // SAFETY: `addr` is a fresh block of `sizeof(ethr_cond)` bytes.
    unsafe { std::ptr::with_exposed_provenance_mut::<EthrCond>(addr).write(EthrCond::new()) }
}

/// `ethr_cond_destroy`.
pub(super) fn cond_destroy(addr: usize) -> i32 {
    // SAFETY: the test driver no longer uses the condition.
    unsafe { crate::ethread::ethr_cond_destroy(std::ptr::with_exposed_provenance_mut(addr)) }
}

/// `ethr_cond_broadcast`.
pub(super) fn cond_broadcast(addr: usize) {
    cond(addr).broadcast();
}

/// `ethr_cond_wait(cnd, mtx)`; the pthread result.
pub(super) fn cond_wait(cnd: usize, mtx: usize) -> i32 {
    // SAFETY: the C caller holds `mtx` (op 0xf0a).
    unsafe { crate::ethread::ethr_cond_wait(cond(cnd), mutex(mtx)) }
}

/// `ethr_thr_create(tid, func, arg, NULL)` into the `ethr_tid` block at `tid`.
pub(super) fn thr_create(tid: usize, func: usize, arg: usize) -> i32 {
    // SAFETY: `func` is the address of a C `void *(*)(void *)` thread function.
    let func: ThrFunc = unsafe {
        std::mem::transmute::<*const c_void, ThrFunc>(std::ptr::with_exposed_provenance(func))
    };
    let mut id: libc::pthread_t = 0;
    let res = crate::ethread::ethr_thr_create(
        &mut id,
        func,
        std::ptr::with_exposed_provenance_mut(arg),
        None,
    );
    // SAFETY: `tid` is a fresh block of `sizeof(ethr_tid)` bytes.
    unsafe { std::ptr::with_exposed_provenance_mut::<libc::pthread_t>(tid).write(id) };
    res
}

/// `ethr_thr_join(*tid, NULL)`.
pub(super) fn thr_join(tid: usize) -> i32 {
    // SAFETY: `tid` holds a thread of op 0xf10 not joined yet.
    unsafe {
        let id = std::ptr::with_exposed_provenance::<libc::pthread_t>(tid).read();
        crate::ethread::ethr_thr_join(id, std::ptr::null_mut())
    }
}

/// `ethr_thr_exit(res)`.
pub(super) fn thr_exit(res: usize) -> ! {
    // SAFETY: the C caller is a thread of op 0xf10 whose frames have no destructors.
    unsafe { crate::ethread::ethr_thr_exit(std::ptr::with_exposed_provenance_mut(res)) }
}

/// The exported C symbol `erts_alc_test` that `allocator_test.h` declares
/// (`Ulong erts_alc_test(Ulong, Ulong, Ulong, Ulong)`) and the C test drivers resolve from the
/// emulator.
#[unsafe(no_mangle)]
extern "C" fn erts_alc_test(op: usize, a1: usize, a2: usize, a3: usize) -> usize {
    super::erts_alc_test(op, a1, a2, a3)
}
