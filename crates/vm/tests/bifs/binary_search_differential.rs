use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

const MODULE: &str = "binary_search_differential";
const SOURCE: &str = r#"
-module(binary_search_differential).
-export([results/0, badargs/0, large/0, needles/0, needles_across_traps/0, tries/0]).

results() ->
    Subject = <<"ababababx">>,
    Pattern = <<"ab">>,
    Compiled = binary:compile_pattern(Pattern),
    {binary:match(Subject, Pattern),
     binary:match(Subject, Compiled),
     binary:at(Subject, 3),
     binary:matches(Subject, Pattern),
     binary:matches(Subject, Compiled),
     binary:split(Subject, Pattern),
     binary:split(Subject, Compiled),
     binary:split(Subject, Compiled, [global]),
     binary:split(Subject, Compiled, [global, trim]),
     binary:split(Subject, Compiled, [global, trim_all])}.

badargs() ->
    {capture(fun() -> binary:match(<<"abc">>, <<>>) end),
     capture(fun() -> binary:split(<<"abc">>, <<>>, [global]) end),
     capture(fun() -> binary:at(<<"abc">>, 3) end)}.

capture(Fun) ->
    try Fun() of
        Value -> {ok, Value}
    catch
        error:Reason:Stack ->
            [{Module, Function, Args, Location} | _] = Stack,
            {Reason, Module, Function, Args,
             proplists:get_value(error_info, Location, undefined)}
    end.

large() ->
    Subject = binary:copy(<<0>>, 1048576),
    Pattern = binary:compile_pattern(<<255>>),
    {binary:match(Subject, Pattern),
     [byte_size(Part) || Part <- binary:split(Subject, Pattern)]}.

%% Subjects and needles around the sizes where the search changes: 8 and 32 positions, needles of
%% 32 and 33 bytes. Few letters give false first and last bytes and overlapping matches.
needles() ->
    [begin
         Subject = letters(Length, Letters, Length * 31 + Letters),
         [begin
              Needle = needle(Subject, Size, Letters, Kind),
              Compiled = binary:compile_pattern(Needle),
              Start = Length div 5,
              Part = [{scope, {Start, Length - Start}}],
              Back = [{scope, {Length, Start - Length}}],
              <<_:3, Shifted:Length/binary, _:5>> = <<5:3, Subject/binary, 9:5>>,
              {Length, Letters, Size, Kind,
               binary:match(Subject, Needle), binary:match(Subject, Compiled, Part),
               binary:matches(Subject, Compiled), binary:matches(Shifted, Needle, Back),
               erlang:phash2({binary:split(Subject, Needle),
                              binary:split(Subject, Compiled, [global]),
                              binary:split(Shifted, Compiled, [global, trim_all]),
                              binary:replace(Subject, Needle, <<"<>">>, [global]),
                              binary:replace(Subject, Needle, <<"..">>, [global, {insert_replaced, 1}])})}
          end || Size <- [1, 2, 3, 8, 9, 31, 32, 33, 40], Kind <- [last, random]]
     end || Length <- [0, 1, 2, 7, 8, 9, 10, 31, 32, 33, 34, 39, 40, 41, 63, 64, 65, 66, 95, 100, 257],
            Letters <- [1, 2, 3, 20]].

%% Sets of patterns over few letters: common prefixes, patterns inside other patterns and at
%% their ends (failure functions of every depth), and duplicates.
tries() ->
    [begin
         Seed = Count * 1009 + Max * 101 + Letters * 11 + Round,
         Patterns = [letters(1 + (Seed * I) rem Max, Letters, Seed + I * 7919)
                     || I <- lists:seq(1, Count)],
         Subject = letters(200, Letters, Seed),
         Compiled = binary:compile_pattern(Patterns),
         {Patterns, binary:match(Subject, Compiled), binary:match(Subject, Patterns, [{scope, {50, 150}}]),
          binary:matches(Subject, Compiled),
          erlang:phash2({binary:split(Subject, Patterns, [global]),
                         binary:replace(Subject, Compiled, <<"<>">>, [global])})}
     end || Count <- [2, 3, 5, 12], Max <- [1, 2, 4, 9], Letters <- [1, 2, 3, 20], Round <- [1, 2, 3]].

needles_across_traps() ->
    [begin
         Subject = letters(300000, Letters, Size),
         Needle = needle(Subject, Size, Letters, last),
         Matches = binary:matches(Subject, Needle),
         {Letters, Size, length(Matches), erlang:phash2(Matches),
          binary:match(Subject, Needle),
          erlang:phash2(binary:split(Subject, Needle, [global]))}
     end || Letters <- [1, 2, 20], Size <- [2, 5, 32, 33]].

needle(Subject, Size, _, last) when byte_size(Subject) >= Size ->
    binary:part(Subject, byte_size(Subject), -Size);
needle(_, Size, Letters, _) ->
    letters(Size, Letters, Size).

letters(Length, Letters, Seed) -> letters(Length, Letters, Seed, []).
letters(0, _, _, Acc) -> list_to_binary(Acc);
letters(N, Letters, Seed, Acc) ->
    Next = (Seed * 1103515245 + 12345) band 16#7fffffff,
    letters(N - 1, Letters, Next, [$a + (Next bsr 16) rem Letters | Acc]).
"#;

#[test]
fn binary_search_results_and_error_info_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping binary search differential tests");
        return;
    };
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();

    for function in ["results", "badargs", "needles", "tries"] {
        let expected = reference.call(MODULE, function, &[]);
        let actual = vm
            .eval_scheduled(MODULE, function, &[], 1)
            .unwrap_or_else(|error| panic!("{function}: {error}"));
        assert_eq!(expected, CallResult::Ok(actual.term), "{function}");
    }
}

#[test]
fn binary_search_large_subject_matches_otp_across_traps() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    for function in ["large", "needles_across_traps"] {
        let expected = reference.call(MODULE, function, &[]);
        let actual = vm
            .eval_scheduled_reductions(MODULE, function, &[], 1, 4_000)
            .unwrap_or_else(|error| panic!("{function}: {error}"));
        assert_eq!(CallResult::Ok(actual.term), expected, "{function}");
    }
}
