use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

/// `count(Needle, Reds, F)`: the cost `Reds` of the call `F`, to be equal to OTP's, or tagged for
/// `assert_at_most_otp` when it searches for a needle of 2 to 32 bytes.
///
/// `process_info(_, reductions)` counts only the first and the last slice of a call that yields
/// more than once, so it does not grow with the work. The yields come first: another process of the
/// only scheduler gets one turn for each. (A `running` trace would count them too, but it allocates
/// on the heap where a search that yielded holds its result open.)
const COUNT: &str = r#"
count(Needle, Reds, F) when byte_size(Needle) >= 2, byte_size(Needle) =< 32 ->
    {reds, yields(Reds, F) * 1000000 + Reds};
count(_, Reds, _) -> Reds.
%% The counter shows a whole slice as soon as a call yields.
yields(Reds, _) when Reds < 3900 -> 0;
yields(_, F) ->
    Peer = spawn(fun() -> turns(0) end),
    Before = turns_of(Peer),
    F(),
    Yields = turns_of(Peer) - Before,
    exit(Peer, kill),
    Yields.
turns(N) ->
    receive {turns, To} -> To ! {turns, N} after 0 -> ok end,
    erlang:yield(),
    turns(N + 1).
turns_of(Peer) ->
    Peer ! {turns, self()},
    receive {turns, N} -> N end.
"#;

/// OTP and this runtime on one scheduler each, for [`COUNT`].
fn on_one_scheduler() -> (RefErl, std::sync::MutexGuard<'static, crate::common::Vm>) {
    crate::common::Vm::request_eval_plus_s(1);
    let reference = RefErl::start_with_erl_args(&["+S", "1"]).expect("OTP 29 reference");
    (reference, crate::common::node())
}

#[test]
fn binary_match_matches_split_match_otp_results_and_reductions() {
    let (reference, mut vm) = on_one_scheduler();
    let source = r#"
-module(binary_find_differential).
-export([run/0]).
f(F) -> try F() catch C:R -> {C, R} end.
reds(F) ->
    erlang:garbage_collect(),
    erlang:yield(),
    {reductions, B} = process_info(self(), reductions),
    F(),
    {reductions, A} = process_info(self(), reductions),
    A - B.
run() ->
    process_flag(min_heap_size, 4000000),
    Small = <<"a,b,,c;d,e,,">>,
    Big = binary:copy(<<"abcdefghij,klmnopqrst;uvwxyz,">>, 60000),
    Never = binary:copy(<<"x">>, 700000),
    {ok, CP} = {ok, binary:compile_pattern(<<",">>)},
    CAC = binary:compile_pattern([<<",">>, <<";">>, <<"ab">>]),
    Pats = [<<",">>, <<"ab">>, [<<",">>, <<";">>], [<<"klm">>, <<"qr">>, <<"z,">>], CP, CAC, <<>>, [], [<<>>], foo, {bm, make_ref()}],
    Opts = [[], [{scope, {2, 5}}], [{scope, {3, -3}}], [{scope, {100, 1}}], [global], [global, trim], [global, trim_all],
            [trim], [trim_all], [global, {scope, {1, 8}}], [bad]],
    Subjects = [<<>>, Small, Big, Never, foo, <<1:3>>],
    Calls = [fun(S, P, O) -> binary:match(S, P, O) end, fun(S, P, O) -> binary:matches(S, P, O) end,
             fun(S, P, O) -> binary:split(S, P, O) end, fun(S, P, _) -> binary:match(S, P) end,
             fun(S, P, _) -> binary:matches(S, P) end, fun(S, P, _) -> binary:split(S, P) end],
    Compile = [f(fun() -> element(1, binary:compile_pattern(P)) end) || P <- Pats],
    Results = [{erlang:phash2(f(fun() -> C(S, P, O) end)),
                f(fun() -> F = fun() -> C(S, P, O) end, count(P, reds(F), F) end)}
               || S <- Subjects, P <- Pats, O <- Opts, C <- Calls, valid(S, P, O)],
    {Compile, length(Results), Results}.
%% Keep the number of combinations of the large subjects bounded.
valid(S, _P, O) when is_binary(S), byte_size(S) > 100000 -> O =:= [] orelse O =:= [global];
valid(_, _, _) -> true.
"#;
    let source = format!("{source}{COUNT}");
    let beam = reference
        .compile_named("binary_find_differential", &source, &[])
        .unwrap();
    reference.load("binary_find_differential", &beam).unwrap();
    let expected = reference.call("binary_find_differential", "run", &[]);
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("binary_find_differential", "run", &[], 1)
        .unwrap();
    crate::common::iodata_reductions::assert_at_most_otp(expected, actual.term);
}

