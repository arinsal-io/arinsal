//! Every way to build a large map, from pairs in every order: the same map, in the same order and
//! of the same size, as in erts (docs/runtime/map-building.md, docs/runtime/map-walks.md).

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::Term;

const SOURCE: &str = r#"
-module(map_build_diff).
-export([late_errors/0, orders/0, moved/0, near/0, builders/0, external/0, errors/0, traced/0, walks/0,
         atoms/0, collected/0, killed/0, few_keys/2]).

key(int, I) -> I;
key(big, I) -> (1 bsl 70) + I;
key(float, I) -> I * 1.5;
key(bin, I) -> <<"user-", (integer_to_binary(I))/binary>>;
key(long, I) -> <<(binary:copy(<<"p">>, 80))/binary, I:32>>;
key(tuple, I) -> {user, I};
key(list, I) -> [I, I + 1];
key(map, I) -> #{I => I};
key(mixed, I) -> key(element(I rem 8 + 1, {int, big, float, bin, long, tuple, list, map}), I).
kinds() -> [int, big, float, bin, long, tuple, list, map, mixed].

pairs(Kind, N) -> [{key(Kind, I), I} || I <- lists:seq(1, N)].

%% What a program can see of a map: its order, its size on the heap, each lookup.
digest(M) ->
    L = maps:to_list(M),
    true = lists:all(fun({K, V}) -> map_get(K, M) =:= V end, L),
    {map_size(M), erlang:phash2(L), erlang:phash2(maps:keys(M)), erts_debug:flat_size(M)}.

shuffle(L) -> [X || {_, _, X} <- lists:sort([{erlang:phash2({I, 7}), I, X}
                                             || {I, X} <- lists:enumerate(L)])].

orders() ->
    [begin
         P = pairs(Kind, N),
         M = maps:from_list(P),
         D = digest(M),
         L = maps:to_list(M),
         [true = maps:from_list(X) =:= M andalso digest(maps:from_list(X)) =:= D
          || X <- [L, lists:reverse(L), lists:sort(L), shuffle(L), lists:reverse(P)]],
         %% the last value of a key wins, wherever the pairs before it lie
         New = [{K, {new, V}} || {K, V} <- L],
         [true = maps:from_list(A ++ B) =:= maps:from_list(New)
          || A <- [L, lists:reverse(L), shuffle(L)],
             B <- [New, lists:reverse(New), shuffle(New)]],
         {Kind, N, D}
     end || Kind <- kinds(), N <- [1, 32, 33, 34, 63, 64, 65, 100, 129, 1000, 5000]].

%% One pair at every wrong place, and one pair twice at every place.
moved() ->
    [begin
         M = maps:from_list(pairs(Kind, N)),
         Up = maps:to_list(M),
         [begin
              {A, [X | B]} = lists:split(At, L),
              {A1, B1} = lists:split((At + Off) rem N, A ++ B),
              true = maps:from_list(A1 ++ [X | B1]) =:= M,
              {K, _} = X,
              Twice = maps:from_list(A1 ++ [{K, again} | B1] ++ [{K, last}]),
              true = Twice =:= M#{K := last}
          end || L <- [Up, lists:reverse(Up)], At <- lists:seq(0, N - 1), Off <- [1, N div 2]],
         {Kind, N, digest(M)}
     end || Kind <- [int, bin, tuple], N <- lists:seq(33, 66)].

%% Random lists that are nearly in the order of a map.
near() ->
    _ = rand:seed(exsss, {29, 12, 2026}),
    [begin
         Kind = lists:nth(rand:uniform(9), kinds()),
         N = 30 + rand:uniform(300),
         From = rand:uniform(100000),
         M = maps:from_list([{key(Kind, From + I), I} || I <- lists:seq(1, N)]),
         L0 = case rand:uniform(2) of
                  1 -> maps:to_list(M);
                  2 -> lists:reverse(maps:to_list(M))
              end,
         L = lists:foldl(fun(_, Acc) -> disturb(rand:uniform(4), Acc) end, L0,
                         lists:seq(1, rand:uniform(6) - 1)),
         {Kind, N, digest(maps:from_list(L)), digest(maps:from_keys([K || {K, _} <- L], v))}
     end || _ <- lists:seq(1, 400)].

