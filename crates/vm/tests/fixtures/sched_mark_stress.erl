%% Work that is queued on a run queue while its scheduler looks for work elsewhere, declares the queue empty and goes to sleep
%% (try_steal_task, end_try_steal_task, scheduler_wait). `run(Trips, Online)`: `ok` when every chain has made Trips round trips,
%% `{stuck, Counts}` when none has moved for 5 s. Scheduler 1 runs only the watchdog, so its timer wakes no scheduler of a chain.
-module(sched_mark_stress).
-export([run/2]).

run(Trips, Online) ->
    Me = self(),
    spawn_opt(fun() -> Me ! {done, watch(Trips, Online)} end, [{scheduler, 1}]),
    receive {done, Result} -> Result end.

watch(Trips, Online) ->
    N = erlang:system_info(schedulers_online),
    Chains = chains(N),
    K = length(Chains),
    C = atomics:new(K, []),
    [start(Chain, fun() -> atomics:add(C, I, 1) end, Trips) || {I, Chain} <- lists:zip(lists:seq(1, K), Chains)],
    Toggler = [spawn_opt(fun() -> toggle(N) end, [{scheduler, 1}]) || Online],
    Result = poll(C, K, Trips, [], 0),
    [begin exit(T, kill), erlang:system_flag(schedulers_online, N) end || T <- Toggler],
    Result.

poll(C, K, Trips, Last, Idle) ->
    receive after 100 -> ok end,
    Now = [atomics:get(C, I) || I <- lists:seq(1, K)],
    case lists:all(fun(X) -> X >= Trips end, Now) of
        true -> ok;
        false when Now =:= Last, Idle >= 50 -> {stuck, Now};
        false when Now =:= Last -> poll(C, K, Trips, Now, Idle + 1);
        false -> poll(C, K, Trips, Now, 0)
    end.

%% Schedulers 2..N: a bound pair across each two neighbours (nothing can be stolen, so a queue that sleeps on its entry stays
%% asleep), a bound echo with a client that may move, a ring of processes that are stolen, and a socket (the poll thread queues).
chains(N) ->
    S = lists:seq(2, N),
    [{pair, [{scheduler, I}], [{scheduler, next(I, N)}]} || I <- S]
        ++ [{pair, [{scheduler, I}], []} || I <- S]
        ++ [{ring, 5}, {ring, 3}, tcp, tcp].

next(N, N) -> 2;
next(I, _) -> I + 1.

start({pair, EchoOpts, ClientOpts}, Count, Trips) ->
    Echo = spawn_opt(fun echo/0, EchoOpts),
    spawn_opt(fun() -> client(Echo, Count, Trips) end, ClientOpts);
start({ring, Size}, Count, Trips) ->
    spawn(fun() ->
                  First = lists:foldl(fun(_, Next) -> spawn(fun() -> forward(Next) end) end, self(), lists:seq(1, Size)),
                  ring(First, Count, Trips)
          end);
start(tcp, Count, Trips) ->
    {ok, L} = gen_tcp:listen(0, [binary, {ip, {127, 0, 0, 1}}, {active, false}, {nodelay, true}]),
    {ok, Port} = inet:port(L),
    Server = spawn(fun() -> {ok, S} = gen_tcp:accept(L), inet:setopts(S, [{active, once}]), serve(S) end),
    ok = gen_tcp:controlling_process(L, Server),
    spawn(fun() ->
                  {ok, S} = gen_tcp:connect({127, 0, 0, 1}, Port, [binary, {active, false}, {nodelay, true}]),
                  request(S, Count, Trips)
          end).

echo() -> receive {From, X} -> From ! X, echo() end.

client(_, _, 0) -> ok;
client(Echo, Count, N) ->
    Echo ! {self(), a},
    receive a -> ok end,
    Count(),
    client(Echo, Count, N - 1).

%% A token goes through every process of the ring and back to the one that started it.
forward(Next) -> receive token -> burn(300), Next ! token, forward(Next) end.

ring(_, _, 0) -> ok;
ring(First, Count, N) ->
    First ! token,
    receive token -> ok end,
    Count(),
    ring(First, Count, N - 1).

serve(S) ->
    receive
        {tcp, S, Data} -> ok = gen_tcp:send(S, Data), ok = inet:setopts(S, [{active, once}]), serve(S);
        {tcp_closed, S} -> ok
    end.

request(_, _, 0) -> ok;
request(S, Count, N) ->
    ok = gen_tcp:send(S, <<1>>),
    {ok, _} = gen_tcp:recv(S, 1),
    Count(),
    request(S, Count, N - 1).

toggle(N) ->
    erlang:system_flag(schedulers_online, 2),
    receive after 20 -> ok end,
    erlang:system_flag(schedulers_online, N),
    receive after 20 -> ok end,
    toggle(N).

burn(0) -> ok;
burn(N) -> burn(N - 1).
