//! Break-menu and tty signal handling.
//!
//! `prim_tty` itself is a static NIF library (`prim_tty_nif_init` in `erts_static_nif_tab`).
//! Select delivery is `enif_select` through `erl_check_io`. This module keeps the Ctrl-C
//! break menu that erts runs in `sys.c` / `break.c`.
// Port of erts/emulator/sys/unix/sys.c (`request_break`, `erts_replace_intr`) and
// erts/emulator/beam/break.c (`do_break`), OTP-29.1.1.

use std::os::fd::{IntoRawFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::thread;

/// First Ctrl-C is being handled. A second one aborts, as in `break_requested`.
static BREAKING: AtomicBool = AtomicBool::new(false);
static BREAK_WRITE: AtomicI32 = AtomicI32::new(-1);

/// Port of erts/emulator/sys/unix/sys.c:626 (`request_break`) and
/// erts/emulator/beam/break.c:571 (`do_break`), OTP-29.1.1.
/// The signal dispatcher records the request; the menu runs on `arinsal-break`.
pub(crate) fn request_break() {
    if BREAKING.swap(true, Ordering::SeqCst) {
        // SAFETY: a second Ctrl-C must leave immediately, without running destructors.
        unsafe { libc::_exit(0) };
    }
    let fd = BREAK_WRITE.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = 1u8;
        // SAFETY: the break pipe write end stays open and one byte is in-bounds.
        unsafe {
            libc::write(fd, std::ptr::from_ref(&byte).cast(), 1);
        }
    }
}

/// Initialize the break menu's wake pipe. `sys_signals` installs the disposition after the
/// node runtime exists, and its dispatcher calls [`request_break`].
pub(crate) fn start_break_menu() {
    let Ok((read_fd, write_fd)) = crate::port::pipe_cloexec() else {
        return;
    };
    BREAK_WRITE.store(write_fd.into_raw_fd(), Ordering::Relaxed);
    let read = read_fd.into_raw_fd();
    thread::Builder::new()
        .name("arinsal-break".into())
        .spawn(move || break_loop(read))
        .expect("break thread");
}

/// Port of erts/emulator/sys/unix/sys.c (erts_replace_intr), OTP-29.1.1: Ctrl-C is disabled on
/// the tty (VINTR = 0) so `user_drv` can use it.
pub(crate) fn replace_intr() {
    use rustix::termios::{OptionalActions, SpecialCodeIndex, tcgetattr, tcsetattr};
    use std::io::IsTerminal;
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        return;
    }
    if let Ok(mut mode) = tcgetattr(&stdin) {
        mode.special_codes[SpecialCodeIndex::VINTR] = 0;
        let _ = tcsetattr(&stdin, OptionalActions::Now, &mode);
    }
}

fn tty_write(fd: RawFd, bytes: &[u8]) {
    // SAFETY: `bytes` is a live buffer and `fd` is stdout or stderr for this process.
    unsafe {
        libc::write(fd, bytes.as_ptr().cast(), bytes.len());
    }
}

fn abort_break(code: i32) -> ! {
    // SAFETY: the break menu exits without running destructors, matching `erts_exit`.
    unsafe { libc::_exit(code) }
}

fn break_loop(read_fd: RawFd) {
    const HELP: &str = "BREAK: (a)bort (A)bort with dump (c)ontinue (p)roc info (i)nfo\n       (l)oaded (v)ersion (k)ill (D)b-tables (d)istribution\n";
    let mut buf = [0u8; 16];
    loop {
        // SAFETY: buf is writable and the break read end stays open.
        let n = unsafe { libc::read(read_fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            continue;
        }
        // Port of erts/emulator/beam/break.c (do_break): clear the screen only when stdin and
        // stdout are ttys; erts_printf adds a CR to every LF on stdout (sys.c).
        use std::io::IsTerminal;
        let on_tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
        let clear = if on_tty { "\u{1b}[J" } else { "" };
        tty_write(
            1,
            format!("\n{clear}{HELP}").replace('\n', "\r\n").as_bytes(),
        );
        loop {
            let mut key = [0u8; 1];
            // SAFETY: one-byte stack buffer and stdin stays open.
            let got = unsafe { libc::read(0, key.as_mut_ptr().cast(), 1) };
            if got <= 0 {
                abort_break(0);
            }
            match key[0] {
                b'a' | b'q' | b'*' => abort_break(0),
                b'A' => {
                    tty_write(2, b"Crash dump requested by user\n");
                    abort_break(1);
                }
                b'c' => break,
                b'v' => {
                    tty_write(1, b"Erlang/OTP 29 [erts-17.1] [arinsal 0.0.1]\n");
                    break;
                }
                b'\n' | b'\r' => continue,
                other => {
                    tty_write(
                        1,
                        format!(
                            "Invalid option '{}'. Please enter one of the following:\n{HELP}",
                            other as char
                        )
                        .as_bytes(),
                    );
                }
            }
        }
        BREAKING.store(false, Ordering::SeqCst);
    }
}
