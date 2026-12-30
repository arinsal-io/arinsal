-module(exchange_nif).
-export([dirty_send/2, switches/0]).
-nifs([dirty_send/2, switches/0]).
-on_load(init/0).
init() -> erlang:load_nif(filename:rootname(code:which(?MODULE)), 0).
%% Pid ! Term, from a dirty I/O scheduler.
dirty_send(_, _) -> erlang:nif_error(not_loaded).
%% {Voluntary, Nonvoluntary}: the context switches of the scheduler thread that runs the caller, or `unknown` where the system
%% does not count them for a thread. A voluntary one is a sleep in the kernel; a yield that gave the core away is nonvoluntary.
switches() -> erlang:nif_error(not_loaded).
