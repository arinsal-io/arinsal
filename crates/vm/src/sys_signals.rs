//! Unix process signal delivery.
//!
//! Port of erts/emulator/sys/unix/sys.c (signal delivery), OTP-29.1.1.

use crate::VmError;
use crate::process::Message;
use arinsal_term::{ProcessHeap, Term, TermBuilder, global_atoms};
mod raw;

use arinsal_alloc::ethread::erts_thr_sigmask;

/// `erts_thr_create_data_t`: what `thr_create_prepare` hands to the child and back to
/// `thr_create_cleanup`.
pub(crate) struct ErtsThrCreateData {
    saved_sigmask: libc::sigset_t,
    sched_bind_data: bool,
}

/// Called in the parent before thread creation; the result is passed to
/// [`thr_create_cleanup`] and [`thr_create_prepare_child`].
// Port of erts/emulator/sys/unix/sys.c (thr_create_prepare), OTP-29.1.1.
fn thr_create_prepare() -> *mut std::ffi::c_void {
    // Any valid set; `erts_thr_sigmask` overwrites it.
    let mut saved_sigmask = raw::THR_CREATE_SIGMASK;
    erts_thr_sigmask(
        libc::SIG_BLOCK,
        Some(&raw::THR_CREATE_SIGMASK),
        Some(&mut saved_sigmask),
    );
    let sched_bind_data = crate::erl_process::erts_sched_bind_atthrcreate_prepare();
    raw::thr_create_data_alloc(ErtsThrCreateData {
        saved_sigmask,
        sched_bind_data,
    })
}

/// Called in the parent after thread creation.
// Port of erts/emulator/sys/unix/sys.c (thr_create_cleanup), OTP-29.1.1.
fn thr_create_cleanup(vtcdp: *mut std::ffi::c_void) {
    let tcdp = raw::thr_create_data(vtcdp);
    crate::erl_process::erts_sched_bind_atthrcreate_parent(tcdp.sched_bind_data);
    // Restore signalmask...
    erts_thr_sigmask(libc::SIG_SETMASK, Some(&tcdp.saved_sigmask), None);
    raw::thr_create_data_free(vtcdp);
}

/// Called in the child before it signals its creator.
// Port of erts/emulator/sys/unix/sys.c (thr_create_prepare_child), OTP-29.1.1.
fn thr_create_prepare_child(vtcdp: *mut std::ffi::c_void) {
    let tcdp = raw::thr_create_data(vtcdp);
    crate::erl_process::erts_sched_bind_atthrcreate_child(tcdp.sched_bind_data);
}

/// The alternate signal stack of the main thread and `SA_ONSTACK` on the handlers already
/// set; `main` calls it before `erl_start`, so before any scheduler thread exists.
// Port of erts/emulator/sys/unix/sys_signal_stack.c (sys_init_signal_stack), called from
// erts/emulator/sys/unix/erl_main.c (main), OTP-29.1.1.
pub(crate) fn sys_init_signal_stack() {
    raw::sys_init_signal_stack();
}

/// Platform-specific scheduler initialization: the first thing a scheduler thread does.
// Port of erts/emulator/sys/unix/sys.c (erts_sys_scheduler_init), OTP-29.1.1.
pub(crate) fn erts_sys_scheduler_init() {
    raw::sys_thread_init_signal_stack();
}

/// The thread-library part of `erts_sys_pre_init`: every thread `ethr_thr_create` makes from
/// now on runs the three functions above.
// Port of erts/emulator/sys/unix/sys.c (erts_sys_pre_init), OTP-29.1.1.
pub(crate) fn erts_sys_pre_init() {
    let eid = arinsal_alloc::ethread::ErtsThrInitData {
        thread_create_child_func: Some(thr_create_prepare_child),
        // Before creation in parent
        thread_create_prepare_func: Some(thr_create_prepare),
        // After creation in parent
        thread_create_parent_func: Some(thr_create_cleanup),
    };
    arinsal_alloc::ethread::erts_thr_init(&eid);
    #[cfg(debug_assertions)]
    crate::erl_lock_check::erts_lc_init();
    crate::erl_time_sup::erts_init_sys_time_sup();
}

