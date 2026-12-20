%% Beyond erts: the driver of `tier2_lists.rs`: each loop of `tier2_lists` in a fresh process on
%% every input kind, then on long inputs that fill the default heap at every allocation site;
%% `lists:sum/2`, `lists:reverse/1`, `lists:seq/2` and `lev:row_body/5` too.
-module(tier2_lists_run).
-export([run/0]).

-record(pt, {x, y, z = 0}).

call(F, Args) -> digest(tier2_call:call(tier2_lists, F, Args)).

%% A result of more than 1000 words is compared by class, hash and size: the deep terms of the
%% long cases (`nest/2` nests 5000 lists) would overflow the test's term decoder.
digest({F, {Res, Reds}}) ->
    case erts_debug:flat_size(Res) of
        N when N > 1000 -> {F, {element(1, Res), erlang:phash2(Res), N}, Reds};
        _ -> {F, Res, Reds}
    end.

run() ->
    Big = lists:seq(1, 20000),
    Improper = [1, 2, 3 | improper],
    Vals = [[], [a], [1, 2, 3], Improper, [a | b], {}, {a}, {a, b}, {a, b, c}, {a, b, c, d},
            {a, b, c, d, e}, list_to_tuple(lists:seq(1, 8)), {ok, 1}, {error, {x, y}},
            {error, {x}}, {error, x}, #pt{x = 1, y = 2}, {pt, 1}, foo, 1, 2.5, <<1>>, #{}],
    %% Every input alone, as an element of a one-element list and as the list itself.
    Each = [call(F, [[V], []]) || F <- [swap, tag, arity, mk, mk8, px, mkpt], V <- Vals]
        ++ [call(F, [Vals, []]) || F <- [tag, arity, mk, mk8, px]]
        ++ [call(F, [V, []]) || F <- [rev, pairs], V <- Vals]
        ++ [call(zip, [V, V, []]) || V <- Vals]
        ++ [call(len, [V, 0]) || V <- Vals]
        ++ [call(heads, [V]) || V <- Vals],
    Large = [call(rev, [Big, []]), call(rev, [Big ++ improper, []]),
             call(len, [Big, 0]), call(len, [Big ++ [x | y], 0]),
             call(heads, [[[I] || I <- lists:seq(1, 5000)]]),
             call(heads, [[[I] || I <- lists:seq(1, 5000)] ++ [[]]]),
             call(pairs, [Big, []]), call(pairs, [lists:seq(1, 20001), []]),
             call(nest, [5000, []]), call(nest, [5000, foo]),
             call(tl_loop, [20000, []]), call(tl_loop, [foo, []]),
             call(zip, [Big, Big, []]), call(zip, [Big, [1], []]),
             call(swap, [[{I, I} || I <- Big], []]),
             call(mkpt, [[{I, I} || I <- Big], []]),
             call(mk8, [Big, []])],
    Seq10 = lists:seq(1, 10),
    Lists = [{lists, sum, [[], 0]}, {lists, sum, [Seq10, 0]}, {lists, sum, [Big, 0]},
             {lists, sum, [Improper, 0]}, {lists, sum, [[1, foo], 0]},
             {lists, reverse, [[]]}, {lists, reverse, [[a]]}, {lists, reverse, [[a, b]]},
             {lists, reverse, [Big]}, {lists, reverse, [Improper]}, {lists, reverse, [foo]},
             {lists, seq, [1, 0]}, {lists, seq, [1, 10]}, {lists, seq, [1, 20000]},
             {lists, seq, [foo, 3]}, {lists, seq, [5, 1]},
             {lev, row_body, [5, Seq10, lists:seq(2, 11), 0, 1]},
             {lev, row_body, [5, lists:seq(1, 3000), lists:seq(2, 3001), 0, 1]},
             {lev, row_body, [5, [1, 2 | x], [1, 2, 3], 0, 1]},
             {lev, row_body, [5, [1, 2], [1], 0, 1]},
             {lev, row_body, [5, [], [], 0, 1]}],
    {Each, Large, [digest(tier2_call:call(M, F, A)) || {M, F, A} <- Lists]}.
