//! Port of erts/lib_src/pthread/ethread.c (`ethr_thr_create`, `thr_wrapper`, `ethr_thr_join`,
//! `ethr_thr_exit`, `ethr_tsd_*`) and erts/lib_src/common/ethr_aux.c
//! (`ethr_install_exit_handler`, `ethr_run_exit_handlers__`), OTP-29.1.1.

use super::{
    EthrRwMutex, EthrRwMutexOptions, NO_SPIN, TsEvent, ethr_alloc, ethr_register_thread,
    ethr_rwmutex_runlock, ethr_rwmutex_rwunlock, get_ts_event,
};
use crate::ethr::{ethr_set_stacklimit__, stack_bounds, thread_stack_size};
use crate::typed::ErtsAlcType;
use std::ffi::{CStr, c_int, c_void};
use std::pin::Pin;
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, AtomicPtr, Ordering::*};

/// `ETHR_THR_NAME_MAX` (ethread.h).
pub const ETHR_THR_NAME_MAX: usize = 15;
/// `ETHR_CHILD_WAIT_SPIN_COUNT` (pthread/ethread.c).
const ETHR_CHILD_WAIT_SPIN_COUNT: i32 = 4000;

/// `ethr_thr_opts`.
#[derive(Clone, Copy, Debug)]
pub struct EthrThrOpts<'a> {
    /// Create the thread detached.
    pub detached: bool,
    /// Stack size in kilo words; negative selects the system default.
    pub suggested_stack_size: c_int,
    /// Name given to the system thread.
    pub name: Option<&'a CStr>,
}

impl Default for EthrThrOpts<'_> {
    /// `ETHR_THR_OPTS_DEFAULT_INITER`.
    fn default() -> Self {
        Self {
            detached: false,
            suggested_stack_size: -1,
            name: None,
        }
    }
}

/// `PTHREAD_SCOPE_SYSTEM` of <pthread.h>. The `libc` crate declares neither it nor, on every
/// target, the two attribute setters below.
#[cfg(target_os = "macos")]
const PTHREAD_SCOPE_SYSTEM: c_int = 1;
#[cfg(not(target_os = "macos"))]
const PTHREAD_SCOPE_SYSTEM: c_int = 0;

// SAFETY: the POSIX prototypes of <pthread.h>.
unsafe extern "C" {
    fn pthread_attr_setscope(attr: *mut libc::pthread_attr_t, scope: c_int) -> c_int;
    fn pthread_attr_setguardsize(attr: *mut libc::pthread_attr_t, size: libc::size_t) -> c_int;
}

/// The entry function of a thread: `void *(*func)(void *)`.
pub type ThrFunc = extern "C" fn(*mut c_void) -> *mut c_void;

/// `ethr_init_data`: functions `ethr_thr_create` calls around every thread it creates.
#[derive(Clone, Copy, Debug, Default)]
pub struct EthrInitData {
    /// Called in the parent before the thread is created; its result goes to the other two.
    pub thread_create_prepare_func: Option<fn() -> *mut c_void>,
    /// Called in the parent after the thread is created, or after creation failed.
    pub thread_create_parent_func: Option<fn(*mut c_void)>,
    /// Called in the child before it signals the parent.
    pub thread_create_child_func: Option<fn(*mut c_void)>,
}

/// `ethr_thr_prepare_func__`, `ethr_thr_parent_func__` and `ethr_thr_child_func__`
/// (common/ethr_aux.c), set once by `ethr_init`.
pub(super) static ETHR_THR_CREATE_FUNCS: OnceLock<EthrInitData> = OnceLock::new();

/// `ethr_thr_wrap_data__`.
struct ThrWrapData<'a> {
    result: AtomicI32,
    tse: &'static TsEvent,
    thr_func: ThrFunc,
    arg: *mut c_void,
    prep_func_res: *mut c_void,
    stacksize: usize,
    name: Option<&'a CStr>,
}

