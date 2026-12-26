%% Placement of woken processes and ports (docs/runtime/wake-affinity.md), run with
%% +S 2:2 +scl false (no compaction of load, which would leave scheduler 2 inactive).
%% Wakers and spinners are bound to a scheduler (process_flag(scheduler, N)). A scheduler with
%% a spinner never runs out of work, so it never steals: what was put in another queue does
%% not run there, however long the thread of the other scheduler waits for a core. Every
%% scenario repeats and reports how many of 100 rounds had the expected placement: balancing
%% may move a process between two rounds.
-module(wake_affinity).
-export([short_run/0, long_run/0, long_last_slice/0, busy_waker/0, idle_home/0, port/0,
         bound/0, burst/0, churn/0]).

%% --- processes -----------------------------------------------------------------------

%% A process whose runs are short runs on the scheduler that wakes it, whatever the queues hold.
short_run() ->
    Spin = [spin(1), spin(1), spin(1), spin(2)],
    W = spawn_link(fun() -> echo(0) end),
    A = waker(1), B = waker(2),
    N = rounds(fun(_) -> ask(A, W, []) =:= 1 andalso ask(B, W, []) =:= 2 end),
    stop([W, A, B | Spin]), N.

%% A process whose runs are long goes to the shorter queue, from both sides.
long_run() -> long_run(3000).
%% The same when a run is several time slices with a short remnant.
long_last_slice() -> long_run(12002).

long_run(Reds) ->
    Spin = [spin(1), spin(1), spin(1), spin(1), spin(2)],
    W = spawn_link(fun() -> echo(Reds) end),
    A = waker(1), B = waker(2),
    N = rounds(fun(_) ->
                       home(W, 1), To2 = ask(B, W, []),
                       home(W, 2), Stay2 = ask(A, W, []),
                       {To2, Stay2} =:= {2, 2}
               end),
    stop([W, A, B | Spin]), N.

%% A waker with more messages queued keeps running: a long process stays at home even though
%% the waker's queue is shorter.
busy_waker() ->
    Spin = [spin(1), spin(2), spin(2), spin(2), spin(2)],
    W = spawn_link(fun() -> echo(3000) end),
    A = waker(1),
    N = rounds(fun(_) ->
                       home(W, 2), Stay = ask(A, W, [queued]),
                       home(W, 2), Move = ask(A, W, []),
                       {Stay, Move} =:= {2, 1}
               end),
    stop([W, A | Spin]), N.

%% With its own scheduler idle a process of short runs goes there, not to the waker's queue.
idle_home() -> idle_homes([2]).

%% The same for each of several idle schedulers in turn.
burst() -> idle_homes([2, 3, 4]).

%% Wakes one process of each of the idle schedulers Ns from scheduler 1. Idle schedulers may
%% steal from each other. The caller stays off them, so they are out of work when A wakes Ws.
idle_homes(Ns) ->
    process_flag(scheduler, 1),
    Spin = spin(1),
    Ws = [spawn_link(fun() -> echo(0) end) || _ <- Ns],
    A = waker(1),
    N = rounds(fun(_) ->
                       [home(W, H) || {W, H} <- lists:zip(Ws, Ns)], timer:sleep(1),
                       A ! {wake_all, Ws, self()},
                       not lists:member(1, [receive {ran, Id} -> Id end || _ <- Ws])
               end),
    stop([A, Spin | Ws]), process_flag(scheduler, 0), N.

%% A bound process never leaves its scheduler.
bound() ->
    Spin = [spin(1), spin(2)],
    W = spawn_link(fun() -> process_flag(scheduler, 2), echo(0) end),
    A = waker(1),
    N = rounds(fun(_) -> ask(A, W, []) =:= 2 end),
    stop([W, A | Spin]), N.

%% --- ports ---------------------------------------------------------------------------

%% The input task of a socket runs on the scheduler of the process that commands the socket.
port() ->
    Spin = [spin(1), spin(2)],
    {ok, L} = gen_tcp:listen(0, [binary, {ip, {127, 0, 0, 1}}, {active, false}]),
    {ok, Port} = inet:port(L),
    {ok, C} = gen_tcp:connect({127, 0, 0, 1}, Port, [binary, {active, true}, {nodelay, true}]),
    {ok, S} = gen_tcp:accept(L),
    Peer = spawn_link(fun() -> receive go -> peer(S) end end),
    ok = gen_tcp:controlling_process(S, Peer), Peer ! go,
    N = rounds(fun(I) ->
                       Sched = 1 + I rem 2,
                       process_flag(scheduler, Sched), erlang:yield(),
                       1 = erlang:trace(C, true, [running_ports, scheduler_id]),
                       ok = gen_tcp:send(C, <<"x">>),
                       receive {tcp, C, <<"x">>} -> ok end,
                       1 = erlang:trace(C, false, [running_ports, scheduler_id]),
                       Ref = erlang:trace_delivered(all),
                       receive {trace_delivered, all, Ref} -> ok end,
                       inputs(C) =:= [Sched]
               end),
    process_flag(scheduler, 0),
    unlink(Peer), exit(Peer, kill), gen_tcp:close(C), gen_tcp:close(L), stop(Spin), N.