/// `init_smp_sig_notify`: the signal pipe and the `erts_ssig_disp` dispatcher thread, from
/// `erl_sys_args` in `early_init`, before any handled disposition is installed.
// Port of erts/emulator/sys/unix/sys.c:1183 (init_smp_sig_notify), OTP-29.1.1.
pub(crate) fn init_smp_sig_notify() -> Result<(), VmError> {
    raw::init_dispatcher()
}

/// `init_break_handler`: `erl_start` installs it after its argument loop unless `-B` or
/// `+Bi` was given.
// Port of erts/emulator/sys/unix/sys.c:799 (init_break_handler), OTP-29.1.1.
pub(crate) fn init_break_handler() {
    // request_break and generic_signal_handler both write the signal to the dispatcher pipe.
    raw::sys_signal(libc::SIGINT, raw::signal_handler());
    raw::sys_signal(libc::SIGQUIT, raw::signal_handler());
}

/// `erts_sys_unix_later_init`: from `erl_sys_late_init`, after the forker has started.
// Port of erts/emulator/sys/unix/sys.c:813 (erts_sys_unix_later_init), OTP-29.1.1.
pub(crate) fn erts_sys_unix_later_init() {
    // sys_signal ignores sigaction's return value.
    raw::sys_signal(libc::SIGTERM, raw::signal_handler());
    raw::sys_signal(libc::SIGUSR1, raw::signal_handler());
    // Ignore SIGCHLD to ensure orphaned processes don't turn into zombies on death when we're
    // pid 1.
    raw::sys_signal(libc::SIGCHLD, libc::SIG_IGN);
}

/// `sys_signal(SIGPIPE, SIG_IGN)` of `erl_sys_late_init`: write failures are handled.
// Port of erts/emulator/sys/unix/sys_drivers.c:175 (erl_sys_late_init), OTP-29.1.1.
pub(crate) fn erl_sys_late_init_sigpipe() {
    raw::sys_signal(libc::SIGPIPE, libc::SIG_IGN);
}

/// Port of `erts_set_signal` in erts/emulator/sys/unix/sys.c, OTP-29.1.1.
pub(crate) fn erts_set_signal(signal: Term, action: Term) -> Result<bool, VmError> {
    let Some(name) = signal.as_atom().and_then(|atom| global_atoms().text(atom)) else {
        return Ok(false);
    };
    let Some(signum) = signal_name_to_signum(name) else {
        return Ok(false);
    };
    if action != Term::atom(arinsal_term::atoms::DEFAULT)
        && action != Term::atom(arinsal_term::atoms::IGNORE)
    {
        raw::init_dispatcher()?;
    }
    let handler = if action == Term::atom(arinsal_term::atoms::IGNORE) {
        libc::SIG_IGN
    } else if action == Term::atom(arinsal_term::atoms::DEFAULT) {
        libc::SIG_DFL
    } else {
        raw::signal_handler()
    };
    raw::sys_signal(signum, handler);
    Ok(true)
}

/// `erts_set_ignore_break`: ignore the signals the controlling terminal's key combinations
/// send to the VM.
// Port of erts/emulator/sys/unix/sys.c:770 (erts_set_ignore_break), OTP-29.1.1.
pub(crate) fn erts_set_ignore_break() {
    for signum in [libc::SIGINT, libc::SIGQUIT, libc::SIGTSTP] {
        raw::sys_signal(signum, libc::SIG_IGN);
    }
}

