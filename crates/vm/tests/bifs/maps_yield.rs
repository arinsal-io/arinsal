//! Large map constructors and `maps:merge/2` yield inside big inputs and must match erts,
//! including projection order, duplicate handling and the final merged map.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;

const SOURCE: &str = r#"
-module(maps_yield_diff).
-export([build/0, merge/0, merge_internal_node/0, trap_count/0]).
%% Keys of several shapes so that many hash prefixes occur (atoms are left out: their
%% internal hash differs from erts, which changes only the entry order).
keys(N) ->
  [case I rem 5 of
     0 -> I;
     1 -> {I, I};
     2 -> integer_to_binary(I);
     3 -> I * 1.5;
     4 -> [I, I + 1]
   end || I <- lists:seq(1, N)].
build() ->
  [begin
     Ks = keys(N),
     Pairs = [{K, I} || {I, K} <- lists:zip(lists:seq(1, length(Ks)), Ks)],
     M1 = maps:from_list(Pairs),
     M2 = maps:from_keys(Ks, v),
     Dups = maps:from_list([{I rem 40, I} || I <- lists:seq(1, N)]),
     Same = maps:from_keys(lists:duplicate(N, x), y),
     H = fun erlang:phash2/1,
     {N, map_size(M1), H(M1), H(M2), H(Dups), H(Same), H(maps:keys(M1)), H(maps:values(M1)),
      H(maps:keys(M2)), H(maps:values(M2)), H(maps:keys(Dups)), H(maps:values(Dups)),
      M1 =:= maps:from_list(maps:to_list(M1)), maps:keys(M1) =:= [K || {K, _} <- maps:to_list(M1)]}
   end || N <- [0, 1, 32, 33, 34, 100, 129, 1000, 5000, 20000]].
merge() ->
  A = maps:from_list([{K, K} || K <- lists:seq(1, 60000)]),
  B = maps:from_list([{K, -K} || K <- lists:seq(30001, 90000)]),
  M = maps:merge(A, B),
  {map_size(M), erlang:phash2(M), maps:get(1, M), maps:get(30001, M), maps:get(90000, M)}.
