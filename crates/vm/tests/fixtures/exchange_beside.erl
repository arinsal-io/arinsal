%% What must go on as usual while two schedulers exchange messages (`+S 2:2`). Every function returns a term that depends on
%% neither the time nor the runtime. Steady: a pair of its own exchanges messages all the time. Burst: the process that waits
%% for the event has just had a few quick answers from the other scheduler, so its scheduler spins for the next one and has to
%% go to sleep properly when the event is something else, or comes later.
-module(exchange_beside).
-export([io/2, nif_read/2, nif_write/2, nif_ready/1, nif_seen/1, port/2, timers/2, cancelled/2, signals/2, dirty/2, code/1, blocked/1, online/1, moved/1, suspended/1,
         started/1, by_partner/1, exchange/0, burst/1, echo/0]).

%%% The exchange

echo() -> receive {From, X} -> From ! X, echo();
                  work -> _ = lists:seq(1, 20000), echo();
                  {write, Pipe, Ms, Work} -> receive after Ms -> ok end, _ = lists:seq(1, Work), 1 = nif_select_probe:transfer(Pipe, 1), echo(); stop -> ok end.

trips(_, 0) -> ok;
trips(Echo, N) -> R = make_ref(), Echo ! {self(), R}, receive R -> trips(Echo, N - 1) end.

forever(Echo, Count) -> trips(Echo, 100), counters:add(Count, 1, 1), forever(Echo, Count).

exchange() ->
    Count = counters:new(1, []),
    Echo = spawn_opt(fun echo/0, [{scheduler, 2}]),
    {spawn_opt(fun() -> forever(Echo, Count) end, [{scheduler, 1}]), Echo, Count}.

%% It goes on: another 200 round trips are made.
goes_on({_, _, Count}) -> At = counters:get(Count, 1), until(fun() -> counters:get(Count, 1) > At + 2 end).

until(F) -> case F() of true -> ok; false -> receive after 1 -> until(F) end end.

%% Echo process of the burst mode.
burst(steady) -> fun() -> ok end;
burst(burst) -> Echo = spawn_opt(fun echo/0, [{scheduler, 2}]), fun() -> trips(Echo, 12) end.
%% A longer one before a timer: four quick answers in a row are rare while other programs take the cores. The echo process has
%% work left at the end, so that scheduler 1, which has the timer, is the first to wait and polls for I/O.
long_burst(steady) -> burst(steady);
long_burst(burst) -> Echo = spawn_opt(fun echo/0, [{scheduler, 2}]), fun() -> trips(Echo, 600), Echo ! work, ok end.

%% The results of N rounds, or of as many as begin within three seconds. A free machine makes all N. When a busy program shares
%% the CPU of a scheduler, each yield of a waiting scheduler costs a time slice, on erl as well, and one exchange of a hundred
%% round trips takes seconds: then there are fewer rounds, and what each of them has to show is the same.
rounds(N, F) -> rounds(1, N, F, erlang:monotonic_time(millisecond) + 3000).
rounds(I, N, F, End) ->
    R = F(I),
    case I < N andalso erlang:monotonic_time(millisecond) < End of true -> [R | rounds(I + 1, N, F, End)]; false -> [R] end.

%% Run Body(Before) bound to scheduler 1 beside a steady exchange, or with Before a burst.
with(Mode, Body) ->
    X = case Mode of steady -> exchange(); burst -> none end,
    Result = on(1, fun() -> Body(burst(Mode)) end),
    X =:= none orelse begin ok = goes_on(X), stop(X) end,
    Result.

stop({Pinger, Echo, _}) -> exit(Pinger, kill), Echo ! stop.

on(S, F) ->
    {P, M} = spawn_opt(fun() -> exit({result, F()}) end, [{scheduler, S}, monitor]),
    receive {'DOWN', M, process, P, {result, R}} -> R; {'DOWN', M, process, P, Why} -> {failed, Why} end.

