//! `erlang:system_info({allocator, A})` reports as many instances as OTP 29.1.1 for the same
//! scheduler and dirty allocator instance flags.

use similar_asserts::assert_eq;

const PROBE: &str = "As = erlang:system_info(alloc_util_allocators), \
    io:format(\"~s~n\", [string:join([atom_to_list(A) ++ \":\" ++ \
    integer_to_list(length([I || I = {instance, _, _} <- erlang:system_info({allocator, A})])) \
    || A <- As], \",\")]), halt().";

fn run(runtime: &str, flags: &[&str], probe: &str) -> String {
    let mut command = if runtime == "erl" {
        arinsal_difftest::reference::erl().expect("reference OTP emulator")
    } else {
        let mut command = arinsal_difftest::child::timeout();
        command.arg("30").arg(env!("CARGO_BIN_EXE_arinsal"));
        command
    };
    let output = command
        .arg("-noshell")
        .args(flags)
        .args(["-eval", probe])
        .env("ERL_AFLAGS", "")
        .env("ERL_FLAGS", "")
        .env("ERL_ZFLAGS", "")
        .env("ERL_OTP29_FLAGS", "")
        .env("ERL_CRASH_DUMP", "/dev/null")
        .output()
        .expect("run probe");
    assert!(
        output.status.success(),
        "{runtime} {flags:?} exited {:?}: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("UTF-8 probe output")
}

fn compare(flags: &[&str]) {
    assert_eq!(
        run("arinsal", flags, PROBE),
        run("erl", flags, PROBE),
        "flags {flags:?}"
    );
}

#[test]
fn one_scheduler_has_one_instance_per_scheduler_plus_global() {
    compare(&["+S", "1"]);
}

#[test]
fn four_schedulers() {
    compare(&["+S", "4"]);
}

#[test]
fn default_scheduler_count() {
    compare(&[]);
}

#[test]
fn dirty_allocator_instances_add_to_the_count() {
    compare(&["+S", "4:2", "+Mdai", "2"]);
    compare(&["+S", "3", "+SDcpu", "2", "+Mdai", "max"]);
}

#[test]
fn dirty_allocator_instances_are_limited_to_the_dirty_cpu_schedulers() {
    compare(&["+S", "2", "+SDcpu", "2", "+Mdai", "100"]);
}

#[test]
fn temp_alloc_options_match_otp() {
    const OPTIONS: &str = "io:format(\"~p\", [[{I, proplists:get_value(options, P)} \
        || {instance, I, P} <- erlang:system_info({allocator, temp_alloc})]]), halt().";
    assert_eq!(run("arinsal", &[], OPTIONS), run("erl", &[], OPTIONS));
}

#[test]
fn mseg_allocator_options_match_otp() {
    const OPTIONS: &str = r#"
        Options = [{I, proplists:get_value(options, P)}
                   || {instance, I, P} <- erlang:system_info({allocator, mseg_alloc})],
        io:format("~w~n", [Options]), halt().
    "#;
    let flags = ["+S", "2", "+SDcpu", "2", "+Mdai", "2", "+MMmcs", "5"];
    assert_eq!(run("arinsal", &flags, OPTIONS), run("erl", &flags, OPTIONS));
}

#[test]
fn mseg_cache_check_evicts_three_segments_per_owner_like_otp() {
    const CHECK: &str = r#"
        Snapshot = fun() ->
            [begin
                 M = proplists:get_value(memkind, Info),
                 Calls = proplists:get_value(calls, M),
                 Status = proplists:get_value(status, M),
                 {mseg_check_cache, 0, Checks} = lists:keyfind(mseg_check_cache, 1, Calls),
                 {mseg_destroy, 0, Evictions} = lists:keyfind(mseg_destroy, 1, Calls),
                 {Ix, Checks, Evictions, proplists:get_value(cached_segments, Status)}
             end || {instance, Ix, Info} <- erlang:system_info({allocator, mseg_alloc})]
        end,
        {Worker, WorkerRef} = spawn_opt(fun() ->
            Parent = self(),
            Heaps = [spawn_opt(fun() ->
                         Binary = binary:copy(<<I>>, (6 + I) * 1024 * 1024),
                         Parent ! {ready, self()},
                         receive stop -> I = binary:at(Binary, byte_size(Binary) - 1) end
                     end, [monitor, {scheduler, 1}, {min_heap_size, 90000}])
                     || I <- lists:seq(1, 3)],
            [receive {ready, Pid} -> ok end || {Pid, _} <- Heaps],
            [begin Pid ! stop, receive {'DOWN', Ref, process, Pid, normal} -> ok end end
             || {Pid, Ref} <- Heaps]
        end, [monitor, {scheduler, 1}]),
        receive {'DOWN', WorkerRef, process, Worker, normal} -> ok end,
        Before = Snapshot(),
        timer:sleep(4500),
        After = Snapshot(),
        Aging = [{Ix, NewChecks - Checks, NewEvictions - Evictions, Segments - Remaining}
                 || {{Ix, Checks, Evictions, Segments},
                     {Ix, NewChecks, NewEvictions, Remaining}} <- lists:zip(Before, After),
                    Ix =< 1],
        io:format("~w~n", [Aging]), halt().
    "#;
    // Binary carriers use ix 0; the pinned workers' heap carriers use ix 1. erts cannot bind
    // schedulers on Darwin (`+sbt db` is "not supported"); the workers are pinned with
    // `{scheduler, 1}` either way.
    #[cfg(not(target_os = "macos"))]
    let flags = ["+S", "2", "+sbt", "db", "+MMmcs", "3", "+MBt", "false"];
    #[cfg(target_os = "macos")]
    let flags = ["+S", "2", "+MMmcs", "3", "+MBt", "false"];
    let otp = run("erl", &flags, CHECK);
    assert_eq!(otp.trim(), "[{0,3,3,3},{1,3,3,3}]");
    assert_eq!(run("arinsal", &flags, CHECK), otp);
}
