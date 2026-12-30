%% Two processes on two schedulers that exchange messages: how much of the time their schedulers sleep, and whether I/O is still seen meanwhile.
-module(exchange_sleep).
-export([windows/3, asleep_io/1, asleep_late/1, io_beside/1, io_late/1]).

%% Round trips between schedulers 1 and 2 in windows of 100, to see what the schedulers do in waits that ended within Limit
%% nanoseconds, whatever else the machine does. A window counts when none of its round trips, each of which holds one wait of
%% either scheduler, took longer than Limit, and the kernel took neither scheduler thread off its core in it (their nonvoluntary
%% context switches did not move). The same holds for the 20 round trips before it, after which the schedulers have settled.
%% A window ends with its first round trip that takes longer. Windows are made until Enough count, or for Ms milliseconds.
%% {Counted, Made, Sleeps, Awake}: the sleeps in the kernel (voluntary context switches) of the two threads in the windows that
%% count, and in how many of these neither thread slept.
%% `unknown` where the system does not count the context switches of a thread.
windows(Limit, Enough, Ms) ->
    Echo = spawn_opt(fun echo/0, [{scheduler, 2}]),
    Me = self(),
    {P, M} = spawn_opt(fun() ->
                           Until = erlang:monotonic_time(millisecond) + Ms,
                           Me ! {windows, case exchange_nif:switches() of
                                              unknown -> unknown;
                                              _ -> count(Echo, {Limit, Enough, Until}, {0, 0, 0, 0})
                                          end}
                       end, [{scheduler, 1}, monitor]),
    receive {'DOWN', M, process, P, normal} -> receive {windows, R} -> R end;
            {'DOWN', M, process, P, Why} -> {failed, Why} end.

count(_, {_, Enough, _}, {Counted, _, _, _} = Sum) when Counted >= Enough -> Sum;
count(Echo, {Limit, _, Until} = How, {Counted, Made, Sleeps, Awake} = Sum) ->
    case erlang:monotonic_time(millisecond) >= Until of
        true -> Sum;
        false ->
            case window(Echo, Limit) of
                not_counted -> count(Echo, How, {Counted, Made + 1, Sleeps, Awake});
                0 -> count(Echo, How, {Counted + 1, Made + 1, Sleeps, Awake + 1});
                In -> count(Echo, How, {Counted + 1, Made + 1, Sleeps + In, Awake})
            end
    end.

%% The sleeps of the two threads in 100 round trips, if the window counts.
window(Echo, Limit) ->
    {_, N0} = exchange_nif:switches(),
    case timed_trips(Echo, 20, erlang:monotonic_time(nanosecond), Limit) of
        false -> not_counted;
        true ->
            T = erlang:monotonic_time(nanosecond),
            {V2, N2} = switches_of(Echo),
            {V1, N1} = exchange_nif:switches(),
            case N1 =:= N0 andalso timed_trips(Echo, 100, T, Limit) of
                false -> not_counted;
                true ->
                    {V1b, N1b} = exchange_nif:switches(),
                    {V2b, N2b} = switches_of(Echo),
                    case N1b =:= N1 andalso N2b =:= N2 of
                        true -> V1b - V1 + V2b - V2;
                        false -> not_counted
                    end
            end
    end.

switches_of(Echo) -> Echo ! {self(), switches}, receive {switches, S} -> S end.

%% N round trips, as long as each takes Limit nanoseconds at most: whether all did. The last one began at T.
timed_trips(_, 0, _, _) -> true;
timed_trips(Echo, N, T, Limit) ->
    Echo ! {self(), N},
    receive N -> ok end,
    T1 = erlang:monotonic_time(nanosecond),
    T1 - T =< Limit andalso timed_trips(Echo, N - 1, T1, Limit).

%% The per cent of the time that scheduler 1 sleeps while each answer takes 100 us of work on scheduler 2, after round trips that were answered at once.
asleep_late(Trips) ->
    Echo = spawn_opt(fun echo/0, [{scheduler, 2}]),
    Late = spawn_opt(fun late/0, [{scheduler, 2}]),
    sleep_of(fun() -> trips(Echo, 20000) end, fun() -> trips(Late, Trips) end, 1).

%% The same for round trips over loopback TCP.
asleep_io(Trips) ->
    C = connect(),
    ok = gen_tcp:controlling_process(C, spawn_opt(fun() -> receive after infinity -> ok end end, [{scheduler, 1}])),
    sleep_of(fun() -> tcp_trips(C, 2000) end, fun() -> tcp_trips(C, Trips) end, 2).