merge_internal_node() ->
  Map = maps:from_list([{K,K} || K <- lists:seq(1, 100)]),
  [Node|_] = [T || T <- erts_internal:map_hashmap_children(Map), is_map(T)],
  Same = erts_debug:same(Node, maps:merge(Node, Node)),
  Left = try maps:merge(Node, #{}) of _ -> accepted catch error:{badmap,Node} -> badmap end,
  Right = try maps:merge(#{}, Node) of _ -> accepted catch error:{badmap,Node} -> badmap end,
  {Same, Left, Right}.
%% Number of schedule-outs inside the five BIFs for a 60000 element input.
trap_count() ->
  Ks = lists:seq(1, 60000),
  Pairs = [{K, K} || K <- Ks],
  A = maps:from_list(Pairs),
  B = maps:from_list([{K, -K} || K <- lists:seq(30001, 90000)]),
  [begin
     Me = self(),
     Tr = spawn(fun() -> tracer(Me, 0) end),
     {Pid, Mon} = spawn_monitor(fun() ->
        erlang:trace(self(), true, [running, {tracer, Tr}]),
        F(),
        ok end),
     receive {'DOWN', Mon, process, Pid, normal} -> ok end,
     TD = erlang:trace_delivered(Pid),
     receive {trace_delivered, Pid, TD} -> ok end,
     Tr ! {done, Fn},
     receive {Fn, Outs} -> Outs end
   end || {Fn, F} <- [{from_list, fun() -> maps:from_list(Pairs) end},
                      {from_keys, fun() -> maps:from_keys(Ks, v) end},
                      {keys, fun() -> maps:keys(maps:from_keys(Ks, v)) end},
                      {keys_only, fun() -> maps:keys(A) end},
                      {values, fun() -> maps:values(maps:from_list(Pairs)) end},
                      {values_only, fun() -> maps:values(A) end},
                      {merge, fun() -> maps:merge(A, B) end}]].
tracer(Me, N) ->
  receive
    {trace, _, out, {maps, F, _}} when F =:= from_list; F =:= from_keys; F =:= keys;
                                       F =:= values ->
      tracer(Me, N + 1);
    {trace, _, out, {maps, merge, _}} ->
      tracer(Me, N + 1);
    {trace, _, _, _} -> tracer(Me, N);
    {done, Fn} -> Me ! {Fn, N}
  end.
"#;

#[test]
fn yielding_map_bifs_match_otp_29() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping maps_yield differential scenarios");
        return;
    };
    let beam = reference
        .compile_named("maps_yield_diff", SOURCE, &[])
        .unwrap();
    reference.load("maps_yield_diff", &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    for function in ["build", "merge", "merge_internal_node"] {
        let expected = reference.call("maps_yield_diff", function, &[]);
        let actual = vm
            .eval_scheduled("maps_yield_diff", function, &[], 2)
            .unwrap_or_else(|error| panic!("{function}: {error}"));
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term), "{function}");
    }

    // erts_qsort seeds its pivot from scheduler-local random state, the compare
    // function pointer and the input array address (`utils.c:3681-3688`, called by
    // `erl_map.c:777`), so constructor yields vary between otherwise equal OTP runs of
    // this workload (from_list 12 in 77% of runs, 13 in 23%, 14 rarely). One draw is
    // therefore not bounded by the range of other draws, in erl either: sample both
    // sides and require each median inside the other side's range. The sample count keeps
    // that from failing erl against erl: resampling 4000 erl samples (each column 77% / 23%),
    // 15 draws a side failed 0.16% of runs and 31 none of 400000. Projection-only and
    // merge counts do not use that randomized construction path and must be equal.
    const SAMPLES: usize = 31;
    let reference_counts: Vec<_> = (0..SAMPLES)
        .map(|_| trap_counts(reference.call("maps_yield_diff", "trap_count", &[])))
        .collect();
    let actual_counts: Vec<_> = (0..SAMPLES)
        .map(|_| {
            let actual = vm
                .eval_scheduled("maps_yield_diff", "trap_count", &[], 2)
                .unwrap_or_else(|error| panic!("trap_count: {error}"));
            trap_counts(CallResult::Ok(actual.term))
        })
        .collect();
    eprintln!("maps_yield trap_count: OTP samples {reference_counts:?}; Arinsal {actual_counts:?}");
    let sorted = |counts: &[Vec<i64>], index: usize| {
        let mut column: Vec<i64> = counts.iter().map(|sample| sample[index]).collect();
        column.sort_unstable();
        column
    };
    for index in [0, 1, 2, 4] {
        let expected = sorted(&reference_counts, index);
        let actual = sorted(&actual_counts, index);
        let within = |column: &[i64], value| (column[0]..=column[SAMPLES - 1]).contains(&value);
        assert!(
            within(&expected, actual[SAMPLES / 2]) && within(&actual, expected[SAMPLES / 2]),
            "qsort-affected trap count at {index}: OTP {expected:?}, Arinsal {actual:?}"
        );
    }
    for index in [3, 5, 6] {
        let expected = sorted(&reference_counts, index);
        similar_asserts::assert_eq!(
            vec![expected[0]; SAMPLES],
            expected,
            "deterministic OTP trap count at {index}"
        );
        similar_asserts::assert_eq!(
            expected,
            sorted(&actual_counts, index),
            "deterministic trap count at {index}"
        );
    }
}

fn trap_counts(result: CallResult) -> Vec<i64> {
    let CallResult::Ok(OwnedTerm::List { elems, tail }) = &result else {
        panic!("trap_count returned an unexpected result: {result:?}");
    };
    assert!(matches!(tail.as_ref(), OwnedTerm::Nil));
    let counts = elems
        .iter()
        .map(|term| match term {
            OwnedTerm::Int(count) => *count,
            other => panic!("trap_count returned a non-integer: {other:?}"),
        })
        .collect::<Vec<_>>();
    similar_asserts::assert_eq!(counts.len(), 7, "trap_count returned an unexpected shape");
    counts
}
