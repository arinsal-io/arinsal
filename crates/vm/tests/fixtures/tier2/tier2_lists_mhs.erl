%% Beyond erts: the allocation sites of `tier2_lists.rs`'s `max_heap_size` kills, each in a
%% loop whose region the install rule admits: `put_list` (`dup/2`), `put_tuple2` (`tup/2`),
%% `allocate` + `put_list` of a body recursion (`body/1`).
-module(tier2_lists_mhs).
-export([dup/2, tup/2, body/1]).

dup([], Acc) -> Acc;
dup([H | T], Acc) -> dup(T, [H, H | Acc]).

tup(0, Acc) -> Acc;
tup(N, Acc) -> tup(N - 1, {N, Acc}).

body([]) -> [];
body([H | T]) -> [H | body(T)].
