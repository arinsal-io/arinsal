-module(nif_first_call_target).
-nifs([wait_and_raise/2]).
-export([load/1, wait_and_raise/2]).
load(Library) -> erlang:load_nif(Library, 0).
wait_and_raise(_Started, _Go) -> erlang:nif_error(not_loaded).
