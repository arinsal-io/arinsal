//! Port task scheduling (erl_port_task.c) against erl 29.1.1: busy port suspension,
//! nosuspend sends and commands, the busy queue with signal order dependencies, port
//! exit resuming suspended senders, and the busy port message queue.
//! Fixtures: crates/drv/tests/fixtures/{sched_drv.c,port_tasks.erl}.

use arinsal_difftest::child::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use arinsal_difftest::{CallOptions, CallResult, RefErl, pretty};
use arinsal_etf::OwnedTerm;
use similar_asserts::assert_eq;

pub(super) fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../drv/tests/fixtures")
}

fn otp_include() -> PathBuf {
    let output = Command::new("erl")
        .args([
            "-noshell",
            "-eval",
            "io:format(\"~s/usr/include\",[code:root_dir()]),halt().",
        ])
        .output_polled()
        .expect("erl on PATH");
    assert!(output.status.success());
    PathBuf::from(String::from_utf8(output.stdout).unwrap())
}

pub(super) fn compile_driver(dir: &Path, name: &str) {
    let status = Command::new("cc")
        .args([
            "-shared",
            "-fPIC",
            #[cfg(target_os = "macos")]
            "-undefined",
            #[cfg(target_os = "macos")]
            "dynamic_lookup",
            "-I",
        ])
        .arg(otp_include())
        .arg(fixtures().join(format!("{name}.c")))
        .arg("-o")
        .arg(dir.join(format!("{name}.so")))
        .status_polled()
        .expect("cc");
    assert!(status.success(), "compile {name}.so");
}

// The driver callback holds the port lock until the file `Release` exists. A caller whose
// unlink/1 returns before the port ran it writes the file itself, after looking for "done".
// A caller blocked in await_port_send_result (+n s) cannot, so a tracer does it when that
// caller is switched out there.
const SCHEDULED_UNLINK: &str = r#"
-module(scheduled_port_unlink).
-export([run/1]).

run(Dir) ->
    ok = erl_ddll:load_driver(Dir, "sched_drv"),
    process_flag(scheduler, 2),
    Port = open_port({spawn_driver, "sched_drv"}, [binary]),
    process_flag(scheduler, 1),
    Release = filename:join(Dir, "release-" ++ os:getpid()),
    spawn_opt(fun() -> true = port_command(Port, [$U, Release]) end, [{scheduler, 2}]),
    receive {Port, {data, <<"held">>}} -> ok end,
    Main = self(),
    Releaser = spawn_opt(fun() -> releaser(Main, Release) end, [{scheduler, 1}]),
    1 = erlang:trace(Main, true, [running, {tracer, Releaser}]),
    self() ! before_unlink,
    true = unlink(Port),
    DoneAtReturn = receive {Port, {data, <<"done">>}} -> true after 0 -> false end,
    receive before_unlink -> ok after 0 -> exit(lost_message) end,
    ok = file:write_file(Release, <<>>),
    true = port_close(Port),
    exit(Releaser, kill),
    ok = file:delete(Release),
    DoneAtReturn.

releaser(Main, Release) ->
    receive
        {trace, Main, out, {erts_internal, await_port_send_result, 3}} ->
            ok = file:write_file(Release, <<>>);
        {trace, Main, _, _} ->
            releaser(Main, Release)
    end.
"#;

#[test]
fn scheduled_port_unlink_waits_for_reply_in_synchronous_mode() {
    let dir = std::env::temp_dir().join(format!("arinsal-port-unlink-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("test directory");
    compile_driver(&dir, "sched_drv");
    let reference = RefErl::start().expect("erl reference node");
    let beam = reference
        .compile_named("scheduled_port_unlink", SCHEDULED_UNLINK, &[])
        .expect("compile scheduled port unlink test");
    std::fs::write(dir.join("scheduled_port_unlink.beam"), beam).unwrap();
    drop(reference);

    let expr = format!("scheduled_port_unlink:run({:?})", dir.to_str().unwrap());
    for (mode, at_return) in [("d", "false"), ("s", "true"), ("a", "false")] {
        let flags = ["+S", "2:2", "+n", mode];
        let expected =
            crate::common::eval_once(Path::new("erl"), &flags, &dir, &expr).expect("erl unlink");
        assert_eq!(expected, OwnedTerm::atom(at_return));
        let actual = crate::common::peer_eval_dir(&flags, &dir, &expr);
        assert_eq!(expected, actual, "+n {mode}");
    }
    drop(std::fs::remove_dir_all(&dir));
}

#[test]
fn port_tasks_match_erl() {
    let dir = std::env::temp_dir().join(format!("arinsal-port-tasks-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(&dir).unwrap();
    compile_driver(&dir, "sched_drv");
    compile_driver(&dir, "io_drv");

    let erl = RefErl::start().expect("erl reference node");
    let source = std::fs::read_to_string(fixtures().join("port_tasks.erl")).unwrap();
    let beam = erl
        .compile_named("port_tasks", &source, &[])
        .unwrap_or_else(|error| panic!("compile port_tasks: {error}"));
    std::fs::write(dir.join("port_tasks.beam"), &beam).unwrap();
    erl.load("port_tasks", &beam).unwrap();
    let main = format!(
        "-module(port_tasks_main).\n-export([run/0, stats/0]).\nrun() -> port_tasks:run({:?}).\nstats() -> port_tasks:stats({:?}).\n",
        dir.to_str().unwrap(),
        dir.to_str().unwrap()
    );
    let main_beam = erl
        .compile_named("port_tasks_main", &main, &[])
        .unwrap_or_else(|error| panic!("compile port_tasks_main: {error}"));
    std::fs::write(dir.join("port_tasks_main.beam"), &main_beam).unwrap();
    erl.load("port_tasks_main", &main_beam).unwrap();
    let options = CallOptions {
        timeout_ms: Some(60_000),
        ..CallOptions::default()
    };
    let expected = match erl
        .call_opts("port_tasks_main", "run", &[], &options)
        .result
    {
        CallResult::Ok(term) => term,
        other => panic!("port_tasks:run/1 on erl: {other:?}"),
    };
    let expected_stats = match erl.call("port_tasks_main", "stats", &[]) {
        CallResult::Ok(term) => term,
        other => panic!("port stats on erl: {other:?}"),
    };
    assert_eq!(expected_stats, OwnedTerm::atom("true"));
    drop(erl);

    let mut vm = crate::common::node_with_dir(&dir);
    let actual = match vm.eval_scheduled("port_tasks_main", "run", &[], 4) {
        Ok(result) => result.term,
        Err(error) => panic!("port_tasks:run/1 on Arinsal: {error}"),
    };
    let sorted = |term: &OwnedTerm| match term {
        OwnedTerm::Map(entries) => {
            let mut entries = entries.clone();
            entries.sort_by(|a, b| arinsal_etf::erl_cmp(&a.0, &b.0));
            OwnedTerm::Map(entries)
        }
        other => other.clone(),
    };
    let (actual, expected) = (sorted(&actual), sorted(&expected));
    assert_eq!(
        actual,
        expected,
        "\nexpected {}\nactual   {}",
        pretty(&expected),
        pretty(&actual)
    );

    let actual = vm
        .eval_scheduled("port_tasks_main", "stats", &[], 4)
        .expect("Arinsal port stats")
        .term;
    assert_eq!(
        actual,
        OwnedTerm::atom("true"),
        "port row executed should be nonzero"
    );
    drop(std::fs::remove_dir_all(&dir));
}
