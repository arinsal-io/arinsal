//! `ets:insert/2` and `ets:insert_new/2` of one object into a bag charge the key chain walk of
//! `db_put_hash` (`consumed_reds / ITERATIONS_PER_RED`, erl_db.c ets_insert_2), as erts does.

use arinsal_difftest::{CallResult, RefErl};

const SOURCE: &str = r#"
-module(ets_insert_reds_diff).
-export([reds/0, lists/0, places/0, slices/0, helper/0]).
reds(F) ->
  {reductions, R0} = process_info(self(), reductions),
  Res = F(),
  {reductions, R1} = process_info(self(), reductions),
  {Res, R1 - R0}.
reds() ->
  B = ets:new(b, [bag, public]),
  [ets:insert(B, {k, I}) || I <- lists:seq(1, 1000)],
  D = ets:new(d, [duplicate_bag, public]),
  [ets:insert(D, {k, I}) || I <- lists:seq(1, 1000)],
  S = ets:new(s, [set, public]),
  [ets:insert(S, {I, I}) || I <- lists:seq(1, 1000)],
  [reds(fun() -> ets:insert(B, {k, 0}) end),
   reds(fun() -> ets:insert(B, {k, 500}) end),
   reds(fun() -> ets:insert(B, [{k, 2000}]) end),
   reds(fun() -> ets:insert_new(B, {k, x}) end),
   reds(fun() -> ets:insert(B, [{k, I} || I <- lists:seq(5001, 5010)]) end),
   reds(fun() -> ets:insert(D, {k, 1}) end),
   reds(fun() -> ets:insert(S, {5, x}) end)].
%% Each call starts with a whole slice.
lists() ->
  [{Type, N, New, sliced(fun() ->
                            T = ets:new(t, [Type, {keypos, 1}]),
                            ets:insert(T, {seen}),
                            L = [{I rem 7, I} || I <- lists:seq(1, N)],
                            [reds(fun() -> ets:F(T, L) end) || F <- New]
                          end)}
   || Type <- [set, ordered_set, bag, duplicate_bag], N <- [2, 3, 7, 8, 16, 100, 1000, 5000],
      New <- [[insert], [insert_new], [insert, insert], [insert, insert_new]]].
%% The insert starts with Left reductions of the slice left, so that each of its loops is the one
%% that gives the slice up. Rows of the same key stand in the table before it.
places() ->
  [{Type, Old, N, Keys, F,
    [sliced(fun() ->
              T = filled(Type, Old),
              L = list(Keys, Old, N),
              erlang:yield(),
              erlang:bump_reductions(4000 - Left),
              reds(fun() -> ets:F(T, L) end)
            end) || Left <- lists:seq(1, 9)]}
   || Type <- [set, ordered_set, bag, duplicate_bag], Old <- [0, 3, 20],
      N <- [2, 3, 5, 8, 9, 10, 11, 17, 24, 100], Keys <- [new, same, other], F <- [insert, insert_new]].
%% From one slice to several: by the length of the list and by the rows a bag compares.
slices() ->
  [{Type, Old, N,
    sliced(fun() ->
             T = filled(Type, Old),
             [reds(fun() -> ets:F(T, L) end)
              || {F, L} <- [{insert, list(new, Old, N)}, {insert, list(same, Old, N)},
                            {insert, list(other, Old, N)}, {insert_new, list(new, Old, N)},
                            {insert_new, list(other, N, N)}, {insert_new, [{last} | list(other, Old, N)]}]]
           end)}
   || Type <- [set, ordered_set, bag, duplicate_bag], Old <- [0, 3, 100, 501, 1000],
      N <- [2, 9, 100, 1000, 5000], Type =/= bag orelse Old * N =< 500000].
%% The insert of one process leaves the table busy, and another one goes on with it before the
%% first runs again: both are bound to one scheduler.
helper() ->
  [{Type, N, F, helped(fun() ->
                         T = filled(Type, 3),
                         L = list(other, 0, N),
                         erlang:yield(),
                         B = spawn_opt(fun() -> exit({result, reds(fun() -> ets:member(T, 1) end)}) end,
                                       [monitor, {scheduler, 1}]),
                         {reds(fun() -> ets:F(T, L) end), result(B)}
                       end)}
   || Type <- [set, bag, duplicate_bag], N <- [10000, 11000, 12000, 15000, 20000], F <- [insert, insert_new]].
helped(F) ->
  result(spawn_opt(fun() -> erlang:yield(), exit({result, F()}) end,
                   [monitor, {scheduler, 1}, {min_heap_size, 200000}])).
result({Pid, Ref}) ->
  receive {'DOWN', Ref, process, Pid, Reason} -> Reason end.
filled(Type, Old) ->
  T = ets:new(t, [Type, public]),
  [ets:insert(T, {k, I}) || I <- lists:seq(1, Old)],
  T.
list(new, Old, N) -> [{k, Old + I} || I <- lists:seq(1, N)];
list(same, _, N) -> [{k, I} || I <- lists:seq(1, N)];
list(other, Old, N) -> [{Old + I, a} || I <- lists:seq(1, N)].
sliced(F) ->
  result(spawn_opt(fun() -> erlang:yield(), exit({result, F()}) end, [monitor, {min_heap_size, 100000}])).
"#;

#[test]
fn ets_insert_bag_reductions_match_otp_29() {
    matches_otp("reds");
}

/// A list that fits the reductions left goes in from the heap, but into a `bag`
/// (`can_insert_without_yield`): one pass over it instead of two.
#[test]
fn ets_insert_list_reductions_match_otp_29() {
    matches_otp("lists");
}

/// An iteration that gives the slice up is paid for once: `YCF_CONSUME_REDS` goes on after the
/// consumption. The insert starts at each of the last places of a slice.
#[test]
fn ets_insert_list_started_late_in_the_slice_matches_otp_29() {
    matches_otp("places");
}

/// The table is busy between the slices; the loops of `continue_busy` finish the insert.
#[test]
fn ets_insert_list_of_several_slices_matches_otp_29() {
    matches_otp("slices");
}

/// Whoever finds the table busy pays for the slice it does (`ets_insert_2_list_continuation`).
#[test]
fn ets_insert_list_helped_by_another_process_matches_otp_29() {
    matches_otp("helper");
}

fn matches_otp(function: &str) {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping ets_insert_reds differential");
        return;
    };
    let beam = reference
        .compile_named("ets_insert_reds_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_insert_reds_diff", &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let expected = reference.call("ets_insert_reds_diff", function, &[]);
    let actual = vm
        .eval_scheduled("ets_insert_reds_diff", function, &[], 2)
        .unwrap();
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}
