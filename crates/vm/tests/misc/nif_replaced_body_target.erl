%% A process waits at the function's entry, at the return address of a call, or in a receive.
-module(nif_replaced_body_target).
-nifs([at_entry/1, in_call/1, in_receive/1]).
-export([load/1, at_entry/1, in_call/1, in_receive/1, slow/1]).
load(Path) -> erlang:load_nif(Path, 0).
at_entry(X) -> {erl, X}.
in_call(X) -> Y = nif_replaced_body_target:slow(X), {erl, Y}.
in_receive(X) -> receive go -> {erl, X} end.
slow(X) -> receive go -> X end.
