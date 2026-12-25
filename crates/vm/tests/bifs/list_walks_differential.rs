//! `lists:keyfind/3`, `keymember/3`, `keysearch/3`, `member/2` and `--/2` against OTP 29.1.1 with
//! random lists: every kind of key, keys that are equal but not identical, elements that are no
//! tuples or too short, improper tails, positions without a tuple that long, and cells at even,
//! changing and random distances (docs/runtime/list-walks.md).

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::Term;
use similar_asserts::assert_eq;

const SOURCE: &str = r#"
-module(list_walks).
-export([run/1, traps/0, reductions/0]).

%% Built anew by each call, so that equal keys are different objects.
key(0) -> 0;
key(1) -> 1;
key(2) -> 1.0;
key(3) -> 0.0;
key(4) -> -0.0;
key(5) -> 1 bsl id(62);
key(6) -> float(1 bsl id(62));
key(7) -> (1 bsl id(62)) + 1;
key(8) -> -(1 bsl id(70));
key(9) -> atom;
key(10) -> [];
key(11) -> list_to_binary(["short ", integer_to_list(id(7))]);
key(12) -> list_to_binary(["short ", integer_to_list(id(8))]);
key(13) -> binary:copy(<<"0123456789">>, id(10));
key(14) -> <<_:3, B/bits>> = <<(id(5)):3, "short 7">>, B;
key(15) -> <<_:3, B/bits>> = <<(id(5)):3, "short 7", 2:3>>, B;
key(16) -> <<"short 7", (id(3)):3>>;
key(17) -> <<_, B/binary>> = binary:copy(<<"0123456789">>, id(10)), B;
key(18) -> {id(1), 2.0};
key(19) -> {id(1.0), 2};
key(20) -> {};
key(21) -> [id(1), 2 | 3];
key(22) -> [id(1.0), 2 | 3];
key(23) -> #{id(1) => 1.0};
key(24) -> #{id(1) => 1};
key(25) -> list_to_pid("<0.7.0>");
key(26) -> fun id/1;
key(27) -> fun list_walks:run/1;
key(28) -> <<>>;
key(29) -> 2.5;
key(30) -> maps:from_list([{I, I} || I <- lists:seq(1, id(40))]);
key(31) -> false;
%% Integers that are small terms and meet in one float.
key(32) -> 1 bsl 53;
key(33) -> (1 bsl 53) + 1;
key(34) -> float(1 bsl id(53));
key(35) -> -((1 bsl 53) + 1);
key(36) -> -float(1 bsl id(53));
key(N) -> N.

id(X) -> X.
rnd(N) -> rand:uniform(N) - 1.

%% Mostly keys of a few kinds, as in real lists.
pool() ->
    case rnd(5) of
        0 -> [rnd(37) || _ <- lists:seq(1, 3)];
        1 -> lists:seq(40, 40 + rnd(60));
        2 -> [2, 3, 4, 6, 29];
        3 -> lists:seq(0, 40);
        4 -> [5, 6, 7, 32, 33, 34, 35, 36]
    end.
pick(Pool) -> key(lists:nth(1 + rnd(length(Pool)), Pool)).

item(Pool, Odd) ->
    K = pick(Pool),
    case rnd(Odd) of
        0 -> K;
        1 -> {K};
        2 -> {};
        3 -> {x, K, y, z};
        4 -> [{K, K}];
        _ -> {K, pick(Pool)}
    end.

%% The distances of the cells: even, other data now and then, random order, two directions; and
%% where they are: the heap, a literal, a message, a table's copy, a fragment.
lay(0, L) -> L;
lay(1, L) -> [X || X <- L];
lay(2, L) ->
    {R, _} = lists:foldl(fun(X, {A, P}) ->
                             case rnd(5) of
                                 0 -> {[X | A], {P}};
                                 1 -> {[X | A], [1, 2 | X]};
                                 _ -> {[X | A], P}
                             end
                         end, {[], []}, L), R;
lay(3, L) ->
    {A, B} = lists:split(rnd(length(L) + 1), L),
    lists:reverse(A, lay(1, B));
