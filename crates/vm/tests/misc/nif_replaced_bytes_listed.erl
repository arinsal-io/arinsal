%% The native functions are listed: the others cannot be replaced.
-module(nif_replaced_bytes_listed).
-nifs([n1/0, n2/1, n3/2]).
-export([load/1, n1/0, n2/1, n3/2, e1/1, e2/0, e3/1]).

load(Library) -> erlang:load_nif(Library, 0).

e1(X) -> X + 1.

n1() -> erlang:nif_error(not_loaded).

e2() -> ok.

n2(X) -> receive go -> {erl, X} end.

e3(L) -> [e1(X) || X <- L].

n3(A, B) ->
    F = fun(X) -> X + A + B end,
    lists:map(F, [1, 2, 3]).
