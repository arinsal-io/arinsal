//! Break-menu and tty signal handling.
//!
//! `prim_tty` itself is a static NIF library (`prim_tty_nif_init` in `erts_static_nif_tab`).
//! Select delivery is `enif_select` through `erl_check_io`. This module keeps the Ctrl-C
//! break handling that erts runs in `sys.c` / `break.c`: the signal dispatcher only records
//! the request and pokes the standard aux thread, which runs the menu with thread progress
//! blocked.
// Port of erts/emulator/sys/unix/sys.c (`break_requested`, `erts_do_break_handling`,
// `erts_replace_intr`, `erl_sys_initial_tty_mode`) and erts/emulator/beam/break.c
// (`do_break`), OTP-29.1.1.

use arinsal_thr_progress::InitOnceStatic;
use rustix::termios::Termios;
use std::os::fd::RawFd;

/// `erl_sys_initial_tty_mode`: the tty mode at boot, restored while the break menu runs.
// `None` is erts's zeroed `struct termios` when `tcgetattr` fails (stdin is not a tty).
static ERL_SYS_INITIAL_TTY_MODE: InitOnceStatic<Option<Termios>> = InitOnceStatic::with_value(None);

/// Save the tty mode of stdin at boot so the break handler can set and reset it.
// Port of erts/emulator/sys/unix/sys.c:429-432 (erl_sys_init: tcgetattr(0,
// &erl_sys_initial_tty_mode)), OTP-29.1.1.
pub(crate) fn erl_sys_init_tty_mode() {
    let stdin = std::io::stdin();
    ERL_SYS_INITIAL_TTY_MODE.init(rustix::termios::tcgetattr(&stdin).ok());
}

/// A SIGINT reached the signal dispatcher: set the break flag and wake the aux thread to
/// handle it. A second request before the first one is handled ends the node.
// Port of erts/emulator/sys/unix/sys.c:612 (break_requested), OTP-29.1.1.
pub(crate) fn break_requested() {
    if crate::erts_break_requested() {
        // erts_exit(ERTS_INTR_EXIT, ""): erl_init.c:2736 exits with status 0.
        crate::erts_exit(0);
    }
    crate::erts_set_break_requested(true);
    crate::erts_aux_thread_poke();
}

/// Run the break menu with every other managed thread blocked and the boot tty mode in
/// effect, then clear the request. Runs on the standard aux thread.
// Port of erts/emulator/sys/unix/sys.c:887 (erts_do_break_handling), OTP-29.1.1.
pub(crate) fn erts_do_break_handling() {
    let Some(scheduler) = crate::erl_process::erts_scheduler_if_started() else {
        crate::erts_set_break_requested(false);
        return;
    };
    scheduler.with_thread_progress_blocked(|| {
        use rustix::termios::{OptionalActions, tcgetattr, tcsetattr};
        let stdin = std::io::stdin();
        let saved = match ERL_SYS_INITIAL_TTY_MODE.get() {
            Some(initial) => {
                let saved = tcgetattr(&stdin).ok();
                let _status = tcsetattr(&stdin, OptionalActions::Now, initial);
                saved
            }
            None => None,
        };
        do_break();
        crate::erts_set_break_requested(false);
        if let Some(saved) = saved {
            let _status = tcsetattr(&stdin, OptionalActions::Now, &saved);
        }
    });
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
        let _status = tcsetattr(&stdin, OptionalActions::Now, &mode);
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

/// The break menu: print the options and act on one choice; `c` (and the commands that
/// only print) return to the node.
// Port of erts/emulator/beam/break.c:571 (do_break), OTP-29.1.1.
fn do_break() {
    const HELP: &str = "BREAK: (a)bort (A)bort with dump (c)ontinue (p)roc info (i)nfo\n       (l)oaded (v)ersion (k)ill (D)b-tables (d)istribution\n";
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
            b'c' => return,
            b'v' => {
                let line = format!(
                    "Erlang/OTP {} [erts-{}] [arinsal {}]\n",
                    env!("ARINSAL_OTP_RELEASE"),
                    env!("ARINSAL_ERTS_VERSION"),
                    crate::ARINSAL_VERSION
                );
                tty_write(1, line.as_bytes());
                return;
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
}
