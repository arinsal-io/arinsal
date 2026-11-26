//! A second `load_module` of the same module is visible only after the code barrier
//! commits (`erts_schedule_code_barrier` then `erts_commit_staging_code_ix`). Callers
//! then see the new export, and `check_old_code` is true until purge.

use arinsal_difftest::{CallResult, RefErl};

const TARGET_V1: &str = r#"
-module(hot_load_target).
-export([value/0, caught/1]).
value() -> one.
caught(Fun) ->
    try Fun()
    catch throw:Reason -> {one, Reason}
    end.
"#;

const TARGET_V2: &str = r#"
-module(hot_load_target).
-export([value/0, caught/1]).
value() -> two.
caught(Fun) ->
    try Fun()
    catch throw:Reason -> {two, Reason}
    end.
"#;

const DRIVER: &str = r#"
-module(hot_load_driver).
-export([run/0]).

run() -> run(?V1, ?V2).

run(V1, V2) ->
    {module, hot_load_target} = erlang:load_module(hot_load_target, V1),
    One = hot_load_target:value(),
    OldCatch = hot_load_target:caught(fun() ->
        {module, hot_load_target} = erlang:load_module(hot_load_target, V2),
        throw(old_catch)
    end),
    Two = hot_load_target:value(),
    NewCatch = hot_load_target:caught(fun() -> throw(new_catch) end),
    Old = erlang:check_old_code(hot_load_target),
    Deleted = code:delete(hot_load_target),
    Purged = code:purge(hot_load_target),
    After = catch hot_load_target:value(),
    {One, Two, OldCatch, NewCatch, Old, Deleted, Purged, After}.
"#;

#[test]
fn hot_load_commit_matches_erl() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping hot-load differential test");
        return;
    };
    let v1 = reference
        .compile_named("hot_load_target", TARGET_V1, &[])
        .expect("compile v1");
    let v2 = reference
        .compile_named("hot_load_target", TARGET_V2, &[])
        .expect("compile v2");
    let literal = |bytes: &[u8]| {
        let body = bytes
            .iter()
            .map(u8::to_string)
            .collect::<Vec<_>>()
            .join(",");
        format!("<<{body}>>")
    };
    let source = DRIVER
        .replace("?V1", &literal(&v1))
        .replace("?V2", &literal(&v2));
    let driver = reference
        .compile_named("hot_load_driver", &source, &[])
        .expect("compile driver");
    reference
        .load("hot_load_driver", &driver)
        .expect("load driver");
    let expected = reference.call("hot_load_driver", "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &driver);
    let actual = vm
        .eval_scheduled("hot_load_driver", "run", &[], 8)
        .expect("hot_load_driver:run");
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}
