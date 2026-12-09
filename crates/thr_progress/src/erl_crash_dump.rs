//! The crash dump `erts_exit_vv` writes for `ERTS_ERROR_EXIT` / `ERTS_DUMP_EXIT`.
//!
//! The dump holds the header and the slogan; the system, scheduler, process, port, ETS, timer
//! and memory sections of erl_crash_dump.c are not written.
// Port of erts/emulator/beam/erl_crash_dump.c (erl_crash_dump_v), OTP-29.1.1.

use std::io::Write;

/// `erl_crash_dump_v(NULL, 0, fmt, args)`: order every managed thread to block, write the dump
/// named by `ERL_CRASH_DUMP` (`erl_crash.dump`), and wait up to a minute for the managed
/// threads to block. The blocks are never released: the node exits next.
// Port of erts/emulator/beam/erl_crash_dump.c (erl_crash_dump_v), OTP-29.1.1.
pub fn erl_crash_dump_v(slogan: &[u8]) {
    // "Order all managed threads to block, this has to be done first to guarantee that this is
    // the only thread to generate crash dump."
    let mut tpd_buf = crate::ErtsThrPrgrDataBuf::new();
    crate::erts_thr_progress_fatal_error_block(&mut tpd_buf);

    // ERL_CRASH_DUMP_SECONDS = 0: no dump. A positive value is the alarm of
    // erts_sys_prepare_crash_dump, a negative one writes the dump until done.
    if let Some(secs) = std::env::var_os("ERL_CRASH_DUMP_SECONDS") {
        let secs = secs.to_str().map_or(0, atoi);
        if secs == 0 {
            return;
        }
    }
    // ERL_CRASH_DUMP_BYTES = 0: no dump.
    if let Some(limit) = std::env::var_os("ERL_CRASH_DUMP_BYTES")
        && limit.to_str().and_then(|limit| limit.parse::<i64>().ok()) == Some(0)
    {
        return;
    }
    let dumpname = std::env::var_os("ERL_CRASH_DUMP")
        .filter(|name| !name.is_empty())
        .map_or_else(|| "erl_crash.dump".into(), std::path::PathBuf::from);

    // erts_fprintf to stderr: `\n` is written as `\r\n`.
    let mut stderr = std::io::stderr().lock();
    let _ = write!(
        stderr,
        "\r\nCrash dump is being written to: {}...",
        dumpname.display()
    );
    let _ = stderr.flush();
    drop(stderr);

    let Ok(mut fp) = std::fs::File::create(&dumpname) else {
        // "Can't create the crash dump, skip it".
        return;
    };
    let _ = fp.write_all(b"=erl_crash_dump:0.5\n");
    let _ = fp.write_all(b"Slogan: ");
    let _ = fp.write_all(slogan);
    let _ = fp.write_all(b"\n");

    // "Wait for all managed threads to block. If all threads haven't blocked after a minute,
    // we go anyway and hope for the best..."
    crate::erts_thr_progress_fatal_error_wait(60000);

    drop(fp);
    let mut stderr = std::io::stderr().lock();
    let _ = stderr.write_all(b"done\r\n");
    let _ = stderr.flush();
}

/// C `atoi`: leading whitespace, an optional sign, then digits; 0 when none.
fn atoi(text: &str) -> i64 {
    let text = text.trim_start();
    let (sign, digits) = match text.as_bytes().first() {
        Some(b'-') => (-1, &text[1..]),
        Some(b'+') => (1, &text[1..]),
        _ => (1, text),
    };
    let end = digits
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(digits.len());
    sign * digits[..end].parse::<i64>().unwrap_or(0)
}
