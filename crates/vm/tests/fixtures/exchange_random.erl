%% Processes that exchange messages, sockets, a port program, timers, processes that exit and changes of the schedulers, all at the
%% same time and all planned from a seed. `run(Seed, Size)` carries the plan out, `model(Seed, Size)` says what comes out of it.
-module(exchange_random).
-export([check/2, long/2]).

%% {the model agrees, a hash of all results}
check(Seed, Size) -> R = run(Seed, Size), {R =:= model(Seed, Size), erlang:phash2(R)}.

%% For the long run by hand: seeds from Seed on until Seconds have passed.
long(Seed, Seconds) -> long(Seed, erlang:monotonic_time(second) + Seconds, 0).
long(Seed, End, N) ->
    case erlang:monotonic_time(second) >= End of
        true -> {ok, N};
        false ->
            Size = 20 + Seed rem 60,
            R = run(Seed, Size),
            case model(Seed, Size) of R -> long(Seed + 1, End, N + 1); M -> {differs, Seed, Size, [X || X <- lists:zip(R, M), element(1, X) =/= element(2, X)]} end
    end.

actors() -> [{pair, 1}, {pair, 2}, {pair, 3}, {socket, 1}, {socket, 2}, {cat, 1}, {timers, 1}, {timers, 2}, {exits, 1}, {changes, 1}].

run(Seed, Size) ->
    Ps = [{A, spawn_monitor(fun() -> exit({result, act(A, plan(A, Seed, Size))}) end)} || A <- actors()],
    [receive {'DOWN', M, process, P, {result, R}} -> {A, R}; {'DOWN', M, process, P, Why} -> {A, {failed, Why}} end || {A, {P, M}} <- Ps].

model(Seed, Size) -> [{A, expected(A, plan(A, Seed, Size))} || A <- actors()].

%%% Plans

plan(A, Seed, Size) -> plan(A, Size, rand:seed_s(exsss, {Seed, erlang:phash2(A), 17}), []).
plan(_, 0, _, Ops) -> lists:reverse(Ops);
plan(A = {Kind, _}, N, S0, Ops) ->
    {R, S1} = rand:uniform_s(100, S0),
    {V, S2} = rand:uniform_s(1 bsl 20, S1),
    plan(A, N - 1, S2, [op(Kind, R, V) | Ops]).

%% Mostly quick exchanges, so that the schedulers get to spin, then something that ends them.
op(pair, R, V) when R =< 60 -> {trips, 1 + V rem 60, V};
op(pair, R, V) when R =< 75 -> {pause, V rem 4};
op(pair, R, V) when R =< 90 -> {work, V rem 20000};
op(pair, _, V) -> {hop, V rem 3, V rem 7 rem 3};
op(socket, _, V) -> {chunk, 1 + case V rem 10 of 0 -> V rem 60000; _ -> V rem 200 end, V};
op(cat, _, V) -> {chunk, 1 + V rem 3000, V};
op(timers, R, V) when R =< 40 -> {fires, V rem 6};
op(timers, R, V) when R =< 60 -> {waits, V rem 4};
op(timers, R, V) when R =< 80 -> {cancelled, V rem 3};
op(timers, _, V) -> {raced, V rem 3};
op(exits, R, V) -> {case R rem 3 of 0 -> spawn_link; 1 -> kill; 2 -> monitor end, V rem 3, V};
op(changes, R, V) when R =< 35 -> {online, V rem 3};
op(changes, R, V) when R =< 70 -> {block, V rem 2};
op(changes, R, V) when R =< 85 -> {purge, V};
op(changes, _, V) -> {pause, V rem 5}.

%%% What comes out

expected({pair, _}, Ops) -> lists:foldl(fun({trips, N, V}, H) -> trips_hash(N, V, H); (_, H) -> H end, 0, Ops);
expected({K, _}, Ops) when K =:= socket; K =:= cat -> lists:foldl(fun({chunk, N, V}, H) -> erlang:phash2({H, bytes(N, V)}) end, 0, Ops);
expected({timers, _}, Ops) -> {length(Ops), nothing_left};
expected({exits, _}, Ops) -> [{K, V} || {K, _, V} <- Ops];
expected({changes, _}, Ops) -> {length(Ops), 2}.

trips_hash(0, _, H) -> H;
trips_hash(N, V, H) -> trips_hash(N - 1, V, erlang:phash2({H, answer(V + N)})).
answer(X) -> X * 7 + 1.
bytes(N, V) -> binary:copy(<<V:32>>, N).

%%% The actors

act({pair, K}, Ops) ->
    _ = process_flag(scheduler, 1 + K rem 2),
    Echo = spawn_opt(fun echo/0, [link, {scheduler, 2 - K rem 2}]),
    R = lists:foldl(fun
        ({trips, N, V}, H) -> trips(Echo, N, V, H);
        ({pause, Ms}, H) -> receive after Ms -> H end;
        ({work, N}, H) -> _ = lists:seq(1, N), H;
        ({hop, Mine, His}, H) -> _ = process_flag(scheduler, Mine), Echo ! {hop, His}, H
    end, 0, Ops),
    unlink(Echo), exit(Echo, kill), R;
