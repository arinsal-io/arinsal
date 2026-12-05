use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

#[test]
fn characters_to_binary_matches_otp_results_and_reductions() {
    let reference = RefErl::start().expect("OTP 29 reference");
    let source = r#"
-module(unicode_to_binary_differential).
-export([run/0]).
f(A, E) ->
    try unicode:characters_to_binary(A, E) of
        R when is_binary(R) -> {bin, erlang:phash2(R), byte_size(R)};
        {T, B, Rest} -> {T, erlang:phash2(B), byte_size(B), erlang:phash2(Rest)}
    catch C:_ -> C end.
binary_layout(B) -> {B, binary:referenced_byte_size(B), erts_debug:flat_size(B)}.
convert(A, E) ->
    case unicode:characters_to_binary(A, E) of
        B when is_binary(B) -> binary_layout(B);
        {Reason, B, Rest} -> {Reason, binary_layout(B), Rest}
    end.
forced_yield() ->
    Available = erts_debug:set_internal_state(available_internal_state, true),
    Limit = erts_debug:set_internal_state(unicode_loop_limit, 1),
    try
        Heap = convert(lists:duplicate(64, $a) ++ [[]], utf8),
        Refc = convert(lists:duplicate(128, $a) ++ [<<226, 130>>], utf8),
        Reset = erts_debug:set_internal_state(unicode_loop_limit, 0),
        Default = erts_debug:set_internal_state(unicode_loop_limit, default),
        [Heap, Refc, Reset, Default]
    after
        erts_debug:set_internal_state(unicode_loop_limit, Limit),
        erts_debug:set_internal_state(available_internal_state, Available)
    end.
run() ->
    process_flag(min_heap_size, 2000000),
    Big = lists:duplicate(60000, $a) ++ [16#1F600, 16#e9] ++ lists:duplicate(30000, 16#4e2d),
    Bin = unicode:characters_to_binary(Big),
    Cases = [
      {<<>>, utf8}, {[], utf8}, {"abc", utf8}, {<<"héllo"/utf8>>, utf8},
      {<<"héllo"/utf8>>, latin1}, {[<<"a">>, "bc", [<<"é"/utf8>>, 16#10FFFF]], utf8},
      {[<<195>>, <<169>>], utf8}, {[<<195>>], utf8}, {[<<255>>], utf8}, {[16#D800], utf8},
      {[16#110000], utf8}, {[-1], utf8}, {"abc" ++ foo, utf8}, {foo, utf8}, {[a], utf8},
      {[<<"é"/utf8>>, 300], latin1}, {[233, <<233>>], latin1}, {<<233>>, latin1},
      {[<<226,130>>, <<172>>], utf8}, {[<<226,130>>], unicode}, {[<<240,159,152>>, 65], utf8},
      {<<1:3>>, utf8}, {[<<1:3>>], utf8}, {<<"abc">>, bad},
      {lists:duplicate(200, <<"é"/utf8>>), utf8},
      {[[[[<<"a">>]]], <<"b">>|<<"c">>], utf8}, {"a" ++ <<"b">>, latin1},
      {Big, utf8}, {[Big, <<"x">>], utf8}, {[Bin, Bin, Big], utf8},
      {[Bin, [<<226,130>>, <<172>>], Bin], utf8}, {Big ++ [16#D800|Big], utf8},
      {[Bin, <<255>>, Bin], utf8}, {[Bin|<<226,130>>], utf8}, {binary:copy(Bin, 3), latin1},
      {Big, latin1}],
    % Calls that finish within a few reductions, and the trapping calls whose result and
    % input stay below the binary virtual heap limit, must match exactly. The calls with
    % the 450000 byte binaries are compared by result only: erts collects garbage after
    % them at a point that depends on its virtual binary heap, which varies from run to run
    % (the reference itself differs by up to 1700 reductions between runs).
    {Exact, ResultOnly} = lists:split(28, Cases),
    Slice = binary:part(binary:copy(<<$a>>, 512), 40, 100),
    Boundary = [
      {Slice, latin1}, {Slice, utf8}, {[Slice], latin1},
      {[<<"abcdefgh">>, []], utf8}, {[<<"abcdefghi">>, []], utf8},
      {<<"abcdefghij", 255>>, utf8}, {<<"abcdefghij", 226, 130>>, utf8},
      {lists:duplicate(64, $a), utf8}, {lists:duplicate(65, $a), utf8},
      {lists:duplicate(32, 16#e9), latin1}, {lists:duplicate(33, 16#e9), latin1},
      {lists:duplicate(17, $a) ++ [16#400, 16#D800 | lists:duplicate(100, $b)], utf8},
      {lists:duplicate(70, $a) ++ [16#D800 | lists:duplicate(100, $b)], utf8},
      {[binary:copy(<<$a>>, 65), <<226, 130>>], utf8},
      {[binary:copy(<<$a>>, 65), <<226, 130>>, <<$a>>, $z], utf8},
      {lists:foldl(fun(_, Acc) -> [Acc, $b] end, [16#1f600], lists:seq(1, 24)), utf8},
      {lists:foldl(fun(_, Acc) -> [Acc, $b] end, [16#d800], lists:seq(1, 24)), utf8},
      {[unaligned(<<16#e9, $a>>), <<16#f1>>], latin1},
      {[unaligned(<<$a, 226, 130>>), <<172>>, 16#1f600], utf8},
      {<<0, 233, 216, 61, 222, 0>>, {utf16, big}},
      {[binary:copy(<<$a>>, 60000), <<226, 130>>], utf8}],
    [{f(A, E), reds(A, E)} || {A, E} <- Exact] ++ [{f(A, E), 0} || {A, E} <- ResultOnly] ++
        [convert(A, E) || {A, E} <- Boundary] ++ forced_yield().
unaligned(B) ->
    Size = byte_size(B),
    <<_:1, Result:Size/binary, _:7>> = <<0:1, B/binary, 0:7>>,
    Result.
reds(A, E) ->
    erlang:garbage_collect(),
    erlang:yield(),
    {reductions, Before} = process_info(self(), reductions),
    f(A, E),
    {reductions, After} = process_info(self(), reductions),
    After - Before.
"#;
    let beam = reference
        .compile_named("unicode_to_binary_differential", source, &[])
        .unwrap();
    reference
        .load("unicode_to_binary_differential", &beam)
        .unwrap();
    let expected = reference.call("unicode_to_binary_differential", "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("unicode_to_binary_differential", "run", &[], 1)
        .unwrap();
    assert_eq!(expected, CallResult::Ok(actual.term));
}
