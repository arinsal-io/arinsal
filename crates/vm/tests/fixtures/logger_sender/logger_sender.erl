%% Which process each emulator log event names as its sender, and its level and metadata.
-module(logger_sender).
-export([run/1, steal/1, bad_command/2]).
-nifs([steal/1, bad_command/2]).

run(Dir) ->
    ok = erlang:load_nif(filename:join(Dir, "logger_sender"), 0),
    process_flag(trap_exit, true),
    Port = open_port({spawn, "cat"}, []),
    Busy = open_port({spawn, "cat"}, [{parallelism, true}]),
    [error_logger:warning_map(),
     %% Called by a NIF: the calling process.
     event(fun() -> bad_command(Port, not_iodata), self() end),
     event(fun() -> steal(make_ref()), self() end),
     %% An immediate port call: the caller; a scheduled one: no process.
     event(fun() -> Port ! {self(), {command, not_iodata}}, self() end),
     event(fun() -> Busy ! {self(), {command, not_iodata}}, self() end),
     %% With a group leader.
     event(fun crash/0),
     event(fun() -> erts_debug:set_internal_state(available_internal_state, true), self() end)].

event(Raise) ->
    Previous = erlang:system_flag(system_logger, self()),
    Who = Raise(),
    Event = receive
                {log, Level, _, _, #{error_logger := #{tag := Tag}} = Meta} ->
                    Sender = case Meta of
                                 #{pid := Who} -> sender;
                                 #{pid := _} -> other;
                                 #{} -> none
                             end,
                    {Level, Tag, lists:sort(maps:keys(Meta)), Sender}
            after 5000 -> nothing
            end,
    erlang:system_flag(system_logger, Previous),
    Event.

crash() ->
    {Pid, Ref} = spawn_monitor(fun() -> erlang:error(boom) end),
    receive {'DOWN', Ref, _, _, _} -> Pid end.

steal(_) -> erlang:nif_error(not_loaded).
bad_command(_, _) -> erlang:nif_error(not_loaded).