// Port of pthread/ethread.c (thr_wrapper). A `pthread_exit` unwinds through this frame, so it
// holds nothing with a destructor.
extern "C" fn thr_wrapper(vtwd: *mut c_void) -> *mut c_void {
    let c = 0u8;
    // SAFETY: `ethr_thr_create` passes its `ThrWrapData` and keeps it until `result` is set.
    let twd = unsafe { &*vtwd.cast::<ThrWrapData<'_>>() };
    let thr_func = twd.thr_func;
    let arg = twd.arg;
    ethr_set_stacklimit__(
        std::hint::black_box(ptr::addr_of!(c)) as usize,
        twd.stacksize,
    );
    ethr_register_thread();
    if let Some(child_func) = ETHR_THR_CREATE_FUNCS
        .get()
        .and_then(|funcs| funcs.thread_create_child_func)
    {
        child_func(twd.prep_func_res);
    }
    // `twd` must not be followed after `result` is set.
    let tsep = twd.tse;
    if let Some(name) = twd.name {
        ethr_setname(name);
    }
    twd.result.store(0, Release);
    tsep.event().signal();
    let result = thr_func(arg);
    ethr_run_exit_handlers__();
    result
}

// Port of pthread/ethread.c (ethr_setname).
fn ethr_setname(name: &CStr) {
    if name.to_bytes().len() > ETHR_THR_NAME_MAX {
        return;
    }
    #[cfg(target_os = "macos")]
    // SAFETY: `name` is a NUL-terminated string and names the calling thread.
    unsafe {
        libc::pthread_setname_np(name.as_ptr());
    }
    #[cfg(not(target_os = "macos"))]
    // SAFETY: `name` is a NUL-terminated string and names the calling thread.
    unsafe {
        libc::pthread_setname_np(libc::pthread_self(), name.as_ptr());
    }
}

/// `ethr_thr_create`: start `func(arg)` on a new system thread and return once the child has
/// taken its ts event, registered and set its stack limit. The thread id is written to `tid`.
/// Returns zero or the errno.
// Port of pthread/ethread.c (ethr_thr_create).
pub fn ethr_thr_create(
    tid: &mut libc::pthread_t,
    func: ThrFunc,
    arg: *mut c_void,
    opts: Option<&EthrThrOpts<'_>>,
) -> c_int {
    let use_stack_size = opts.map_or(-1, |opts| opts.suggested_stack_size);
    if let Some(name) = opts.and_then(|opts| opts.name)
        && name.to_bytes().len() > ETHR_THR_NAME_MAX
    {
        return libc::EINVAL;
    }
    let mut attr = std::mem::MaybeUninit::<libc::pthread_attr_t>::uninit();
    // SAFETY: `attr` is out storage for the attributes.
    let res = unsafe { libc::pthread_attr_init(attr.as_mut_ptr()) };
    if res != 0 {
        return res;
    }
    let tse = get_ts_event();
    let mut twd = ThrWrapData {
        result: AtomicI32::new(-1),
        tse: tse.0,
        thr_func: func,
        arg,
        prep_func_res: ptr::null_mut(),
        stacksize: 0,
        name: opts.and_then(|opts| opts.name),
    };
    // SAFETY: `attr` is initialised above.
    let mut res = unsafe { pthread_attr_setscope(attr.as_mut_ptr(), PTHREAD_SCOPE_SYSTEM) };
    if res == libc::ENOTSUP {
        res = 0;
    }
    if res == 0 {
        if let Ok(kilo_words) = usize::try_from(use_stack_size) {
            let (stack_size, usable) = thread_stack_size(kilo_words);
            // SAFETY: `attr` is initialised; a refused size leaves the default, as in erts.
            unsafe { libc::pthread_attr_setstacksize(attr.as_mut_ptr(), stack_size) };
            twd.stacksize = usable;
        }
        // SAFETY: `attr` is initialised; `ETHR_STACK_GUARD_SIZE` is one page.
        unsafe { pthread_attr_setguardsize(attr.as_mut_ptr(), stack_bounds().page) };
        let detach = if opts.is_some_and(|opts| opts.detached) {
            libc::PTHREAD_CREATE_DETACHED
        } else {
            libc::PTHREAD_CREATE_JOINABLE
        };
        // SAFETY: `attr` is initialised.
        res = unsafe { libc::pthread_attr_setdetachstate(attr.as_mut_ptr(), detach) };
    }
    // erts reaches the parent function with an unset `prep_func_res` when an attribute call
    // fails; these calls never fail on the supported systems, and the parent function runs
    // here only after the prepare function did.
    let funcs = ETHR_THR_CREATE_FUNCS.get().filter(|_| res == 0);
    if let Some(prepare_func) = funcs.and_then(|funcs| funcs.thread_create_prepare_func) {
        twd.prep_func_res = prepare_func();
    }
    if res == 0 {
        // SAFETY: the child reads `twd` only until it sets `result`, which this thread awaits
        // below; `func` is a safe function, so any `arg` may be passed to it.
        res = unsafe {
            libc::pthread_create(
                tid,
                attr.as_ptr(),
                thr_wrapper,
                ptr::from_ref(&twd).cast_mut().cast(),
            )
        };
    }
    if res == 0 {
        let mut spin_count = if NO_SPIN.get() == Some(&true) {
            0
        } else {
            ETHR_CHILD_WAIT_SPIN_COUNT
        };
        loop {
            tse.0.event().reset();
            if twd.result.load(Acquire) == 0 {
                break;
            }
            tse.0.event().swait(spin_count);
            spin_count = 0;
        }
    }
    drop(tse);
    // SAFETY: `attr` is initialised and not used again.
    let dres = unsafe { libc::pthread_attr_destroy(attr.as_mut_ptr()) };
    if res == 0 {
        res = dres;
    }
    if let Some(parent_func) = funcs.and_then(|funcs| funcs.thread_create_parent_func) {
        parent_func(twd.prep_func_res);
    }
    res
}

/// `ethr_thr_join`: store the value the thread returned or exited with in `result`, which may
/// be null. Returns zero or the errno.
///
/// # Safety
/// `tid` is a joinable thread of [`ethr_thr_create`] that has not been joined, and `result` is
/// null or writable.
// Port of pthread/ethread.c (ethr_thr_join).
pub unsafe fn ethr_thr_join(tid: libc::pthread_t, result: *mut *mut c_void) -> c_int {
    // SAFETY: forwarded from the caller.
    unsafe { libc::pthread_join(tid, result) }
}

/// `ethr_thr_exit`: run the exit handlers and end the calling thread with `result`.
///
/// # Safety
/// The calling thread was created by [`ethr_thr_create`] and no frame between this call and its
/// entry function has a destructor to run.
// Port of pthread/ethread.c (ethr_thr_exit).
pub unsafe fn ethr_thr_exit(result: *mut c_void) -> ! {
    ethr_run_exit_handlers__();
    // SAFETY: forwarded from the caller.
    unsafe { libc::pthread_exit(result) }
}

/// `ethr_sigmask`: `pthread_sigmask(how, set, oset)`. Returns zero or the errno.
// Port of pthread/ethread.c (ethr_sigmask).
pub fn ethr_sigmask(
    how: c_int,
    set: Option<&libc::sigset_t>,
    oset: Option<&mut libc::sigset_t>,
) -> c_int {
    // SAFETY: both sets are valid or null; `oset` is writable.
    unsafe {
        libc::pthread_sigmask(
            how,
            set.map_or(ptr::null(), ptr::from_ref),
            oset.map_or(ptr::null_mut(), ptr::from_mut),
        )
    }
}

/// `ethr_tsd_key_create`.
// Port of pthread/ethread.c (ethr_tsd_key_create).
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
// Port of pthread/ethread.c (ethr_tsd_set).
#[expect(
    clippy::not_unsafe_ptr_arg_deref,
    reason = "the pointer is only stored"
)]
pub fn ethr_tsd_set(key: libc::pthread_key_t, value: *mut c_void) -> c_int {
    // SAFETY: the system only stores the pointer value; an invalid key is reported.
    unsafe { libc::pthread_setspecific(key, value) }
}

