//! The node exit of erl_init.c that every runtime layer calls directly: it sits in the lowest
//! runtime crate so the thread library, the allocators and the emulator reach it without a
//! callback, as they all call erl_init.c's functions in erts.
// Port of erts/emulator/beam/erl_init.c (erts_initialized, erts_exit, erts_exit_vv,
// erts_exit_epilogue, erts_thr_fatal_error, erts_writing_erl_crash_dump,
// erts_is_crash_dumping_key), OTP-29.1.1.

use std::cell::Cell;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

/// `erts_initialized`: set by `erl_start` once the preloaded modules are committed; a crash
/// dump is written only after it.
static ERTS_INITIALIZED: AtomicBool = AtomicBool::new(false);

/// `erts_initialized = 1` (erl_start, after `erts_commit_staging_code_ix`).
pub fn erts_set_initialized() {
    ERTS_INITIALIZED.store(true, Ordering::Release);
}

/// `erts_initialized`.
#[inline(always)]
pub fn erts_initialized() -> bool {
    ERTS_INITIALIZED.load(Ordering::Acquire)
}

/// `erts_no_crash_dump`: `-d` (`+d` on the erl command line) suppresses the crash dump of an
/// `ERTS_ERROR_EXIT`.
static ERTS_NO_CRASH_DUMP: AtomicBool = AtomicBool::new(false);

/// `erts_no_crash_dump = 1` (erl_init.c `erl_start`, case `'d'`).
pub fn erts_set_no_crash_dump() {
    ERTS_NO_CRASH_DUMP.store(true, Ordering::Relaxed);
}

/// `erts_writing_erl_crash_dump`: set once the dumping thread owns the node.
static ERTS_WRITING_ERL_CRASH_DUMP: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// `erts_is_crash_dumping_key`: set in the thread that writes the dump.
    static ERTS_IS_CRASH_DUMPING_KEY: Cell<bool> = const { Cell::new(false) };
}

/// `ERTS_IS_CRASH_DUMPING` (sys.h): whether the calling thread writes the crash dump, and so may
/// pass locks (atom.c, register.c, erl_node_tables.c, ...). Every other thread still takes them:
/// schedulers run until they reach the block of the dump, dirty ones all through it.
#[inline]
pub fn erts_is_crash_dumping() -> bool {
    ERTS_IS_CRASH_DUMPING_KEY.get()
}

/// `ERTS_SOMEONE_IS_CRASH_DUMPING` (sys.h).
pub fn erts_someone_is_crash_dumping() -> bool {
    ERTS_WRITING_ERL_CRASH_DUMP.load(Ordering::SeqCst)
}

/// `erts_atomic32_set_mb(&erts_writing_erl_crash_dump, 1)` and
/// `erts_tsd_set(erts_is_crash_dumping_key, 1)` (erl_crash_dump.c).
pub fn erts_set_writing_erl_crash_dump() {
    ERTS_WRITING_ERL_CRASH_DUMP.store(true, Ordering::SeqCst);
    ERTS_IS_CRASH_DUMPING_KEY.set(true);
}

/// `erts_exit_code`: the mode `erts_exit_vv` stored for `erts_exit_epilogue`.
static ERTS_EXIT_CODE: AtomicU8 = AtomicU8::new(ExitMode::Abort as u8);

/// `erts_exit` modes (sys.h `ERTS_DUMP_EXIT`, `ERTS_ERROR_EXIT`, `ERTS_ABORT_EXIT`).
#[derive(Clone, Copy)]
#[repr(u8)]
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
    erts_exit_epilogue()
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
    drop(stderr.write_all(slogan));
    drop(stderr.write_all(b"\r\n"));
    drop(stderr.flush());
    drop(stderr);
    ERTS_EXIT_CODE.store(mode as u8, Ordering::Relaxed);
    let dump = match mode {
        ExitMode::Error => !ERTS_NO_CRASH_DUMP.load(Ordering::Relaxed),
        ExitMode::Dump => true,
        ExitMode::Abort => false,
    };
    if dump && ERTS_INITIALIZED.load(Ordering::Acquire) {
        crate::raw::erl_crash_dump_v(slogan);
    }
}

/// `erts_exit_epilogue(flush)` for the fatal modes `erts_exit_vv` stored in `erts_exit_code`:
/// `exit(1)` after a dump exit, else `abort()`. erl_crash_dump.c's size-limited writer calls
/// it directly once the dump reached `ERL_CRASH_DUMP_BYTES`.
// Port of erts/emulator/beam/erl_init.c (erts_exit_epilogue), OTP-29.1.1.
pub fn erts_exit_epilogue() -> ! {
    if ERTS_EXIT_CODE.load(Ordering::Relaxed) == ExitMode::Dump as u8 {
        std::process::exit(1)
    }
    std::process::abort()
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
    drop(writeln!(stderr, "{slogan}"));
    drop(stderr.flush());
    std::process::abort()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only the thread that writes the dump passes locks; the others know that someone does.
    #[test]
    fn a_crash_dump_is_written_by_one_thread() {
        assert!(!erts_is_crash_dumping() && !erts_someone_is_crash_dumping());
        std::thread::scope(|scope| {
            scope.spawn(|| {
                erts_set_writing_erl_crash_dump();
                assert!(erts_is_crash_dumping() && erts_someone_is_crash_dumping());
            });
        });
        assert!(!erts_is_crash_dumping() && erts_someone_is_crash_dumping());
    }
}