// Port of `signalterm_to_signum` in erts/emulator/sys/unix/sys.c, OTP-29.1.1.
fn signal_name_to_signum(name: &str) -> Option<i32> {
    Some(match name {
        "sighup" => libc::SIGHUP,
        "sigquit" => libc::SIGQUIT,
        "sigabrt" => libc::SIGABRT,
        "sigalrm" => libc::SIGALRM,
        "sigterm" => libc::SIGTERM,
        "sigusr1" => libc::SIGUSR1,
        "sigusr2" => libc::SIGUSR2,
        "sigchld" => libc::SIGCHLD,
        "sigcont" => libc::SIGCONT,
        "sigstop" => libc::SIGSTOP,
        "sigtstp" => libc::SIGTSTP,
        "sigwinch" => libc::SIGWINCH,
        #[cfg(any(target_os = "macos", target_os = "freebsd"))]
        "siginfo" => libc::SIGINFO,
        _ => return None,
    })
}

// Port of `signum_to_signalterm` in erts/emulator/sys/unix/sys.c, OTP-29.1.1.
fn signum_to_signal_name(signum: i32) -> Option<&'static str> {
    Some(match signum {
        libc::SIGHUP => "sighup",
        libc::SIGQUIT => "sigquit",
        libc::SIGABRT => "sigabrt",
        libc::SIGALRM => "sigalrm",
        libc::SIGTERM => "sigterm",
        libc::SIGUSR1 => "sigusr1",
        libc::SIGUSR2 => "sigusr2",
        libc::SIGCHLD => "sigchld",
        libc::SIGSTOP => "sigstop",
        libc::SIGTSTP => "sigtstp",
        libc::SIGCONT => "sigcont",
        libc::SIGWINCH => "sigwinch",
        #[cfg(any(target_os = "macos", target_os = "freebsd"))]
        libc::SIGINFO => "siginfo",
        _ => return None,
    })
}

// Port of `signal_dispatcher_thread_func` in erts/emulator/sys/unix/sys.c.
pub(super) fn dispatch_signal(signum: i32) -> bool {
    if signum == 0 {
        return true;
    }
    if signum == libc::SIGINT {
        crate::natives::tty::break_requested();
    } else if let Some(name) = signum_to_signal_name(signum) {
        signal_notify_requested(name);
    } else {
        return false;
    }
    true
}

// Port of `signal_notify_requested` in erts/emulator/sys/unix/sys.c: the message is queued
// straight into the receiver as `erts_queue_message(.., am_system)` (erl_message.c), from the
// signal dispatcher thread; as the sender is no process, the receiver's own pid is not a self
// sender (no `ERTS_PXSFLG_MAYBE_SELF_SIGS`).
fn signal_notify_requested(signal: &str) {
    let Some(pid) = crate::register::whereis_proc_str("erl_signal_server") else {
        return;
    };
    let Some(scheduler) = crate::erl_process::erts_scheduler_if_started() else {
        return;
    };
    let mut heap = ProcessHeap::with_words(8);
    let message = TermBuilder::new(&mut heap)
        .tuple(&[
            Term::atom(arinsal_term::atoms::NOTIFY),
            crate::atom_cache::put(signal),
        ])
        .ok()
        .and_then(|term| Message::copy_from(term).ok());
    if let Some(message) = message {
        let _ = scheduler.send(Term::atom(arinsal_term::atoms::SYSTEM), pid, message);
    }
}

/// The main thread after `erl_start` has started the schedulers: it never returns. On Darwin it
/// serves `erl_drv_steal_main_thread` requests from its pipe; then, as on every Unix, it waits
/// forever, since signals are dispatched by the signal dispatcher thread and the node ends only
/// through `erts_exit`.
// Port of erts/emulator/sys/unix/sys.c:1230 (erts_sys_main_thread), OTP-29.1.1.
pub(crate) fn erts_sys_main_thread() -> ! {
    #[cfg(target_os = "macos")]
    {
        if let Err(error) = crate::drv::darwin_main_thread_init() {
            crate::natives::node::erts_exit_dump(&format!(
                "Failed to initialize the Darwin main thread pipes: {error}"
            ));
        }
        crate::drv::darwin_main_thread_park();
    }
    #[cfg(not(target_os = "macos"))]
    loop {
        // `select(0, NULL, NULL, NULL, NULL)`: sleep until the process ends.
        std::thread::park();
    }
}

