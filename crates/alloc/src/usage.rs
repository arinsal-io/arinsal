//! The emulator usage text.
// Port of erts/emulator/beam/erl_init.c (erts_usage), OTP-29.1.1.

use std::io::Write as _;

/// The text `erts_usage` writes to stderr, as beam.smp 29.1.1 prints it (`\r\n` line ends:
/// erts_fprintf adds the carriage returns on stderr).
pub const ERTS_USAGE: &str = include_str!("otp_29_1_1_usage.txt");

/// Writes `text` and a line end to stderr, as `erts_fprintf(stderr, "<text>\n")` does.
pub(crate) fn erts_fprintf_stderr_line(text: &str) {
    let mut stderr = std::io::stderr().lock();
    let _ = write!(stderr, "{text}\r\n");
    let _ = stderr.flush();
}

/// `erts_usage()`: prints the usage text and `erts_exit(1, "")`.
// Port of erts/emulator/beam/erl_init.c (erts_usage), OTP-29.1.1.
pub fn erts_usage() -> ! {
    let mut stderr = std::io::stderr().lock();
    let _ = stderr.write_all(ERTS_USAGE.as_bytes());
    let _ = stderr.flush();
    std::process::exit(1)
}