disturb(1, L) -> {A, [X | B]} = split(L), {C, D} = split(A ++ B), C ++ [X | D];
disturb(2, L) -> {_, [{K, _} | _]} = split(L), {C, D} = split(L), C ++ [{K, rand:uniform(9)} | D];
disturb(3, L) -> {A, B} = split(L), B ++ A;
disturb(4, L) -> {A, B} = split(L), A ++ lists:reverse(B).
split(L) -> lists:split(rand:uniform(length(L)) - 1, L).

builders() ->
    [begin
         P = pairs(Kind, N),
         M = maps:from_list(P),
         {P1, P2} = lists:split(N div 2, P),
         T = ets:new(t, [set]),
         true = ets:insert(T, {k, M}),
         S = self(),
         Pid = spawn_link(fun() -> receive X -> S ! {self(), X} end end),
         Pid ! M,
         Bin = term_to_binary(M),
         All = [M,
                #{K => V || {K, V} <- P},
                #{K => V || K := V <- M},
                maps:map(fun(_, V) -> V end, M),
                maps:filter(fun(_, _) -> true end, M),
                maps:filtermap(fun(_, V) -> {true, V} end, M),
                maps:from_list(maps:to_list(maps:iterator(M))),
                maps:merge(maps:from_list(P1), maps:from_list(P2)),
                maps:merge(maps:from_list(P2), maps:from_list(P1)),
                maps:merge_with(fun(_, _, V) -> V end, maps:from_list(P2), maps:from_list(P1)),
                lists:foldl(fun({K, V}, A) -> A#{K => V} end, #{}, P),
                maps:map(fun(_, [V]) -> V end,
                         maps:groups_from_list(fun({K, _}) -> K end, fun({_, V}) -> V end, P)),
                binary_to_term(Bin),
                binary_to_term(term_to_binary(M, [deterministic])),
                binary_to_term(term_to_binary(M, [compressed])),
                element(2, hd(ets:lookup(T, k))),
                hd(ets:select(T, [{{k, '$1'}, [], ['$1']}])),
                hd(ets:select(T, [{{k, '_'}, [], [{const, M}]}])),
                receive {Pid, Y} -> Y end],
         D = digest(M),
         [true = X =:= M andalso digest(X) =:= D || X <- All],
         Ks = [K || {K, _} <- P],
         {Kind, N, D, digest(maps:from_keys(Ks, v)), digest(maps:from_keys(maps:keys(M), v))}
     end || Kind <- kinds(), N <- [20, 33, 40, 63, 64, 200, 3000]].

%% Pairs in every order in the external format, which allows no key twice.
external() ->
    [begin
         M = maps:from_list(pairs(Kind, N)),
         L = maps:to_list(M),
         [true = digest(binary_to_term(ext(X))) =:= digest(M)
          || X <- [L, lists:reverse(L), lists:sort(L), shuffle(L)]],
         [{'EXIT', {badarg, _}} = (catch binary_to_term(ext(X)))
          || X <- [L ++ [hd(L)], [hd(L) | L], [lists:last(L) | L], shuffle(L) ++ [lists:nth(9, L)]]],
         {Kind, N, digest(M)}
     end || {Kind, N} <- [{int, 70000} | [{K, N} || K <- kinds(), N <- [33, 64, 65, 1000]]]].
ext(L) ->
    Ext = fun(T) -> <<131, B/binary>> = term_to_binary(T), B end,
    iolist_to_binary([131, 116, <<(length(L)):32>>, [[Ext(K), Ext(V)] || {K, V} <- L]]).

%% The call must find the fault before it yields for the first time, after 160,000 pairs: erl
%% 29.1.1 loses the exception of a call that has yielded and never returns.
errors() -> errors(30000, [0, 32, 33, 5000, 29999, 30000]).
late_errors() ->
    lists:usort([{C, R, M, F, I} || {C, R, M, F, _, I} <- errors(400000, [170000, 399999, 400000])]).
errors(N, Places) ->
    P = [{I, I} || I <- lists:seq(1, N)],
    Up = maps:to_list(maps:from_list(P)),
    [try erlang:yield(), F() of _ -> no_error
     catch C:R:St -> {Mod, Fn, As, Info} = hd(St), {C, R, Mod, Fn, erlang:phash2(As), Info} end
     || L <- [P, Up], At <- Places,
        {A, B} <- [lists:split(At, L)],
        F <- [fun() -> maps:from_list(A ++ [bad | B]) end,
              fun() -> maps:from_list(A ++ [{1, 2, 3} | B]) end,
              fun() -> maps:from_list(A ++ tail) end,
              fun() -> maps:from_keys(A ++ tail, v) end]].

traced() ->
    [begin
         L = maps:to_list(maps:from_list([{I, I} || I <- lists:seq(1, N)])),
         S = self(),
         Pid = spawn_link(fun() ->
             receive go -> ok end,
             A = maps:from_list(L),
             B = maps:from_list(shuffle(L)),
             C = maps:map(fun(_, V) -> V end, A),
             S ! {self(), A =:= B andalso B =:= C}
         end),
         1 = erlang:trace(Pid, true, [call]),
         MFs = [{maps, F, '_'} || F <- [from_list, map, iterator]],
         [erlang:trace_pattern(MF, [{'_', [], [{return_trace}]}], [local]) || MF <- MFs],
         Pid ! go,
         true = receive {Pid, R} -> R end,
         Ref = erlang:trace_delivered(Pid),
         Es = events(Pid, Ref),
         [erlang:trace_pattern(MF, false, [local]) || MF <- MFs],
         {N, Es}
     end || N <- [10, 33, 1000, 100000]].
events(Pid, Ref) ->
    receive
        {trace_delivered, Pid, Ref} -> [];
        {trace, Pid, call, {M, F, As}} -> [{call, M, F, length(As)} | events(Pid, Ref)];
        {trace, Pid, return_from, MFA, R} ->
            Seen = case R of _ when is_map(R) -> map_size(R); _ -> other end,
            [{return_from, MFA, Seen} | events(Pid, Ref)]
    end.

%% An iterator yields the pairs of maps:to_list/1, however the walk is cut into batches.
walks() ->
    [begin
         M = maps:from_list(pairs(Kind, N)),
         L = maps:to_list(M),
         [begin
              erlang:yield(),
              erlang:bump_reductions(max(0, 4000 - Left)),
              L = walk(maps:next(maps:iterator(M)))
          end || Left <- [1, 5, 130, 509, 513, 1000, 4000]],
         L = [{K, V} || K := V <- M],
         L = lists:reverse(maps:fold(fun(K, V, A) -> [{K, V} | A] end, [], M)),
         {Kind, N, digest(M)}
     end || Kind <- [int, bin, mixed],
            N <- [32, 33, 64, 127, 128, 129, 159, 160, 161, 200, 1000, 20000]].
walk({K, V, I}) -> [{K, V} | walk(maps:next(I))];
walk(none) -> [].

%% The hash of an atom, and with it the order, is the runtime's own.
atoms() ->
    [begin
         P = [{list_to_atom("map_build_" ++ integer_to_list(I)), I} || I <- lists:seq(1, N)],
         M = maps:from_list(P),
         L = maps:to_list(M),
         [true = maps:from_list(X) =:= M andalso maps:to_list(maps:from_list(X)) =:= L
          || X <- [L, lists:reverse(L), shuffle(L)]],
         true = maps:to_list(binary_to_term(term_to_binary(M))) =:= L,
         {N, lists:sort(L) =:= lists:sort(P), erts_debug:flat_size(M) > 0}
     end || N <- [33, 64, 1000, 5000]].

%% The reductions of lists of N pairs with K different keys, which come equally often in no order
%% or in runs, or of which one has nearly all pairs. The sum over many lists: the pivots of the
%% quicksort are drawn at random. For up to 128 records the draw is the same in all lists of a
%% node, so the runs begin at another place in each list.
few_keys(N, Lists) ->
    [{{N, K, Shape}, lists:sum([charge(few(Shape, N, K, J * 1000003)) || J <- lists:seq(1, Lists)])}
     || K <- lists:usort([1, 2, 3, 5, 10, 16, 32, N div 10, N div 2, N]), K =< N,
        Shape <- [even, runs, one]].
few(even, N, K, Key) -> [{Key + I rem K, I} || {_, I} <- lists:sort([{erlang:phash2({I, K, Key}), I} || I <- lists:seq(1, N)])];
few(runs, N, K, Key) -> [{Key + (I + Key) rem N * K div N, I} || I <- lists:seq(0, N - 1)];
few(one, N, K, Key) -> [{Key + min(I, K), I} || {_, I} <- lists:sort([{erlang:phash2({I, K, Key}), I} || I <- lists:seq(1, N)])].
charge(L) ->
    S = self(),
    Pid = spawn_opt(fun() ->
        receive go -> ok end,
        erlang:yield(),
        {_, R0} = process_info(self(), reductions),
        M = maps:from_list(L),
        {_, R1} = process_info(self(), reductions),
        S ! {self(), R1 - R0},
        map_size(M)
    end, [link, {min_heap_size, 1000000}]),
    Pid ! go,
    receive {Pid, R} -> R end.

long() ->
    Up = maps:to_list(maps:from_list([{I, I} || I <- lists:seq(1, 100000)])),
    [Up, lists:reverse(Up), shuffle(Up), lists:sort(Up),
     [{I rem 1000, I} || I <- lists:seq(1, 100000)]].

%% Collections are asked for from outside while the calls are under way.
collected() ->
    [begin
         S = self(),
         Pid = spawn_link(fun() ->
             Ms = [maps:from_list(L) || _ <- lists:seq(1, 2)],
             S ! {self(), done, [digest(M) || M <- lists:usort(Ms)]}
         end),
         [begin
              under_way(Pid, 4000 * Yields),
              Pid ! ignored,
              erlang:garbage_collect(Pid)
          end || Yields <- lists:seq(1, 12)],
         receive {Pid, done, D} -> D end
     end || L <- long()].

%% A call that is killed under way gives its memory back: 120 kills leave less than the counters
%% of one array of records (262,144 bytes; its records have 3,200,000).
killed() ->
    erts_debug:set_internal_state(available_internal_state, true),
    Ls = [[{I rem 5, I} || I <- lists:seq(1, 100000)] | long()],
    kill_all(Ls),
    Before = system(),
    kill_all(Ls),
    Grown = system() - Before,
    erts_debug:set_internal_state(available_internal_state, false),
    case Grown < 100000 of true -> given_back; false -> {kept, Grown} end.
kill_all(Ls) ->
    [begin
         {Pid, Ref} = spawn_monitor(fun() -> build(L) end),
         under_way(Pid, 4000 * Yields),
         exit(Pid, kill),
         receive {'DOWN', Ref, process, Pid, killed} -> ok end
     end || L <- Ls, Yields <- lists:seq(1, 20)].
build(L) -> maps:from_list(L), build(L).
under_way(Pid, Reds) ->
    case process_info(Pid, reductions) of
        {reductions, R} when R < Reds -> erlang:yield(), under_way(Pid, Reds);
        _ -> ok
    end.
%% Without the blocks that wait for the scheduler they come from to free them.
system() ->
    ok = erts_debug:set_internal_state(wait, deallocations),
    erlang:memory(system).
"#;

fn compare_with_otp(functions: &[&str]) {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let source = arinsal_difftest::scale_hang_limits(SOURCE);
    let beam = reference
        .compile_named("map_build_diff", &source, &[])
        .unwrap();
    reference.load("map_build_diff", &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    for function in functions {
        let expected = reference.call("map_build_diff", function, &[]);
        assert!(
            matches!(expected, CallResult::Ok(_)),
            "OTP {function}: {expected:?}"
        );
        let actual = vm
            .eval_scheduled("map_build_diff", function, &[], 2)
            .unwrap_or_else(|error| panic!("{function}: {error}"));
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term), "{function}");
    }
}