/// `ethr_tsd_get`.
// Port of pthread/ethread.c (ethr_tsd_get).
pub fn ethr_tsd_get(key: libc::pthread_key_t) -> *mut c_void {
    // SAFETY: `key` comes from `ethr_tsd_key_create`, which are never deleted.
    unsafe { libc::pthread_getspecific(key) }
}

/// `ethr_xhndl_list`.
struct XhndlList {
    next: *mut XhndlList,
    funcp: fn(),
}

static XHNDL_LIST: AtomicPtr<XhndlList> = AtomicPtr::new(ptr::null_mut());
static XHNDL_RWMTX: OnceLock<EthrRwMutex> = OnceLock::new();

// `xhndl_rwmtx`, which erts initializes in `ethr_late_init_common__`.
fn xhndl_rwmtx() -> Pin<&'static EthrRwMutex> {
    // SAFETY: a static is never moved or dropped.
    unsafe {
        Pin::new_unchecked(
            XHNDL_RWMTX.get_or_init(|| EthrRwMutex::with_options(EthrRwMutexOptions::default())),
        )
    }
}

/// `ethr_install_exit_handler`: call `funcp` when a thread of ethread ends.
// Port of common/ethr_aux.c (ethr_install_exit_handler).
pub fn ethr_install_exit_handler(funcp: fn()) {
    let xhp = ethr_alloc(ErtsAlcType::ETHR_STD, size_of::<XhndlList>()).cast::<XhndlList>();
    let lock = xhndl_rwmtx();
    std::mem::forget(lock.write());
    // SAFETY: `xhp` is a fresh block of the node's size, published under the write lock; nodes
    // are never freed.
    unsafe {
        xhp.as_ptr().write(XhndlList {
            next: XHNDL_LIST.load(Relaxed),
            funcp,
        });
    }
    XHNDL_LIST.store(xhp.as_ptr(), Relaxed);
    // SAFETY: this thread took the write lock above and forgot its guard.
    unsafe { ethr_rwmutex_rwunlock(lock) };
}

/// `ethr_run_exit_handlers__`.
// Port of common/ethr_aux.c (ethr_run_exit_handlers__).
pub fn ethr_run_exit_handlers__() {
    let lock = xhndl_rwmtx();
    std::mem::forget(lock.read());
    let mut xhp = XHNDL_LIST.load(Relaxed);
    // SAFETY: this thread took the read lock above and forgot its guard.
    unsafe { ethr_rwmutex_runlock(lock) };
    // SAFETY: published nodes are immutable and never freed.
    while let Some(node) = unsafe { xhp.as_ref() } {
        (node.funcp)();
        xhp = node.next;
    }
}