lay(4, L) ->
    N = length(L),
    P = {{lists, list_walks}, N},
    persistent_term:put(P, L),
    C = persistent_term:get(P),
    [hd([x | C]) | C];
lay(5, L) -> self() ! {m, L}, receive {m, M} -> M end;
lay(6, L) ->
    T = ets:new(t, []),
    true = ets:insert(T, {k, L}),
    [{k, C}] = ets:lookup(T, k),
    true = ets:delete(T),
    C;
lay(7, L) -> binary_to_term(term_to_binary(L)).

tail(0) -> improper;
tail(1) -> {1, 2};
tail(2) -> <<"tail">>;
tail(_) -> [].

r(F) ->
    try F() of
        V when is_function(V) -> {function, V};
        V -> V
    catch
        C:R:S ->
            case hd(S) of
                {M, F1, A, I} when is_list(A) -> {C, R, M, F1, length(A), I};
                Top -> {C, R, Top}
            end
    end.

keys() ->
    Pool = pool(),
    N = case rnd(3) of 0 -> rnd(12); 1 -> rnd(60); 2 -> rnd(300) end,
    Odd = case rnd(2) of 0 -> 5 + rnd(20); 1 -> 1000 end,
    L = lay(rnd(8), [item(Pool, Odd) || _ <- lists:seq(1, N)]) ++ tail(rnd(12)),
    case rnd(3) of 0 -> erlang:garbage_collect(); _ -> ok end,
    Pos = element(1 + rnd(12), {1, 1, 1, 1, 1, 2, 2, 2, 4, 5, 1 bsl 40, (1 bsl 58) + 1}),
    [begin
         K = pick(Pool),
         {r(fun() -> lists:keyfind(K, Pos, L) end), r(fun() -> lists:keymember(K, Pos, L) end),
          r(fun() -> lists:keysearch(K, Pos, L) end)}
     end || _ <- lists:seq(1, 6)] ++
        [r(fun() -> lists:keyfind(key(0), P, L) end)
         || P <- [0, -1, 1 bsl 64, -(1 bsl 64), a, 1.0, (1 bsl 59) - 1]].

members() ->
    Pool = pool(),
    L = lay(rnd(8), [pick(Pool) || _ <- lists:seq(1, rnd(100))]) ++ tail(rnd(12)),
    [r(fun() -> lists:member(pick(Pool), L) end) || _ <- lists:seq(1, 8)].

subtract() ->
    Pool = pool(),
    N = element(1 + rnd(4), {4, 10, 40, 200}),
    M = element(1 + rnd(5), {3, 6, 17, 18, 100}),
    A = lay(rnd(8), [pick(Pool) || _ <- lists:seq(1, rnd(N))]) ++ tail(rnd(30)),
    B = lay(rnd(8), [pick(Pool) || _ <- lists:seq(1, rnd(M))]) ++ tail(rnd(30)),
    R = r(fun() -> A -- B end),
    case rnd(2) of 0 -> erlang:garbage_collect(); _ -> ok end,
    {R, r(fun() -> B -- A end)}.

%% Numbers over the whole range of a word meet in the same places of a filter.
wide() ->
    W = [(rnd(1 bsl 59) - (1 bsl 58)) band -(1 bsl rnd(50)) || _ <- lists:seq(1, 60)],
    {A, B} = lists:split(40, W ++ W),
    {A -- lists:sublist(B, 1 + rnd(20)), lists:sublist(A, 1 + rnd(16)) -- B}.

digest(X) -> erlang:phash2(X, 1 bsl 32).

run(Seed) ->
    _ = rand:seed(exsss, {Seed, 2, 3}),
    [{I, digest(keys()), digest(members()), digest(subtract()), digest(wide())}
     || I <- lists:seq(1, 400)].