/// The crash dump companion descriptor of erl_sys_init.
// Port of erts/emulator/sys/unix/sys.c (erl_sys_init: crashdump_companion_cube_fd),
// OTP-29.1.1.
pub(crate) fn erl_sys_init_crashdump_companion_cube() {
    raw::open_crashdump_companion_cube();
}

/// `erts_sys_prepare_crash_dump(secs)` → `prepare_crash_dump`: set the dump alarm, close
/// every viable socket through its driver's emergency close (epmd's above all), tell a heart
/// port that a dump is coming, release the companion descriptor and apply
/// `ERL_CRASH_DUMP_NICE`. True when a heart port was found.
// Port of erts/emulator/sys/unix/sys.c (prepare_crash_dump, erts_sys_prepare_crash_dump) and
// erts/emulator/beam/io.c (erts_get_heart_port), OTP-29.1.1.
pub(crate) fn erts_sys_prepare_crash_dump(secs: i32) -> bool {
    use std::sync::atomic::{AtomicBool, Ordering};
    /// `ERTS_PREPARED_CRASH_DUMP`.
    static PREPARED_CRASH_DUMP: AtomicBool = AtomicBool::new(false);
    if PREPARED_CRASH_DUMP.swap(true, Ordering::Relaxed) {
        // "We have already been called".
        return false;
    }

    let heart_port = crate::drv::io::erts_get_heart_port();

    // "Set alarm before we try to write to a port we don't want to hang on a port write with
    // no alarm."
    if secs >= 0 {
        raw::alarm(secs as u32);
    }

    // "close all viable sockets via emergency close callbacks. Specifically we want to close
    // epmd sockets."
    crate::drv::io::erts_emergency_close_ports();

    let has_heart = heart_port.is_some();
    if let Some(id) = heart_port {
        // "send to heart port, CMD = 8, i.e. prepare crash dump": erts_port_output of [8] with
        // ERTS_PORT_SIG_FLG_FORCE_IMM_CALL and no caller.
        crate::port::erts_port().id2port_sflgs(
            id,
            crate::drv::SFLGS_INVALID_DRIVER_LOOKUP,
            |port| {
                let _lock = port.lock().lock();
                let mut buf = [8u8, 0];
                port.output(&mut buf[..1], Term::NIL.tagged_word());
            },
        );
    }

    // "Make sure we have a fd for our crashdump file."
    raw::close_crashdump_companion_cube();

    if let Some(env) = crate::erl_osenv::get(b"ERL_CRASH_DUMP_NICE") {
        let nice_val = crate::erl_init::c_scan::atoi(&String::from_utf8_lossy(&env)).min(39);
        raw::nice(nice_val);
    }
    has_heart
}

/// `init_smp_sig_suspend()` of erl_sys_args.
// Port of erts/emulator/sys/unix/sys.c (erl_sys_args, init_smp_sig_suspend), OTP-29.1.1.
pub(crate) fn erl_sys_init_smp_sig_suspend() {
    if let Err(err) = raw::init_smp_sig_suspend() {
        arinsal_term::erts_exit(
            arinsal_term::ExitMode::Abort,
            &format!(
                "Failed to create sig_suspend pipe: {} ({})\n",
                err,
                err.raw_os_error().unwrap_or(0)
            ),
        );
    }
}

/// The `CATCH` branch of `ERTS_SYS_TRY_CATCH` ran: a read of the guarded expression faulted
/// and the rest of the expression was skipped.
// Port of erts/emulator/sys/unix/erl_unix_sys.h (ERTS_SYS_TRY_CATCH), OTP-29.1.1.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ErtsSysCaught {
    #[cfg(not(target_vendor = "apple"))]
    Sigsegv,
}

#[cfg(test)]
pub(crate) use raw::words_before_unreadable_page;
pub(crate) use raw::{
    erts_sys_is_area_readable, erts_sys_try_catch_read_words, sys_init_suspend_handler,
    sys_thr_resume, sys_thr_suspend,
};