#[test]
fn pairs_in_every_order_build_the_map_of_otp() {
    compare_with_otp(&["orders", "atoms"]);
}

#[test]
fn a_pair_at_every_wrong_place_builds_the_map_of_otp() {
    compare_with_otp(&["moved"]);
}

#[test]
fn random_lists_near_the_order_of_a_map_build_the_map_of_otp() {
    compare_with_otp(&["near"]);
}

#[test]
fn every_builder_of_a_large_map_builds_the_map_of_otp() {
    compare_with_otp(&["builders"]);
}

#[test]
fn map_pairs_in_external_format_decode_in_every_order() {
    compare_with_otp(&["external"]);
}

#[test]
fn map_constructors_fail_and_trace_like_otp() {
    compare_with_otp(&["errors", "traced"]);
    let mut vm = crate::common::node();
    let late = vm
        .eval_scheduled("map_build_diff", "late_errors", &[], 2)
        .unwrap();
    let atom = |name: &str| OwnedTerm::Atom(name.into());
    let error_info = OwnedTerm::Tuple(vec![
        atom("error_info"),
        OwnedTerm::Map(vec![(atom("module"), atom("erl_stdlib_errors"))]),
    ]);
    let failed = |function: &str| {
        OwnedTerm::Tuple(vec![
            atom("error"),
            atom("badarg"),
            atom("maps"),
            atom(function),
            OwnedTerm::list(vec![error_info.clone()]),
        ])
    };
    similar_asserts::assert_eq!(
        OwnedTerm::list(vec![failed("from_keys"), failed("from_list")]),
        late.term
    );
}