%% For the tests that end the node: an exchange is under way.
started(F) -> X = exchange(), ok = goes_on(X), F().

%% One of the two calls F between two messages, so that the scheduler of the other one has just begun to wait for the next.
by_partner(F) ->
    Echo = spawn_opt(fun echo/0, [{scheduler, 2}]),
    spawn_opt(fun() -> trips(Echo, 200), F() end, [{scheduler, 1}]),
    receive after infinity -> ok end.

%%% Everything else arrives

sockets(Active) ->
    O = [binary, {nodelay, true}, {ip, {127, 0, 0, 1}}],
    {ok, L} = gen_tcp:listen(0, [{active, false} | O]),
    {ok, Port} = inet:port(L),
    {ok, C} = gen_tcp:connect({127, 0, 0, 1}, Port, [{active, false} | O]),
    {ok, S} = gen_tcp:accept(L),
    ok = inet:setopts(S, [{active, Active}]),
    {C, S}.

%% Each N is written by a process on scheduler 2 after it was asked for, and read here through an active and a passive socket.
%% More than 10 events in a row, so that the active one is watched by the schedulers alone.
io(Mode, N) ->
    with(Mode, fun(Before) ->
        {Ca, Sa} = sockets(true),
        {Cp, Sp} = sockets(false),
        Writer = spawn_opt(fun() -> writer() end, [link, {scheduler, 2}]),
        ok = gen_tcp:controlling_process(Ca, Writer),
        ok = gen_tcp:controlling_process(Cp, Writer),
        rounds(N, fun(I) ->
             Before(),
             Writer ! {Ca, I, I rem 3},
             <<I:32>> = active(Sa, <<>>),
             Before(),
             Writer ! {Cp, I, I rem 3},
             {ok, <<I:32>>} = gen_tcp:recv(Sp, 4)
         end),
        Writer ! {close, self()},
        receive {tcp_closed, Sa} -> ok end,
        {gen_tcp:recv(Sp, 1), receive X -> X after 0 -> nothing_else end}
    end).

active(_, <<B:4/binary>>) -> B;
active(S, B) -> receive {tcp, S, More} -> active(S, <<B/binary, More/binary>>) end.

writer() ->
    receive
        {close, _} -> ok;
        {S, I, Wait} -> receive after Wait -> ok end, ok = gen_tcp:send(S, <<I:32>>), writer()
    end.

%% enif_select for reading: each selection is answered once, when the byte written on scheduler 2 is there.
%% The writer is the process that has just answered, and works a little longer each time: the byte comes in any moment of the spin
%% that follows, when nothing else wakes scheduler 1.
nif_read(Mode, N) ->
    with(Mode, fun(_) ->
        Pipe = nif_select_probe:make_pipe(),
        Writer = spawn_opt(fun echo/0, [link, {scheduler, 2}]),
        R = lists:usort(rounds(N, fun(I) ->
             Ref = make_ref(),
             Selected = nif_select_probe:select_fd(Pipe, 0, 1, Ref),
             Mode =:= burst andalso trips(Writer, 12),
             Writer ! {write, Pipe, case I rem 4 of 0 -> I rem 3; _ -> 0 end, I * 7 rem 300},
             Got = receive {select, _, Ref, What} -> What end,
             {Selected, Got, nif_select_probe:transfer(Pipe, 0)}
         end)),
        {R, nif_select_probe:transfer(Pipe, 0) < 0, receive X -> X after 0 -> nothing_else end}
    end).

