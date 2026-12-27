%% A normal scheduler that sleeps although processes wait on the other run queues (try_steal_task). The poll threads queue a port on the scheduler it ran on
%% last while that scheduler, out of work, looks for some; another one steals it. `asleep(Ms)`: the least use of a scheduler within Ms, in per cent.
-module(sched_asleep).
-export([asleep/1, turns/1]).

asleep(Ms) ->
    erlang:system_flag(scheduler_wall_time, true),
    Servers = list_to_tuple([spawn(fun server/0) || _ <- lists:seq(1, 4)]),
    {ok, L} = gen_tcp:listen(0, [binary, {ip, {127, 0, 0, 1}}, {active, once}, {nodelay, true}]),
    {ok, Port} = inet:port(L),
    [begin
         spawn(fun() -> client(Port) end),
         {ok, S} = gen_tcp:accept(L),
         P = spawn(fun() -> receive go -> connection(S, Servers) end end),
         ok = gen_tcp:controlling_process(S, P),
         P ! go
     end || _ <- lists:seq(1, 6)],
    timer:sleep(1500),
    A = wall_time(),
    timer:sleep(Ms),
    B = wall_time(),
    lists:min([100 * (B1 - A1) div (B2 - A2) || {{I, A1, A2}, {I, B1, B2}} <- lists:zip(A, B)]).

wall_time() ->
    Online = erlang:system_info(schedulers_online),
    [X || {I, _, _} = X <- lists:sort(erlang:statistics(scheduler_wall_time)), I =< Online].

client(Port) ->
    {ok, S} = gen_tcp:connect({127, 0, 0, 1}, Port, [binary, {active, false}, {nodelay, true}]),
    request(S).

request(S) ->
    ok = gen_tcp:send(S, <<1>>),
    {ok, _} = gen_tcp:recv(S, 1),
    request(S).

%% A request is about 1 ms of work in 20 parts with a message after each.
connection(S, Servers) ->
    receive {tcp, S, _} -> ok end,
    [begin burn(12000), element(1 + I rem 4, Servers) ! I end || I <- lists:seq(1, 20)],
    ok = gen_tcp:send(S, <<1>>),
    ok = inet:setopts(S, [{active, once}]),
    connection(S, Servers).

server() -> receive _ -> server() end.

burn(0) -> ok;
burn(N) -> burn(N - 1).

%% A process that takes turns with one bound to scheduler 1: the per cent of its Trips round trips that end on another scheduler.
turns(Trips) ->
    Echo = spawn_opt(fun echo/0, [{scheduler, 1}]),
    Me = self(),
    spawn(fun() -> _ = turns(Echo, 20000, 0), Me ! {away, turns(Echo, Trips, 0)} end),
    receive {away, Away} -> 100 * Away div Trips end.

turns(_, 0, Away) -> Away;
turns(Echo, N, Away) ->
    Echo ! {self(), N},
    receive N -> ok end,
    turns(Echo, N - 1, case erlang:system_info(scheduler_id) of 1 -> Away; _ -> Away + 1 end).

echo() -> receive {From, N} -> From ! N, echo() end.
