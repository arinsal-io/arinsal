-module(ddll_driver_list).
-export([run/2]).

run(Dir, ReloadDir) ->
    process_flag(trap_exit, true),
    Self = self(),
    Name = smoke_drv,
    {ok, BuiltIns} = erl_ddll:loaded_drivers(),
    badarg = open_error(tcp_inet, [exit_status]),
    {ok, loaded} = erl_ddll:try_load(Dir, Name, []),
    badarg = open_error(Name, [{busy_limits_port, {8, 16}}]),
    {ok, WithDriver} = erl_ddll:loaded_drivers(),
    {ok, already_loaded} = erl_ddll:try_load(Dir, Name, []),
    LoadedPath = iolist_to_binary([Dir, "/smoke_drv", 0, "ignored"]),
    {ok, already_loaded} = erl_ddll:try_load(LoadedPath, Name, []),
    {ok, pending_process} = erl_ddll:try_unload(Name, []),
    [{Self, 2}] = erl_ddll:info(Name, processes),
    {ok, pending_process} = erl_ddll:try_unload(Name, [{monitor, pending_driver}]),
    Port = open_port({spawn_driver, Name}, []),
    1 = erl_ddll:info(Name, port_count),
    UnloadOnly = erl_ddll:monitor(driver, {Name, unloaded_only}),
    {ok, pending_driver, Cancelled} = erl_ddll:try_unload(Name, [{monitor, pending}]),
    [{Self, 2}] = erl_ddll:info(Name, awaiting_unload),
    {ok, already_loaded} = erl_ddll:try_load(Dir, Name, []),
    receive {'UP', Cancelled, driver, Name, unload_cancelled} -> ok after 10000 -> error(cancel) end,
    [{Self, 1}] = erl_ddll:info(Name, awaiting_unload),

    ReloadPath = iolist_to_binary([ReloadDir, "/smoke_drv", 0, "ignored"]),
    {ok, pending_driver, Reloaded} =
        erl_ddll:try_load(ReloadPath, Name, [{reload, pending_driver}, {monitor, pending_driver}]),
    Removed = erl_ddll:monitor(driver, {Name, loaded}),
    true = erl_ddll:demonitor(Removed),
    [{Self, 1}] = erl_ddll:info(Name, awaiting_load),
    true = port_close(Port),
    %% Both messages come from the same deferred operation, in this order.
    receive First = {_, _, driver, Name, _} -> {'DOWN', UnloadOnly, driver, Name, unloaded} = First
    after 10000 -> error(unload_only) end,
    receive Second = {_, _, driver, Name, _} -> {'UP', Reloaded, driver, Name, loaded} = Second
    after 10000 -> error(reload) end,
    {error, inconsistent} = erl_ddll:try_load(Dir, Name, []),
    [{Self, 1}] = erl_ddll:info(Name, processes),

    {ok, pending_driver, Failed} =
        erl_ddll:try_load(filename:join(Dir, "missing"), Name, [{reload, pending_driver}, {monitor, pending}]),
    receive {'DOWN', Failed, driver, Name, {load_failure, {open_error, _}}} -> ok
    after 10000 -> error(failed_reload) end,
    {ok, BuiltIns} = erl_ddll:loaded_drivers(),

    {Loader, LoaderMon} = spawn_monitor(fun() ->
        {ok, loaded} = erl_ddll:try_load(Dir, Name, [{driver_options, [kill_ports]}]),
        Self ! {self(), loaded},
        receive stop -> ok end
    end),
    receive {Loader, loaded} -> ok after 10000 -> error(load_in_child) end,
    Forced = open_port({spawn_driver, Name}, []),
    Dead = erl_ddll:monitor(driver, {Name, unloaded}),
    Loader ! stop,
    receive {'EXIT', Forced, driver_unloaded} -> ok after 10000 -> error(kill_port) end,
    receive {'DOWN', LoaderMon, process, Loader, normal} -> ok after 10000 -> error(loader) end,
    receive {'DOWN', Dead, driver, Name, unloaded} -> ok after 10000 -> error(last_user) end,
    undefined = erlang:port_info(Forced),
    {ok, BuiltIns} = erl_ddll:loaded_drivers(),

    ByteName = "latin" ++ [195, 169],
    {ok, loaded} = erl_ddll:try_load(Dir, ByteName, []),
    ByteAtom = list_to_existing_atom(ByteName),
    {ok, ByteDrivers} = erl_ddll:loaded_drivers(),
    true = lists:member(ByteName, ByteDrivers),
    [{Self, 1}] = erl_ddll:info(ByteName ++ [0, $x], processes),
    {ok, pending_driver, ByteUnloaded} = erl_ddll:try_unload(ByteName, [{monitor, pending}]),
    receive {'DOWN', ByteUnloaded, driver, ByteAtom, unloaded} -> ok
    after 10000 -> error(byte_name) end,
    {ok, BuiltIns} = erl_ddll:loaded_drivers(),
    {BuiltIns, WithDriver}.

open_error(Name, Options) ->
    try open_port({spawn_driver, Name}, Options) of
        Port -> port_close(Port), opened
    catch
        error:Reason -> Reason
    end.
