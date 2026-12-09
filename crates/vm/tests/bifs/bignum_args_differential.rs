//! Integer arguments at the word boundaries, for the BIFs that read them with big.c:
//! `term_to_UWord`, `term_to_Uint`, `term_to_Sint64`, `term_to_Uint64`, `big_comp` and the
//! bignum sign tests of `erl_is_function` and `time_unit_conversion`. Also the number cases
//! of `erts_cmp_compound` and the timeout terms `parse_timeout_pos` reads.

use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

const MODULE: &str = "bignum_args_vm_diff";
const SOURCE: &str = r#"
-module(bignum_args_vm_diff).
-export([atomics/0, counters/0, chksum/0, guards/0, functions/0, timers/0, units/0,
         float_compare/0, to_float/0, receive_after/0, timer_errors/0, timer_replies/0]).

integers() ->
    [0, 1, -1, 2, -2, 255, 256,
     16#ffffffff, 16#100000000, -16#100000000,
     (1 bsl 59) - 1, 1 bsl 59, -(1 bsl 59), -(1 bsl 59) - 1,
     (1 bsl 63) - 1, 1 bsl 63, -(1 bsl 63), -(1 bsl 63) - 1,
     (1 bsl 64) - 1, 1 bsl 64, -(1 bsl 64), (1 bsl 64) + 1,
     1 bsl 128, -(1 bsl 128), 1 bsl 200, -(1 bsl 200)].

values() -> integers() ++ [1.0, -1.0, a, <<>>, [], {1}].

atomics() ->
    {[atomics_values(Signed, V) || Signed <- [true, false], V <- values()],
     [capture(fun() -> erts_internal:atomics_new(V, 0) end)
      || V <- values(), not is_integer(V) orelse V =< 0 orelse V >= (1 bsl 61)],
     [capture(fun() -> atomics:info(erts_internal:atomics_new(2, V)) end) || V <- values()]}.

atomics_values(Signed, V) ->
    A = atomics:new(2, [{signed, Signed}]),
    Ops = [fun() -> atomics:get(A, V) end,
           fun() -> atomics:put(A, 1, V) end,
           fun() -> atomics:get(A, 1) end,
           fun() -> atomics:add_get(A, 1, V) end,
           fun() -> atomics:add(A, 1, V) end,
           fun() -> atomics:exchange(A, 1, V) end,
           fun() -> atomics:compare_exchange(A, 1, V, 5) end,
           fun() -> atomics:compare_exchange(A, 1, 5, V) end,
           fun() -> atomics:compare_exchange(A, 1, 0, V) end,
           fun() -> atomics:add_get(A, V, 1) end,
           fun() -> atomics:get(A, 1) end],
    [capture(Op) || Op <- Ops].

counters() ->
    {[counter_values(Mode, V) || Mode <- [atomics, write_concurrency], V <- values()],
     [capture(fun() -> erts_internal:counters_new(V) end)
      || V <- values(), not is_integer(V) orelse V =< 0 orelse V >= (1 bsl 61)]}.

counter_values(Mode, V) ->
    C = counters:new(2, [Mode]),
    Ops = [fun() -> counters:get(C, V) end,
           fun() -> counters:put(C, 1, V) end,
           fun() -> counters:get(C, 1) end,
           fun() -> counters:add(C, 1, V) end,
           fun() -> counters:get(C, 1) end,
           fun() -> counters:add(C, V, 1) end,
           fun() -> counters:put(C, V, 1) end,
           fun() -> counters:info(C) end],
    [capture(Op) || Op <- Ops].

chksum() ->
    [[capture(fun() -> erlang:crc32(V, <<"abc">>) end),
      capture(fun() -> erlang:adler32(V, <<"abc">>) end),
      capture(fun() -> erlang:crc32_combine(V, 7, 3) end),
      capture(fun() -> erlang:crc32_combine(7, V, 3) end),
      capture(fun() -> erlang:crc32_combine(7, 9, V) end),
      capture(fun() -> erlang:adler32_combine(V, 7, 3) end),
      capture(fun() -> erlang:adler32_combine(7, V, 3) end),
      capture(fun() -> erlang:adler32_combine(7, 9, V) end)]
     || V <- values()].

guards() ->
    Vs = values(),
    Is = integers(),
    {[capture(fun() -> apply(erlang, is_integer, [X, L, U]) end)
      || X <- Vs, L <- Vs, U <- Vs],
     [{X < Y, X =< Y, X > Y, X >= Y, X == Y, X =:= Y} || X <- Is, Y <- Is],
     lists:sort(Vs)}.