#[test]
fn binary_find_result_buffer_growth_matches_otp() {
    let reference = RefErl::start().expect("OTP 29 reference");
    let module = "binary_find_buffer_differential";
    let source = r#"
-module(binary_find_buffer_differential).
-export([run/0]).
run() ->
    Padding = binary:copy(<<"xyz">>, 32),
    [begin
         <<_:3, Unaligned/binary>> = <<0:3, Subject/binary>>,
         [results(B, P)
          || B <- [Subject, Unaligned],
             Raw <- [<<"abc">>, <<"abcxyzabc">>, [<<"ab">>, <<"abc">>, <<"bc">>, <<"ab">>]],
             P <- [Raw, binary:compile_pattern(Raw)]]
     end || N <- [0, 1, 10, 11, 20, 21, 41],
            Core <- [binary:copy(<<"abcxyz">>, N)],
            Subject <- [Core, <<Padding/binary, Core/binary, Padding/binary>>]].

results(B, P) ->
    {binary:match(B, P), binary:matches(B, P), binary:split(B, P, [global]),
     binary:replace(B, P, <<"!">>), binary:replace(B, P, <<"!">>, [global])}.
"#;
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap();
    assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn boyer_moore_restarts_after_suffix_mismatches_like_otp() {
    let reference = RefErl::start().expect("OTP 29 reference");
    let module = "boyer_moore_restart_differential";
    let source = r#"
-module(boyer_moore_restart_differential).
-export([run/0]).

run() ->
    Prefix = binary:copy(<<"xbcabx">>, 100000),
    Subject = <<Prefix/binary, "abcabc", Prefix/binary, "abc">>,
    <<_:3, Unaligned/binary>> = <<0:3, Subject/binary>>,
    Scope = {scope, {3, byte_size(Subject) - 3}},
    Needle = <<"abc">>,
    [begin
         Split = binary:split(B, P, [global, trim, Scope]),
         {binary:match(B, P, [Scope]), binary:matches(B, P, [Scope]),
          [{byte_size(Part), erlang:phash2(Part)} || Part <- Split]}
     end || B <- [Subject, Unaligned], P <- [Needle, binary:compile_pattern(Needle)]].
"#;
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap();
    assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn aho_corasick_compilation_initializes_every_transition() {
    let reference = RefErl::start().expect("OTP 29 reference");
    let source = r#"
-module(binary_find_ac_initialization).
-export([run/0]).
unaligned(B) -> <<_:3, U/binary>> = <<0:3, B/binary>>, U.
run() ->
    Low = unaligned(<<0, 0, 255>>),
    High = unaligned(<<255, 0, 255>>),
    Needles = [Low, High, <<0, 255>>, High],
    AllBytes = list_to_binary(lists:seq(0, 255)),
    Subject = unaligned(<<AllBytes/binary, 0, 0, 255, 255, 0, 255, AllBytes/binary>>),
    [[binary:match(Subject, P), binary:matches(Subject, P),
      binary:split(Subject, P, [global])]
     || P <- [Needles, binary:compile_pattern(Needles)]].
"#;
    let module = "binary_find_ac_initialization";
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap();
    assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn binary_split_releases_only_the_unused_result_heap() {
    let reference = RefErl::start().expect("OTP 29 reference");
    let source = r#"
-module(binary_split_result_heap).
-export([run/0]).
unaligned(B) -> <<_:3, U/binary>> = <<0:3, B/binary>>, U.
run() ->
    Pieces = [binary:copy(<<42>>, N) || N <- [0, 1, 64, 65]],
    Results = [binary:split(Subject, <<255>>, Options)
               || Left <- Pieces, Right <- Pieces,
                  Subject <- [<<Left/binary, 255, Right/binary>>,
                              unaligned(<<Left/binary, 255, Right/binary>>)],
                  Options <- [[], [trim], [trim_all]]],
    true = erlang:garbage_collect(),
    Results.
"#;
    let module = "binary_split_result_heap";
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap();
    assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn binary_split_pieces_match_otp_at_on_heap_limit() {
    let reference = RefErl::start().expect("OTP 29 reference");
    let module = "binary_split_heap_limit";
    let source = r#"
-module(binary_split_heap_limit).
-export([run/0]).
run() ->
    [begin
         Subject = <<Left/binary, ",", Right/binary, ",">>,
         <<_:3, Unaligned/binary>> = <<0:3, Subject/binary>>,
         [[{P, binary:referenced_byte_size(P)} || P <- binary:split(B, <<",">>, Opts)]
          || B <- [Subject, Unaligned], Opts <- [[], [trim], [global], [global, trim_all]]]
     end || LeftSize <- [0, 1, 63, 64, 65, 66],
            RightSize <- [63, 64, 65],
            Left <- [binary:copy(<<"a">>, LeftSize)],
            Right <- [binary:copy(<<"b">>, RightSize)]].
"#;
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap();
    assert_eq!(expected, CallResult::Ok(actual.term));
}

/// A 2 MB subject with 500000 matches traps many times in the search phase and in the result
/// phase (`BFResult`) of `matches/2,3` and `split/3 [global]`.
#[test]
fn binary_global_result_phase_matches_otp_results_and_reductions() {
    let (reference, mut vm) = on_one_scheduler();
    let source = r#"
-module(binary_global_result_differential).
-export([run/0]).
reds(F) ->
    erlang:garbage_collect(),
    erlang:yield(),
    {reductions, B} = process_info(self(), reductions),
    R = F(),
    {reductions, A} = process_info(self(), reductions),
    {A - B, erlang:phash2(R), if is_list(R) -> length(R); true -> 0 end}.
run() ->
    process_flag(min_heap_size, 20000000),
    Subject = binary:copy(<<"abc,">>, 524288),
    Tail = iolist_to_binary([Subject, <<"abc,,">>]),
    BM = binary:compile_pattern(<<",">>),
    AC = binary:compile_pattern([<<",">>, <<"bc">>]),
    Calls = [fun(S) -> binary:matches(S, BM) end,
             fun(S) -> binary:matches(S, AC) end,
             fun(S) -> binary:matches(S, <<"c,">>, [{scope, {10, 2000000}}]) end,
             fun(S) -> binary:split(S, BM, [global]) end,
             fun(S) -> binary:split(S, AC, [global, trim]) end,
             fun(S) -> binary:split(S, BM, [global, trim_all]) end,
             fun(S) -> binary:split(S, <<"c,">>, [global, trim, {scope, {5, 2000000}}]) end],
    Needles = [<<",">>, multi, <<"c,">>, <<",">>, multi, <<",">>, <<"c,">>],
    [begin
         F = fun() -> C(S) end,
         {Reds, Hash, Length} = reds(F),
         {count(Needle, Reds, F), Hash, Length}
     end || S <- [Subject, Tail], {Needle, C} <- lists:zip(Needles, Calls)].
"#;
    let source = format!("{source}{COUNT}");
    let module = "binary_global_result_differential";
    let beam = reference.compile_named(module, &source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, "run", &[]);
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap();
    crate::common::iodata_reductions::assert_at_most_otp(expected, actual.term);
}

/// Option-list and pattern edge cases of erl_bif_binary.c: improper option tails (accepted by
/// `parse_match_opts_list`/`parse_split_opts_list`), bignum and negative scopes, unaligned
/// sub-binary subjects and patterns, mismatched `{bm|ac, Ref}` tags, overlapping
/// Aho-Corasick patterns, single splits with `trim`/`trim_all`, and first matches far into a
/// large subject (search-phase traps of `match/2,3` and `split/2,3`).
#[test]
fn binary_find_option_and_pattern_edges_match_otp() {
    let (reference, mut vm) = on_one_scheduler();
    let source = r#"
-module(binary_find_edges_differential).
-export([run/0]).
f(F) -> try F() catch C:R -> {C, R} end.
reds(F) ->
    erlang:garbage_collect(),
    erlang:yield(),
    {reductions, B} = process_info(self(), reductions),
    R = f(F),
    {reductions, A} = process_info(self(), reductions),
    {A - B, R}.
counted(Needle, F) -> {Reds, R} = reds(F), {count(Needle, Reds, fun() -> f(F) end), R}.
unaligned(B) -> <<_:3, U/binary>> = <<0:3, B/binary>>, U.
run() ->
    process_flag(min_heap_size, 4000000),
    S = <<"he said she sells sea shells;; by the sea, shore,">>,
    U = unaligned(S),
    BM = binary:compile_pattern(<<"se">>),
    AC = binary:compile_pattern([<<"he">>, <<"she">>, <<"hers">>, <<"s">>]),
    Pats = [<<"se">>, unaligned(<<"se">>), [<<"he">>, <<"she">>, <<"hers">>, <<"s">>],
            [<<"sea">>, unaligned(<<"ea">>), <<"a">>], [<<",">>, <<";">>], <<";">>, BM, AC,
            {bm, element(2, AC)}, {ac, element(2, BM)}, {bm, make_ref()}, {xx, element(2, BM)},
            {bm}, [<<"a">> | <<"b">>], [<<1:4>>]],
    Opts = [[{scope, {0, 10}} | foo], [global | foo], [trim | bar], [{scope, {1 bsl 64, 1}}],
            [{scope, {1 bsl 63, -1}}], [{scope, {49, -49}}], [{scope, {0, 1 bsl 63}}],
            [{scope, {3, -4}}], [{scope, {5, 0}}], [global, trim], [global, trim_all], [trim],
            [trim_all], [global, {scope, {11, 30}}, trim_all], [{scope, {0, 49}}, global, trim],
            [{scope, 3}], [{scope, {a, 1}}], [{other, {0, 1}}], [{scope, {0, 1}, x}], foo],
    Calls = [fun(Sub, P, O) -> binary:match(Sub, P, O) end,
             fun(Sub, P, O) -> binary:matches(Sub, P, O) end,
             fun(Sub, P, O) -> binary:split(Sub, P, O) end],
    Needle = fun(P) when P =:= BM -> <<"se">>; (P) -> P end,
    Edges = [counted(Needle(P), fun() -> C(Sub, P, O) end)
             || Sub <- [S, U], P <- Pats, O <- Opts, C <- Calls],
    Splits = [binary:split(Sub, P, O)
              || Sub <- [<<",a,,b,">>, <<",">>, <<",,">>, <<"a,">>, <<",a">>, <<>>],
                 P <- [<<",">>, [<<",">>, <<"a">>]],
                 O <- [[], [trim], [trim_all], [global], [global, trim], [global, trim_all]]],
    Big = binary:copy(<<"abcdefghij">>, 300000),
    BigEnd = <<Big/binary, "needle", Big/binary, "needle">>,
    Far = [counted(P, fun() -> C(P) end)
           || {P, C} <- [
                {<<"needle">>, fun(P) -> binary:match(BigEnd, P) end},
                {[<<"needle">>, <<"nee">>, <<"zz">>], fun(P) -> binary:match(BigEnd, P) end},
                {<<"needle">>, fun(P) -> binary:split(BigEnd, P) end},
                {[<<"needle">>, <<"q">>], fun(P) -> binary:split(BigEnd, P, [trim]) end},
                {[<<"needle">>, <<"eed">>], fun(P) -> binary:matches(BigEnd, P) end},
                {<<"needle">>, fun(P) -> binary:split(BigEnd, P, [global, trim_all]) end},
                {<<"needle">>, fun(P) -> binary:match(unaligned(BigEnd), P,
                                                      [{scope, {byte_size(BigEnd), -3000000}}]) end},
                {<<"x">>, fun(P) -> binary:match(Big, P) end},
                {<<"jab">>, fun(P) -> binary:match(Big, P) end},
                {<<Big:40/binary, "needle">>, fun(P) -> binary:match(BigEnd, P) end},
                {<<"eedle", Big:35/binary>>, fun(P) -> binary:matches(BigEnd, P) end}]],
    Compile = [f(fun() -> element(1, binary:compile_pattern(P)) end)
               || P <- [[<<"a">>], [<<"a">>, <<"a">>], unaligned(<<"ab">>), [<<>>, <<"a">>],
                        [<<"a">> | x], <<1:7>>, 42]],
    {Edges, Splits, Far, Compile}.
"#;
    let source = format!("{source}{COUNT}");
    let module = "binary_find_edges_differential";
    let beam = reference.compile_named(module, &source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, "run", &[]);
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap();
    crate::common::iodata_reductions::assert_at_most_otp(expected, actual.term);
}