%% A descriptor that the schedulers watch is readable when scheduler 1 begins to wait, and the process that selected it is busy
%% on scheduler 2. Scheduler 1 has just had quick answers, so it looks at the pollset and spins; the look reports the event,
%% and nothing looks at that pollset again before the process has seen it: a second look would find the descriptor readable
%% and not selected, and hand it back to the poll threads. Whether the schedulers still watched it each time.
nif_ready(N) ->
    on(1, fun() ->
        Pipe = nif_select_probe:make_pipe(),
        Me = self(),
        Owner = spawn_opt(fun() ->
                              %% Selected again at once more than 10 times: watched by the schedulers from now on.
                              Ref = make_ref(),
                              0 = nif_select_probe:select_fd(Pipe, 0, 1, Ref),
                              ready_input = nif_select_probe:read_loop(Pipe, Ref, 20),
                              Me ! {watched, watched()},
                              owner(Pipe)
                          end, [link, {scheduler, 2}]),
        Watched = receive {watched, W} -> W end,
        R = lists:usort(rounds(N, fun(_) ->
             trips(Owner, 100),
             Owner ! {select, self()},
             receive selected -> ok end,
             1 = nif_select_probe:transfer(Pipe, 1),
             receive {seen, Still} -> Still =:= Watched end
         end)),
        {R, receive X -> X after 0 -> nothing_else end}
    end).

owner(Pipe) ->
    receive
        {From, X} when is_reference(X) -> From ! X, owner(Pipe);
        {select, From} ->
            Ref = make_ref(),
            0 = nif_select_probe:select_fd(Pipe, 0, 1, Ref),
            From ! selected,
            busy_for(300),
            receive {select, _, Ref, ready_input} -> ok end,
            Still = watched(),
            1 = nif_select_probe:transfer(Pipe, 0),
            From ! {seen, Still},
            owner(Pipe)
    end.

%% The number of descriptors in the pollset of the schedulers, which comes after the one for descriptors that cannot be polled.
watched() -> [_, Sched | _] = [proplists:get_value(total_poll_set_size, P) || P <- erlang:system_info(check_io)], Sched.

busy_for(Us) -> busy_until(erlang:monotonic_time() + erlang:convert_time_unit(Us, microsecond, native)).
busy_until(T) -> case erlang:monotonic_time() >= T of true -> ok; false -> busy_until(T) end.

%% A descriptor that the schedulers watch becomes readable while two processes exchange messages without a pause, each answer
%% in time. Every wait of the scheduler that polls begins with a look at the pollset, so the event is there after a few round
%% trips, however long the exchange goes on. The byte is written by one of the two between two round trips, 200 of them after
%% it was asked for: nothing else has run on either scheduler for that long, and both are spinning if the machine lets them.
%% Whether none of N events took more than 50 round trips.
nif_seen(N) ->
    Count = counters:new(2, []),
    Echo = spawn_opt(fun echo/0, [{scheduler, 2}]),
    Pinger = spawn_opt(fun() -> counted(Echo, Count) end, [{scheduler, 1}]),
    R = on(1, fun() ->
        Pipe = nif_select_probe:make_pipe(),
        %% Selected again at once more than 10 times: watched by the schedulers alone from now on.
        Ref = make_ref(),
        0 = nif_select_probe:select_fd(Pipe, 0, 1, Ref),
        ready_input = nif_select_probe:read_loop(Pipe, Ref, 20),
        lists:max(rounds(N, fun(_) -> seen(Pipe, Pinger, Count) end)) =< 50
    end),
    exit(Pinger, kill),
    Echo ! stop,
    R.

%% Round trips, counted. Asked to, writes a byte into the pipe after 200 more, and notes the count.
counted(Echo, Count) ->
    trips(Echo, 1),
    counters:add(Count, 1, 1),
    receive {write, Pipe} -> counted(Echo, Count, Pipe, 200) after 0 -> counted(Echo, Count) end.

counted(Echo, Count, Pipe, 0) ->
    counters:put(Count, 2, counters:get(Count, 1)),
    1 = nif_select_probe:transfer(Pipe, 1),
    counted(Echo, Count);
counted(Echo, Count, Pipe, N) -> trips(Echo, 1), counters:add(Count, 1, 1), counted(Echo, Count, Pipe, N - 1).

