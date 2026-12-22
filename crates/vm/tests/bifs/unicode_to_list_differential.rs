use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

#[test]
fn characters_to_list_matches_otp_results_and_reductions() {
    let reference = RefErl::start().expect("OTP 29 reference");
    let source = r#"
-module(unicode_to_list_differential).
-export([run/0]).
f(A, E) ->
    try unicode:characters_to_list(A, E) of
        R when is_list(R) -> {lst, erlang:phash2(R), length(R)};
        {T, B, Rest} -> {T, erlang:phash2(B), erlang:phash2(Rest)}
    catch C:_ -> C end.
run() ->
    process_flag(min_heap_size, 2000000),
    Big = lists:duplicate(60000, $a) ++ [16#1F600, 16#e9] ++ lists:duplicate(30000, 16#4e2d),
    Bin = unicode:characters_to_binary(Big),
    Cases = [
      {<<>>, utf8}, {[], utf8}, {"abc", utf8}, {<<"h\u00e9llo"/utf8>>, utf8},
      {<<"h\u00e9llo"/utf8>>, latin1}, {[<<"a">>, "bc", [<<"\u00e9"/utf8>>, 16#10FFFF]], utf8},
      {<<195>>, utf8}, {<<195,169>>, utf8}, {[<<195>>, <<169>>], utf8}, {[<<195>>], utf8},
      {[<<255>>], utf8}, {<<255>>, utf8}, {<<"ab", 255, "cd">>, utf8}, {<<"ab", 226, 130>>, utf8},
      {[16#D800], utf8}, {[16#110000], utf8}, {"abc" ++ foo, utf8}, {foo, utf8}, {[a], utf8},
      {[<<"\u00e9"/utf8>>, 300], latin1}, {[233, <<233>>], latin1}, {<<233>>, latin1},
      {<<1:3>>, utf8}, {<<"abc">>, bad}, {lists:duplicate(200, <<"\u00e9"/utf8>>), utf8},
      {Bin, utf8}, {Big, utf8}, {[Big, <<"x">>], utf8}, {[Bin, Bin, Big], utf8},
      {<<Bin/binary, 255, Bin/binary>>, utf8}, {<<Bin/binary, 226, 130>>, utf8},
      {[Bin, <<255>>, Bin], utf8}, {Big ++ [16#D800|Big], utf8}, {[Bin|<<226,130>>], utf8},
      {binary:copy(Bin, 3), latin1}, {Big, latin1},
      {[Bin, [<<226,130>>, <<172>>], Bin], utf8},
      {unaligned(<<"a", 16#80/utf8, 16#800/utf8, 16#10000/utf8, "z">>), utf8},
      {unaligned(<<Bin/binary, 16#f4, 16#8f, 16#bf>>), utf8},
      {unaligned(<<Bin/binary, 16#ed, 16#a0, 16#80>>), utf8}] ++
      [{Input, utf8}
       || Suffix <- [<<16#7F>>, <<16#C2, 16#80>>, <<16#E0, 16#A0, 16#80>>,
                     <<16#F4, 16#8F, 16#BF, 16#BF>>, <<16#80>>, <<16#C0, 16#AF>>,
                     <<16#E0, 16#80, 16#AF>>, <<16#ED, 16#A0, 16#80>>,
                     <<16#F0, 16#80, 16#80, 16#AF>>, <<16#F4, 16#90, 16#80, 16#80>>,
                     <<16#F5, 16#80, 16#80, 16#80>>, <<16#F4, 16#8F, 16#BF>>],
          Prefixed <- [<<"prefix", Suffix/binary>>],
          Input <- [Prefixed, unaligned(Prefixed)]],
    % Calls that finish within a few reductions, and the trapping calls whose result and
    % input stay below the binary virtual heap limit, must match exactly. The calls with
    % the 450000 byte binaries are compared by result only: erts collects garbage after
    % them at a point that depends on its virtual binary heap, which varies from run to run
    % (the reference itself differs by up to 1700 reductions between runs).
    {Exact, ResultOnly} = lists:split(24, Cases),
    [{f(A, E), reds(A, E)} || {A, E} <- Exact] ++ [{f(A, E), 0} || {A, E} <- ResultOnly].
unaligned(Bin) ->
    Size = byte_size(Bin),
    <<_:3, Part:Size/binary, _:5>> = <<5:3, Bin/binary, 19:5>>,
    Part.
reds(A, E) ->
    erlang:garbage_collect(),
    erlang:yield(),
    {reductions, Before} = process_info(self(), reductions),
    f(A, E),
    {reductions, After} = process_info(self(), reductions),
    After - Before.
"#;
    let beam = reference
        .compile_named("unicode_to_list_differential", source, &[])
        .unwrap();
    reference
        .load("unicode_to_list_differential", &beam)
        .unwrap();
    let expected = reference.call("unicode_to_list_differential", "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("unicode_to_list_differential", "run", &[], 1)
        .unwrap();
    assert_eq!(expected, CallResult::Ok(actual.term));
}

/// Every kind of sequence, whole, cut short and wrong, at every offset around a block of eight
/// bytes, with every length of ASCII behind it.
#[test]
fn sequences_at_every_offset_match_otp() {
    let reference = RefErl::start().expect("OTP 29 reference");
    let source = r#"
-module(unicode_offsets_differential).
-export([run/0]).
run() ->
    Sequences = [<<16#C2, 16#80>>, <<16#DF, 16#BF>>, <<16#E0, 16#A0, 16#80>>,
                 <<16#ED, 16#9F, 16#BF>>, <<16#EE, 16#80, 16#80>>, <<16#EF, 16#BF, 16#BF>>,
                 <<16#F0, 16#90, 16#80, 16#80>>, <<16#F4, 16#8F, 16#BF, 16#BF>>,
                 <<16#C2>>, <<16#E2, 16#82>>, <<16#E2>>, <<16#F0, 16#9F, 16#98>>, <<16#F0>>,
                 <<16#80>>, <<16#BF>>, <<16#C0, 16#80>>, <<16#C1, 16#BF>>,
                 <<16#E0, 16#9F, 16#BF>>, <<16#ED, 16#A0, 16#80>>, <<16#E2, 16#28, 16#A1>>,
                 <<16#E2, 16#82, 16#28>>, <<16#F0, 16#8F, 16#BF, 16#BF>>,
                 <<16#F4, 16#90, 16#80, 16#80>>, <<16#F5, 16#80, 16#80, 16#80>>,
                 <<16#F0, 16#28, 16#8C, 16#BC>>, <<16#F0, 16#90, 16#28, 16#BC>>,
                 <<16#F0, 16#90, 16#8C, 16#28>>, <<16#F8, 16#88, 16#80, 16#80, 16#80>>,
                 <<16#FE>>, <<16#FF>>],
    [{Sequence, Before, After, unicode:characters_to_list(Input),
      unicode:characters_to_list(unaligned(Input)),
      unicode:characters_to_list([$x, Input | <<"y">>])}
     || Sequence <- Sequences, Before <- lists:seq(0, 17), After <- [0, 1, 2, 3, 7, 8, 9],
        Input <- [<<(ascii(Before))/binary, Sequence/binary, (ascii(After))/binary>>]].
ascii(N) -> binary:part(<<"abcdefghijklmnopq">>, 0, N).
unaligned(Bin) ->
    Size = byte_size(Bin),
    <<_:3, Part:Size/binary, _:5>> = <<5:3, Bin/binary, 19:5>>,
    Part.
"#;
    let module = "unicode_offsets_differential";
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap();
    assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn unicode_trap_reductions_match_otp() {
    let reference = RefErl::start().expect("OTP 29 reference");
    let source = r#"
-module(unicode_trap_reductions_diff).
-export([run/0]).

measure(Prep, Fun) ->
    Parent = self(),
    spawn_opt(fun() ->
        In = Prep(),
        erlang:yield(),
        {reductions, R0} = process_info(self(), reductions),
        _ = Fun(In),
        {reductions, R1} = process_info(self(), reductions),
        Parent ! {done, R1 - R0}
    end, [{min_heap_size, 2000000}, {min_bin_vheap_size, 2000000}]),
    receive {done, Delta} -> Delta end.

run() ->
    % characters_to_list analyzes and builds in one walk up to about 20000 characters.
    Sizes = [1000, 19000, 21000, 30000, 100000],
    [begin
        AsciiList = fun() -> lists:duplicate(N, $a) end,
        AsciiBin = fun() -> binary:copy(<<"a">>, N) end,
        Utf8List = fun() -> lists:duplicate(N, 16#e9) end,
        Utf8Bin = fun() -> binary:copy(<<16#e9/utf8>>, N) end,
        Latin1Bin = fun() -> binary:copy(<<233>>, N) end,
        {N, [
            {c2l_1_ascii_list, measure(AsciiList, fun(In) -> unicode:characters_to_list(In) end)},
            {c2l_1_ascii_bin, measure(AsciiBin, fun(In) -> unicode:characters_to_list(In) end)},
            {c2l_1_utf8_bin, measure(Utf8Bin, fun(In) -> unicode:characters_to_list(In) end)},
            {c2l_2_utf8_list, measure(AsciiList, fun(In) -> unicode:characters_to_list(In, utf8) end)},
            {c2l_2_latin1_bin, measure(Latin1Bin, fun(In) -> unicode:characters_to_list(In, latin1) end)},
            {c2b_1_ascii_list, measure(AsciiList, fun(In) -> unicode:characters_to_binary(In) end)},
            {c2b_1_utf8_list, measure(Utf8List, fun(In) -> unicode:characters_to_binary(In) end)},
            {c2b_2_utf8_list, measure(AsciiList, fun(In) -> unicode:characters_to_binary(In, utf8) end)},
            {c2b_2_latin1_list, measure(Utf8List, fun(In) -> unicode:characters_to_binary(In, latin1) end)},
            {c2b_2_latin1_bin, measure(Latin1Bin, fun(In) -> unicode:characters_to_binary(In, latin1) end)}
        ]}
    end || N <- Sizes].
"#;
    let beam = reference
        .compile_named("unicode_trap_reductions_diff", source, &[])
        .unwrap();
    reference
        .load("unicode_trap_reductions_diff", &beam)
        .unwrap();
    let expected = reference.call("unicode_trap_reductions_diff", "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("unicode_trap_reductions_diff", "run", &[], 1)
        .unwrap();
    assert_eq!(expected, CallResult::Ok(actual.term));
}
