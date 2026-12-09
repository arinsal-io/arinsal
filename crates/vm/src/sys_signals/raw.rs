//! POSIX signal and pipe operations for `sys_signals`.
// Port of erts/emulator/sys/unix/sys.c (`init_smp_sig_notify`), OTP-29.1.1.

use crate::VmError;
use arinsal_alloc::ethread::{ErtsTid, EthrThrOpts, erts_thr_create};
use std::ffi::c_void;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicI32, Ordering};

/// `sig_notify_fds[1]`.
static SIGNAL_WRITE_FD: AtomicI32 = AtomicI32::new(-1);
/// `sig_notify_fds[0]`.
static SIGNAL_READ_FD: AtomicI32 = AtomicI32::new(-1);

// Port of `init_smp_sig_notify` in erts/emulator/sys/unix/sys.c (`pipe(sig_notify_fds)`),
// OTP-29.1.1. erts does not SET_CLOEXEC on this pipe.
pub(super) fn init_dispatcher() -> Result<(), VmError> {
    let mut fds = [-1; 2];
    // SAFETY: `pipe` writes two new descriptors into `fds` or returns -1.
    let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if rc != 0 {
        return Err(VmError::Unsupported(format!(
            "signal pipe creation: {}",
            std::io::Error::last_os_error()
        )));
    }
    if SIGNAL_WRITE_FD
        .compare_exchange(-1, fds[1], Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        // SAFETY: another initializer published the process signal pipe first.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
        return Ok(());
    }
    SIGNAL_READ_FD.store(fds[0], Ordering::Relaxed);
    // `thr_opts.detached = 1; thr_opts.name = "erts_ssig_disp"`.
    let opts = EthrThrOpts {
        detached: true,
        name: Some(c"erts_ssig_disp"),
        ..EthrThrOpts::default()
    };
    let mut sig_dispatcher_tid: ErtsTid = 0;
    erts_thr_create(
        &mut sig_dispatcher_tid,
        signal_dispatcher_thread_func,
        std::ptr::null_mut(),
        Some(&opts),
    );
    Ok(())
}

pub(super) fn signal_handler() -> libc::sighandler_t {
    signal_handler_impl as *const () as libc::sighandler_t
}

pub(super) fn set_disposition(signum: i32, handler: libc::sighandler_t) {
    // Port of `sys_signal` in erts/emulator/sys/unix/sys.c, OTP-29.1.1.
    // SAFETY: zeroed sigaction is initialized before being passed to sigaction.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: sigemptyset initializes the mask; sigaction installs the disposition.
    unsafe {
        libc::sigemptyset(&mut action.sa_mask);
        action.sa_flags = 0;
        action.sa_sigaction = handler;
        libc::sigaction(signum, &action, std::ptr::null_mut());
    }
}

// Port of `generic_signal_handler` and `smp_sig_notify` in erts/emulator/sys/unix/sys.c.
extern "C" fn signal_handler_impl(signum: libc::c_int) {
    let fd = SIGNAL_WRITE_FD.load(Ordering::Relaxed);
    loop {
        // SAFETY: write is async-signal-safe; the integer and pipe remain valid for this call.
        let rc = unsafe {
            libc::write(
                fd,
                std::ptr::from_ref(&signum).cast(),
                std::mem::size_of::<libc::c_int>(),
            )
        };
        if rc < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        } else if rc != std::mem::size_of::<libc::c_int>() as isize {
            // SAFETY: fatal pipe failure must not return to a VM with a broken dispatcher.
            unsafe { libc::_exit(1) };
        }
        break;
    }
}

