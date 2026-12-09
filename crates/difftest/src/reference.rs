//! Packaging-independent launch of the reference OTP emulator.
//!
//! The installed `erl` program is a shell script that derives `ROOTDIR` and
//! `BINDIR` from its own path, sets `PROGNAME` from `$0`, and then `exec`s
//! `erlexec`. Distribution packagers rewrite that script: Nix moves it aside
//! as `.erl-wrapped` and inserts its own wrapper, so `PROGNAME` becomes
//! `.erl-wrapped` and leaks into `init:get_arguments()` and
//! `erl -emu_args_exit`.
//!
//! Differential tests must compare against OTP semantics, not against a
//! packaging artifact. This module therefore launches `erlexec` directly with
//! the environment the stock `erl` script would have produced, including
//! `PROGNAME=erl`.

use std::path::{Path, PathBuf};
use std::process::Command;

pub use arinsal_test_child::otp_root;

/// The emulator directory of the installed release.
///
/// `Install` records the ERTS version in `releases/start_erl.data`
/// (erts/etc/unix/Install.src:119, OTP-29.1.1), and the `erl` script it writes
/// hardcodes the same `erts-<vsn>`; a root may hold several `erts-*` trees.
fn erts_bin_for(root: &Path) -> Option<PathBuf> {
    let data = std::fs::read_to_string(root.join("releases/start_erl.data")).ok()?;
    let version = data.split_whitespace().next()?;
    let bin = root.join(format!("erts-{version}")).join("bin");
    bin.join(program("erlexec")).is_file().then_some(bin)
}

/// A reference emulator `Command`, launched the way the stock OTP `erl` script
/// launches it: directly through `erlexec`, with the derived environment and
/// `PROGNAME=erl`.
///
/// Returns `None` when the OTP root or emulator executable cannot be found.
pub fn erl() -> Option<Command> {
    let root = otp_root()?;
    let bin = erts_bin_for(&root)?;
    let mut command = Command::new(bin.join(program("erlexec")));
    command
        .env("ROOTDIR", &root)
        .env("BINDIR", &bin)
        .env("EMU", "beam")
        .env("PROGNAME", "erl");
    Some(command)
}

/// Return the executable name for this platform.
pub fn program(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    }
}