act({socket, K}, Ops) ->
    O = [binary, {nodelay, true}, {ip, {127, 0, 0, 1}}],
    {ok, L} = gen_tcp:listen(0, [{active, false} | O]),
    {ok, Port} = inet:port(L),
    Peer = spawn_opt(fun() -> {ok, S} = gen_tcp:accept(L), ok = inet:setopts(S, [{active, K =:= 1}]), sock_echo(S) end, [link, {scheduler, K}]),
    {ok, C} = gen_tcp:connect({127, 0, 0, 1}, Port, [{active, false} | O]),
    R = lists:foldl(fun({chunk, N, V}, H) ->
        B = bytes(N, V),
        Me = self(),
        %% Sent beside the reading: a large chunk does not fit in the buffers.
        P = spawn_link(fun() -> ok = gen_tcp:send(C, B), Me ! {sent, self()} end),
        {ok, Got} = gen_tcp:recv(C, byte_size(B)),
        receive {sent, P} -> ok end,
        erlang:phash2({H, Got})
    end, 0, Ops),
    unlink(Peer), exit(Peer, kill), R;
act({cat, _}, Ops) ->
    P = open_port({spawn, "cat"}, [{packet, 2}, binary]),
    lists:foldl(fun({chunk, N, V}, H) -> true = port_command(P, bytes(N, V)), receive {P, {data, Got}} -> erlang:phash2({H, Got}) end end, 0, Ops);
act({timers, K}, Ops) ->
    _ = process_flag(scheduler, K),
    N = length([timer_op(Op) || Op <- Ops]),
    {N, receive X -> X after 10 -> nothing_left end};
act({exits, _}, Ops) ->
    process_flag(trap_exit, true),
    [begin
         P = spawn_opt(fun() -> case Kind of kill -> receive after infinity -> ok end; _ -> exit(V) end end,
                       [case Kind of monitor -> monitor; _ -> link end | case Where of 0 -> []; _ -> [{scheduler, Where}] end]),
         case {Kind, P} of
             {monitor, {Pid, M}} -> receive {'DOWN', M, process, Pid, V} -> {monitor, V} end;
             {kill, _} -> exit(P, V), receive {'EXIT', P, V} -> {kill, V} end;
             {spawn_link, _} -> receive {'EXIT', P, V} -> {spawn_link, V} end
         end
     end || {Kind, Where, V} <- Ops];
act({changes, _}, Ops) ->
    [case Op of
         {online, Ms} -> 2 = erlang:system_flag(schedulers_online, 1), receive after Ms -> ok end, 1 = erlang:system_flag(schedulers_online, 2);
         {block, Ms} ->
             _ = erlang:system_flag(multi_scheduling, block), receive after Ms -> ok end, enabled = erlang:system_flag(multi_scheduling, unblock);
         {purge, V} ->
             {ok, M, B} = compile:forms([{attribute, 1, module, exchange_random_code}, {attribute, 1, export, [{f, 0}]},
                                         {function, 1, f, 0, [{clause, 1, [], [], [{integer, 1, V}]}]}]),
             _ = code:purge(M), {module, M} = code:load_binary(M, "", B), V = M:f(), true = code:delete(M), _ = code:purge(M);
         {pause, Ms} -> receive after Ms -> ok end
     end || Op <- Ops],
    {length(Ops), erlang:system_info(schedulers_online)}.

echo() ->
    receive
        {From, R, X} -> From ! {R, answer(X)}, echo();
        {hop, S} -> _ = process_flag(scheduler, S), echo()
    end.

trips(_, 0, _, H) -> H;
trips(Echo, N, V, H) -> R = make_ref(), Echo ! {self(), R, V + N}, receive {R, A} -> trips(Echo, N - 1, V, erlang:phash2({H, A})) end.

sock_echo(S) ->
    case inet:getopts(S, [active]) of
        {ok, [{active, true}]} -> active_echo(S);
        _ -> {ok, B} = gen_tcp:recv(S, 0), ok = gen_tcp:send(S, B), sock_echo(S)
    end.
active_echo(S) -> receive {tcp, S, B} -> ok = gen_tcp:send(S, B), active_echo(S) end.

timer_op({fires, Ms}) ->
    T = erlang:monotonic_time(millisecond), R = erlang:start_timer(Ms, self(), x),
    receive {timeout, R, x} -> true = erlang:monotonic_time(millisecond) >= T + Ms end;
timer_op({waits, Ms}) ->
    T = erlang:monotonic_time(millisecond),
    receive never -> never after Ms -> true = erlang:monotonic_time(millisecond) >= T + Ms end;
timer_op({cancelled, Ms}) ->
    R = erlang:send_after(3600000, self(), never), receive after Ms -> ok end, true = is_integer(erlang:cancel_timer(R));
%% Cancelled about when it fires: one of the two, not both and not neither.
timer_op({raced, Ms}) ->
    R = erlang:start_timer(Ms, self(), x), receive after Ms -> ok end,
    case erlang:cancel_timer(R) of false -> receive {timeout, R, x} -> ok end; _ -> receive {timeout, R, x} -> exit(both) after 0 -> ok end end.
