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

/// `sys_signal(sig, func)`: install `func` for `sig` and return the disposition it replaced.
/// The previous disposition comes back whole rather than as its `sa_handler`: the one this
/// process starts with for SIGSEGV is the Rust runtime's `SA_SIGINFO` handler, which must be
/// reinstalled with its flags.
// Port of erts/emulator/sys/unix/sys.c (sys_signal), OTP-29.1.1. x86-64 BeamAsm defines
// `NATIVE_ERLANG_STACK`, so a handler gets `SA_ONSTACK` there.
pub(super) fn sys_signal(signum: i32, handler: libc::sighandler_t) -> libc::sigaction {
    let mut extra_flags = 0;
    if cfg!(target_arch = "x86_64") && handler != libc::SIG_DFL && handler != libc::SIG_IGN {
        extra_flags |= libc::SA_ONSTACK;
    }
    // SAFETY: zeroed sigaction is initialized before being passed to sigaction.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_flags = extra_flags;
    action.sa_sigaction = handler;
    // SAFETY: an all-zero sigaction is a valid out-parameter for sigaction to fill.
    let mut oact: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: sigemptyset initializes the mask; sigaction installs `action` and writes the
    // previous disposition into `oact`.
    unsafe {
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(signum, &action, &mut oact);
    }
    oact
}

/// `HIGHEST_SIGNAL`: `NSIG` (`_NSIG` where only that exists).
#[cfg(target_os = "linux")]
const HIGHEST_SIGNAL: i32 = 65;
#[cfg(not(target_os = "linux"))]
const HIGHEST_SIGNAL: i32 = 32;

/// `sysconf(_SC_SIGSTKSZ)` / `sysconf(_SC_MINSIGSTKSZ)` of glibc >= 2.34 (`bits/confname.h`):
/// the libc crate does not export them for Linux.
#[cfg(target_os = "linux")]
const SC_SIGSTKSZ: libc::c_int = 250;
#[cfg(target_os = "linux")]
const SC_MINSIGSTKSZ: libc::c_int = 249;

/// `SIGSTKSZ` as `<signal.h>` defines it when `_GNU_SOURCE` is set (erts builds with it on
/// Linux): `sysconf(_SC_SIGSTKSZ)` on glibc >= 2.34, the constant before.
fn sigstksz() -> usize {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `sysconf` has no memory precondition.
        let size = unsafe { libc::sysconf(SC_SIGSTKSZ) };
        if size > 0 {
            return size as usize;
        }
    }
    libc::SIGSTKSZ
}

/// `sys_thread_init_signal_stack()`: an alternate signal stack for the calling thread, sized
/// `MAX(sysconf(_SC_MINSIGSTKSZ) or SIGSTKSZ, SIGSTKSZ)` and never freed. As in erts it exists
/// only where Erlang code runs on the native stack (x86-64 BeamAsm: `NATIVE_ERLANG_STACK`).
// Port of erts/emulator/sys/unix/sys_signal_stack.c (sys_thread_init_signal_stack),
// OTP-29.1.1.
pub(super) fn sys_thread_init_signal_stack() {
    if !cfg!(target_arch = "x86_64") {
        return;
    }
    #[cfg(target_os = "linux")]
    let size = {
        // SAFETY: `sysconf` has no memory precondition.
        let min = unsafe { libc::sysconf(SC_MINSIGSTKSZ) };
        (if min > 0 { min as usize } else { sigstksz() }).max(sigstksz())
    };
    #[cfg(not(target_os = "linux"))]
    let size = sigstksz();
    // SAFETY: `malloc` has no memory precondition; the block is the signal stack for the rest
    // of the thread's life and is never freed.
    let sp = unsafe { libc::malloc(size) };
    let ss = libc::stack_t {
        ss_sp: sp,
        ss_flags: 0,
        ss_size: size,
    };
    // SAFETY: `ss` describes the live allocation above; the old stack is not wanted.
    if unsafe { libc::sigaltstack(&ss, std::ptr::null_mut()) } < 0 {
        arinsal_term::erts_exit(
            arinsal_term::ExitMode::Abort,
            "erts/emulator/sys/unix/sys_signal_stack.c:111:sys_thread_init_signal_stack(): Internal error: Failed to set alternate signal stack\n",
        );
    }
}

