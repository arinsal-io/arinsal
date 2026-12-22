//! `integer_to_binary/1,2` against erl: the bignum branch charges `digits / 16` reductions and,
//! past the reductions left, reschedules itself on a dirty CPU scheduler.
// Port check of erts/emulator/beam/binary.c:82-184 (integer_to_binary, integer_to_binary_1,
// integer_to_binary_2), OTP-29.1.1.
use arinsal_difftest::{CallResult, RefErl};

const MODULE: &str = "integer_to_binary_reds_test";
const SOURCE: &str = r#"
    -module(integer_to_binary_reds_test).
    -export([run/0, edges/0]).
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
                 {small_max, id(16#7ffffffffffffff), 2},
                 {big_1, big_words(1), 10},
                 {big_1_neg, -big_words(1), 7},
                 {big_100, big_words(100), 10},
                 {big_100_neg, -big_words(100), 10},
                 {big_100_b2, big_words(100) - 1, 2},
                 {big_100_b16, big_words(100), 16},
                 {big_100_b36, -big_words(100), 36}],
        Reds = [{Name, measure1(A, B), measure2(A, B)} || {Name, A, B} <- Cases],
        Radix = [{B, integer_to_binary(big_words(3) + 77, B), integer_to_binary(-big_words(3) - 5, B)}
                 || B <- lists:seq(2, 36)],
        %% Past the reductions left on a normal scheduler: rescheduled on a dirty CPU scheduler,
        %% which first bumps all the reductions left (erts_nfunc_schedule).
        Huge = big_words(20000) + 12345,
        Dirty = [{huge_1, dirty(fun() -> integer_to_binary(Huge) end), integer_to_list(Huge)},
                 {huge_2, dirty(fun() -> integer_to_binary(-Huge, 16) end),
                  integer_to_list(-Huge, 16)}],
        Errors = [error(fun() -> integer_to_binary(id(1.0)) end),
                  error(fun() -> integer_to_binary(id(a), 10) end),
                  error(fun() -> integer_to_binary(10, id(37)) end),
                  error(fun() -> integer_to_binary(10, id(1)) end),
                  error(fun() -> integer_to_binary(big_words(2), id(x)) end),
                  error(fun() -> integer_to_binary(big_words(2), id(big_words(2))) end)],
        {Reds, Radix, [{N, B, binary_to_list(Bin) =:= L} || {N, {B, Bin}, L} <- Dirty], Errors}.

    %% Digits at the edges of the chunks of 19 and of the words, from one word past a small to
    %% widths that are divided and conquered, as binary and as list.
    edges() ->
        Values = [Sign * (Power + Delta)
                  || Digits <- lists:seq(18, 20) ++ lists:seq(37, 39) ++ lists:seq(56, 58)
                               ++ [95, 190, 380, 600, 850, 903, 912, 950, 1500, 2500],
                     Power <- [pow10(Digits), pow10(Digits) * 7 + pow10(Digits div 2),
                               1 bsl (Digits * 10 div 3)],
                     Delta <- [-1, 0, 1, 9999999999999999999, 10000000000000000000],
                     Sign <- [1, -1]],
        [begin
             Bin = integer_to_binary(Value),
             {byte_size(Bin), Bin =:= list_to_binary(integer_to_list(Value)),
              binary_to_integer(Bin) =:= Value, erlang:phash2(Bin),
              erlang:phash2([integer_to_list(Value, Base) || Base <- [2, 8, 11, 16, 36]])}
         end || Value <- Values].

    pow10(0) -> 1;
    pow10(N) -> 10 * pow10(N - 1).

    dirty(F) ->
        erlang:yield(),
        {reductions, Before} = process_info(self(), reductions),
        Bin = F(),
        {reductions, After} = process_info(self(), reductions),
        {After - Before > 1000, Bin}.

    error(F) ->
        try F() catch C:R -> {C, R} end.

    measure1(A, 10) ->
        erlang:yield(),
        {reductions, Before} = process_info(self(), reductions),
        B = integer_to_binary(A),
        {reductions, After} = process_info(self(), reductions),
        {After - Before, B};
    measure1(_, _) -> absent.

    measure2(A, B) ->
        erlang:yield(),
        {reductions, Before} = process_info(self(), reductions),
        Bin = integer_to_binary(A, B),
        {reductions, After} = process_info(self(), reductions),
        {After - Before, Bin}.
"#;

#[test]
fn integer_to_binary_reductions_and_dirty_reschedule_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping integer_to_binary differential test");
        return;
    };
    let beam = reference
        .compile_named(MODULE, SOURCE, &[])
        .expect("compile integer_to_binary fixture");
    reference.load(MODULE, &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    for function in ["run", "edges"] {
        let CallResult::Ok(expected) = reference.call(MODULE, function, &[]) else {
            panic!("OTP integer_to_binary fixture failed: {function}");
        };
        let actual = vm
            .eval_scheduled(MODULE, function, &[], 1)
            .expect("run integer_to_binary fixture");
        similar_asserts::assert_eq!(expected, actual.term, "{function}");
    }
}