#[test]
fn iterator_batches_of_every_length_yield_the_pairs_of_the_map() {
    compare_with_otp(&["walks"]);
}

#[test]
fn a_map_is_built_across_collections_and_gives_its_memory_back_when_killed() {
    compare_with_otp(&["collected"]);
    let mut vm = crate::common::node();
    let given_back = vm
        .eval_scheduled("map_build_diff", "killed", &[], 2)
        .unwrap();
    assert_eq!(given_back.term, OwnedTerm::Atom("given_back".into()));
}

/// The passes that place the records by their hash would be more than the quicksort of OTP makes
/// over a list with few different keys. Such a list goes to the quicksort here too, and costs the
/// same. With one key there is nothing to draw, and the charges are equal. Otherwise the sums over
/// many lists differ by the luck of the pivots, up to 4 % between two runs of erl. To place the
/// records of such lists would cost 15 % more. Lists without repeats are placed, and never cost
/// more than two thirds of the quicksort, nor do longer lists with each key twice.
#[test]
fn lists_with_few_different_keys_charge_no_more_than_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference
        .compile_named("map_build_diff", SOURCE, &[])
        .unwrap();
    reference.load("map_build_diff", &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let mut wrong = Vec::new();
    for (pairs, lists) in [
        (33, 100),
        (40, 100),
        (64, 100),
        (65, 100),
        (100, 100),
        (300, 60),
        (1_000, 40),
        (10_000, 12),
        (30_000, 4),
    ] {
        let args = [OwnedTerm::Int(pairs), OwnedTerm::Int(lists)];
        let expected = match reference.call("map_build_diff", "few_keys", &args) {
            CallResult::Ok(expected) => expected,
            other => panic!("OTP, {pairs} pairs: {other:?}"),
        };
        let args = [pairs, lists].map(|n| Term::small(n).unwrap());
        let actual = vm
            .eval_scheduled("map_build_diff", "few_keys", &args, 1)
            .unwrap()
            .term;
        let (expected, actual) = (rows(&expected), rows(&actual));
        assert_eq!(expected.len(), actual.len());
        let placed = |keys: i64, shape: &OwnedTerm| {
            let twice =
                pairs >= 300 && keys == pairs / 2 && *shape != OwnedTerm::Atom("one".into());
            keys == pairs || twice
        };
        for (otp, here) in expected.iter().zip(actual) {
            // {{pairs, keys, shape}, sum of the reductions}
            let (OwnedTerm::Tuple(otp), OwnedTerm::Tuple(here)) = (otp, here) else {
                panic!("not lists and their charge: {otp:?} {here:?}");
            };
            assert_eq!(otp[0], here[0]);
            let (OwnedTerm::Tuple(list), OwnedTerm::Int(charge), OwnedTerm::Int(ours)) =
                (&otp[0], &otp[1], &here[1])
            else {
                panic!("reductions are integers: {otp:?} {here:?}");
            };
            let right = match list[1] {
                OwnedTerm::Int(1) => ours == charge,
                OwnedTerm::Int(keys) if placed(keys, &list[2]) => ours * 3 <= charge * 2,
                _ => *ours <= charge + charge / 12,
            };
            if !right {
                wrong.push(format!("{list:?}: OTP {charge}, here {ours}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

fn rows(term: &OwnedTerm) -> &[OwnedTerm] {
    match term {
        OwnedTerm::List { elems, .. } => elems,
        other => panic!("not a list: {other:?}"),
    }
}