// Port of `signal_dispatcher_thread_func` in erts/emulator/sys/unix/sys.c.
extern "C" fn signal_dispatcher_thread_func(_unused: *mut c_void) -> *mut c_void {
    let read_fd: RawFd = SIGNAL_READ_FD.load(Ordering::Relaxed);
    loop {
        let mut signum = 0i32;
        let mut offset = 0;
        while offset < std::mem::size_of::<i32>() {
            // SAFETY: signum is writable and read_fd is this thread's open pipe read end.
            let rc = unsafe {
                libc::read(
                    read_fd,
                    (std::ptr::from_mut(&mut signum).cast::<u8>())
                        .add(offset)
                        .cast(),
                    std::mem::size_of::<i32>() - offset,
                )
            };
            if rc > 0 {
                offset += rc as usize;
            } else if rc < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
            {
                continue;
            } else {
                // SAFETY: the process-lifetime pipe must not close or lose dispatching.
                unsafe { libc::_exit(1) };
            }
        }
        if !crate::sys_signals::dispatch_signal(signum) {
            // SAFETY: C treats unknown pipe values as a fatal dispatcher error.
            unsafe { libc::_exit(1) };
        }
    }
}

/// `thr_create_sigmask`. erts declares it `static` and never adds a signal, so it is the empty
/// set, which on both supported systems is all zero bits.
// Port of erts/emulator/sys/unix/sys.c (`static sigset_t thr_create_sigmask`), OTP-29.1.1.
// SAFETY: an all-zero `sigset_t` is a valid (empty) set on Linux and macOS.
pub(super) static THR_CREATE_SIGMASK: libc::sigset_t = unsafe { std::mem::zeroed() };

/// `tcdp = erts_alloc(ERTS_ALC_T_TMP, sizeof(erts_thr_create_data_t))`, filled with `data`.
pub(super) fn thr_create_data_alloc(data: super::ErtsThrCreateData) -> *mut c_void {
    use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf};
    let size = size_of::<super::ErtsThrCreateData>();
    let block = erts_alloc_fnf(ErtsAlcType::TMP, size)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::TMP, size))
        .cast::<super::ErtsThrCreateData>();
    // SAFETY: a fresh word-aligned block of the struct's size.
    unsafe { block.as_ptr().write(data) };
    block.as_ptr().cast()
}

/// `(erts_thr_create_data_t *) vtcdp`.
pub(super) fn thr_create_data<'a>(vtcdp: *mut c_void) -> &'a super::ErtsThrCreateData {
    // SAFETY: `ethr_thr_create` passes the block of `thr_create_prepare`, which lives until
    // `thr_create_cleanup` frees it after the child stopped reading it.
    unsafe { &*vtcdp.cast::<super::ErtsThrCreateData>() }
}

/// `erts_free(ERTS_ALC_T_TMP, tcdp)`.
pub(super) fn thr_create_data_free(vtcdp: *mut c_void) {
    let block = std::ptr::NonNull::new(vtcdp.cast::<u8>()).expect("thr_create_prepare block");
    arinsal_alloc::typed::erts_free(arinsal_alloc::typed::ErtsAlcType::TMP, block);
}

/// `crashdump_companion_cube_fd`: a descriptor kept open from boot so the crash dump can
/// always get one for its file.
static CRASHDUMP_COMPANION_CUBE_FD: AtomicI32 = AtomicI32::new(-1);

/// `crashdump_companion_cube_fd = open("/dev/null", O_RDONLY)` of erl_sys_init.
// Port of erts/emulator/sys/unix/sys.c (erl_sys_init), OTP-29.1.1.
pub(super) fn open_crashdump_companion_cube() {
    // SAFETY: the path is a NUL-terminated literal; `open` returns a new descriptor or -1.
    let fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
    CRASHDUMP_COMPANION_CUBE_FD.store(fd, Ordering::Relaxed);
}

/// `close(crashdump_companion_cube_fd)` of prepare_crash_dump.
pub(super) fn close_crashdump_companion_cube() {
    let fd = CRASHDUMP_COMPANION_CUBE_FD.swap(-1, Ordering::Relaxed);
    if fd >= 0 {
        // SAFETY: the descriptor was opened by `open_crashdump_companion_cube` and nothing
        // else owns it; the swap hands it to this one close.
        unsafe { libc::close(fd) };
    }
}

/// `alarm((unsigned int)secs)`.
pub(super) fn alarm(secs: u32) {
    // SAFETY: `alarm` has no memory precondition.
    unsafe { libc::alarm(secs) };
}

/// `erts_silence_warn_unused_result(nice(nice_val))`.
pub(super) fn nice(nice_val: i32) {
    // SAFETY: `nice` has no memory precondition.
    unsafe { libc::nice(nice_val) };
}

