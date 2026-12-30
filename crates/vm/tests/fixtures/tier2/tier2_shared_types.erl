%% Beyond erts: a float that the file calls an integer from 0 to 7 (`tier2_type_ranges.rs`).
%% `beam_ssa_share` makes one arm of two that do the same and keeps the types of the first. erl
%% compares the words of two immediates, and by that type 3.0 is one: unequal to 3.
-module(tier2_shared_types).
-export([run/0]).

run() ->
    L = mark([{S, B} || S <- [a, b], B <- [3, 3.0, 4.0, foo]]),
    [{Q, loop(L, Z, Z, Q, [])} || Z <- [5, 0], Q <- [3, 3.0, 4]].

mark([{b, B} | T]) when is_integer(B) -> [{b, B band 7} | mark(T)];
mark([{_, B} | T]) -> [{a, B} | mark(T)];
mark([]) -> [].

loop([{b, X} | T], 5, Z, Q, A) when X == Q -> loop(T, Z, Z, Q, [same | A]);
loop([{b, _} | T], 77, Z, Q, A) -> loop(T, Z, Z, Q, [never | A]);
loop([{a, X} | T], 5, Z, Q, A) when X == Q -> loop(T, Z, Z, Q, [same | A]);
loop([{a, _} | T], 77, Z, Q, A) -> loop(T, Z, Z, Q, [never | A]);
loop([_ | T], _, Z, Q, A) -> loop(T, Z, Z, Q, [other | A]);
loop([], _, _, _, A) -> A.