%% The per cent of the time that schedulers 1 to Last spend in the state `sleep` while Run runs.
sleep_of(Before, Run, Last) ->
    on_1(Before),
    erlang:system_flag(microstate_accounting, reset),
    erlang:system_flag(microstate_accounting, true),
    on_1(Run),
    erlang:system_flag(microstate_accounting, false),
    All = [C || #{type := scheduler, id := I, counters := C} <- erlang:statistics(microstate_accounting), I =< Last],
    Sum = fun(M) -> lists:sum(maps:values(M)) end,
    100 * lists:sum([maps:get(sleep, C) || C <- All]) div lists:sum([Sum(C) || C <- All]).

%% Trips round trips over loopback TCP while the exchange goes on: `true` when all are answered.
io_beside(Trips) ->
    Echo = spawn_opt(fun echo/0, [{scheduler, 2}]),
    Pinger = spawn_opt(fun() -> forever(Echo) end, [{scheduler, 1}]),
    ok = tcp_trips(connect(), Trips),
    exit(Pinger, kill),
    true.

%% Trips round trips whose answer takes 100 us of work on scheduler 2, each begun with 4 bytes for a socket in active mode
%% whose port and owner are on scheduler 2 as well: the data waits there while scheduler 1 waits for the answer and looks at
%% the pollset. The number of bytes the owner got.
io_late(Trips) ->
    Echo = spawn_opt(fun echo/0, [{scheduler, 2}]),
    Me = self(),
    Late = spawn_opt(fun() ->
                         O = [binary, {nodelay, true}, {ip, {127, 0, 0, 1}}],
                         {ok, L} = gen_tcp:listen(0, [{active, false} | O]),
                         {ok, Port} = inet:port(L),
                         {ok, C} = gen_tcp:connect({127, 0, 0, 1}, Port, [{active, false} | O]),
                         {ok, S} = gen_tcp:accept(L),
                         Sink = spawn_opt(fun() -> sink(0) end, [{scheduler, 2}]),
                         ok = gen_tcp:controlling_process(S, Sink),
                         ok = inet:setopts(S, [{active, true}]),
                         %% A socket that stays selected is watched by the schedulers alone after 10 events.
                         [begin ok = gen_tcp:send(C, <<0:32>>), receive after 2 -> ok end end || _ <- lists:seq(1, 30)],
                         Me ! ready,
                         late_io(C, Sink)
                     end, [{scheduler, 2}]),
    receive ready -> ok end,
    on_1(fun() -> trips(Echo, 20000), trips(Late, Trips) end),
    Late ! {close, self()},
    receive {bytes, N} -> N end.

late_io(C, Sink) ->
    receive
        {close, From} ->
            Sink ! {report, From},
            ok = gen_tcp:close(C);
        {From, X} ->
            ok = gen_tcp:send(C, <<X:32>>),
            busy_until(erlang:monotonic_time() + erlang:convert_time_unit(100, microsecond, native)),
            From ! X,
            late_io(C, Sink)
    end.

sink(N) ->
    receive
        {tcp, _, B} -> sink(N + byte_size(B));
        {report, To} -> receive {tcp_closed, _} -> To ! {bytes, N + flush(0)} end
    end.

flush(N) -> receive {tcp, _, B} -> flush(N + byte_size(B)) after 0 -> N end.

%% The client socket of a connection whose other end is echoed on scheduler 2.
connect() ->
    O = [binary, {active, false}, {nodelay, true}, {ip, {127, 0, 0, 1}}],
    Me = self(),
    spawn_opt(fun() ->
                  {ok, L} = gen_tcp:listen(0, O),
                  Me ! {listening, inet:port(L)},
                  {ok, S} = gen_tcp:accept(L),
                  tcp_echo(S)
              end, [{scheduler, 2}]),
    receive {listening, {ok, Port}} -> ok end,
    {ok, C} = gen_tcp:connect({127, 0, 0, 1}, Port, O),
    C.

on_1(Fun) ->
    {P, M} = spawn_opt(Fun, [{scheduler, 1}, monitor]),
    receive {'DOWN', M, process, P, normal} -> ok end.

echo() -> receive {From, switches} -> From ! {switches, exchange_nif:switches()}, echo(); {From, X} -> From ! X, echo() end.

late() -> receive {From, X} -> busy_until(erlang:monotonic_time() + erlang:convert_time_unit(100, microsecond, native)), From ! X, late() end.

busy_until(T) -> case erlang:monotonic_time() >= T of true -> ok; false -> busy_until(T) end.

trips(_, 0) -> ok;
trips(Echo, N) -> Echo ! {self(), N}, receive N -> trips(Echo, N - 1) end.

forever(Echo) -> trips(Echo, 1000), forever(Echo).

tcp_echo(S) ->
    {ok, B} = gen_tcp:recv(S, 4),
    ok = gen_tcp:send(S, B),
    tcp_echo(S).

tcp_trips(_, 0) -> ok;
tcp_trips(S, N) ->
    ok = gen_tcp:send(S, <<N:32>>),
    {ok, <<N:32>>} = gen_tcp:recv(S, 4, 5000),
    tcp_trips(S, N - 1).