functions() ->
    Funs = [fun() -> ok end, fun(X) -> X end, fun erlang:abs/1, fun lists:seq/2, not_a_fun],
    [{capture(fun() -> erlang:is_function(F, V) end),
      capture(fun() -> apply(erlang, is_function, [F, V]) end)}
     || F <- Funs, V <- values()].

timers() ->
    [[timer(fun() -> erlang:start_timer(V, self(), m) end),
      timer(fun() -> erlang:send_after(V, self(), m) end),
      timer(fun() -> erlang:start_timer(V, self(), m, [{abs, true}]) end),
      timer(fun() -> erlang:send_after(V, self(), m, [{abs, true}]) end)]
     %% An expired timer would only add a message; 0 ms and 1 ms are such values.
     || V <- values()].

timer(F) ->
    case capture(F) of
        {ok, Ref} -> _ = erlang:cancel_timer(Ref), started;
        Error -> Error
    end.

units() ->
    Known = [native, second, seconds, millisecond, milli_seconds, microsecond,
             micro_seconds, nanosecond, nano_seconds, 1, 1000, 1000000, 1000000000],
    Units = Known ++ [perf_counter, bad_unit] ++ values(),
    {[{kind(fun() -> erlang:monotonic_time(U) end),
       kind(fun() -> erlang:system_time(U) end),
       kind(fun() -> erlang:time_offset(U) end),
       kind(fun() -> os:system_time(U) end)} || U <- Units],
     %% The converted value has the magnitude of the unit.
     [abs(erlang:system_time(U)
          - erlang:convert_time_unit(erlang:system_time(), native, U))
          =< erlang:convert_time_unit(60, second, U) || U <- Known],
     [abs(erlang:system_time(U)
          - erlang:convert_time_unit(erlang:system_time(), native, U))
          =< erlang:convert_time_unit(60, second, U) || U <- [7, 1 bsl 64, 1 bsl 200]]}.

%% Magnitudes around the lossless float range, the small range, digit boundaries and the
%% largest finite double; floats hold the nearest double of those below 2^1024.
magnitudes() ->
    Max = ((1 bsl 53) - 1) bsl 971,
    Around = [M + D || M <- [1 bsl 52, (1 bsl 53) - 2, 1 bsl 53, 1 bsl 58, 1 bsl 59,
                             1 bsl 63, 1 bsl 64, 1 bsl 65, 1 bsl 127, 1 bsl 128,
                             1 bsl 192, 1 bsl 959, 1 bsl 960, 1 bsl 1023, Max],
                       D <- [-1, 0, 1]],
    [0, 1, 2, (1 bsl 1024) - 1, 1 bsl 1024, (1 bsl 1024) + 1, 1 bsl 1088, 1 bsl 2000
     | Around].

float_compare() ->
    Max = ((1 bsl 53) - 1) bsl 971,
    Magnitudes = magnitudes(),
    Integers = Magnitudes ++ [-I || I <- Magnitudes],
    Finite = [float(I) || I <- Integers, abs(I) =< Max],
    Floats = lists:usort(Finite)
        ++ [-0.0, 0.5, -0.5, 1.5, -1.5, 4503599627370495.5, -4503599627370495.5],
    {[{I < F, I =< F, I > F, I >= F, I == F, I /= F, F < I, F == I, I =:= F,
       erts_internal:cmp_term(I, F), erts_internal:cmp_term(F, I)}
      || I <- Integers, F <- Floats],
     [{X < Y, X == Y, erts_internal:cmp_term(X, Y)} || X <- Integers, Y <- Integers],
     lists:sort(Integers ++ Floats),
     maps:to_list(maps:from_list([{K, K} || K <- Integers ++ Floats]))}.

%% Rounding to the nearest double, ties to even: a set half bit with the deciding bits in
%% the same digit, in a lower one, or nowhere, up to the carry past the largest double.
to_float() ->
    Mantissas = [1 bsl 52, (1 bsl 52) + 1, (1 bsl 53) - 2, (1 bsl 53) - 1],
    Shifts = [1, 6, 7, 10, 11, 12, 63, 64, 65, 75, 127, 128, 139, 400, 970, 971, 972],
    Tails = fun(S) -> Half = 1 bsl (S - 1),
                      [0, 1, Half - 1, Half, Half + 1, (1 bsl S) - 1]
            end,
    [capture(fun() -> float(Sign * ((M bsl S) + Tail)) end)
     || M <- Mantissas, S <- Shifts, Tail <- Tails(S), Sign <- [1, -1]]
        ++ [capture(fun() -> float(Sign * V) end)
            || V <- magnitudes(), Sign <- [1, -1]].

