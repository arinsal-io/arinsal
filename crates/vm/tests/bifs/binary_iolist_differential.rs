use arinsal_difftest::{CallResult, RefErl};

#[test]
fn binary_checksums_and_unicode_rest_preserve_writable_capacity() {
    let reference = RefErl::start().expect("OTP 29 reference");
    let source = r#"
-module(writable_binary_checksums).
-export([run/0]).

run() ->
    [probe(F, 50000) || F <- [fun erlang:md5/1, fun erlang:crc32/1, fun erlang:adler32/1]]
        ++ [unicode_rest(50000)].

unicode_rest(N) ->
    Bin = <<(grow(N, <<>>))/binary, 255>>,
    Capacity = binary:referenced_byte_size(Bin),
    {error, _, Rest} = unicode:characters_to_list(Bin),
    {Rest, Capacity =:= binary:referenced_byte_size(Bin)}.

probe(F, N) ->
    Bin = grow(N, <<>>),
    Capacity = binary:referenced_byte_size(Bin),
    true = Capacity > byte_size(Bin),
    Digest = F(Bin),
    {Digest, Capacity =:= binary:referenced_byte_size(Bin)}.

grow(0, Acc) -> Acc;
grow(N, Acc) -> grow(N - 1, <<Acc/binary, (N rem 10 + $0)>>).
"#;
    let module = "writable_binary_checksums";
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, "run", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled(module, "run", &[], 1)
        .unwrap_or_else(|error| panic!("writable binary checksum differential: {error}"));

    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn small_iolists_match_otp_at_heap_binary_and_walk_boundaries() {
    let reference = RefErl::start().expect("OTP 29 reference");
    let source = r#"
-module(small_iolist_fill).
-export([run/0]).
convert(F, X) -> try F(X) catch error:R -> {error, R} end.
run() ->
    Inputs = lists:append([[lists:duplicate(N, 173),
        [<<1,2,3>>, [lists:duplicate(N, 97)], <<255>>],
        [lists:duplicate(N, 97) | <<3,4,5>>],
        [lists:duplicate(N, 97), bad],
        [lists:duplicate(N, 97), <<1:3>>]] || N <- lists:seq(0, 70)]),
    [{convert(fun erlang:iolist_to_binary/1, X),
      convert(fun erlang:list_to_binary/1, X),
      convert(fun binary:list_to_bin/1, X)} || X <-
        [[], <<>>, <<1:3>>, [<<1,2,3>>], [256], [-1], [0|1] | Inputs]].
"#;
    let beam = reference
        .compile_named("small_iolist_fill", source, &[])
        .unwrap();
    reference.load("small_iolist_fill", &beam).unwrap();
    let expected = reference.call("small_iolist_fill", "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("small_iolist_fill", "run", &[], 1)
        .unwrap();
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn list_to_bitstring_matches_otp_for_unaligned_output_boundaries() {
    let reference = RefErl::start().expect("OTP 29 reference");
    let source = r#"
-module(iolist_bit_boundaries).
-export([run/0]).

run() ->
    Bs = binary:copy(<<16#a6, 16#d3, 16#79>>, 50),
    Cuts = [copy(Bs, Source, Target, Count) ||
        Source <- lists:seq(0, 7), Target <- lists:seq(0, 7),
        Count <- [1, 7, 8, 9, 15, 16, 503, 504, 511, 512]],
    Long = binary:copy(Bs, 8001),
    <<_:3, Part:1200000/binary, _/bitstring>> = Long,
    <<P:1, Body:1200000/binary, Tail:10>> =
        erlang:list_to_bitstring([<<1:1>>, [Part, 16#db], <<3:2>>]),
    {Cuts, P, erlang:crc32(Body), Tail}.

copy(Bs, Source, Target, Count) ->
    <<_:Source, Part:Count/bitstring, _/bitstring>> = Bs,
    erlang:list_to_bitstring([[<<16#ff:Target>>, Part], 16#db, <<3:2>>]).
"#;
    let beam = reference
        .compile_named("iolist_bit_boundaries", source, &[])
        .unwrap();
    reference.load("iolist_bit_boundaries", &beam).unwrap();
    let expected = reference.call("iolist_bit_boundaries", "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("iolist_bit_boundaries", "run", &[], 1)
        .unwrap();
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn large_iolist_conversion_and_size_match_otp_after_yields() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping large iolist differential test");
        return;
    };
    let source = r#"
-module(binary_iolist_differential).
-export([run/0]).

run() ->
    List = lists:seq(0, 255) ++ lists:duplicate(300000, 97),
    ListBin = list_to_binary(List),
    Chunk = binary:copy(<<173>>, 64),
    Chunks = lists:duplicate(20000, Chunk),
    Iolist = [[Chunks, [<<1,2>>, [4,5]]], binary:copy(<<6>>, 131072)],
    Flat = iolist_to_binary(Iolist),
    Small = iolist_to_binary([<<1,2>>, [3, [4,5]]]),
    {byte_size(ListBin), erlang:crc32(ListBin),
     iolist_size(Iolist), byte_size(Flat), erlang:crc32(Flat), Small}.
"#;
    let beam = reference
        .compile_named("binary_iolist_differential", source, &[])
        .unwrap();
    reference.load("binary_iolist_differential", &beam).unwrap();
    let expected = reference.call("binary_iolist_differential", "run", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("binary_iolist_differential", "run", &[], 1)
        .unwrap_or_else(|error| panic!("large iolist conversion: {error}"));

    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn binary_substring_and_conversion_entries_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping binary substring differential test");
        return;
    };
    let source = r#"
-module(binary_iolist_differential).
-export([substrings/0]).

substrings() ->
    Small = <<0:512>>,
    SmallPart = binary:part(Small, 1, 20),
    SmallRangePart = erlang:binary_part(Small, {3, 20}),
    Large = binary:copy(<<173>>, 1024),
    LargePart = binary:part(Large, 11, 100),
    LargeRangePart = erlang:binary_part(Large, {13, 100}),
    <<_:3, Unaligned:127/binary, _/bitstring>> = Large,
    HugeInteger = (1 bsl 1024) - 1,
    Iolist = [[1, 2], [<<3, 4>>, [5, 6]]],
    {binary:referenced_byte_size(SmallPart),
     binary:referenced_byte_size(SmallRangePart),
     binary:referenced_byte_size(LargePart),
     binary:referenced_byte_size(LargeRangePart),
     binary_to_list(LargePart, 2, 4),
     binary_to_list(Unaligned), binary_to_list(Unaligned, 2, 126),
     iolist_size(Iolist), list_to_binary(Iolist),
     integer_to_binary(-1234567890123), integer_to_binary(HugeInteger)}.
"#;
    let beam = reference
        .compile_named("binary_iolist_differential", source, &[])
        .unwrap();
    reference.load("binary_iolist_differential", &beam).unwrap();
    let expected = reference.call("binary_iolist_differential", "substrings", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("binary_iolist_differential", "substrings", &[], 1)
        .unwrap_or_else(|error| panic!("binary substring/conversion differential: {error}"));

    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn overlapping_multi_pattern_search_matches_otp_after_backtracking() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping binary search differential test");
        return;
    };
    let source = r#"
-module(binary_iolist_differential).
-export([search/0]).

search() ->
    Subject = <<"abcdef">>,
    Patterns = [<<"ab">>, <<"de">>, <<"bcdef">>],
    {binary:matches(Subject, Patterns), binary:split(Subject, Patterns)}.
"#;
    let beam = reference
        .compile_named("binary_iolist_differential", source, &[])
        .unwrap();
    reference.load("binary_iolist_differential", &beam).unwrap();
    let expected = reference.call("binary_iolist_differential", "search", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("binary_iolist_differential", "search", &[], 1)
        .unwrap_or_else(|error| panic!("overlapping binary search: {error}"));

    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn large_flat_list_to_bitstring_matches_otp_across_traps() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping list_to_bitstring differential test");
        return;
    };
    let source = r#"
-module(binary_iolist_differential).
-export([flat_bitstring/0, after_list_to_binary/0,
         after_iolist_to_binary/0, after_both_binary_conversions/0]).

list() -> lists:duplicate(50000, $@).
result(List) ->
    Bitstring = list_to_bitstring(List),
    {bit_size(Bitstring), erlang:crc32(Bitstring)}.
flat_bitstring() -> result(list()).
after_list_to_binary() ->
    List = list(),
    _ = list_to_binary(List),
    result(List).
after_iolist_to_binary() ->
    List = list(),
    _ = iolist_to_binary(List),
    result(List).
after_both_binary_conversions() ->
    List = lists:duplicate(50000, $@),
    _ = list_to_binary(List),
    _ = iolist_to_binary(List),
    result(List).
"#;
    let beam = reference
        .compile_named("binary_iolist_differential", source, &[])
        .unwrap();
    reference.load("binary_iolist_differential", &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    for function in [
        "flat_bitstring",
        "after_list_to_binary",
        "after_iolist_to_binary",
        "after_both_binary_conversions",
    ] {
        let expected = reference.call("binary_iolist_differential", function, &[]);
        let actual = vm
            .eval_scheduled("binary_iolist_differential", function, &[], 1)
            .unwrap_or_else(|error| panic!("large list_to_bitstring after {function}: {error}"));
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
    }
}
