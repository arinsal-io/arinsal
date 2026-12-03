%% Ports on the run queues (erl_port_task.c erts_port_task_execute, erl_process.c
%% schedule/evacuate_runq) and the port's reference count (erl_port.h common.refc) as seen
%% from Erlang: a port is freed, and its driver unloaded, only after every holder (table,
%% queued tasks, the port timer) released it. Run with +S 2:2.
-module(port_runq).
-export([run/1]).

run(Dir) ->
    ok = erl_ddll:load_driver(Dir, "sched_drv"),
    ok = erl_ddll:load_driver(Dir, "io_drv"),
    process_flag(trap_exit, true),
    Tasks = tasks(),
    Evacuate = evacuate(),
    Timer = timer_release(),
    Abort = abort_release(),
    [{tasks, Tasks}, {evacuate, Evacuate}, {timer_release, Timer},
     {abort_release, Abort}].

%% The caller holds the port lock in a 200 ms callback on scheduler 2; commands from
%% scheduler 1 are queued as port tasks and run by the port's run queue until it is out of
%% tasks, in order.
tasks() ->
    true = erlang:system_flag(scheduling_statistics, clear),
    true = erlang:system_flag(scheduling_statistics, enable),
    process_flag(scheduler, 1),
    Port = open_port({spawn_driver, "sched_drv"}, [binary]),
    hold(Port, 20),
    [true = port_command(Port, <<"C", V>>) || V <- "bcde"],
    receive held -> ok after 5000 -> exit(not_held) end,
    true = port_close(Port),
    Data = receive {Port, {data, D}} -> D after 5000 -> timeout end,
    Stats = erlang:system_info(total_scheduling_statistics),
    true = erlang:system_flag(scheduling_statistics, disable),
    [Executed] = [E || {port, E, _Migrated} <- Stats],
    {Data, Executed > 0}.

%% A port created on scheduler 2 with tasks queued in run queue 2 keeps running after
%% scheduler 2 goes offline: its run queue is evacuated to run queue 1.
evacuate() ->
    process_flag(scheduler, 2),
    Port = open_port({spawn_driver, "sched_drv"}, [binary]),
    process_flag(scheduler, 1),
    hold(Port, 30),
    [true = port_command(Port, <<"C", V>>) || V <- "bc"],
    2 = erlang:system_flag(schedulers_online, 1),
    receive held -> ok after 5000 -> exit(not_held) end,
    [true = port_command(Port, <<"C", V>>) || V <- "de"],
    true = port_close(Port),
    Data = receive {Port, {data, D}} -> D after 5000 -> timeout end,
    1 = erlang:system_flag(schedulers_online, 2),
    Data.

%% `driver_set_timer` retains the port; termination cancels the timer and drops that
%% reference, so the pending unload completes. A timer that expired already released it.
timer_release() ->
    Armed = open_port({spawn_driver, "io_drv"}, [binary]),
    <<"0">> = iolist_to_binary(port_control(Armed, 10, "100000")),
    Fired = open_port({spawn_driver, "io_drv"}, [binary]),
    <<"0">> = iolist_to_binary(port_control(Fired, 10, "10")),
    Timeout = receive {Fired, {data, T}} -> T after 5000 -> timeout end,
    true = port_close(Armed),
    true = port_close(Fired),
    {Timeout, unload("io_drv")}.

%% Commands queued behind a held port lock when the port is closed: their tasks are
%% executed or aborted, and each releases its port reference.
abort_release() ->
    Port = open_port({spawn_driver, "sched_drv"}, [binary]),
    hold(Port, 30),
    Self = self(),
    Senders = [spawn_opt(fun() -> port_command(Port, <<"C", V>>), Self ! {sent, V} end,
                         [{scheduler, 1}]) || V <- "bc"],
    [receive {sent, _} -> ok after 5000 -> exit(not_sent) end || _ <- Senders],
    true = port_close(Port),
    receive held -> ok after 5000 -> exit(not_held) end,
    flush(Port),
    unload("sched_drv").

hold(Port, Ticks) ->
    Self = self(),
    spawn_opt(fun() -> true = port_command(Port, <<"D", $a, Ticks>>), Self ! held end,
              [{scheduler, 2}]),
    timer:sleep(50).

flush(Port) ->
    receive {Port, _} -> flush(Port) after 0 -> ok end.

unload(Name) ->
    case erl_ddll:try_unload(Name, [{monitor, pending_driver}]) of
        {ok, unloaded} -> unloaded;
        {ok, pending_driver, Ref} ->
            receive {'DOWN', Ref, driver, _, Reason} -> Reason after 5000 -> timeout end;
        Other -> Other
    end.
