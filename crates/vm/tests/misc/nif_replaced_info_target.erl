-module(nif_replaced_info_target).
-export([load/1, waits/1, outer/1, calls_out/1, helper/1, raises/1, raises_term/1, id/1,
         plain/1]).

load(Library) -> erlang:load_nif(Library, 0).

%% Replaced while a process waits in its receive.
waits(Parent) ->
    Parent ! {waiting, self()},
    receive {go, Value} -> {erl_waits, Value} end.

%% Stays; its return address is below the frame of `waits/1`.
outer(Parent) ->
    Result = waits(Parent),
    {outer, Result}.

%% Replaced while a return address of a process lies in it.
calls_out(Parent) ->
    Result = helper(Parent),
    {erl_calls_out, Result}.

helper(Parent) ->
    Parent ! {waiting, self()},
    receive {go, Value} -> {helper, Value} end.

raises(Value) -> erlang:error({erl_raises, Value}).

raises_term(Value) -> erlang:error({erl_raises_term, Value}).

id(Value) -> {erl_id, Value}.

plain(Value) -> {plain, Value}.