%% Longer than a time slice, with the hit, the end or an improper end around each pause.
traps() ->
    Long = lists:seq(1, 300000),
    Kv = [{I, float(I)} || I <- Long],
    At = [39998, 39999, 40000, 40001, 40002, 64000, 64001, 80000, 80001, 299999, 300000, 300001],
    [{r(fun() -> lists:keyfind(I, 1, Kv) end), r(fun() -> lists:keyfind(I, 2, Kv) end),
      r(fun() -> lists:keyfind(float(I), 1, Kv) end),
      r(fun() -> lists:member(I, Long) end)} || I <- At] ++
        [[r(fun() -> lists:keyfind(x, 1, lists:sublist(Kv, N) ++ T) end),
          r(fun() -> lists:member(x, lists:sublist(Long, N) ++ T) end)]
         || N <- lists:seq(39998, 40002) ++ lists:seq(63998, 64002), T <- [[], x]] ++
        [length(Long -- lists:seq(1, 300000, S)) || S <- [7, 20000, 100000]] ++
        [length(lists:seq(299990, 299990 + N) -- Long) || N <- [3, 12, 40]] ++
        %% A short list that is used up, before and after the first pause and never, and what the
        %% long one ends in.
        [r(fun() -> lists:seq(At0, At0 + N) -- (lists:sublist(Long, Cells) ++ T) end)
         || At0 <- [1, 63990, 100000, 199990], N <- [0, 5, 15],
            Cells <- [64000, 64001, 100001, 200000], T <- [[], x]].

%% What a call costs, from a fresh slice on.
cost(F) ->
    erlang:yield(),
    {_, A} = process_info(self(), reductions),
    _ = r(F),
    {_, B} = process_info(self(), reductions),
    B - A.

reductions() ->
    [begin
         Self = self(),
         %% No collection, which costs reductions as well.
         Pid = spawn_opt(fun() -> Self ! {self(), costs(N)} end, [{min_heap_size, 1000000}]),
         receive {Pid, Costs} -> {N, Costs} end
     end || N <- [1, 7, 8, 9, 15, 16, 17, 31, 32, 33, 100, 1000, used_up]].

%% The short list is used up in the first slice, the end of the long one is reached in the second.
%% Whatever else runs at a pause can only add to the cost, in OTP as well: the least of a few.
costs(used_up) ->
    Ls = [lists:seq(1, Cells) || Cells <- [15000, 43000, 63000, 90000]],
    [lists:min([cost(fun() -> lists:seq(At, At + 15) -- L end) || _ <- [1, 2, 3, 4, 5]])
     || At <- [1, 3000, 3980], L <- Ls];
costs(N) ->
    L = lists:seq(1, N),
    Kv = [{I} || I <- L],
    B = [<<I:32>> || I <- L],
    [cost(F) || F <- [fun() -> lists:member(N, L) end, fun() -> lists:member(x, L) end,
                      fun() -> lists:member(x, L ++ x) end, fun() -> lists:member(<<N:32>>, B) end,
                      fun() -> lists:keyfind(N, 1, Kv) end, fun() -> lists:keyfind(1.5, 1, Kv) end,
                      fun() -> L -- [N] end, fun() -> L -- [x, y, 1, 2, z] end,
                      fun() -> [1, x, 2] -- L end, fun() -> L -- L end,
                      fun() -> [1, 2, 3] -- L end, fun() -> [1, 2, 3] -- (L ++ x) end,
                      fun() -> [N, x] -- L end]].
"#;

#[test]
fn random_lists_match_otp() {
    let reference = RefErl::start().expect("OTP 29 reference");
    let beam = reference.compile_named("list_walks", SOURCE, &[]).unwrap();
    reference.load("list_walks", &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let mut check = |function: &str, args: &[i64]| {
        let owned: Vec<_> = args.iter().map(|&arg| OwnedTerm::Int(arg)).collect();
        let expected = reference.call("list_walks", function, &owned);
        assert!(matches!(expected, CallResult::Ok(_)), "{expected:?}");
        let terms: Vec<_> = args.iter().map(|&arg| Term::small(arg).unwrap()).collect();
        let actual = vm
            .eval_scheduled("list_walks", function, &terms, 1)
            .unwrap();
        assert_eq!(expected, CallResult::Ok(actual.term));
    };
    for seed in 1..=8 {
        check("run", &[seed]);
    }
    check("traps", &[]);
    check("reductions", &[]);
}