%% The round trips between a byte and its event.
seen(Pipe, Pinger, Count) ->
    Ref = make_ref(),
    0 = nif_select_probe:select_fd(Pipe, 0, 1, Ref),
    Pinger ! {write, Pipe},
    receive {select, _, Ref, ready_input} -> ok end,
    Trips = counters:get(Count, 1) - counters:get(Count, 2),
    1 = nif_select_probe:transfer(Pipe, 0),
    Trips.

%% For writing: the pipe is full until scheduler 2 has read it empty.
nif_write(Mode, N) ->
    with(Mode, fun(Before) ->
        Pipe = nif_select_probe:make_pipe(),
        R = lists:usort(rounds(N, fun(_) ->
             Bytes = fill(Pipe, 0),
             Ref = make_ref(),
             Selected = nif_select_probe:select_fd(Pipe, 1, 2, Ref),
             Before(),
             Me = self(),
             spawn_opt(fun() -> Me ! {drained, drain(Pipe, 0)} end, [{scheduler, 2}]),
             Got = receive {select, _, Ref, What} -> What end,
             receive {drained, Bytes} -> {Selected, Got} end
         end)),
        {R, receive X -> X after 0 -> nothing_else end}
    end).

fill(Pipe, N) -> case nif_select_probe:transfer(Pipe, 1) of 1 -> fill(Pipe, N + 1); _ -> N end.
drain(Pipe, N) -> case nif_select_probe:transfer(Pipe, 0) of 1 -> drain(Pipe, N + 1); _ -> N end.

%% A port program.
port(Mode, N) ->
    with(Mode, fun(Before) ->
        P = open_port({spawn, "cat"}, [{packet, 2}, binary]),
        rounds(N, fun(I) -> Before(), true = port_command(P, <<I:32>>), receive {P, {data, <<I:32>>}} -> ok end end),
        true = port_close(P),
        receive X -> X after 0 -> nothing_else end
    end).

%% Timers in the order of their times, none early.
timers(Mode, N) ->
    with(Mode, fun(_) ->
        Before = long_burst(Mode),
        lists:usort(rounds(N, fun(_) ->
            T0 = erlang:monotonic_time(millisecond),
            erlang:send_after(3, self(), {T0 + 3, sent}),
            R = erlang:start_timer(1, self(), started),
            Before(),
            receive {timeout, R, started} -> true = erlang:monotonic_time(millisecond) >= T0 + 1 end,
            receive {At, sent} -> true = erlang:monotonic_time(millisecond) >= At end,
            Before(),
            T1 = erlang:monotonic_time(millisecond),
            receive never -> never after 2 -> erlang:monotonic_time(millisecond) >= T1 + 2 end
        end))
    end).

%% A timer cancelled in time does not come, one of the same moment does.
cancelled(Mode, N) ->
    with(Mode, fun(Before) ->
        rounds(N, fun(_) ->
             Off = erlang:start_timer(600000, self(), off),
             On = erlang:start_timer(2, self(), on),
             Before(),
             true = is_integer(erlang:cancel_timer(Off)),
             false = erlang:cancel_timer(Off),
             receive {timeout, On, on} -> ok end
         end),
        receive X -> X after 5 -> nothing_else end
    end).

%% Messages of each sender in their order; exit signals and monitors of processes on both schedulers and on none.
signals(Mode, N) ->
    with(Mode, fun(Before) ->
        process_flag(trap_exit, true),
        Me = self(),
        Where = [[{scheduler, 1}], [{scheduler, 2}], []],
        Senders = [spawn_opt(fun() -> [begin Me ! {self(), I}, I rem 7 =:= 0 andalso erlang:yield() end || I <- lists:seq(1, N)], exit({done, K}) end,
                             [link, monitor | O]) || {K, O} <- lists:zip([1, 2, 3], Where)],
        Counts = [begin
             Before(),
             [receive {P, I} -> ok end || I <- lists:seq(1, N)],
             Down = receive {'DOWN', M, process, P, Why} -> Why end,
             Exit = receive {'EXIT', P, Why2} -> Why2 end,
             {Down, Exit}
         end || {P, M} <- Senders],
        Killed = rounds(N div 10, fun(I) -> [begin
             V = spawn_opt(fun() -> receive after infinity -> ok end end, [link | O]),
             Before(),
             exit(V, {asked, I}),
             receive {'EXIT', V, Reason} -> Reason =:= {asked, I} end
         end || O <- Where] end),
        {Counts, lists:usort(lists:append(Killed)), receive X -> X after 0 -> nothing_else end}
    end).

