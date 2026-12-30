%% No list of native functions: the library chooses which functions it replaces.
-module(nif_replaced_bytes_any).
-export([load/1, a/0, b/1, c/2, d/0]).

load(Library) -> erlang:load_nif(Library, 0).

a() -> try b(1) catch _:_ -> error end.

b(X) -> receive {go, Y} -> X + Y after 0 -> X end.

c(A, B) ->
    F = fun(X) -> X + A + B end,
    [F(X) || X <- [1, 2, 3]].

d() -> c(1, 2).
