//! `re:run` yields between PCRE2 loop budgets, so a process stuck in a long match can be killed.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;

const MODULE: &str = "re_run_yield";
const SOURCE: &str = r#"
-module(re_run_yield).
-export([kill/0, same_result/0, kill_internal/0, internal_result/0, edge_cases/0,
         sub_binaries/0, sub_binary_fallbacks/0, unicode_global/0, trapping_result/0,
         configured_budget/0]).
kill() ->
    Subject = binary:copy(<<"hejsan">>, 100000),
    {ok, Compiled} = re:compile(<<"\\w+\\d">>, []),
    [begin
         {Pid, MRef} = spawn_monitor(fun() -> re:run(Subject, RE) end),
         erlang:yield(),
         exit(Pid, kill),
         receive {'DOWN', MRef, process, Pid, Reason} -> Reason after 5000 -> timeout end
     end || RE <- [<<"\\w+\\d">>, Compiled]].
kill_internal() ->
    Subject = binary:copy(<<"hejsan">>, 100000),
    {Pid, MRef} = spawn_monitor(fun() -> re:internal_run(Subject, <<"\\w+\\d">>, [], true) end),
    erlang:yield(),
    exit(Pid, kill),
    receive {'DOWN', MRef, process, Pid, Reason} -> Reason after 5000 -> timeout end.
internal_result() ->
    S = binary:copy(<<"abc123 def456 ">>, 2000),
    [re:internal_run(S, <<"\\d+">>, [{capture, all, binary}], true),
     re:internal_run(S, <<"[a-z]+">>, [{offset, 40}], false),
     (try re:internal_run(S, <<"\\d+">>, [], unknown) catch error:E -> {caught, E} end)].
same_result() ->
    S = binary:copy(<<"abc123 def456 ">>, 2000),
    [re:run(S, <<"\\d+">>, [global, {capture, all, binary}]),
     re:run(S, <<"x*">>, [global]),
     re:run(S, <<"(?<n>[a-z]+)(\\d)">>, [{capture, all_names, list}])].
edge_cases() ->
    [(try re:run([<<"ap">>|$a], <<"(p)">>, []) catch error:badarg -> badarg end),
     re:run("Xabcdefghi", "abc\\K|def\\K", [global]),
     re:replace("Xabcdefghi", "abc\\K|def\\K", "\\1e&&X&vW", [global]),
     re:split("Xabcdefghi", "abc\\K|def\\K", [{parts, 2}]),
     re:run("a\nb\nc", "^", [multiline, global]),
     re:replace("a\nb\nc", "^", "prefix&", [multiline, global])].
sub_binaries() ->
    Bin = << <<I>> || I <- lists:seq(1, 4096) >>,
    {match, [B, C]} = re:run(Bin, "a(.+)$", [{capture, all, binary}]),
    {match, [D]} = re:run(Bin, "a(.+)$", [{capture, [1], binary}]),
    {binary:referenced_byte_size(B), binary:referenced_byte_size(C),
     binary:referenced_byte_size(D)}.
sub_binary_fallbacks() ->
    Data = <<"abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ">>,
    <<_:1, Unaligned:((byte_size(Data) * 8))/bitstring, _:7>> = <<0:1, Data/binary, 0:7>>,
    Small = <<"abcdefghijklmnopqrstuvwxyz0123456789">>,
    {match, [U]} = re:run(Unaligned, "(cdefgh)", [{capture, [1], binary}]),
    {match, [S]} = re:run(Small, "(cdefgh)", [{capture, [1], binary}]),
    {binary:referenced_byte_size(U), binary:referenced_byte_size(S)}.
unicode_global() ->
    {ok, Compiled} = re:compile("é", [unicode]),
    [re:run("éaé", "é", [unicode, global, {capture, all, list}]),
     re:run("éaé", Compiled, [global, {capture, all, binary}])].
trapping_result() ->
    Subject = binary:copy(<<"a">>, 1000000),
    re:run(Subject, <<"^a+$">>, [{capture, none}]).
configured_budget() ->
    _ = erts_debug:set_internal_state(available_internal_state, true),
    Previous = erts_debug:set_internal_state(re_loop_limit, 512),
    try
        Limited = measure(fun() ->
            re:run(binary:copy(<<"a">>, 32768), <<"^a+$">>, [{capture, none}])
        end),
        _ = erts_debug:set_internal_state(re_loop_limit, default),
        Default = measure(fun() ->
            re:run(binary:copy(<<"a">>, 32768), <<"^a+$">>, [{capture, none}])
        end),
        {Limited, Default}
    after
        erts_debug:set_internal_state(re_loop_limit, Previous)
    end.
