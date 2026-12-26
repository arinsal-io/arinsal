%% Maps of 29 to 36 keys made in every way, among them from more pairs than they have keys. A map
%% is a small one up to 32 keys and a large one above, whatever made it: the order of two maps of
%% one size takes them to be of one form.
-module(map_form_limit).
-export([run/0]).

run() ->
    Ms = lists:append([made(N) || N <- lists:seq(29, 36)]),
    Forms = [{Name, map_size(M), erts_internal:term_type(M)} || {Name, M} <- Ms],
    %% For each map a row: against every map `<`, `==` with `=:=`, the exact order, the order in a
    %% tuple with a sort.
    Rows = [{Name, [[$0 + b(A < B), $0 + b(A == B) + 2 * b(A =:= B), $1 + sign(erts_internal:cmp_term(A, B)),
                     $0 + b({x, A} < {x, B}) + 2 * b(lists:sort([B, A]) =:= [A, B])] || {_, B} <- Ms]}
            || {Name, A} <- Ms],
    {Forms, Rows}.

b(true) -> 1;
b(false) -> 0.

sign(0) -> 0;
sign(N) when N < 0 -> -1;
sign(_) -> 1.

%% The keys 1..N. `d/1` gives a key for the place of a pair in a literal: N different ones.
d(I) -> (I - 1) rem get(keys) + 1.
k(N) -> lists:seq(1, N).
made(N) ->
    put(keys, N),
    Full = maps:from_list([{I, I} || I <- k(40)]),
    T = ets:new(t, []),
    ets:insert(T, list_to_tuple([d(I) || I <- k(36)])),
    Tuple = list_to_tuple([list_to_atom("$" ++ integer_to_list(I)) || I <- k(36)]),
    %% 36 pairs, so a large map is made first (`matchMkHashMap`), whatever is left of it. Pairs with
    %% one key have one value: which of them stays depends on the numbers of the atoms `'$N'`, and
    %% these differ from one start of erl to the next.
    Selected = ets:select(T, [{Tuple, [], [maps:from_list([{element(I, Tuple), element(I, Tuple)} || I <- k(36)])]}]),
    ets:delete(T),
    [{{N, Name}, M} || {Name, M} <- [
        {from_list, maps:from_list([{I, I} || I <- k(N)])},
        {from_list_twice, maps:from_list([{I, I} || I <- k(N) ++ k(N)])},
        {from_list_more, maps:from_list([{d(I), I} || I <- k(36)])},
        {from_keys, maps:from_keys(k(N) ++ k(5), v)},
        {literal, literal()},
        {put, lists:foldl(fun(I, M) -> maps:put(d(I), I, M) end, #{}, k(40))},
        {update, lists:foldl(fun(I, M) -> M#{d(I) => I} end, #{}, k(40))},
        {remove, lists:foldl(fun(I, M) -> maps:remove(I, M) end, Full, lists:seq(N + 1, 40))},
        {take, lists:foldl(fun(I, M) -> {_, R} = maps:take(I, M), R end, Full, lists:seq(40, N + 1, -1))},
        {without, maps:without(lists:seq(N + 1, 40), Full)},
        {with, maps:with(k(N), Full)},
        {filter, maps:filter(fun(K, _) -> K =< N end, Full)},
        {merge, maps:merge(maps:from_list([{I, I} || I <- k(N - 3)]), maps:from_list([{I, I} || I <- lists:seq(N - 20, N)]))},
        {merge_same, maps:merge(maps:from_list([{I, I} || I <- k(N)]), maps:from_list([{I, I} || I <- k(N)]))},
        {decoded, binary_to_term(term_to_binary(maps:from_list([{I, I} || I <- k(N)])))},
        {copied, begin Self = self(), Ref = make_ref(), spawn(fun() -> Self ! {Ref, maps:from_list([{I, I} || I <- k(N)])} end), receive {Ref, M} -> M end end},
        {comprehension, #{d(I) => I || I <- k(40)}},
        {intersect, maps:intersect(Full, maps:from_list([{I, I} || I <- k(N)]))},
        {map, maps:map(fun(_, V) -> V end, maps:from_list([{I, I} || I <- k(N)]))}
        | [{selected, M} || M <- Selected]
    ]].

%% `new_map` with 36 pairs, of which some have one key.
literal() -> #{d(1) => 1, d(2) => 2, d(3) => 3, d(4) => 4, d(5) => 5, d(6) => 6, d(7) => 7, d(8) => 8, d(9) => 9, d(10) => 10, d(11) => 11, d(12) => 12, d(13) => 13, d(14) => 14, d(15) => 15, d(16) => 16, d(17) => 17, d(18) => 18, d(19) => 19, d(20) => 20, d(21) => 21, d(22) => 22, d(23) => 23, d(24) => 24, d(25) => 25, d(26) => 26, d(27) => 27, d(28) => 28, d(29) => 29, d(30) => 30, d(31) => 31, d(32) => 32, d(33) => 33, d(34) => 34, d(35) => 35, d(36) => 36}.
