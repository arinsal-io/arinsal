//! The node exit of erl_init.c that every runtime layer calls directly: it sits in the lowest
//! runtime crate so the thread library, the allocators and the emulator reach it without a
//! callback, as they all call erl_init.c's functions in erts.
// Port of erts/emulator/beam/erl_init.c (erts_initialized, erts_exit, erts_exit_vv,
// erts_exit_epilogue, erts_thr_fatal_error), OTP-29.1.1.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

/// `erts_initialized`: set by `erl_start` once the preloaded modules are committed; a crash
/// dump is written only after it.
static ERTS_INITIALIZED: AtomicBool = AtomicBool::new(false);

/// `erts_initialized = 1` (erl_start, after `erts_commit_staging_code_ix`).
pub fn erts_set_initialized() {
    ERTS_INITIALIZED.store(true, Ordering::Release);
}

/// `erts_exit` modes (sys.h `ERTS_DUMP_EXIT`, `ERTS_ERROR_EXIT`, `ERTS_ABORT_EXIT`).
#[derive(Clone, Copy)]
pub enum ExitMode {
    /// `ERTS_DUMP_EXIT`: crash dump, then `exit(1)`.
    Dump,
    /// `ERTS_ERROR_EXIT`: crash dump, then `abort()`.
    Error,
    /// `ERTS_ABORT_EXIT`: no crash dump, only `abort()`.
    Abort,
}

/// `erts_exit(mode, slogan)`.
pub fn erts_exit(mode: ExitMode, slogan: &str) -> ! {
    erts_exit_vv_report(mode, slogan.as_bytes());
    erts_exit_epilogue(mode)
}

/// `erts_exit_vv` up to `erts_exit_epilogue`: print the slogan (`erl_error`), then, for
/// `ERTS_ERROR_EXIT` and `ERTS_DUMP_EXIT` once `erts_initialized`, the crash dump
/// (`erl_crash_dump_v`, which first blocks thread progress for good). The caller ends the
/// process next.
// Port of erts/emulator/beam/erl_init.c (erts_exit_vv), OTP-29.1.1.
pub fn erts_exit_vv_report(mode: ExitMode, slogan: &[u8]) {
    // erl_error of the caller's "<slogan>\n" format: erts_fprintf writes `\n` as `\r\n` on
    // this platform.
    let mut stderr = std::io::stderr().lock();
    let _ = stderr.write_all(slogan);
    let _ = stderr.write_all(b"\r\n");
    let _ = stderr.flush();
    drop(stderr);
    if matches!(mode, ExitMode::Error | ExitMode::Dump) && ERTS_INITIALIZED.load(Ordering::Acquire)
    {
        crate::erl_crash_dump::erl_crash_dump_v(slogan);
    }
}

/// `erts_exit_epilogue` for the fatal modes: `exit(1)` after a dump exit, else `abort()`.
// Port of erts/emulator/beam/erl_init.c (erts_exit_epilogue), OTP-29.1.1.
fn erts_exit_epilogue(mode: ExitMode) -> ! {
    match mode {
        ExitMode::Dump => std::process::exit(1),
        ExitMode::Error | ExitMode::Abort => std::process::abort(),
    }
}

/// `erts_thr_fatal_error`: report a failed thread-library operation and end the node.
// Port of erts/emulator/beam/erl_init.c (erts_thr_fatal_error), OTP-29.1.1.
pub fn erts_thr_fatal_error(err: i32, what: &str) -> ! {
    let errstr = (err != 0).then(|| std::io::Error::from_raw_os_error(err).to_string());
    // `strerror` text without the " (os error N)" suffix std appends.
    let errstr = errstr.map(|text| match text.rfind(" (os error ") {
        Some(end) => text[..end].to_owned(),
        None => text,
    });
    let slogan = format!(
        "Failed to {what}: {}{}({err})",
        errstr.as_deref().unwrap_or(""),
        if errstr.is_some() { " " } else { "" },
    );
    if err == libc::ENOMEM {
        erts_exit(ExitMode::Dump, &slogan)
    }
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(stderr, "{slogan}");
    let _ = stderr.flush();
    std::process::abort()
}
