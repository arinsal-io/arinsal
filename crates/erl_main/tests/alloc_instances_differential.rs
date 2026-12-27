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

/// OTP destroys one cached segment per check, Arinsal all that nobody needed since the check
/// before (docs/runtime/segment-cache.md). In both the caches of a scheduler and of the instance
/// without one are empty some seconds after the last use, and no check is made after that.
///
/// The checks are counted from a look at the caches after the last segment was freed. The timer
/// of one second can fire between the two, so the look gives what is still cached, and the checks
/// after it are counted against that: OTP makes one for each segment, Arinsal at most two
/// (the first can be the one that sees them freed, the second destroys them and is the last).
#[test]
fn mseg_cache_checks_empty_the_cache_of_each_owner_as_in_otp() {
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
        Freed = Snapshot(),
        timer:sleep(4500),
        Empty = Snapshot(),
        timer:sleep(2500),
        Idle = Snapshot(),
        [io:format("~w ~w ~w ~w ~w ~w~n",
                   [Ix, Segments, EmptyChecks - Checks, EmptyEvictions - Evictions, Remaining,
                    IdleChecks - EmptyChecks])
         || {{Ix, Checks, Evictions, Segments}, {Ix, EmptyChecks, EmptyEvictions, Remaining},
             {Ix, IdleChecks, _, _}} <- lists:zip3(Freed, Empty, Idle),
            Ix =< 1],
        halt().
    "#;
    // Binary carriers use ix 0; the pinned workers' heap carriers use ix 1. erts cannot bind
    // schedulers on Darwin (`+sbt db` is "not supported"); the workers are pinned with
    // `{scheduler, 1}` either way.
    #[cfg(not(target_os = "macos"))]
    let flags = ["+S", "2", "+sbt", "db", "+MMmcs", "3", "+MBt", "false"];
    #[cfg(target_os = "macos")]
    let flags = ["+S", "2", "+MMmcs", "3", "+MBt", "false"];
    // Per instance: segments cached at the look, checks and destroyed segments after it,
    // segments left, checks after the cache was empty.
    let aging = |runtime: &str| -> Vec<[usize; 6]> {
        let output = run(runtime, &flags, CHECK);
        let rows = output.lines().map(|line| {
            let numbers: Vec<usize> = line
                .split(' ')
                .map(|number| number.parse().expect("a count"))
                .collect();
            numbers.try_into().expect("six counts")
        });
        rows.collect()
    };
    for (ix, row) in aging("erl").into_iter().enumerate() {
        let [instance, cached, checks, destroyed, left, idle_checks] = row;
        assert_eq!(instance, ix);
        assert!(cached > 0, "erl {row:?}");
        assert_eq!((checks, destroyed), (cached, cached), "erl {row:?}");
        assert_eq!((left, idle_checks), (0, 0), "erl {row:?}");
    }
    for (ix, row) in aging("arinsal").into_iter().enumerate() {
        let [instance, cached, checks, destroyed, left, idle_checks] = row;
        assert_eq!(instance, ix);
        assert!(cached > 0 && destroyed > 0, "{row:?}");
        assert!((1..=2).contains(&checks), "{row:?}");
        assert_eq!((left, idle_checks), (0, 0), "{row:?}");
    }
}

/// OTP never checks the caches of the dirty allocator instances (`+Mdai`): the segments that
/// collections on dirty schedulers freed stay for the life of the node. Arinsal checks them with
/// instance 0 (docs/runtime/segment-cache.md).
#[test]
fn the_caches_of_dirty_instances_are_emptied() {
    const CHECK: &str = r#"
        Dirty = fun() ->
            S = erlang:system_info(schedulers),
            lists:sum([N || {instance, I, L} <- erlang:system_info({allocator, mseg_alloc}),
                            I > S, {memkind, M} <- L, {status, St} <- M,
                            {cached_segments, N} <- St])
        end,
        Collect = fun(K) ->
            {_, M} = spawn_monitor(fun() ->
                L = lists:seq(1, K), erlang:garbage_collect(), K = length(L)
            end),
            receive {'DOWN', M, _, _, normal} -> ok end
        end,
        [Collect(K * 250000) || _ <- lists:seq(1, 3), K <- lists:seq(1, 8)],
        Used = Dirty(),
        timer:sleep(4500),
        io:format("~p", [{Used > 0, Dirty() > 0}]),
        halt().
    "#;
    let flags = ["+S", "2", "+SDcpu", "2", "+Mdai", "max"];
    assert_eq!(run("erl", &flags, CHECK).trim(), "{true,true}");
    assert_eq!(run("arinsal", &flags, CHECK).trim(), "{true,false}");
}

/// OTP 29.1.1 gives the free blocks of a fixed size back only when the scheduler has no other aux
/// work at that moment (`handle_fix_alloc`, erl_process.c, clears its flags before it passes them
/// on). The check of the segment cache is asked for by the same timer, so a scheduler that frees
/// a large block now and then keeps them all. Arinsal gives them back
/// (docs/runtime/resident-memory.md).
#[test]
fn fixed_size_blocks_go_back_while_the_segment_cache_is_in_use() {
    const CHECK: &str = r#"
        Held = fun() ->
            [B] = [B || {instance, 1, L} <- erlang:system_info({allocator, fix_alloc}),
                        {mbcs, M} <- L, {blocks, B} <- M],
            {fix_alloc, C} = lists:keyfind(fix_alloc, 1, B),
            element(2, lists:keyfind(count, 1, C))
        end,
        Large = fun Loop() -> _ = binary:copy(<<0>>, 1 bsl 20), timer:sleep(100), Loop() end,
        spawn_opt(Large, [{scheduler, 1}]),
        timer:sleep(1500),
        Ps = [spawn_opt(fun() -> receive stop -> ok end end, [{scheduler, 1}])
              || _ <- lists:seq(1, 900)],
        timer:sleep(300),
        With = Held(),
        [P ! stop || P <- Ps],
        timer:sleep(4500),
        io:format("~p", [With - Held() > 800]),
        halt().
    "#;
    let flags = ["+S", "1"];
    assert_eq!(run("erl", &flags, CHECK).trim(), "false");
    assert_eq!(run("arinsal", &flags, CHECK).trim(), "true");
}
