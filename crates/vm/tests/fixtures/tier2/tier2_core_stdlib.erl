%% Beyond erts: the driver of `tier2_core.rs`'s stdlib loops: each exported entry of a stdlib
%% loop whose region the install rule admits, called in a fresh process on arguments of every
%% term kind (most leave the region with an exception) and on valid and long inputs.
-module(tier2_core_stdlib).
-export([run/0]).

%% A result of more than 1000 words is compared by class, hash and size.
digest({F, {Res, Reds}}) ->
    case erts_debug:flat_size(Res) of
        N when N > 1000 -> {F, {element(1, Res), erlang:phash2(Res), N}, Reds};
        _ -> {F, Res, Reds}
    end.

pool() ->
    [0, 1, -1, -(1 bsl 70), 1.5, true, false, ok, [], [1, 2], [a | b],
     {}, {ok, 1}, {1, 2, 3}, #{}, <<"hi">>, <<1:3>>].

entries() ->
    [{lists, nth, 2}, {lists, nthtail, 2}, {lists, prefix, 2}, {lists, last, 1},
     {lists, duplicate, 2}, {lists, min, 1}, {lists, max, 1}, {lists, sublist, 2},
     {lists, delete, 2}, {lists, unzip, 1}, {lists, sum, 1}, {lists, seq, 2},
     {orddict, is_key, 2}, {orddict, find, 2}, {orddict, erase, 2},
     {ordsets, is_element, 2}, {ordsets, is_subset, 2}, {ordsets, intersection, 2},
     {ordsets, subtract, 2}, {ordsets, is_disjoint, 2},
     {string, chr, 2}, {string, rchr, 2}, {string, chars, 2}].

valid() ->
    L = lists:seq(1, 5000),
    D = [{K, K * 2} || K <- L],
    S = "hello, world",
    [{lists, nth, [3, [a, b, c, d]]}, {lists, nth, [5000, L]}, {lists, nth, [6000, L]},
     {lists, nthtail, [2, [a, b, c]]}, {lists, nthtail, [4999, L]}, {lists, nthtail, [4, [a]]},
     {lists, prefix, [[1, 2], [1, 2, 3]]}, {lists, prefix, [L, L]}, {lists, prefix, [L, [1]]},
     {lists, last, [L]}, {lists, last, [[a | b]]},
     {lists, duplicate, [3, x]}, {lists, duplicate, [5000, x]},
     {lists, min, [L]}, {lists, min, [[3, 1.0, a, 1]]}, {lists, max, [L]},
     {lists, max, [[3, 1.0, a, 1]]},
     {lists, sublist, [L, 4000]}, {lists, sublist, [[a, b], 5]},
     {lists, delete, [4999, L]}, {lists, delete, [x, [a | b]]},
     {lists, unzip, [D]}, {lists, unzip, [[{a, b}, c]]},
     {lists, sum, [L]}, {lists, sum, [[1, 2.5, 1 bsl 70]]},
     {lists, seq, [1, 5000]}, {lists, seq, [-5, 5]},
     {orddict, is_key, [4999, D]}, {orddict, is_key, [0, D]}, {orddict, find, [2500, D]},
     {orddict, find, [x, D]}, {orddict, erase, [4999, D]},
     {ordsets, is_element, [4999, L]}, {ordsets, is_element, [0.5, L]},
     {ordsets, is_subset, [lists:seq(1, 5000, 3), L]},
     {ordsets, intersection, [lists:seq(1, 5000, 2), lists:seq(1, 5000, 3)]},
     {ordsets, subtract, [L, lists:seq(1, 5000, 7)]},
     {ordsets, is_disjoint, [lists:seq(1, 5000, 2), lists:seq(2, 5000, 2)]},
     {string, chr, [S, $w]}, {string, chr, [S, $z]}, {string, rchr, [S, $o]},
     {string, chars, [$a, 5000]}, {string, chars, [$a, 3]}].

args(0) -> [[]];
args(1) -> [[X] || X <- pool()];
args(2) -> [[X, Y] || X <- pool(), Y <- pool()].

run() ->
    %% `lists:seq/2` on two pool integers would build a list of 2^70 elements.
    Pool = [digest(tier2_call:call(M, F, Args))
            || {M, F, A} <- entries(), {M, F, A} =/= {lists, seq, 2}, Args <- args(A)],
    Valid = [digest(tier2_call:call(M, F, Args)) || {M, F, Args} <- valid()],
    {Pool, Valid}.
