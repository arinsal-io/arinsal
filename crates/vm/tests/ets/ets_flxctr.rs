//! `ets:info` size and memory during concurrent writes, against the snapshot protocol of
//! erl_flxctr.c in `erl`.

use arinsal_difftest::{CallOptions, CallResult, RefErl};
use similar_asserts::assert_eq;

const SOURCE: &str = r#"
-module(ets_flxctr_diff).
-export([quiet/0, concurrent/0, repeated/0, info_list/0, trap_args/0, info_deleted/0,
         requester_exit/0, grouped_snapshots/0, reader_groups/0, empty_read_concurrent_tables/0, catree_memory/0]).
reader_groups() ->
  erlang:system_info(reader_groups_map).
empty_read_concurrent_tables() ->
  [begin
     T = ets:new(t, [{decentralized_counters, false} | Opts]),
     Words = ets:info(T, memory),
     true = ets:delete(T),
     Words
   end || Opts <- [[ordered_set, {write_concurrency, true}],
                   [set, {read_concurrency, true}],
                   [ordered_set, {write_concurrency, true}, {read_concurrency, true}]]].
%% CA-tree memory is the table counter: base and route nodes charge themselves through
%% erts_db_alloc / erts_schedule_db_free, so memory returns to the empty value once every
%% node a contended tree split into has been freed again.
catree_memory() ->
  [begin
     T = ets:new(t, Opts),
     Empty = ets:info(T, memory),
     ets:insert(T, [{I, I} || I <- lists:seq(1, 10)]),
     Filled = ets:info(T, memory),
     ets:delete_all_objects(T),
     Cleared = ets:info(T, memory),
     Me = self(),
     Ps = [spawn_link(fun() ->
                          [ets:insert(T, {{W, I}, I}) || I <- lists:seq(1, 4000)],
                          Me ! {done, self()}
                      end) || W <- lists:seq(1, 8)],
     [receive {done, P} -> ok end || P <- Ps],
     true = ets:info(T, memory) > Empty,
     ets:delete_all_objects(T),
     {Opts, Empty, Filled, Cleared =:= Empty, ets:info(T, memory) =:= Empty}
   end || Opts <- [[ordered_set, public, {write_concurrency, true}],
                   [ordered_set, public, {write_concurrency, true}, {read_concurrency, true}],
                   [ordered_set, public, {write_concurrency, true}, {decentralized_counters, false}]]].
kinds() ->
  [{set, [set, public]},
   {set_decentralized, [set, public, {write_concurrency, true}, {decentralized_counters, true}]},
   {set_auto, [set, public, {write_concurrency, auto}]},
   {ordered, [ordered_set, public]},
   {ordered_cacheline, [ordered_set, public, {write_concurrency, true}]},
   {ordered_centralized, [ordered_set, public, {write_concurrency, true}, {decentralized_counters, false}]},
   {bag, [bag, public, {write_concurrency, true}, {decentralized_counters, true}]}].
%% Quiet tables: every kind reports the same size, and memory once objects are in.
quiet() ->
  [begin
     T = ets:new(t, Opts),
     E = {ets:info(T, size), ets:info(T, memory) > 0},
     ets:insert(T, [{I, I} || I <- lists:seq(1, 1000)]),
     ets:delete(T, 7),
     {Name, E, ets:info(T, size), ets:info(T, memory) > 1000, ets:info(T, decentralized_counters)}
   end || {Name, Opts} <- kinds()].
%% Inserts from several processes, then the exact size from the snapshot.
concurrent() ->
  [begin
     T = ets:new(t, Opts),
     Me = self(),
     Ps = [spawn_link(fun() ->
                          [ets:insert(T, {{W, I}, I}) || I <- lists:seq(1, 2000)],
                          [ets:delete(T, {W, I}) || I <- lists:seq(1, 2000, 2)],
                          Me ! {done, self()}
                      end) || W <- lists:seq(1, 8)],
     [receive {done, P} -> ok end || P <- Ps],
     {Name, ets:info(T, size), ets:info(T, memory) > 8000, proplists:get_value(size, ets:info(T))}
   end || {Name, Opts} <- kinds()].
