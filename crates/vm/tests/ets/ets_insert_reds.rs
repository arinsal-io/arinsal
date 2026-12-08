//! `ets:insert/2` and `ets:insert_new/2` of one object into a bag charge the key chain walk of
//! `db_put_hash` (`consumed_reds / ITERATIONS_PER_RED`, erl_db.c ets_insert_2), as erts does.

use arinsal_difftest::{CallResult, RefErl};

const SOURCE: &str = r#"
-module(ets_insert_reds_diff).
-export([reds/0]).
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
"#;

#[test]
fn ets_insert_bag_reductions_match_otp_29() {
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
    let expected = reference.call("ets_insert_reds_diff", "reds", &[]);
    let actual = vm
        .eval_scheduled("ets_insert_reds_diff", "reds", &[], 2)
        .unwrap();
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}