%% Work on dirty schedulers: a process that comes back from one, messages sent there, an exit signal caught there.
dirty(Mode, N) ->
    with(Mode, fun(Before) ->
        process_flag(trap_exit, true),
        Me = self(),
        rounds(N, fun(I) ->
             Before(),
             {ok, _} = prim_file:read_file_info("/"),
             P = spawn_opt(fun() -> ok = exchange_nif:dirty_send(Me, {dirty, self(), I}), exit({back, I}) end, [link, {scheduler, 1 + I rem 2}]),
             Before(),
             receive {dirty, P, I} -> ok end,
             receive {'EXIT', P, {back, I}} -> ok end
         end),
        receive X -> X after 0 -> nothing_else end
    end).

%%% Nothing stalls

%% N versions of a module loaded and purged, each called once.
code(N) ->
    beside(fun() ->
        R = rounds(N, fun(I) ->
             {ok, M, Beam} = compile:forms([{attribute, 1, module, exchange_code}, {attribute, 1, export, [{f, 0}]},
                                            {function, 1, f, 0, [{clause, 1, [], [], [{integer, 1, I}]}]}]),
             {module, M} = code:load_binary(M, "", Beam),
             V = M:f(),
             _ = code:purge(M),
             V =:= I
         end),
        {lists:usort(R), code:delete(exchange_code), code:purge(exchange_code), code:is_loaded(exchange_code)}
    end).

%% While other schedulers are blocked nobody exchanges anything; afterwards they do.
blocked(N) ->
    beside(fun() ->
        lists:usort(rounds(N, fun(_) ->
            A = erlang:system_flag(multi_scheduling, block),
            Alone = erlang:system_info(multi_scheduling),
            {A, Alone, erlang:system_flag(multi_scheduling, unblock)}
        end))
    end).

online(N) ->
    beside(fun() ->
        lists:usort(rounds(N, fun(_) ->
            2 = erlang:system_flag(schedulers_online, 1),
            until(fun() -> erlang:system_info(schedulers_online) =:= 1 end),
            1 = erlang:system_flag(schedulers_online, 2)
        end))
    end).

%% The two that exchange messages change their schedulers meanwhile.
moved(N) ->
    beside(fun() ->
        Echo = spawn(fun() -> hopping(0) end),
        rounds(N, fun(I) ->
             _ = process_flag(scheduler, 1 + I rem 2),
             erlang:yield(),
             true = erlang:system_info(scheduler_id) =:= 1 + I rem 2,
             trips(Echo, 10),
             _ = process_flag(scheduler, 0)
         end),
        Echo ! stop,
        moved
    end).

hopping(N) ->
    receive
        {From, X} -> N rem 7 =:= 0 andalso process_flag(scheduler, N rem 3), From ! X, hopping(N + 1);
        stop -> ok
    end.

%% One of the two is suspended: the other gets no answer. Resumed: it goes on.
suspended(N) ->
    {Pinger, Echo, Count} = X = exchange(),
    R = lists:usort(rounds(N, fun(I) ->
        P = case I rem 2 of 0 -> Pinger; 1 -> Echo end,
        true = erlang:suspend_process(P),
        receive after 1 -> ok end,
        At = counters:get(Count, 1),
        receive after 2 -> ok end,
        Still = counters:get(Count, 1) =< At + 1,
        true = erlang:resume_process(P),
        ok = goes_on(X),
        Still
    end)),
    stop(X),
    R.

beside(F) -> X = exchange(), ok = goes_on(X), R = F(), ok = goes_on(X), stop(X), R.