%% Size reads racing with the writers: every read is a consistent snapshot, so it never
%% exceeds the final size and never shrinks while only inserting.
repeated() ->
  [begin
     T = ets:new(t, Opts),
     Me = self(),
     Ps = [spawn_link(fun() ->
                          [ets:insert(T, {{W, I}, I}) || I <- lists:seq(1, 1500)],
                          Me ! {done, self()}
                      end) || W <- lists:seq(1, 4)],
     Sizes = poll(T, Ps, []),
     [receive {done, P} -> ok end || P <- Ps],
     Final = ets:info(T, size),
     {Name, Final, lists:all(fun(S) -> S =< Final end, Sizes), monotonic(Sizes)}
   end || {Name, Opts} <- kinds()].
poll(T, Ps, Acc) ->
  case erlang:is_process_alive(hd(Ps)) of
    true -> poll(T, Ps, [ets:info(T, size) | Acc]);
    false -> lists:reverse(Acc)
  end.
monotonic([A, B | Rest]) -> A =< B andalso monotonic([B | Rest]);
monotonic(_) -> true.
grouped_snapshots() ->
  T = ets:new(t, [set, public, {write_concurrency, true}, {decentralized_counters, true}]),
  Empty = ets:info(T, memory),
  Me = self(),
  Ps = [spawn_link(fun() ->
                       true = ets:insert(T, {{W, 0}, 0}),
                       Me ! {ready, self()},
                       receive go -> ok end,
                       [begin true = ets:insert(T, {{W, I}, I}), erlang:yield() end
                        || I <- lists:seq(1, 31)],
                       Me ! {done, self()}
                   end) || W <- lists:seq(1, 4)],
  [receive {ready, P} -> ok end || P <- Ps],
  Ready = {ets:info(T, size), ets:info(T, memory)},
  [P ! go || P <- Ps],
  Reads = [{ets:info(T, size), ets:info(T, memory)} || _ <- lists:seq(1, 16)],
  [receive {done, P} -> ok end || P <- Ps],
  FinalSize = ets:info(T, size),
  FinalMemory = ets:info(T, memory),
  {Empty, Ready, FinalSize, FinalMemory,
   monotonic([S || {S, _} <- Reads]),
   monotonic([M || {_, M} <- Reads]),
   lists:all(fun({S, M}) -> S >= 4 andalso S =< FinalSize andalso
                            M >= element(2, Ready) andalso M =< FinalMemory end, Reads)}.
info_list() ->
  [begin
     T = ets:new(t, Opts),
     ets:insert(T, [{I, I} || I <- lists:seq(1, 100)]),
     I = ets:info(T),
     {Name, proplists:get_value(size, I), proplists:get_value(memory, I) > 100}
   end || {Name, Opts} <- kinds()].
%% The trap state of ets:info/1 and /2 is not a user value.
trap_args() ->
  T = ets:new(t, [set, public, {write_concurrency, true}, {decentralized_counters, true}]),
  ets:insert(T, {a, 1}),
  R = try ets:info(T, no_such_item) catch error:badarg -> badarg end,
  {R, ets:info(T, size), ets:info(T, name), try ets:info(make_ref(), size) catch error:badarg -> badarg end}.
info_deleted() ->
  T = ets:new(t, [set, public, {write_concurrency, true}, {decentralized_counters, true}]),
  ets:delete(T),
  {ets:info(T), ets:info(T, size), ets:info(T, memory)}.
requester_exit() ->
  T = ets:new(t, [set, public, {write_concurrency, true}, {decentralized_counters, true}]),
  true = ets:insert(T, [{I, I} || I <- lists:seq(1, 200)]),
  Parent = self(),
  Readers = [spawn_monitor(fun() ->
                               200 = ets:info(T, size),
                               Parent ! {reading, self()},
                               read_until_killed(T)
                           end) || _ <- lists:seq(1, 32)],
  [begin
     receive {reading, Pid} -> ok end,
     true = exit(Pid, kill),
     receive {'DOWN', Ref, process, Pid, killed} -> ok end
   end || {Pid, Ref} <- Readers],
  %% The surviving table must publish its counters even when the requester is gone.
  Info = ets:info(T),
  {proplists:get_value(size, Info), ets:info(T, size),
   proplists:get_value(memory, Info) =:= ets:info(T, memory)}.