%% The `after` values that start a timer keep the process waiting.
receive_after() ->
    [after_value(V) || V <- [0, 1, 16#ffffffff, 16#100000000, -1, 1 bsl 59, 1 bsl 64,
                             -(1 bsl 64), 1.0, a, infinity]].

after_value(V) ->
    {Pid, M} = spawn_monitor(fun() ->
                                 exit(try receive after V -> done end
                                      catch error:E -> E end)
                             end),
    receive {'DOWN', M, process, Pid, Reason} -> Reason
    after 500 ->
        exit(Pid, kill),
        receive {'DOWN', M, process, Pid, killed} -> waiting end
    end.

timer_errors() ->
    Self = self(),
    Calls = [fun() -> erlang:start_timer(-1, Self, m) end,
             fun() -> erlang:send_after(a, Self, m) end,
             fun() -> erlang:send_after(1.0, Self, m) end,
             fun() -> erlang:start_timer(1 bsl 64, Self, m) end,
             fun() -> erlang:send_after(-(1 bsl 64), Self, m) end,
             fun() -> erlang:start_timer(1 bsl 62, Self, m, [{abs, true}]) end,
             fun() -> erlang:send_after(1, Self, m, [{bad, true}]) end,
             fun() -> erlang:start_timer(1, 42, m) end],
    [try F() of
         _ -> started
     catch error:Reason:Stack -> {Reason, erl_erts_errors:format_error(Reason, Stack)}
     end || F <- Calls].

%% The asynchronous replies of timers that exist, are gone, and never existed here.
timer_replies() ->
    Own = erlang:start_timer(100000, self(), m),
    Local = make_ref(),
    External = binary_to_term(<<131, 90, 0, 3, 119, 13, "other@nowhere",
                                1:32, 1:32, 2:32, 3:32>>),
    ok = erlang:read_timer(Own, [{async, true}]),
    ok = erlang:cancel_timer(Own, [{async, true}]),
    ok = erlang:read_timer(Own, [{async, true}]),
    ok = erlang:cancel_timer(Local, [{async, true}]),
    ok = erlang:read_timer(External, [{async, true}]),
    ok = erlang:cancel_timer(External, [{async, true}, {info, false}]),
    [reply(Own, read_timer), reply(Own, cancel_timer), reply(Own, read_timer),
     reply(Local, cancel_timer), reply(External, read_timer),
     receive Unexpected -> Unexpected after 0 -> none end].

reply(Ref, Tag) ->
    receive
        {Tag, Ref, Left} when is_integer(Left), Left > 90000, Left =< 100000 -> {Tag, left};
        {Tag, Ref, Result} -> {Tag, Result}
    after 5000 -> timeout
    end.

kind(F) ->
    case capture(F) of
        {ok, V} -> {ok, is_integer(V)};
        Error -> Error
    end.

capture(F) ->
    try F() of
        V when is_reference(V) -> {ok, V};
        V -> {ok, V}
    catch Class:Reason -> {exception, Class, Reason}
    end.
"#;

/// Compare one export of the fixture on the reference node and on the VM.
fn compare(function: &str) {
    let reference = RefErl::shared().expect("OTP 29 reference node");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let CallResult::Ok(expected) = reference.call(MODULE, function, &[]) else {
        panic!("reference {function} failed");
    };
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &beam);
    let actual = vm
        .eval_scheduled(MODULE, function, &[], 1)
        .unwrap_or_else(|error| panic!("VM {function} failed: {error:?}"));
    assert_eq!(actual.term, expected, "{function}");
}

#[test]
fn atomics_integer_boundaries_match_otp() {
    compare("atomics");
}

#[test]
fn counters_integer_boundaries_match_otp() {
    compare("counters");
}

#[test]
fn chksum_integer_boundaries_match_otp() {
    compare("chksum");
}

#[test]
fn is_integer_3_and_integer_compare_boundaries_match_otp() {
    compare("guards");
}

#[test]
fn is_function_arity_boundaries_match_otp() {
    compare("functions");
}

#[test]
fn timer_time_boundaries_match_otp() {
    compare("timers");
}

#[test]
fn time_unit_boundaries_match_otp() {
    compare("units");
}

#[test]
fn float_and_bignum_compare_boundaries_match_otp() {
    compare("float_compare");
}

#[test]
fn receive_after_timeout_values_match_otp() {
    compare("receive_after");
}

#[test]
fn timer_time_error_info_matches_otp() {
    compare("timer_errors");
}

#[test]
fn timer_async_replies_match_otp() {
    compare("timer_replies");
}

#[test]
fn bignum_to_float_rounding_matches_otp() {
    compare("to_float");
}
