-module(ddll_refs).
-export([run/2]).

%% erl_ddll with ports open on the driver: load, unload and reload, info/0 and info/2,
%% driver monitors, forced unload and loaded_drivers/0. `run(Dir, ReloadDir)` returns a
%% trace with pids, ports and references replaced by atoms.
run(Dir, ReloadDir) ->
    process_flag(trap_exit, true),
    Name = smoke_drv,
    {ok, BuiltIns} = erl_ddll:loaded_drivers(),
    Start = [BuiltIns, erl_ddll:info()],

    %% Load and open ports.
    Load = erl_ddll:try_load(Dir, Name, []),
    P1 = open_port({spawn_driver, Name}, []),
    P2 = open_port({spawn_driver, Name}, [binary]),
    Open = [Load, infos(Name), erl_ddll:info(Name), erl_ddll:info(), loaded()],

    %% Unload while the ports are open stays pending; new ports still open.
    MonUnload = erl_ddll:monitor(driver, {Name, unloaded}),
    Unload = erl_ddll:try_unload(Name, []),
    P3 = open_port({spawn_driver, Name}, []),
    Pending = [Unload, infos(Name), loaded(), erl_ddll:info()],

    %% Loading again cancels the pending unload.
    Cancel = [erl_ddll:try_load(Dir, Name, []),
              recv(MonUnload),
              erl_ddll:try_load(Dir ++ "/other", Name, []),
              infos(Name)],

    %% Reload waits for the open ports to close.
    {ok, pending_driver, Reloaded} =
        erl_ddll:try_load(ReloadDir, Name, [{reload, pending_driver}, {monitor, pending_driver}]),
    Watch = erl_ddll:monitor(driver, {Name, loaded}),
    Dropped = erl_ddll:monitor(driver, {Name, loaded}),
    Extra = open_port({spawn_driver, Name}, []),
    Reload1 = [erl_ddll:demonitor(Dropped), infos(Name), erl_ddll:try_load(Dir, Name, [])],
    true = port_close(P1),
    true = port_close(P2),
    Reload2 = [infos(Name), loaded()],
    true = port_close(P3),
    true = port_close(Extra),
    Reload3 = [recv(Reloaded), recv(Watch), infos(Name), erl_ddll:info()],

    %% A port of the reloaded driver works, then a forced unload kills it.
    P4 = open_port({spawn_driver, Name}, []),
    true = port_command(P4, "hej"),
    Echo = receive {P4, {data, Data}} -> Data after 10000 -> timeout end,
    UnloadOnly = erl_ddll:monitor(driver, {Name, unloaded_only}),
    {ok, pending_driver, Forced} = erl_ddll:try_unload(Name, [kill_ports, {monitor, pending_driver}]),
    Force = [Echo,
             receive {'EXIT', P4, Why} -> Why after 10000 -> timeout end,
             recv(UnloadOnly), recv(Forced), erlang:port_info(P4), loaded(), erl_ddll:info()],

    %% Monitors of drivers that are not loaded or are linked in.
    Monitors = [recv(erl_ddll:monitor(driver, {Name, unloaded})),
                recv(erl_ddll:monitor(driver, {Name, loaded})),
                recv(erl_ddll:monitor(driver, {tcp_inet, loaded})),
                recv(erl_ddll:monitor(driver, {ram_file_drv, unloaded})),
                infos(tcp_inet), infos(ram_file_drv),
                safe(fun() -> erl_ddll:info(Name, processes) end)],

    %% Two users with a port open, the last one leaving with kill_ports.
    Self = self(),
    ok = erl_ddll:load_driver(Dir, Name),
    {Other, OtherMon} = spawn_monitor(fun() ->
        Self ! {self(), erl_ddll:try_load(Dir, Name, [{driver_options, [kill_ports]}])},
        receive stop -> Self ! {self(), erl_ddll:unload_driver(Name)} end
    end),
    Second = receive {Other, R0} -> R0 after 10000 -> timeout end,
    P5 = open_port({spawn_driver, Name}, []),
    Users = [Second, infos(Name)],
    LastMon = erl_ddll:monitor(driver, {Name, unloaded}),
    UnloadFirst = erl_ddll:unload_driver(Name),
    Other ! stop,
    Last = [UnloadFirst,
            receive {Other, R1} -> R1 after 10000 -> timeout end,
            receive {'EXIT', P5, Why5} -> Why5 after 10000 -> timeout end,
            receive {'DOWN', OtherMon, process, Other, Exit} -> Exit after 10000 -> timeout end,
            recv(LastMon), loaded(), erl_ddll:info()],

    %% A failed reload frees the handle once the port closes.
    {ok, loaded} = erl_ddll:try_load(Dir, Name, []),
    P6 = open_port({spawn_driver, Name}, []),
    {ok, pending_driver, FailRef} =
        erl_ddll:try_load(filename:join(Dir, "missing"), Name,
                          [{reload, pending_driver}, {monitor, pending}]),
    Failing = [infos(Name)],
    true = port_close(P6),
    Failed = [recv(FailRef), loaded(), erl_ddll:info(), erl_ddll:loaded_drivers()],

    norm([{start, Start}, {open, Open}, {pending, Pending}, {cancel, Cancel},
          {reload, [Reload1, Reload2, Reload3]}, {force, Force}, {monitors, Monitors},
          {users, Users}, {last, Last}, {failing, Failing}, {failed, Failed}]).

items() ->
    [processes, driver_options, port_count, linked_in_driver, permanent,
     awaiting_load, awaiting_unload].

infos(Name) ->
    [safe(fun() -> erl_ddll:info(Name, Item) end) || Item <- items()].

safe(F) ->
    try F() catch Class:Reason -> {Class, Reason} end.

loaded() ->
    {ok, Drivers} = erl_ddll:loaded_drivers(),
    lists:sort(Drivers).

recv(Ref) ->
    receive
        {Tag, Ref, driver, Name, What} ->
            {Tag, Name, case What of
                            {load_failure, {open_error, _}} -> {load_failure, open_error};
                            _ -> What
                        end}
    after 10000 -> timeout
    end.

norm(Term) ->
    Self = self(),
    norm(Term, Self).

norm(Self, Self) -> self;
norm(Pid, _) when is_pid(Pid) -> other;
norm(Port, _) when is_port(Port) -> port;
norm(Ref, _) when is_reference(Ref) -> ref;
norm({'EXIT', _, Reason}, Self) -> {'EXIT', norm(Reason, Self)};
norm(List, Self) when is_list(List) -> [norm(E, Self) || E <- List];
norm(Tuple, Self) when is_tuple(Tuple) ->
    list_to_tuple(norm(tuple_to_list(Tuple), Self));
norm(Other, _) -> Other.
