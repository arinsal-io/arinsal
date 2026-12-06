//! `+sbt` binds the scheduler threads at startup, as `erts_init_cpu_topology` does.

use similar_asserts::assert_eq;
use std::process::{Command, Output};

const PROBE: &str = "io:format(\"~p ~p~n\", [erlang:system_info(scheduler_bind_type), \
    erlang:system_info(scheduler_bindings)]), halt().";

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
fn startup_bind_type_binds_schedulers_as_otp() {
    if arinsal_difftest::reference::erl().is_none() {
        eprintln!("erl unavailable; skipping scheduler bind differential");
        return;
    }
    let mut cases = vec![vec!["+S", "4", "+sbt", "u"]];
    // A cpuset smaller than the topology (a container) makes the bindings depend on the host.
    if cfg!(target_os = "linux") {
        cases.push(vec!["+S", "4", "+sbt", "db"]);
        cases.push(vec!["+S", "4", "+sbt", "ns"]);
        cases.push(vec!["+S", "2", "+sbt", "ts"]);
    }
    for flags in cases {
        let expected = {
            let mut command = arinsal_difftest::reference::erl().unwrap();
            run(&mut command, &flags)
        };
        let mut command = arinsal_difftest::child::timeout();
        command.arg("30").arg(env!("CARGO_BIN_EXE_arinsal"));
        let actual = run(&mut command, &flags);
        assert!(actual.status.success(), "{flags:?}: {actual:?}");
        assert_eq!(
            String::from_utf8_lossy(&actual.stdout),
            String::from_utf8_lossy(&expected.stdout),
            "{flags:?}"
        );
    }
}
