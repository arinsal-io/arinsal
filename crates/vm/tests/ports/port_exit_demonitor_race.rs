use arinsal_difftest::child::CommandExt as _;
use arinsal_difftest::{CallOptions, CallResult, RefErl};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MODULE: &str = "port_exit_demonitor_race_diff";
const DRIVER: &str = "port_exit_race_drv";
const SOURCE: &str = r#"
-module(port_exit_demonitor_race_diff).
-export([run/0]).

run() ->
    ok = erl_ddll:load_driver("{driver_dir}", "port_exit_race_drv"),
    process_flag(scheduler, 1),
    repeat(1000).

repeat(0) -> ok;
repeat(N) ->
    Parent = self(),
    Schedulers = erlang:system_info(schedulers_online),
    {OwnerScheduler, SenderSchedulers} = scheduler_plan(Schedulers),
    {Owner, OwnerRef} = spawn_opt(fun() ->
        Port = open_port({spawn_driver, "port_exit_race_drv"}, []),
        Port ! {self(), {command, "hej"}},
        receive {Port, {data, "hej"}} -> ok after 5000 -> exit(echo_timeout) end,
        Parent ! {prepared, self(), Port},
        receive {go, Parent} -> ok end,
        Port ! {self(), close}
    end, [link, monitor, {scheduler, OwnerScheduler}]),
    Port = receive {prepared, Owner, OpenPort} -> OpenPort
           after 5000 -> exit(open_timeout) end,
    Senders = [spawn_opt(fun() ->
        KeepRef = monitor(port, Port),
        DropRef = monitor(port, Port),
        Parent ! {prepared, self()},
        receive {go, Parent} -> true = demonitor(DropRef, [flush]) end,
        receive {'DOWN', KeepRef, port, Port, _} -> ok
        after 5000 -> exit(missing_down) end,
        receive {bye, Parent} -> ok end,
        receive Msg -> exit({unexpected_message, Msg}) after 0 -> ok end
    end, [link, monitor, {scheduler, Scheduler}]) || Scheduler <- SenderSchedulers],
    lists:foreach(fun({Pid, _Ref}) ->
        receive {prepared, Pid} -> ok after 5000 -> exit(prepare_timeout) end
    end, Senders),
    Owner ! {go, Parent},
    lists:foreach(fun({Pid, _Ref}) -> Pid ! {go, Parent} end, Senders),
    receive {'DOWN', OwnerRef, process, Owner, normal} -> ok
    after 5000 -> exit(owner_timeout) end,
    lists:foreach(fun({Pid, _Ref}) -> Pid ! {bye, Parent} end, Senders),
    lists:foreach(fun({Pid, Ref}) ->
        receive {'DOWN', Ref, process, Pid, normal} -> ok;
                {'DOWN', Ref, process, Pid, Reason} -> exit({sender_failed, Reason})
        after 5000 -> exit(sender_timeout) end
    end, Senders),
    repeat(N - 1).

scheduler_plan(1) -> {1, [1]};
scheduler_plan(2) -> {2, [1]};
scheduler_plan(3) -> {2, [3]};
scheduler_plan(N) -> {2, lists:seq(3, N)}.
"#;

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "arinsal-port-exit-race-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir(&path).expect("create driver scratch directory");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn otp_root() -> PathBuf {
    let output = arinsal_difftest::child::timeout()
        .args([
            "30",
            "erl",
            "-noshell",
            "-eval",
            "io:format(\"~s\",[code:root_dir()]),halt().",
        ])
        .output_polled()
        .expect("run OTP to locate erl_driver.h");
    assert!(
        output.status.success(),
        "OTP root query failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    PathBuf::from(String::from_utf8(output.stdout).expect("OTP path is UTF-8"))
}

fn compile_driver(directory: &Path, root: &Path) -> PathBuf {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/port_exit_race_drv.c");
    let library = directory.join(format!("{DRIVER}.so"));
    let mut command = arinsal_difftest::child::timeout();
    command.args(["60", "cc"]);
    #[cfg(target_os = "macos")]
    command.args(["-bundle", "-undefined", "dynamic_lookup", "-fPIC"]);
    #[cfg(not(target_os = "macos"))]
    command.args(["-shared", "-fPIC"]);
    let output = command
        .arg("-I")
        .arg(root.join("usr/include"))
        .arg("-o")
        .arg(&library)
        .arg(source)
        .output_polled()
        .expect("compile the test driver");
    assert!(
        output.status.success(),
        "driver compile failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    library
}

#[test]
fn demonitor_flush_drops_a_racing_dynamic_port_down() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping demonitor_flush_drops_a_racing_dynamic_port_down");
        return;
    };
    let scratch = ScratchDir::new();
    let root = otp_root();
    let _driver = compile_driver(scratch.path(), &root);
    let driver_dir = scratch.path().to_str().expect("scratch path is UTF-8");
    assert!(driver_dir.is_ascii() && !driver_dir.contains('"'));
    let source = SOURCE.replace("{driver_dir}", driver_dir);
    let beam = reference.compile_named(MODULE, &source, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();

    // 1000 rounds of port open, close and eight racing processes: far over the server's
    // 5 s default call budget when the machine is loaded.
    let options = CallOptions {
        timeout_ms: Some(120_000),
        ..CallOptions::default()
    };
    let expected = match reference.call_opts(MODULE, "run", &[], &options).result {
        CallResult::Ok(term) => term,
        other => panic!("OTP port monitor race failed: {other:?}"),
    };
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &beam);
    let actual = vm.eval_scheduled(MODULE, "run", &[], 10).unwrap();
    similar_asserts::assert_eq!(expected, actual.term);
}

