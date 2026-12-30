%% Beyond erts: programs in which erl answers a test by a claim of the `Type` chunk, right or wrong
%% (`tier2_type_ranges.rs`). A region gives the same answer. Without `export_all`, which would take
%% the types of the arguments away.
-module(tier2_claimed_answers).
-export([run/0]).

%% W is 1 bsl 62 and the file says "at most -7": -17 bor 16 is -1 and is said to be below -14.
-define(BIG(E), V0 = X bor 16, if V0 > -1000 -> W = (V0 div 2) bor (1 bsl 62), E; true -> small end).
-define(STEPS, Y1 = N + H, Y2 = Y1 + H, Y3 = Y2 - Y1).

%% V is -1 and the file says "a tuple or foo": what is not boxed is an atom (on x86-64).
atom([X | T], C, A) when is_integer(X, -17, -15), is_integer(A) ->
    V = case C of 1 -> {A}; 2 -> foo; _ -> X bor 16 end,
    Y = case C of 4 -> {A}; 5 -> foo; _ -> X rem 8 end,
    N = A + 1, M = N + X,
    if V =:= Y -> if is_atom(V) -> atom(T, C, M + 1); true -> atom(T, C, M + 1000000) end;
       true -> atom(T, C, M)
    end;
atom([], _, A) -> A.

%% A boxed V that the file calls a tuple or foo is a tuple.
tuple(X, C, K, L) when is_integer(X, -17, -15) ->
    ?BIG((begin V = case C of 1 -> {K}; 2 -> foo; _ -> W end,
                Y = case C of 4 -> {K}; 5 -> foo; _ -> large(1 bsl 62) end,
                tuples(L, V, Y, 0, []) end)).
large(X) when is_integer(X, 1, 1 bsl 63) -> X.
tuples([H | T], V, Y, N, A) when is_integer(H, -100, 100) ->
    ?STEPS,
    if V =:= Y -> if is_tuple(V) -> tuples(T, V, Y, Y3 + 1, [tuple | A]); true -> tuples(T, V, Y, Y3 + 1000, [no | A]) end;
       true -> tuples(T, V, Y, Y3, [unequal | A])
    end;
tuples([], _, _, N, A) -> {N, A}.

%% An integer beyond the small ones has the sign of its range: W is less than every H.
less(X, L) when is_integer(X, -17, -15) -> ?BIG(less(L, W, 0, [])).
less([H | T], W, N, A) when is_integer(H, -100, 100) ->
    ?STEPS,
    if W < H -> less(T, W, Y3, [less | A]); true -> less(T, W, Y3 + 1000, [no | A]) end;
less([], _, N, A) -> {N, A}.

at_least(X, L) when is_integer(X, -17, -15) -> ?BIG(at_least(L, W, 0, [])).
at_least([H | T], W, N, A) when is_integer(H, -100, 100) ->
    ?STEPS,
    if W >= H -> at_least(T, W, Y3, [at_least | A]); true -> at_least(T, W, Y3 + 1000, [no | A]) end;
at_least([], _, N, A) -> {N, A}.

most(X, L) when is_integer(X, -17, -15) -> ?BIG(most(L, W, 0, [])).
most([H | T], W, N, A) when is_integer(H, -100, 100) ->
    ?STEPS,
    most(T, W, Y3, [max(W, H), min(H, W) | A]);
most([], _, N, A) -> {N, A}.

%% erl never comes to behind/4, whose code says that W is -100 to -7 and adds to it without a test:
%% a region that found the right answer to `W < H` stopped the node.
never(X, L, K) when is_integer(X, -17, -15) -> ?BIG(never(L, W, 0, K)).
never([H | T], W, N, K) when is_integer(H, -100, 100) ->
    ?STEPS,
    if W < H -> never(T, W, Y3, K); true -> behind(T, W, Y3, K) end;
never([], _, N, _) -> N.
behind(T, W, N, K) -> U = W + 1, V = U * 3, [U, V, N, K, T].

%% No wrong type: P is a list or an integer. erl takes two boxed words for unequal there, Arinsal
%% compares them: in erl the answers are those of a comparison without a type.
words([P0 | T], Z, A) ->
    P = case P0 of [_ | _] -> P0; I when is_integer(I) -> I end,
    words(T, Z, [if P =:= Z -> equal; true -> unequal end | A]);
words([], _, A) -> A.

words(Ps, Z) ->
    case tier2_sync:runtime() of
        tier2 -> words(Ps, Z, []);
        _ -> lists:reverse([case P == Z of true -> equal; false -> unequal end || P <- Ps])
    end.

%% A copy in words of its own: a literal in a message is not copied.
copy(X) -> binary_to_term(term_to_binary(X)).

cases() ->
    L = [-17, 3, 99, -100, 0],
    Ps = [1, [1], 1 bsl 62, -(1 bsl 62)],
    [{atom, C, fun() -> atom([-17, -17, -16, -15, -17], C, 0) end} || C <- [1, 2, 3, 4, 5]]
        ++ [{tuple, {X, C}, fun() -> tuple(X, C, copy(k), L) end} || X <- [-17, -16], C <- [1, 2, 3, 4, 5]]
        ++ [{less, X, fun() -> less(X, L) end} || X <- [-17, -16]]
        ++ [{at_least, X, fun() -> at_least(X, L) end} || X <- [-17, -16]]
        ++ [{most, X, fun() -> most(X, L) end} || X <- [-17, -16]]
        ++ [{never, X, fun() -> never(X, L, k) end} || X <- [-17, -16]]
        ++ [{words, Z, fun() -> words([copy(P) || P <- Ps], copy(Z)) end} || Z <- [foo | Ps]].

%% The answers before the functions have regions, the ones that differ with the regions (none), and
%% the loops without a region (none).
run() ->
    Before = [{F, C, Do()} || {F, C, Do} <- cases()],
    Installed = tier2_sync:load([?MODULE]),
    After = [{F, C, Do()} || {F, C, Do} <- cases()],
    Loops = [atom, tuples, less, at_least, most, never, words],
    Without = case tier2_sync:runtime() of
                  tier2 -> [F || F <- Loops, not lists:keymember(F, 2, Installed)];
                  _ -> []
              end,
    {Before, After -- Before, Without}.