read_until_killed(T) ->
  200 = ets:info(T, size),
  200 = proplists:get_value(size, ets:info(T)),
  read_until_killed(T).
"#;

#[test]
fn ets_flxctr_matches_otp_29() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping ets_flxctr differential scenarios");
        return;
    };
    let beam = reference
        .compile_named("ets_flxctr_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_flxctr_diff", &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    for function in [
        "quiet",
        "concurrent",
        "repeated",
        "info_list",
        "trap_args",
        "info_deleted",
        "requester_exit",
    ] {
        // Reference call budget: the concurrent scenarios take far longer than the default
        // under machine load.
        let expected = reference
            .call_opts(
                "ets_flxctr_diff",
                function,
                &[],
                &CallOptions {
                    timeout_ms: Some(120_000),
                    ..CallOptions::default()
                },
            )
            .result;
        let actual = vm
            .eval_scheduled("ets_flxctr_diff", function, &[], 4)
            .unwrap_or_else(|error| panic!("{function}: {error}"));
        assert_eq!(expected, CallResult::Ok(actual.term), "{function}");
    }
}

#[test]
fn ets_flxctr_group_limits_and_concurrent_info_match_otp_29() {
    let cases: &[&[&str]] = &[
        &["+S", "4", "+dcg0"],
        &["+S", "4", "+dcg2"],
        #[cfg(target_os = "linux")]
        &["+S", "4", "+dcg2", "+sbt", "ns"],
    ];
    for &flags in cases {
        let reference = RefErl::start_with_erl_args(flags).expect("OTP 29.1.1 reference runtime");
        let beam = reference
            .compile_named("ets_flxctr_diff", SOURCE, &[])
            .unwrap();
        reference.load("ets_flxctr_diff", &beam).unwrap();
        let expected = reference.call("ets_flxctr_diff", "grouped_snapshots", &[]);
        let actual =
            crate::common::peer_eval(flags, &[&beam], "ets_flxctr_diff:grouped_snapshots()");
        assert_eq!(expected, CallResult::Ok(actual), "{flags:?}");
    }
}

#[test]
fn ets_reader_groups_map_matches_otp_29() {
    let cases: &[&[&str]] = &[&["+S", "4:4", "+rg", "2"], &["+S", "4:4", "+rg100"]];
    for &flags in cases {
        let reference = RefErl::start_with_erl_args(flags).expect("OTP 29.1.1 reference runtime");
        let beam = reference
            .compile_named("ets_flxctr_diff", SOURCE, &[])
            .unwrap();
        reference.load("ets_flxctr_diff", &beam).unwrap();
        let expected = reference.call("ets_flxctr_diff", "reader_groups", &[]);
        let actual = crate::common::peer_eval(flags, &[&beam], "ets_flxctr_diff:reader_groups()");
        assert_eq!(expected, CallResult::Ok(actual), "{flags:?}");
    }
}

#[test]
fn ets_empty_read_concurrent_table_memory_matches_otp_29() {
    let flags = &["+S", "4:4", "+rg", "2"];
    let reference = RefErl::start_with_erl_args(flags).expect("OTP 29.1.1 reference runtime");
    let beam = reference
        .compile_named("ets_flxctr_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_flxctr_diff", &beam).unwrap();
    let expected = reference.call("ets_flxctr_diff", "empty_read_concurrent_tables", &[]);
    let actual = crate::common::peer_eval(
        flags,
        &[&beam],
        "ets_flxctr_diff:empty_read_concurrent_tables()",
    );
    assert_eq!(expected, CallResult::Ok(actual));
}

#[test]
fn ets_catree_memory_matches_otp_29() {
    let flags = &["+S", "4:4", "+rg", "2"];
    let reference = RefErl::start_with_erl_args(flags).expect("OTP 29.1.1 reference runtime");
    let beam = reference
        .compile_named("ets_flxctr_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_flxctr_diff", &beam).unwrap();
    let expected = reference.call("ets_flxctr_diff", "catree_memory", &[]);
    let actual = crate::common::peer_eval(flags, &[&beam], "ets_flxctr_diff:catree_memory()");
    assert_eq!(expected, CallResult::Ok(actual));
}
