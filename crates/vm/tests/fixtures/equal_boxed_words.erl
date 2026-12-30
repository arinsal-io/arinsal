%% `=:=` and `=/=` where the file says "a list or an integer" (a pid, a port) of one side.
-module(equal_boxed_words).
-export([run/0]).

%% A copy in words of its own.
copy(X) -> binary_to_term(term_to_binary(X)).

int(P0, Z) ->
    P = case P0 of [_ | _] -> P0; I when is_integer(I) -> I end,
    {if P =:= Z -> equal; true -> unequal end, if Z =/= P -> unequal; true -> equal end}.

pid(P0, Z) ->
    P = case P0 of [_ | _] -> P0; I when is_pid(I) -> I end,
    {if P =:= Z -> equal; true -> unequal end, if Z =/= P -> unequal; true -> equal end}.

port(P0, Z) ->
    P = case P0 of [_ | _] -> P0; I when is_port(I) -> I end,
    {if P =:= Z -> equal; true -> unequal end, if Z =/= P -> unequal; true -> equal end}.

%% Every pair whose answer is not that of the comparison without a type.
run() ->
    Pid = binary_to_term(<<131, 88, 119, 3, "a@b", 1:32, 2:32, 7:32>>),
    Port = binary_to_term(<<131, 120, 119, 3, "a@b", 5:64, 7:32>>),
    Lists = [[1], [1 bsl 62], [[]]],
    [{F, P, Z}
     || {F, Do, Own} <- [{int, fun int/2, [1, 1 bsl 62, -(1 bsl 62), 1 bsl 200]},
                         {pid, fun pid/2, [self(), Pid]}, {port, fun port/2, [hd(erlang:ports()), Port]}],
        P <- Own ++ Lists, Z <- Own ++ Lists ++ [foo, [], {}, 1.5, <<"a">>],
        Do(copy(P), copy(Z)) =/= case P == Z of true -> {equal, equal}; false -> {unequal, unequal} end].