/// `sys_init_signal_stack()`: the main thread's alternate signal stack, then `SA_ONSTACK` on
/// every user-defined handler already installed (`SIG_DFL`/`SIG_IGN` and handlers that
/// have the flag are left alone).
// Port of erts/emulator/sys/unix/sys_signal_stack.c (sys_init_signal_stack), OTP-29.1.1.
pub(super) fn sys_init_signal_stack() {
    if !cfg!(target_arch = "x86_64") {
        return;
    }
    sys_thread_init_signal_stack();
    for signum in 1..HIGHEST_SIGNAL {
        // SAFETY: an all-zero sigaction is a valid out-parameter for sigaction to fill.
        let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
        // SAFETY: a null new action only queries; `sa` is a valid out-parameter.
        if unsafe { libc::sigaction(signum, std::ptr::null(), &mut sa) } != 0 {
            continue;
        }
        if sa.sa_sigaction == libc::SIG_DFL
            || sa.sa_sigaction == libc::SIG_IGN
            || sa.sa_flags & libc::SA_ONSTACK != 0
        {
            continue;
        }
        sa.sa_flags |= libc::SA_ONSTACK;
        // SAFETY: `sa` is the disposition just read, with one more flag.
        if unsafe { libc::sigaction(signum, &sa, std::ptr::null_mut()) } != 0 {
            arinsal_term::erts_exit(
                arinsal_term::ExitMode::Abort,
                "erts/emulator/sys/unix/sys_signal_stack.c:146:sys_init_signal_stack(): Internal error: Failed to use alternate signal stack\n",
            );
        }
    }
}

