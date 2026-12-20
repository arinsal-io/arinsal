%% Beyond erts: the loops of `tier2_lists.rs`: list and tuple tests, `get_list`/`get_hd`/
%% `get_tl`, `get_tuple_element`, `put_list`, `put_tuple2`, `test_heap`, `allocate_heap` and
%% `select_tuple_arity`, each in a loop whose region the install rule admits.
-module(tier2_lists).
-compile([export_all, nowarn_export_all]).

-record(pt, {x, y, z = 0}).

%% A self tail call that applies `Expr` to every element and accumulates the results.
-define(LOOP(Name, Pat, Expr),
        Name([Pat | T], Acc) -> Name(T, [Expr | Acc]); Name([], Acc) -> Acc).

rev([H | T], Acc) -> rev(T, [H | Acc]);
rev([], Acc) -> Acc.

len([_ | T], N) -> len(T, N + 1);
len([], N) -> N.

heads([[H | _] | T]) -> [H | heads(T)];
heads([]) -> [].

pairs([A, B | T], Acc) -> pairs(T, [{A, B} | Acc]);
pairs([A], Acc) -> [{A} | Acc];
pairs([], Acc) -> Acc.

zip([A | As], [B | Bs], Acc) -> zip(As, Bs, [{A, B} | Acc]);
zip([], [], Acc) -> Acc.

nest(0, Acc) -> Acc;
nest(N, Acc) -> nest(N - 1, {N, [Acc]}).

tl_loop(0, Acc) -> Acc;
tl_loop(N, Acc) -> tl_loop(N - 1, {N, Acc}).

?LOOP(swap, {A, B}, {B, A}).

?LOOP(tag, V, case V of
                  {ok, X} -> {X, ok};
                  {error, R} when is_tuple(R), tuple_size(R) =:= 2 ->
                      {element(1, R), element(2, R)};
                  [_ | _] = L -> {list, hd(L), tl(L)};
                  _ -> other
              end).

?LOOP(arity, V, case V of
                    {} -> 0;
                    {_} -> 1;
                    {_, _} -> 2;
                    {_, _, _} -> 3;
                    {_, _, _, _} -> 4;
                    T when is_tuple(T) -> {n, element(1, T)};
                    _ -> no
                end).

?LOOP(mk, A, {{}, {A}, {A, A}, {A, A, A}, [A]}).

?LOOP(mk8, A, {A, A, A, A, A, A, A, A}).

?LOOP(px, V, case V of #pt{x = X, z = Z} -> {X, Z}; _ -> none end).

?LOOP(mkpt, {X, Y}, #pt{x = X, y = Y}).
