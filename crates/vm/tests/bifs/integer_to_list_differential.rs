//! `integer_to_list/1,2` against erl: the bignum branch charges `digits / 16` reductions and,
//! past the reductions left, reschedules itself on a dirty CPU scheduler.
// Port check of erts/emulator/beam/bif.c:3266-3375 (integer_to_list, integer_to_list_1,
// integer_to_list_2), OTP-29.1.1.
use arinsal_difftest::{CallResult, RefErl};

const MODULE: &str = "integer_to_list_reds_test";
const SOURCE: &str = r#"
    -module(integer_to_list_reds_test).
    -export([run/0]).
    -compile({no_auto_import, [error/1]}).

    id(Value) -> Value.
    big_words(Words) -> id(1) bsl (64 * Words).

    %% A heap large enough that no measured call collects garbage: only the BIF's own
    %% reductions are counted.
    run() ->
        Parent = self(),
        {Pid, Ref} = spawn_opt(fun() -> Parent ! {self(), measure()} end,
                               [monitor, {min_heap_size, 200000}]),
        receive {Pid, Result} -> receive {'DOWN', Ref, _, _, _} -> Result end end.

    measure() ->
        Cases = [{small, id(1234567), 10},
                 {small_neg, id(-987654321), 10},
                 {small_b36, id(123456789012), 36},
                 {big_1, big_words(1), 10},
                 {big_100, big_words(100), 10},
                 {big_100_neg, -big_words(100), 10},
                 {big_100_b2, big_words(100) - 1, 2},
                 {big_100_b16, big_words(100), 16},
                 {big_100_b36, big_words(100), 36}],
        Reds = [{Name, measure1(A, B), measure2(A, B)} || {Name, A, B} <- Cases],
        %% Past the reductions left on a normal scheduler: rescheduled on a dirty CPU one.
        Huge = big_words(20000) + 12345,
        Dirty = [{huge_1, check(integer_to_list(Huge), integer_to_binary(Huge))},
                 {huge_2, check(integer_to_list(Huge, 16), integer_to_binary(Huge, 16))}],
        Errors = [error(fun() -> integer_to_list(id(1.0)) end),
                  error(fun() -> integer_to_list(id(a), 10) end),
                  error(fun() -> integer_to_list(10, id(37)) end),
                  error(fun() -> integer_to_list(10, id(1)) end),
                  error(fun() -> integer_to_list(big_words(2), id(x)) end)],
        {Reds, Dirty, Errors}.

    error(F) ->
        try F() catch C:R -> {C, R} end.

    check(List, Bin) -> {length(List), list_to_binary(List) =:= Bin}.

    measure1(A, 10) ->
        erlang:yield(),
        {reductions, Before} = process_info(self(), reductions),
        L = integer_to_list(A),
        {reductions, After} = process_info(self(), reductions),
        {After - Before, L};
    measure1(_, _) -> absent.

    measure2(A, B) ->
        erlang:yield(),
        {reductions, Before} = process_info(self(), reductions),
        L = integer_to_list(A, B),
        {reductions, After} = process_info(self(), reductions),
        {After - Before, L}.
"#;

#[test]
fn integer_to_list_reductions_and_dirty_reschedule_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping integer_to_list differential test");
        return;
    };
    let beam = reference
        .compile_named(MODULE, SOURCE, &[])
        .expect("compile integer_to_list fixture");
    reference.load(MODULE, &beam).unwrap();
    let CallResult::Ok(expected) = reference.call(MODULE, "run", &[]) else {
        panic!("OTP integer_to_list fixture failed");
    };
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled(MODULE, "run", &[], 1)
        .expect("run integer_to_list fixture");
    similar_asserts::assert_eq!(expected, actual.term);
}
