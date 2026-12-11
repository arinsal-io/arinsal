//! SIGTERM reaches `erl_signal_server`, whose default handler stops the node: a node blocked
//! in a receive exits with the status `erl` exits with when `timeout` sends it SIGTERM.
//! Port of erts/emulator/sys/unix/sys.c (signal_notify_requested) and
//! lib/kernel/src/erl_signal_handler.erl, OTP-29.1.1.

use arinsal_difftest::child::ReapedChild;
use arinsal_difftest::child::{ChildExt as _, CommandExt as _};
use similar_asserts::assert_eq;
use std::io::{BufRead, BufReader};
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn shim_dir() -> arinsal_difftest::ScratchDir {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let binary = root.join("target/release/arinsal");
    assert!(binary.is_file(), "build target/release/arinsal first");
    let dir = arinsal_difftest::ScratchDir::new("arinsal-sigterm");
    let link = dir.join("erl");
    drop(std::fs::remove_file(&link));
    #[cfg(unix)]
    std::os::unix::fs::symlink(binary.canonicalize().unwrap(), &link).unwrap();
    dir
}

/// A node left behind by a failed assertion would block in its receive forever.
struct KillOnDrop(ReapedChild);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        drop(self.0.kill());
        drop(self.0.wait_polled());
    }
}

/// Starts a node on `expression`, waits until it prints `ready` (the VM is booted and
/// `erl_signal_server` is registered: erts drops a SIGTERM notification before that, see
/// sys.c signal_notify_requested), then sends SIGTERM as `timeout` would and reports the
/// exit status `timeout --preserve-status -k 4` reports plus the time from SIGTERM to exit.
fn run(shim: Option<&std::path::Path>, expression: &str) -> (Option<i32>, f64) {
    let mut path = Vec::new();
    if let Some(dir) = shim {
        path.push(dir.to_path_buf());
    }
    path.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let mut child = KillOnDrop(
        Command::new("erl")
            .args(["-noshell", "-eval", expression])
            .env("PATH", std::env::join_paths(path).unwrap())
            .env_remove("ERL_ROOTDIR")
            .env_remove("ARINSAL_OTP_ROOT")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn_reaped()
            .expect("start node"),
    );
    let stdout = child.0.stdout.take().unwrap();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        BufReader::new(stdout)
            .read_line(&mut line)
            .expect("read emulator readiness");
        drop(ready_tx.send(line));
    });
    // Boot time depends on machine load; the budget only bounds a node that never boots.
    let line = ready_rx.recv_timeout(Duration::from_secs(300));
    assert_eq!(line.as_deref(), Ok("ready\n"), "node did not report ready");
    let pid = child.0.id().to_string();
    let signal = |name: &str| {
        Command::new("/bin/kill")
            .args([name, &pid])
            .status_polled()
            .expect("run kill");
    };
    let started = Instant::now();
    signal("-TERM");
    let killed_at = started + Duration::from_secs(4 * arinsal_difftest::timeout_scale());
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= killed_at {
            signal("-KILL");
            break child.0.wait_polled().unwrap();
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let elapsed = started.elapsed().as_secs_f64();
    let code = status.code().or(status.signal().map(|s| 128 + s));
    (code, elapsed)
}

#[test]
fn sigterm_matches_erts_when_the_vm_is_stalled() {
    let shim = shim_dir();
    let cases = [
        (
            "blocked receive",
            "io:put_chars(\"ready\\n\"), receive after infinity -> ok end",
        ),
        (
            "all schedulers busy",
            "N=erlang:system_info(schedulers_online), [spawn(fun F()->F() end) || _ <- lists:seq(1,N)], io:put_chars(\"ready\\n\"), receive after infinity -> ok end",
        ),
        (
            "blocked code server",
            "R=sys:suspend(code_server), io:put_chars(\"ready\\n\"), receive after infinity -> {ok,R} end",
        ),
    ];

    for (name, expression) in cases {
        let (reference, reference_elapsed) = run(None, expression);
        let (arinsal, arinsal_elapsed) = run(Some(shim.path()), expression);
        eprintln!(
            "{name}: SIGTERM to exit: arinsal {arinsal_elapsed:.2}s, erts {reference_elapsed:.2}s"
        );
        similar_asserts::assert_eq!(arinsal, reference, "{name}: exit status after SIGTERM");
        assert!(
            (arinsal_elapsed - reference_elapsed).abs() < 2.0,
            "{name}: Arinsal took {arinsal_elapsed:.2}s after SIGTERM, erts took {reference_elapsed:.2}s"
        );
        assert!(
            arinsal_elapsed < 8.0 * arinsal_difftest::timeout_scale() as f64,
            "{name}: SIGTERM was ignored for {arinsal_elapsed:.2}s"
        );
    }
}