peer(S) -> {ok, D} = gen_tcp:recv(S, 0), ok = gen_tcp:send(S, D), peer(S).

%% Schedulers the port ran its input task on (traced without a name, as 0).
inputs(C) ->
    receive
        {trace, C, in, 0, Id} -> [Id | inputs(C)];
        {trace, C, _, _, _} -> inputs(C)
    after 0 -> []
    end.

%% --- progress ----------------------------------------------------------------------------

%% +S 4:4. Chains of every priority exchange a fixed number of messages while schedulers go
%% offline and online, multi-scheduling is blocked and processes bind and unbind. Every message
%% arrives, in order.
churn() ->
    Self = self(),
    Pairs = [begin
                 Prio = lists:nth(1 + I rem 3, [low, normal, high]),
                 B = spawn_opt(fun() -> pong(0) end, [link, {priority, Prio}]),
                 spawn_opt(fun() -> ping(B, 0, 3000, I), Self ! {pair, I} end, [link, {priority, Prio}])
             end || I <- lists:seq(1, 24)],
    Toggler = spawn_link(fun() -> toggle(1) end),
    Done = [receive {pair, I} -> I end || I <- lists:seq(1, length(Pairs))],
    Toggler ! {stop, self()}, receive stopped -> ok end,
    erlang:system_flag(schedulers_online, 4),
    length(Done).

toggle(N) ->
    receive {stop, P} -> P ! stopped
    after 1 ->
            erlang:system_flag(schedulers_online, 1 + N rem 4),
            N rem 5 =:= 0 andalso begin
                erlang:system_flag(multi_scheduling, block),
                erlang:system_flag(multi_scheduling, unblock)
            end,
            toggle(N + 1)
    end.

pong(N) -> receive {P, N} -> P ! {self(), N}, pong(N + 1) end.
ping(_, N, N, _) -> ok;
ping(B, I, N, K) ->
    I rem 100 =:= 0 andalso process_flag(scheduler, (I div 100 + K) rem 5),
    B ! {self(), I}, receive {B, I} -> ping(B, I + 1, N, K) end.

%% --- helpers ---------------------------------------------------------------------------

rounds(F) -> length([ok || I <- lists:seq(1, 100), F(I)]).

stop(Ps) -> [begin unlink(P), exit(P, kill) end || P <- Ps], ok.

spin(N) -> spawn_link(fun() -> process_flag(scheduler, N), spin_loop() end).
spin_loop() -> spin_loop().

spend(0) -> ok;
spend(N) -> spend(N - 1).

%% Answers with the scheduler it ran on, after Reds reductions.
echo(Reds) ->
    receive
        {ask, From} ->
            Id = erlang:system_info(scheduler_id), spend(Reds), From ! {ran, Id}, echo(Reds);
        {home, From, N} ->
            process_flag(scheduler, N), process_flag(scheduler, 0), spend(Reds), From ! home, echo(Reds)
    end.

%% Moves W to scheduler N, unbound, with a run as long as the ones of `ask`.
home(W, N) -> W ! {home, self(), N}, receive home -> ok end, settle(W).
settle(W) ->
    case process_info(W, status) of
        {status, waiting} -> ok;
        _ -> erlang:yield(), settle(W)
    end.

%% A process bound to scheduler N that wakes W on request.
waker(N) -> spawn_link(fun() -> process_flag(scheduler, N), waker_loop() end).
waker_loop() ->
    receive
        {wake, W, From, Opts} ->
            settle(W),
            [self() ! queued || queued <- Opts],
            W ! {ask, From},
            [receive queued -> ok end || queued <- Opts],
            waker_loop();
        {wake_all, Ws, From} ->
            [settle(W) || W <- Ws],
            [W ! {ask, From} || W <- Ws],
            waker_loop()
    end.

ask(Waker, W, Opts) -> Waker ! {wake, W, self(), Opts}, receive {ran, Id} -> Id end.
