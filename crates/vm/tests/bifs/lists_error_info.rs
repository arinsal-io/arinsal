use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

const MODULE: &str = "lists_error_info";
const SOURCE: &str = r#"
-module(lists_error_info).
-export([badargs/0, trapped_length_badarg/0]).

badargs() ->
    Improper = [1 | tail],
    {capture(fun() -> lists:keyfind(key, 0, []) end),
     capture(fun() -> lists:keymember(key, 1, Improper) end),
     capture(fun() -> lists:keysearch(key, 1, not_a_list) end),
     capture(fun() -> lists:member(1, Improper) end),
     capture(fun() -> lists:reverse(Improper, []) end),
     capture(fun() -> erlang:length(Improper) end)}.

%% length/1 fails after it trapped (the list exceeds the reductions): the stack trace still
%% names length/1 with the original list (ERTS_BIF_ERROR_TRAPPED1).
trapped_length_badarg() ->
    Bad = lists:seq(1, 300000) ++ [bad | tail],
    L = id(length),
    {capture_shape(fun() -> length(Bad) end),
     capture_shape(fun() -> erlang:L(Bad) end),
     capture_shape(fun() -> apply(erlang, L, [Bad]) end)}.

id(X) -> X.

capture_shape(Fun) ->
    try Fun() of
        Value -> {ok, Value}
    catch
        error:Reason:Stack ->
            [{Module, Function, Args, Location} | _] = Stack,
            {Reason, Module, Function, length(Args),
             [{is_list(A), erts_debug:flat_size(A)} || A <- Args],
             proplists:get_value(error_info, Location, undefined)}
    end.

capture(Fun) ->
    try Fun() of
        Value -> {ok, Value}
    catch
        error:Reason:Stack ->
            [{Module, Function, Args, Location} | _] = Stack,
            {Reason, Module, Function, Args,
             proplists:get_value(error_info, Location, undefined)}
    end.
"#;

#[test]
fn list_bif_badarg_error_info_matches_otp_29() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let expected = reference.call(MODULE, "badargs", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled(MODULE, "badargs", &[], 1)
        .unwrap_or_else(|error| panic!("badargs: {error}"));

    assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn trapped_length_badarg_names_length_1_with_original_list() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let expected = reference.call(MODULE, "trapped_length_badarg", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled(MODULE, "trapped_length_badarg", &[], 1)
        .unwrap_or_else(|error| panic!("trapped_length_badarg: {error}"));

    assert_eq!(expected, CallResult::Ok(actual.term));
}