/// `sys_signal(sig, prev_handler)`: reinstall a disposition `sys_signal` returned; only the
/// `ERTS_SYS_TRY_CATCH` read, which is not built for Apple targets, puts a disposition back.
#[cfg(not(target_vendor = "apple"))]
fn sys_signal_restore(signum: i32, oact: &libc::sigaction) {
    // SAFETY: `oact` is a disposition sigaction itself returned for `signum`.
    unsafe { libc::sigaction(signum, oact, std::ptr::null_mut()) };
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
    sys_signal(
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

/// `erts_sys_is_area_readable(start, stop)`: whether every byte of `start..stop` can be read,
/// found by letting `write` into a fresh pipe copy it.
// Port of erts/emulator/sys/unix/sys.c (erts_sys_is_area_readable), OTP-29.1.1.
pub(crate) fn erts_sys_is_area_readable(start: usize, stop: usize) -> bool {
    let mut fds = [-1; 2];
    // SAFETY: `pipe` writes two new descriptors into `fds` or returns -1.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } == 0 {
        // "We let write try to figure out if the pointers are readable". The kernel checks the
        // range and fails with EFAULT instead of faulting.
        // SAFETY: `write` reads the range in the kernel only; both descriptors are the fresh
        // pipe and are closed here, nothing else owns them.
        unsafe {
            let res = libc::write(fds[1], start as *const c_void, stop.wrapping_sub(start));
            libc::close(fds[0]);
            libc::close(fds[1]);
            return res != -1;
        }
    }
    false
}

/// `erts_sys_sigsegv_jmp`: the `jmp_buf` of `ERTS_SYS_TRY_CATCH`. Sized and aligned for the
/// largest supported `struct __jmp_buf_tag` (glibc aarch64: 312 bytes).
#[cfg(not(target_vendor = "apple"))]
#[repr(C, align(16))]
struct JmpBuf(std::cell::UnsafeCell<[u8; 512]>);

// SAFETY: erts' comment on ERTS_SYS_TRY_CATCH: "It is also not thread safe, so make sure that
// only one thread can call this at a time!". Only the crash-dumping thread uses it, after
// erts_thr_progress_fatal_error_block made it the only one.
#[cfg(not(target_vendor = "apple"))]
unsafe impl Sync for JmpBuf {}

#[cfg(not(target_vendor = "apple"))]
static ERTS_SYS_SIGSEGV_JMP: JmpBuf = JmpBuf(std::cell::UnsafeCell::new([0; 512]));

#[cfg(not(target_vendor = "apple"))]
unsafe extern "C" {
    /// `setjmp(env)`, which `<setjmp.h>` defines as `_setjmp`: the signal mask is not saved.
    fn _setjmp(env: *mut c_void) -> libc::c_int;
    fn longjmp(env: *mut c_void, val: libc::c_int) -> !;
}

/// `erts_sys_sigsegv_handler(signo)`: leave a faulting `ERTS_SYS_TRY_CATCH` expression for
/// its catch branch.
// Port of erts/emulator/sys/unix/sys.c (erts_sys_sigsegv_handler), OTP-29.1.1.
#[cfg(not(target_vendor = "apple"))]
extern "C" fn erts_sys_sigsegv_handler(signo: libc::c_int) {
    if signo == libc::SIGSEGV {
        // SAFETY: the handler is installed only around `try_catch_copy_words`, which filled
        // the buffer with `_setjmp` and is still on the stack. The frames left are this
        // handler's (no values to drop), the kernel's signal frame and the assembly copy loop.
        unsafe { longjmp(ERTS_SYS_SIGSEGV_JMP.0.get().cast(), 1) }
    }
}

/// The expression of `ERTS_SYS_TRY_CATCH` for the stack reads of `erts_limited_stack_trace`:
/// `if (!setjmp(erts_sys_sigsegv_jmp)) { EXPR } else { CATCH }` where EXPR copies `words`
/// words from `src` to `dst`, storing the count done in `*copied` after each one. Returns 0
/// when EXPR completed and 1 when a SIGSEGV longjmp'ed back. The setjmp, the loads that may
/// fault and the return are all in this one assembly frame, so no Rust frame is skipped by
/// the longjmp and no load of a possibly unmapped address is a Rust access.
#[cfg(all(not(target_vendor = "apple"), target_arch = "x86_64"))]
#[unsafe(naked)]
unsafe extern "C" fn try_catch_copy_words(
    env: *mut c_void,
    src: usize,
    words: usize,
    dst: *mut u64,
    copied: *mut usize,
) -> libc::c_int {
    // rbx/r12-r15 are callee-saved, so `_setjmp` records them and `longjmp` restores them.
    // Five pushes over the return address leave rsp 16-byte aligned for the call.
    core::arch::naked_asm!(
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "mov rbx, rdi",
        "mov r12, rsi",
        "mov r13, rdx",
        "mov r14, rcx",
        "mov r15, r8",
        "mov qword ptr [r15], 0",
        "mov rdi, rbx",
        "call {setjmp}@PLT",
        "test eax, eax",
        "jnz 3f",
        "xor ecx, ecx",
        "2:",
        "cmp rcx, r13",
        "jae 4f",
        "mov rax, qword ptr [r12 + rcx*8]",
        "mov qword ptr [r14 + rcx*8], rax",
        "inc rcx",
        "mov qword ptr [r15], rcx",
        "jmp 2b",
        "4:",
        "xor eax, eax",
        "3:",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "ret",
        setjmp = sym _setjmp,
    )
}

/// aarch64 form of [`try_catch_copy_words`]: x19-x22, x29 and x30 are callee-saved and
/// restored by `longjmp`, and the frame they are saved in stays intact below `sp`.
#[cfg(all(not(target_vendor = "apple"), target_arch = "aarch64"))]
#[unsafe(naked)]
unsafe extern "C" fn try_catch_copy_words(
    env: *mut c_void,
    src: usize,
    words: usize,
    dst: *mut u64,
    copied: *mut usize,
) -> libc::c_int {
    core::arch::naked_asm!(
        "stp x29, x30, [sp, #-48]!",
        "mov x29, sp",
        "stp x19, x20, [sp, #16]",
        "stp x21, x22, [sp, #32]",
        "mov x19, x1",
        "mov x20, x2",
        "mov x21, x3",
        "mov x22, x4",
        "str xzr, [x22]",
        "bl {setjmp}",
        "cbnz w0, 3f",
        "mov x9, #0",
        "2:",
        "cmp x9, x20",
        "b.hs 4f",
        "ldr x10, [x19, x9, lsl #3]",
        "str x10, [x21, x9, lsl #3]",
        "add x9, x9, #1",
        "str x9, [x22]",
        "b 2b",
        "4:",
        "mov w0, #0",
        "3:",
        "ldp x21, x22, [sp, #32]",
        "ldp x19, x20, [sp, #16]",
        "ldp x29, x30, [sp], #48",
        "ret",
        setjmp = sym _setjmp,
    )
}

/// `ERTS_SYS_TRY_CATCH(EXPR, CATCH)` around the stack reads of a suspended scheduler's
/// process: SIGSEGV is routed to `erts_sys_sigsegv_handler`, the words at `src` are copied
/// into `dst`, and the previous SIGSEGV disposition is put back. A fault returns the count of
/// words copied before the catch. As in erts the signal mask is not restored by the longjmp,
/// so SIGSEGV stays blocked in this thread.
// Port of erts/emulator/sys/unix/erl_unix_sys.h (ERTS_SYS_TRY_CATCH), OTP-29.1.1.
#[cfg(not(target_vendor = "apple"))]
pub(crate) fn erts_sys_try_catch_read_words(
    src: usize,
    dst: &mut [u64],
) -> Result<(), (super::ErtsSysCaught, usize)> {
    let prev_handler = sys_signal(
        libc::SIGSEGV,
        erts_sys_sigsegv_handler as *const () as libc::sighandler_t,
    );
    let mut copied = 0usize;
    // SAFETY: the jmp_buf is used by this thread alone (see `JmpBuf`); `dst` is writable for
    // `dst.len()` words and `copied` for one word. `src` may be unreadable: its loads happen in
    // the assembly frame, where a SIGSEGV is caught by the handler installed above.
    unsafe {
        try_catch_copy_words(
            ERTS_SYS_SIGSEGV_JMP.0.get().cast(),
            src,
            dst.len(),
            dst.as_mut_ptr(),
            &mut copied,
        );
    }
    sys_signal_restore(libc::SIGSEGV, &prev_handler);
    if copied == dst.len() {
        Ok(())
    } else {
        Err((super::ErtsSysCaught::Sigsegv, copied))
    }
}

/// Without `ERTS_HAVE_TRY_CATCH` (Darwin) the stack is read unguarded: erts prints the
/// scheduler blocks only after every scheduler blocked, so the stack is stable.
#[cfg(target_vendor = "apple")]
pub(crate) fn erts_sys_try_catch_read_words(
    src: usize,
    dst: &mut [u64],
) -> Result<(), (super::ErtsSysCaught, usize)> {
    // SAFETY: the caller passes a range of STACK_TOP..STACK_START of a process whose
    // scheduler is blocked in erts_thr_progress_fatal_error_wait, so the stack is mapped and
    // does not move.
    unsafe { std::ptr::copy_nonoverlapping(src as *const u64, dst.as_mut_ptr(), dst.len()) };
    Ok(())
}

/// Test fixture: `words` laid out to end exactly at a page mapped `PROT_NONE`. Returns the
/// address of the first word; the mapping is never unmapped (one per test process).
#[cfg(test)]
pub(crate) fn words_before_unreadable_page(words: &[u64]) -> usize {
    // SAFETY: `sysconf` has no memory precondition.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    let len = (words.len() * 8).div_ceil(page) * page;
    // SAFETY: a fresh private anonymous mapping of `len + page` bytes; its last page is then
    // made unreadable and `words` copied right below it, inside the readable part.
    unsafe {
        let base = libc::mmap(
            std::ptr::null_mut(),
            len + page,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        );
        assert_ne!(base, libc::MAP_FAILED);
        let guard = base.cast::<u8>().add(len);
        assert_eq!(libc::mprotect(guard.cast(), page, libc::PROT_NONE), 0);
        let first = guard.cast::<u64>().sub(words.len());
        std::ptr::copy_nonoverlapping(words.as_ptr(), first, words.len());
        first as usize
    }
}

/// The thread-level state `sys_signal_stack.c` sets up, observed from inside a handler: a
/// handler installed with `SA_ONSTACK` runs on the alternate stack only if the thread has one,
/// and then `sigaltstack` reports `SS_ONSTACK`.
// Test of erts/emulator/sys/unix/sys_signal_stack.c (sys_thread_init_signal_stack), OTP-29.1.1.
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Threads whose handler ran on the alternate stack / on the normal stack.
    static ON_ALT: AtomicUsize = AtomicUsize::new(0);
    static ON_NORMAL: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn probe_handler(_signum: libc::c_int) {
        // SAFETY: an all-zero stack_t is a valid out-parameter; `sigaltstack` is
        // async-signal-safe.
        let mut ss: libc::stack_t = unsafe { std::mem::zeroed() };
        // SAFETY: a null new stack only queries.
        unsafe { libc::sigaltstack(std::ptr::null(), &mut ss) };
        let counter = if ss.ss_flags & libc::SS_ONSTACK != 0 {
            &ON_ALT
        } else {
            &ON_NORMAL
        };
        counter.fetch_add(1, Ordering::SeqCst);
    }

    /// Every scheduler thread (normal and dirty) has an alternate signal stack, as erts'
    /// `sched_thread_func` / `sched_dirty_*_thread_func` set up through `erts_sys_scheduler_init`.
    #[test]
    fn scheduler_threads_run_handlers_on_the_alternate_stack() {
        let _node = crate::boot::test_node();
        let mut sched_tids = Vec::new();
        for entry in std::fs::read_dir("/proc/self/task").expect("task dir") {
            let entry = entry.expect("task entry");
            let comm = std::fs::read_to_string(entry.path().join("comm")).unwrap_or_default();
            let comm = comm.trim();
            if ["erts_sched", "erts_dcpus", "erts_dios"]
                .iter()
                .any(|prefix| comm.starts_with(prefix))
            {
                let tid: libc::pid_t = entry.file_name().to_str().unwrap().parse().unwrap();
                sched_tids.push(tid);
            }
        }
        assert!(!sched_tids.is_empty(), "no scheduler thread found");
        // `sys_signal` adds SA_ONSTACK on x86-64, like the C one.
        let previous = super::sys_signal(libc::SIGURG, probe_handler as *const () as usize);
        for &tid in &sched_tids {
            // SAFETY: `tgkill` sends SIGURG to a thread of this process.
            let rc = unsafe { libc::syscall(libc::SYS_tgkill, libc::getpid(), tid, libc::SIGURG) };
            assert_eq!(rc, 0, "tgkill {tid}");
        }
        for _ in 0..2000 {
            if ON_ALT.load(Ordering::SeqCst) + ON_NORMAL.load(Ordering::SeqCst) >= sched_tids.len()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        super::sys_signal_restore(libc::SIGURG, &previous);
        assert_eq!(ON_NORMAL.load(Ordering::SeqCst), 0);
        assert_eq!(ON_ALT.load(Ordering::SeqCst), sched_tids.len());
    }

    /// `sys_init_signal_stack` adds `SA_ONSTACK` to a handler installed without it and leaves
    /// `SIG_DFL` / `SIG_IGN` alone.
    #[test]
    fn init_signal_stack_adds_sa_onstack_to_user_handlers() {
        // SAFETY: all-zero sigaction values are valid; the handlers are plain functions.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = probe_handler as *const () as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            assert_eq!(
                libc::sigaction(libc::SIGWINCH, &sa, std::ptr::null_mut()),
                0
            );
            sa.sa_sigaction = libc::SIG_IGN;
            assert_eq!(libc::sigaction(libc::SIGURG, &sa, std::ptr::null_mut()), 0);
        }
        crate::sys_signals::sys_init_signal_stack();
        // SAFETY: all-zero sigaction is a valid out-parameter.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            libc::sigaction(libc::SIGWINCH, std::ptr::null(), &mut sa);
            assert_ne!(sa.sa_flags & libc::SA_ONSTACK, 0);
            libc::sigaction(libc::SIGURG, std::ptr::null(), &mut sa);
            assert_eq!(sa.sa_sigaction, libc::SIG_IGN);
            assert_eq!(sa.sa_flags & libc::SA_ONSTACK, 0);
        }
    }
}