/// `ERTS_SYS_SUSPEND_SIGNAL`: `SIGRTMIN+1` where the platform has real-time signals, else
/// `SIGUSR2`.
// Port of erts/emulator/beam/sys.h (ERTS_SYS_SUSPEND_SIGNAL), OTP-29.1.1.
#[cfg(target_os = "linux")]
fn erts_sys_suspend_signal() -> i32 {
    libc::SIGRTMIN() + 1
}
#[cfg(not(target_os = "linux"))]
fn erts_sys_suspend_signal() -> i32 {
    libc::SIGUSR2
}

/// `sig_suspend_fds`: a suspended thread blocks reading `[0]`; a resume writes `[1]`.
static SIG_SUSPEND_FDS: [AtomicI32; 2] = [AtomicI32::new(-1), AtomicI32::new(-1)];

/// `init_smp_sig_suspend()`: the suspend pipe of erl_sys_args.
// Port of erts/emulator/sys/unix/sys.c (init_smp_sig_suspend), OTP-29.1.1.
pub(super) fn init_smp_sig_suspend() -> Result<(), std::io::Error> {
    let mut fds = [-1; 2];
    // SAFETY: `pipe` writes two new descriptors into `fds` or returns -1.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    SIG_SUSPEND_FDS[0].store(fds[0], Ordering::Relaxed);
    SIG_SUSPEND_FDS[1].store(fds[1], Ordering::Relaxed);
    Ok(())
}

/// `suspend_signal(signum)`: block the signalled thread until a resume writes the pipe,
/// keeping the interrupted code's `errno`.
// Port of erts/emulator/sys/unix/sys.c (suspend_signal), OTP-29.1.1.
extern "C" fn suspend_signal(_signum: libc::c_int) {
    let fd = SIG_SUSPEND_FDS[0].load(Ordering::Relaxed);
    let mut buf = [0i32; 1];
    #[cfg(target_os = "linux")]
    let errno_location = libc::__errno_location;
    #[cfg(not(target_os = "linux"))]
    let errno_location = libc::__error;
    // SAFETY: `read` writes at most `size_of::<i32>()` bytes into `buf`; `errno_location`
    // returns this thread's errno slot, valid for the thread's lifetime. Both are
    // async-signal-safe.
    unsafe {
        let tmp_errno = *errno_location();
        while libc::read(fd, buf.as_mut_ptr().cast(), std::mem::size_of::<i32>()) < 0
            && *errno_location() == libc::EINTR
        {}
        // "restore previous errno in case read changed it"
        *errno_location() = tmp_errno;
    }
}

/// `sys_init_suspend_handler()`: install the suspend handler.
// Port of erts/emulator/sys/unix/sys.c (sys_init_suspend_handler), OTP-29.1.1.
pub(crate) fn sys_init_suspend_handler() {
    set_disposition(
        erts_sys_suspend_signal(),
        suspend_signal as *const () as libc::sighandler_t,
    );
}

/// `sys_thr_suspend(tid)`: `erts_thr_kill(tid, ERTS_SYS_SUSPEND_SIGNAL)`.
// Port of erts/emulator/sys/unix/sys.c (sys_thr_suspend), OTP-29.1.1.
pub(crate) fn sys_thr_suspend(tid: ErtsTid) {
    // SAFETY: `tid` names a scheduler thread created detached by erts_start_schedulers; a
    // scheduler thread never exits while the node runs.
    unsafe { libc::pthread_kill(tid, erts_sys_suspend_signal()) };
}

/// `sys_thr_resume(tid)`: release one suspended thread through the pipe.
// Port of erts/emulator/sys/unix/sys.c (sys_thr_resume), OTP-29.1.1.
pub(crate) fn sys_thr_resume(_tid: ErtsTid) {
    let fd = SIG_SUSPEND_FDS[1].load(Ordering::Relaxed);
    let i = 0i32;
    loop {
        // SAFETY: `i` is a live 4-byte value; `write` reads exactly its size.
        let res = unsafe { libc::write(fd, (&raw const i).cast(), std::mem::size_of::<i32>()) };
        if !(res < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EAGAIN)) {
            break;
        }
    }
}
