//! `+Bi`, `+pad` and `+zdntgc` against the installed OTP 29.1.1 emulator.

use similar_asserts::assert_eq;
use std::process::{Command, Output, Stdio};

const PROBE: &str = "\
Self = self(), \
Child = spawn(fun() -> Self ! {child, process_flag(async_dist, false)} end), \
Opt = spawn_opt(fun() -> Self ! {opt, process_flag(async_dist, false)} end, [{async_dist, true}]), \
Info = spawn(fun() -> receive stop -> ok end end), \
Rcv = fun(Tag) -> receive {Tag, V} -> V after 5000 -> timeout end end, \
io:format(\"~p~n\", [[{break_ignored, erlang:system_info(break_ignored)}, \
  {async_dist, erlang:system_info(async_dist)}, \
  {dntgc, erlang:system_info(delayed_node_table_gc)}, \
  {self_flag, process_flag(async_dist, false)}, \
  {child_info, process_info(Info, async_dist)}, \
  {child_flag, Rcv(child)}, {spawn_opt_flag, Rcv(opt)}, \
  {self_info, process_info(self(), async_dist)}]]), \
Child =/= Opt, halt().";

fn reference(flags: &[&str]) -> Option<Output> {
    let mut command = arinsal_difftest::reference::erl()?;
    Some(run(&mut command, flags))
}

fn arinsal(flags: &[&str]) -> Output {
    let mut command = arinsal_difftest::child::timeout();
    command.arg("30").arg(env!("CARGO_BIN_EXE_arinsal"));
    run(&mut command, flags)
}

fn run(command: &mut Command, flags: &[&str]) -> Output {
    command
        .args(flags)
        .args(["-noshell", "-eval", PROBE])
        .env("ERL_AFLAGS", "")
        .env("ERL_FLAGS", "")
        .env("ERL_ZFLAGS", "")
        .env("ERL_CRASH_DUMP", "/dev/null")
        .output()
        .expect("run emulator")
}

#[test]
fn flags_reach_system_info_and_spawned_processes() {
    if arinsal_difftest::reference::erl().is_none() {
        eprintln!("erl unavailable; skipping emulator flag differential");
        return;
    }
    for flags in [
        vec![],
        vec!["+Bi"],
        vec!["+B", "i"],
        vec!["+pad", "true"],
        vec!["+pad", "false"],
        vec!["+zdntgc", "0"],
        vec!["+zdntgc", "infinity"],
        vec!["+zdntgc", "1500"],
        vec!["+Bi", "+pad", "true", "+zdntgc", "7"],
    ] {
        let expected = reference(&flags).unwrap();
        let actual = arinsal(&flags);
        assert!(actual.status.success(), "{flags:?}: {actual:?}");
        assert_eq!(
            String::from_utf8_lossy(&actual.stdout),
            String::from_utf8_lossy(&expected.stdout),
            "{flags:?}"
        );
    }
}

#[test]
fn invalid_values_are_diagnosed_as_erts_does() {
    if arinsal_difftest::reference::erl().is_none() {
        eprintln!("erl unavailable; skipping emulator flag differential");
        return;
    }
    for flags in [
        ["+pad", "maybe"],
        ["+zdntgc", "-1"],
        ["+zdntgc", "abc"],
        ["+zdntgc", "100000001"],
    ] {
        let expected = reference(&flags).unwrap();
        let actual = arinsal(&flags);
        assert_eq!(actual.status.code(), expected.status.code(), "{flags:?}");
        let first_line = |output: &Output| {
            String::from_utf8_lossy(&output.stderr)
                .lines()
                .next()
                .unwrap_or("")
                .to_owned()
        };
        assert_eq!(first_line(&actual), first_line(&expected), "{flags:?}");
    }
}

/// With `+Bi` SIGINT, SIGQUIT and SIGTSTP are ignored: the emulator survives them and halts
/// normally.
#[test]
fn ignore_break_survives_terminal_signals() {
    let Some(mut reference) = arinsal_difftest::reference::erl() else {
        eprintln!("erl unavailable; skipping emulator flag differential");
        return;
    };
    let eval = "io:format(\"ready~n\"), timer:sleep(2500), halt().";
    // Signalled directly: a `timeout` wrapper would itself receive SIGQUIT, and how it
    // handles it depends on which `timeout` is on PATH.
    let mut arinsal = Command::new(env!("CARGO_BIN_EXE_arinsal"));
    for command in [&mut reference, &mut arinsal] {
        command
            .args(["+Bi", "-noshell", "-eval", eval])
            .env("ERL_AFLAGS", "")
            .env("ERL_FLAGS", "")
            .env("ERL_ZFLAGS", "")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
    }
    for (name, command) in [("erl", &mut reference), ("arinsal", &mut arinsal)] {
        let mut child = command.spawn().expect("spawn emulator");
        // Signal only once the node has booted (and so has applied +Bi); a fixed delay raced
        // the boot under load.
        let mut line = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(child.stdout.as_mut().expect("stdout")),
            &mut line,
        )
        .expect("read ready");
        assert_eq!(line.trim(), "ready", "{name}");
        for signal in ["-INT", "-QUIT"] {
            Command::new("kill")
                .args([signal, &child.id().to_string()])
                .status()
                .expect("kill");
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let status = loop {
            if let Some(status) = child.try_wait().expect("wait") {
                break status;
            }
            if std::time::Instant::now() > deadline {
                let _ = child.kill();
                break child.wait().expect("wait");
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        assert_eq!(status.code(), Some(0), "{name}");
    }
}

/// SIGINT to a `-noshell` node with stdin at /dev/null. Without `+Bd` the break handler is
/// installed at boot whether or not stdin is a tty: the BREAK menu is printed to stdout, stdin
/// reads EOF and the node exits 0. With `+Bd` no handler is installed, the default action kills
/// the node. `+Bc` only touches a tty, so off a tty it behaves like the default.
#[test]
fn sigint_break_handler_matches_erts_without_tty() {
    use std::os::unix::process::ExitStatusExt;
    if arinsal_difftest::reference::erl().is_none() {
        eprintln!("erl unavailable; skipping emulator flag differential");
        return;
    }
    for flags in [&[][..], &["+Bd"][..], &["+Bc"][..], &["+B"][..]] {
        let mut results = Vec::new();
        for arinsal in [false, true] {
            let mut command = if arinsal {
                Command::new(env!("CARGO_BIN_EXE_arinsal"))
            } else {
                arinsal_difftest::reference::erl().expect("erl")
            };
            let mut child = command
                .args(flags)
                .args([
                    "-noshell",
                    "-eval",
                    "io:format(\"ready~n\"), timer:sleep(5000), halt(3).",
                ])
                .env("ERL_AFLAGS", "")
                .env("ERL_FLAGS", "")
                .env("ERL_ZFLAGS", "")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn emulator");
            // Signal only once the node has booted and installed (or not) its break handler; a
            // fixed delay raced the boot under load.
            let mut line = String::new();
            std::io::BufRead::read_line(
                &mut std::io::BufReader::new(child.stdout.as_mut().expect("stdout")),
                &mut line,
            )
            .expect("read ready");
            assert_eq!(line.trim(), "ready", "flags {flags:?}");
            Command::new("kill")
                .args(["-INT", &child.id().to_string()])
                .status()
                .expect("kill");
            let out = child.wait_with_output().expect("wait");
            results.push((
                out.status.code(),
                out.status.signal(),
                out.stdout,
                out.stderr,
            ));
        }
        assert_eq!(results[0], results[1], "flags {flags:?}: erl vs arinsal");
    }
}