#[test]
fn driver_exit_port_unlink_is_processed_before_down() {
    let reference = RefErl::start().expect("start OTP reference");
    let scratch = ScratchDir::new();
    let _driver = compile_driver(scratch.path(), &otp_root());
    let driver_dir = scratch.path().to_str().expect("scratch path is UTF-8");
    let module = "driver_exit_unlink_diff";
    let source = r#"
-module(driver_exit_unlink_diff).
-export([run/0]).

run() ->
    ok = erl_ddll:load_driver("{driver_dir}", "port_exit_race_drv"),
    Parent = self(),
    {Owner, OwnerRef} = spawn_monitor(fun() ->
        process_flag(trap_exit, true),
        Port = open_port({spawn_driver, "port_exit_race_drv"}, []),
        PortRef = monitor(port, Port),
        Parent ! {open, self(), Port},
        receive go -> ok end,
        true = port_command(Port, "exit"),
        receive
            {'DOWN', PortRef, port, Port, normal} -> ok;
            {'EXIT', Port, Reason} -> exit({unexpected_exit, Reason})
        after 3000 -> exit(port_timeout)
        end,
        {links, Links} = process_info(self(), links),
        Parent ! {unlinked, self(), not lists:member(Port, Links)}
    end),
    Port = receive {open, Owner, P} -> P after 3000 -> exit(open_timeout) end,
    1 = erlang:trace(Owner, true, [procs, {tracer, Parent}]),
    Owner ! go,
    Traced = receive {trace, Owner, getting_unlinked, Port} -> true
             after 1000 -> false end,
    Unlinked = receive {unlinked, Owner, Value} -> Value after 3000 -> exit(unlink_timeout) end,
    receive {'DOWN', OwnerRef, process, Owner, normal} -> {Traced, Unlinked}
    after 3000 -> exit(owner_timeout) end.
"#
    .replace("{driver_dir}", driver_dir);
    let beam = reference.compile_named(module, &source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &beam);
    let actual = vm.eval_scheduled(module, "run", &[], 2).unwrap();
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn port_reply_fragment_words_match_otp() {
    let reference = RefErl::start().expect("start OTP reference");
    let scratch = ScratchDir::new();
    let _driver = compile_driver(scratch.path(), &otp_root());
    let driver_dir = scratch.path().to_str().expect("scratch path is UTF-8");
    assert!(driver_dir.is_ascii() && !driver_dir.contains('"'));
    let module = "port_reply_fragment_words_diff";
    let source = r#"
-module(port_reply_fragment_words_diff).
-export([run/0]).

run() ->
    ok = erl_ddll:load_driver("{driver_dir}", "port_exit_race_drv"),
    Parent = self(),
    {Pid, Ref} = spawn_opt(fun() -> Parent ! {self(), probe()} end,
                           [monitor, {message_queue_data, off_heap}, {min_heap_size, 28690}]),
    Result = receive {Pid, Stats} -> Stats end,
    receive {'DOWN', Ref, process, Pid, normal} -> Result end.

probe() ->
    Port = open_port({spawn_driver, "port_exit_race_drv"}, [binary]),
    Before = stats(),
    true = erlang:port_command(Port, <<"echo">>),
    receive {Port, {data, <<"echo">>}} -> ok end,
    After = stats(),
    true = erlang:port_close(Port),
    {Before, After}.

stats() ->
    {garbage_collection_info, Info} = process_info(self(), garbage_collection_info),
    {garbage_collection, Gc} = process_info(self(), garbage_collection),
    {proplists:get_value(mbuf_size, Info), proplists:get_value(minor_gcs, Gc)}.
"#
    .replace("{driver_dir}", driver_dir);
    let beam = reference.compile_named(module, &source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = match reference
        .call_opts(module, "run", &[], &CallOptions::default())
        .result
    {
        CallResult::Ok(term) => term,
        other => panic!("OTP port reply failed: {other:?}"),
    };
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &beam);
    let actual = vm.eval_scheduled(module, "run", &[], 10).unwrap();
    similar_asserts::assert_eq!(expected, actual.term);
}
