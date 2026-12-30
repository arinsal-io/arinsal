%% Two equal integers, pids or ports in words of their own, compared where the region knows from its
%% own tests that one is a list or such a term and the file says nothing (`tier2_equal_words.rs`).
%% For a type of the file erl takes them for unequal; without one it compares them.
-module(tier2_equal_words).
-compile(no_type_opt).
-export([run/0]).

equal([P | T], Z, A) when is_list(P); is_integer(P) ->
    equal(T, Z, [if P =:= Z -> equal; true -> unequal end | A]);
equal([_ | T], Z, A) -> equal(T, Z, [other | A]);
equal([], _, A) -> A.

unequal([P | T], Z, A) when is_list(P); is_integer(P) ->
    unequal(T, Z, [if Z =/= P -> unequal; true -> equal end | A]);
unequal([_ | T], Z, A) -> unequal(T, Z, [other | A]);
unequal([], _, A) -> A.

pids([P | T], Z, A) when is_list(P); is_pid(P); is_port(P) ->
    pids(T, Z, [if P =:= Z -> equal; true -> unequal end | A]);
pids([_ | T], Z, A) -> pids(T, Z, [other | A]);
pids([], _, A) -> A.

%% A copy in words of its own: a literal in a message is not copied.
copy(X) -> binary_to_term(term_to_binary(X)).

%% A pid and a port of another node.
external() ->
    [binary_to_term(<<131, Tag, 119, 3, "a@b", Id/binary, 7:32>>)
     || {Tag, Id} <- [{88, <<1:32, 2:32>>}, {120, <<5:64>>}]].

cases() ->
    Ps = [1, [1], foo, 1.5, 1 bsl 62, -(1 bsl 62), [1 bsl 62] | external()],
    [{F, P, Z, Do([copy(P), copy(P)], copy(Z), [])}
     || {F, Do} <- [{equal, fun equal/3}, {unequal, fun unequal/3}, {pids, fun pids/3}], P <- Ps, Z <- Ps].

%% The answers before the functions have regions, the ones that differ with the regions (none), and
%% the loops without a region (none).
run() ->
    Before = cases(),
    Installed = tier2_sync:load([?MODULE]),
    After = cases(),
    Without = case tier2_sync:runtime() of
                  tier2 -> [F || F <- [equal, unequal, pids], not lists:keymember(F, 2, Installed)];
                  _ -> []
              end,
    {Before, After -- Before, Without}.
