//! Arithmetic BIF exports and edge cases compared with OTP 29.1.1.

use arinsal_difftest::{CallResult, RefErl};

const MODULE: &str = "arith_moved_differential";
const SOURCE: &str = r#"
-module(arith_moved_differential).
-export([run/0, large_integer_text/0, overflow/0, static_div/2,
         binary_integer_inputs/0, list_integer_inputs/0, bignum_multiplication/0]).

top([{M, F, Args, Location} | _]) ->
    {M, F, frame_arity(Args), proplists:get_value(error_info, Location)};
top([]) -> [];
top(_) -> other.

frame_arity(Args) when is_list(Args) -> length(Args);
frame_arity(Arity) -> Arity.

attempt(M, F, Args) ->
    try apply(M, F, Args) of
        Value -> {ok, Value}
    catch
        Class:Reason:Stack -> {exception, Class, Reason, top(Stack)}
    end.

static_attempt(Fun) ->
    try Fun() of
        Value -> {ok, Value}
    catch
        Class:Reason:Stack -> {exception, Class, Reason, top(Stack)}
    end.

run() ->
    Big = 1 bsl 120,
    [attempt(erlang, '+', [4, 5]),
     attempt(erlang, '+', [Big, 17]),
     attempt(erlang, '+', [1.25, 2]),
     attempt(erlang, '+', [bad, 2]),
     attempt(erlang, '+', [1]),
     attempt(erlang, '-', [-0.0]),
     attempt(erlang, '-', [Big, 1]),
     attempt(erlang, '*', [Big, Big + 3]),
     attempt(erlang, '*', [1.0e308, 1.0e308]),
     attempt(erlang, '/', [9, 2]),
     attempt(erlang, '/', [1, 0]),
     attempt(erlang, 'div', [-17, 5]),
     attempt(erlang, 'rem', [-17, 5]),
     attempt(erlang, 'rem', [4, 0]),
     attempt(erlang, 'band', [Big, 16#ff]),
     attempt(erlang, 'bor', [Big, 3]),
     attempt(erlang, 'bxor', [Big, 7]),
     attempt(erlang, 'bsl', [-3, 70]),
     attempt(erlang, 'bsr', [Big, 65]),
     attempt(erlang, 'bnot', [Big]),
     attempt(erlang, 'bsl', [bad, 2]),
     static_attempt(fun() -> Big + 17 end),
     static_attempt(fun() -> Big * (Big + 3) end),
     static_div(1, 0)].

%% A float result that is not finite raises badarith (erl_arith.c, ERTS_FP_ERROR): no
%% infinity or NaN can be made inside a node.
overflow() ->
    Huge = 1.0e308,
    [attempt(erlang, '*', [Huge, Huge]),
     attempt(erlang, '+', [Huge, Huge]),
     attempt(erlang, '-', [-Huge, Huge]),
     attempt(erlang, '/', [Huge, 1.0e-308]),
     attempt(erlang, '*', [Huge, 1 bsl 64]),
     attempt(math, exp, [1000.0]),
     attempt(math, pow, [10.0, 400]),
     static_attempt(fun() -> Huge * Huge end),
     static_attempt(fun() -> Huge + Huge end)].

static_div(A, B) -> static_attempt(fun() -> A / B end).

bignum_multiplication() ->
    S0 = rand:seed_s(exsss, {3049, 6143, 9127}),
    {RandomSizes, S1} = lists:mapfoldl(fun(_, State0) ->
        {NX, State1} = rand:uniform_s(128, State0),
        {NY, State2} = rand:uniform_s(128, State1),
        {{NX, NY}, State2}
    end, S0, lists:seq(1, 12)),
    Edges = [{1, 1}, {1, 9}, {4, 3}, {15, 15}, {16, 15}, {16, 16}, {17, 16},
             {17, 17}, {32, 16}, {40, 16}, {65, 33}, {96, 95}],
    {Results, _} = lists:mapfoldl(fun multiplication_case/2, S1, Edges ++ RandomSizes),
    Sparse = (1 bsl 1024) + (2 bsl 192) + (1 bsl 64),
    Results ++ [square(Sparse), square(-Sparse),
                [products(Sparse, Small) || Small <- [-3, -2, -1, 0, 1, 2, 3]],
                [products(Small, Sparse) || Small <- [-3, -2, -1, 0, 1, 2, 3]]].

multiplication_case({NX, NY}, S0) ->
    {XBytes, S1} = rand:bytes_s(NX * 8, S0),
    {YBytes, S2} = rand:bytes_s(NY * 8, S1),
    X = binary:decode_unsigned(XBytes, little) bor (1 bsl (NX * 64 - 4)),
    Y = binary:decode_unsigned(YBytes, little) bor (1 bsl (NY * 64 - 4)),
    {[square(X), square(-X), products(X, -Y), products(-Y, X), products(-X, -Y)], S2}.

square(X) -> X * X.

products(X, Y) -> {X * Y, attempt(erlang, '*', [X, Y])}.

large_integer_text() ->
    Big = (1 bsl 511) + 16#deadbeef,
    [[attempt(erlang, integer_to_list, [Big]),
      attempt(erlang, integer_to_binary, [Big]),
      attempt(erlang, integer_to_list, [Big, Base]),
      attempt(erlang, integer_to_binary, [Big, Base])]
     || Base <- [2, 8, 10, 16, 36]] ++
    [attempt(erts_internal, list_to_integer, ["-0012x", 10]),
     attempt(erts_internal, list_to_integer, ["x", 10]),
     attempt(erts_internal, list_to_integer, [<<>>, 10]),
     attempt(erts_internal, binary_to_integer, [<<"-0012">>, 10]),
     attempt(erts_internal, binary_to_integer, [<<"x">>, 10])].

binary_integer_inputs() ->
    Zeros = binary:copy(<<"0">>, 80),
    Large = <<"1000000000000000000000000000000000000000000001">>,
    Slices = [binary_slice(Bin, Offset)
              || Offset <- lists:seq(0, 15),
                 Bin <- [<<"+000001234567">>, <<"-", Zeros/binary, "123">>,
                         <<"-", Zeros/binary>>, <<Zeros/binary, "/">>, Large]],
    Cases = [{Bin, 10}
             || Bin <- Slices ++ [<<>>, <<"+">>, <<"-">>, <<"+0">>, <<"-0">>,
                                  <<0>>, <<255>>, <<"-+1">>, <<" 1">>, <<"1 ">>,
                                  <<"x000000000000000000">>, <<49, 0:1>>, [49], invalid]]
        ++ [{<<"10">>, Base} || Base <- [-1, 0, 1, 37, 10.0, 1 bsl 64, invalid]]
        ++ [{erlang:integer_to_binary(Int, Base), Base}
            || Base <- lists:seq(2, 36),
               Int <- [1, Base - 1, Base, (1 bsl 59) - 1, 1 bsl 59, -(1 bsl 59),
                       -(1 bsl 59) - 1, (1 bsl 160) + 35]]
        ++ [{<<"aF">>, 16}, {<<"/">>, 10}, {<<":">>, 10}, {<<"2">>, 2},
            {<<"g">>, 16}, {<<"G">>, 16}, {<<"Zz">>, 36}, {<<"Z">>, 35}],
    [{erts_internal:binary_to_integer(Bin, Base),
      attempt(erlang, binary_to_integer, [Bin, Base])}
     || {Bin, Base} <- Cases].

binary_slice(Bin, Offset) ->
    Size = byte_size(Bin),
    Pad = 0,
    Source = <<Pad:Offset, Bin/binary, 0:520>>,
    <<_:Offset, Slice:Size/binary, _/bits>> = Source,
    Slice.

list_integer_inputs() ->
    Cases = [{List, 10}
             || List <- [[], invalid, "+", "-", "-00", "+0012x", [45|tail],
                         [304, 305|tail], [48, 308|tail], [48, a|tail],
                         [48, 256|tail], [48|tail], [-207|tail],
                         [49, 1 bsl 100|tail], [48, 1 bsl 100|tail],
                         [48, 49, 256|tail], "12345678901234567x",
                         "123456789012345678x"]]
        ++ [{List, 16} || List <- ["-aF", "+000Ff~", [48, 48, 71|tail]]]
        ++ [{List, invalid} || List <- [[], [49], invalid]]
        ++ [{erlang:integer_to_list(Int, Base), Base}
            || Base <- lists:seq(2, 36),
               Int <- [(1 bsl 59) - 1, 1 bsl 59, -(1 bsl 59), (1 bsl 160) + 35]],
    [{erts_internal:list_to_integer(List, Base),
      attempt(erlang, list_to_integer, [List, Base])}
     || {List, Base} <- Cases].
"#;

fn compare(function: &str) {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference
        .compile_named(MODULE, SOURCE, &[])
        .expect("compile arithmetic fixture");
    reference
        .load(MODULE, &beam)
        .expect("load reference fixture");
    let expected = reference.call(MODULE, function, &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load VM fixture");
    let actual = vm
        .eval_scheduled(MODULE, function, &[], 1)
        .expect("run VM arithmetic fixture");
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn arithmetic_exports_match_otp_values_and_error_info() {
    compare("run");
}

#[test]
fn bignum_multiplication_matches_otp_for_random_digits_and_signs() {
    compare("bignum_multiplication");
}

#[test]
fn bignum_integer_text_matches_otp_for_each_base() {
    compare("large_integer_text");
}

#[test]
fn binary_to_integer_matches_otp_for_aligned_and_unaligned_inputs() {
    compare("binary_integer_inputs");
}

#[test]
fn list_to_integer_matches_otp_for_byte_narrowing_and_list_tails() {
    compare("list_integer_inputs");
}

#[test]
fn float_overflow_raises_badarith() {
    compare("overflow");
}