measure(Fun) ->
    Parent = self(),
    Pid = spawn(fun() ->
        Parent ! {ready, self()},
        receive go -> ok end,
        erlang:yield(),
        {reductions, R0} = process_info(self(), reductions),
        Result = Fun(),
        {reductions, R1} = process_info(self(), reductions),
        Parent ! {measured, Result, R1 - R0}
    end),
    receive {ready, Pid} -> ok end,
    1 = erlang:trace(Pid, true, [running, {tracer, Parent}]),
    Pid ! go,
    receive
        {measured, Result, Reds} -> {Result, Reds, schedule_ins(Pid, 0)}
    after 10000 -> timeout
    end.
schedule_ins(Pid, Count) ->
    receive
        {trace, Pid, in, _} -> schedule_ins(Pid, Count + 1);
        {trace, Pid, _, _} -> schedule_ins(Pid, Count)
    after 200 -> Count
    end.
"#;

fn both(function: &str) -> (CallResult, CallResult) {
    let reference = RefErl::start().expect("OTP 29.1.1");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let expected = reference.call(MODULE, function, &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled(MODULE, function, &[], 2)
        .map(|outcome| CallResult::Ok(outcome.term))
        .unwrap_or_else(|error| CallResult::TransportError(format!("{error:?}")));
    (expected, actual)
}

#[test]
fn a_long_match_can_be_killed() {
    let (expected, actual) = both("kill");
    similar_asserts::assert_eq!(expected, actual);
}

#[test]
fn internal_run_traps_with_the_restart_state() {
    for function in ["kill_internal", "internal_result"] {
        let (expected, actual) = both(function);
        similar_asserts::assert_eq!(expected, actual, "{function}");
    }
}

#[test]
fn sliced_matches_give_the_same_result() {
    let (expected, actual) = both("same_result");
    similar_asserts::assert_eq!(expected, actual);
}

#[test]
fn global_empty_matches_and_improper_iodata_match_erts() {
    let (expected, actual) = both("edge_cases");
    similar_asserts::assert_eq!(expected, actual);
}

#[test]
fn unicode_global_inputs_trap_through_urun_and_grun_like_erts() {
    let (expected, actual) = both("unicode_global");
    similar_asserts::assert_eq!(expected, actual);
}

#[test]
fn binary_captures_keep_or_copy_the_subject_as_erts_does() {
    for function in ["sub_binaries", "sub_binary_fallbacks"] {
        let (expected, actual) = both(function);
        similar_asserts::assert_eq!(expected, actual, "{function}");
    }
}

#[test]
fn a_large_match_resumes_through_the_hidden_trap_export() {
    let (expected, actual) = both("trapping_result");
    similar_asserts::assert_eq!(expected, actual);
}

#[test]
fn configured_loop_limit_controls_regex_reductions() {
    let (expected, actual) = both("configured_budget");
    let measurements = |label: &str, result: &CallResult| {
        let CallResult::Ok(OwnedTerm::Tuple(pairs)) = result else {
            panic!("{label}: expected measurements, got {result:?}");
        };
        assert_eq!(pairs.len(), 2, "{label}");
        pairs
            .iter()
            .map(|pair| {
                let OwnedTerm::Tuple(values) = pair else {
                    panic!("{label}: expected measurement tuple, got {pair:?}");
                };
                let [
                    result,
                    OwnedTerm::Int(reductions),
                    OwnedTerm::Int(schedules),
                ] = values.as_slice()
                else {
                    panic!("{label}: malformed measurement {pair:?}");
                };
                similar_asserts::assert_eq!(result, &OwnedTerm::atom("match"));
                (*reductions, *schedules)
            })
            .collect::<Vec<_>>()
    };
    let expected = measurements("OTP", &expected);
    let actual = measurements("Arinsal", &actual);
    for (label, measurements) in [("OTP", &expected), ("Arinsal", &actual)] {
        assert!(
            measurements[0].1 > measurements[1].1,
            "{label}: configured limit did not add trap slices: {measurements:?}"
        );
    }
    similar_asserts::assert_eq!(expected[0].0, actual[0].0);
    similar_asserts::assert_eq!(expected[1].0, actual[1].0);
}
