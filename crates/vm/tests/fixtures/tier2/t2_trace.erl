%% Trace patterns, call counting, call time, return_trace and breakpoints set and cleared
%% while loops run through the traced functions. The traced functions are the loops themselves
%% (spin/2, work/2, body/1), in shapes the install rule admits, so every pattern lands on a
%% function whose region is installed and running; add/2 stays baseline for the exception trace.
-module(t2_trace).
-export([call_count/0, call_time/0, return_trace/0, call_trace/0, toggle/0, toggle_return_trace/0]).

%% Loops that report their own results, started before the pattern is set.
loop(N, Acc) ->
    receive
        {From, probe} -> From ! {self(), alive}, loop(N, Acc);
        stop -> N >= 0 andalso Acc =:= N
    after 0 ->
        [5, 4, 3, 2, 1] = body(5),
        loop(spin(1000, N), spin(1000, Acc))
    end.

spin(0, A) -> A;
spin(K, A) -> spin(K - 1, A + 1).

work(0, Acc) -> Acc;
work(N, Acc) -> work(N - 1, Acc + N).

add(A, B) -> A + B.

body(0) -> [];
body(N) -> [N | body(N - 1)].

start() -> spawn_monitor(fun() -> exit({result, loop(0, 0)}) end).

probe({P, _}) ->
    P ! {self(), probe},
    receive {P, alive} -> alive after 5000 -> no_reply end.

finish({P, Mon}) ->
    P ! stop,
    receive {'DOWN', Mon, process, P, R} -> R after 5000 -> still_alive end.

call_count() ->
    L = start(),
    alive = probe(L),
    1 = erlang:trace_pattern({?MODULE, work, 2}, true, [local, call_count]),
    R1 = work(100000, 0),
    C1 = erlang:trace_info({?MODULE, work, 2}, call_count),
    1 = erlang:trace_pattern({?MODULE, work, 2}, pause, [local, call_count]),
    R2 = work(1000, 0),
    C2 = erlang:trace_info({?MODULE, work, 2}, call_count),
    1 = erlang:trace_pattern({?MODULE, work, 2}, restart, [local, call_count]),
    R3 = work(77, 0),
    C3 = erlang:trace_info({?MODULE, work, 2}, call_count),
    1 = erlang:trace_pattern({?MODULE, spin, 2}, true, [local, call_count]),
    Steps = counted({?MODULE, spin, 2}),
    alive = probe(L),
    1 = erlang:trace_pattern({?MODULE, spin, 2}, false, [local, call_count]),
    1 = erlang:trace_pattern({?MODULE, work, 2}, false, [local, call_count]),
    R4 = work(10, 0),
    C4 = erlang:trace_info({?MODULE, work, 2}, call_count),
    {R1, C1, R2, C2, R3, C3, Steps > 0, R4, C4, finish(L)}.

%% Waits until the running loop has called the counted function.
counted(MFA) ->
    case erlang:trace_info(MFA, call_count) of
        {call_count, 0} -> erlang:yield(), counted(MFA);
        {call_count, C} -> C
    end.

call_time() ->
    1 = erlang:trace_pattern({?MODULE, work, 2}, true, [local, call_time]),
    Self = self(),
    {P, Mon} = spawn_monitor(fun() ->
        receive go -> ok end,
        Self ! {self(), work(50000, 0)},
        receive stop -> ok end
    end),
    1 = erlang:trace(P, true, [call]),
    P ! go,
    R = receive {P, V} -> V end,
    {call_time, Times} = erlang:trace_info({?MODULE, work, 2}, call_time),
    %% Time is not comparable; the process and its call count are.
    Counts = [{Pid =:= P, Count, is_integer(S), is_integer(Us)} || {Pid, Count, S, Us} <- Times],
    P ! stop,
    receive {'DOWN', Mon, process, P, normal} -> ok end,
    1 = erlang:trace_pattern({?MODULE, work, 2}, false, [local, call_time]),
    {R, Counts, erlang:trace_info({?MODULE, work, 2}, call_time)}.

%% The messages of one traced process, collected after trace_delivered.
traced(Fun, Specs) ->
    Self = self(),
    Tracer = spawn(fun() -> collect([]) end),
    {P, Mon} = spawn_monitor(fun() ->
        receive go -> ok end,
        Self ! {self(), Fun()}
    end),
    1 = erlang:trace(P, true, [call, return_to, {tracer, Tracer}]),
    _ = [erlang:trace_pattern(MFA, MS, [local]) || {MFA, MS} <- Specs],
    P ! go,
    R = receive {P, V} -> V end,
    receive {'DOWN', Mon, process, P, normal} -> ok end,
    Ref = erlang:trace_delivered(P),
    receive {trace_delivered, P, Ref} -> ok end,
    _ = [erlang:trace_pattern(MFA, false, [local]) || {MFA, _} <- Specs],
    Tracer ! {self(), fetch},
    Msgs = receive {Tracer, M} -> M end,
    {R, [norm(Msg, P) || Msg <- Msgs]}.

norm(Msg, P) ->
    list_to_tuple([case E of P -> traced_pid; _ -> E end || E <- tuple_to_list(Msg)]).

collect(Acc) ->
    receive
        {From, fetch} -> From ! {self(), lists:reverse(Acc)};
        Msg -> collect([Msg | Acc])
    end.

return_trace() ->
    MS = [{'_', [], [{return_trace}]}],
    {traced(fun() -> work(20, 0) end, [{{?MODULE, work, 2}, MS}]),
     traced(fun() -> body(30) end, [{{?MODULE, body, 1}, MS}]),
     traced(fun() -> spin(10, 0) end, [{{?MODULE, spin, 2}, true}]),
     traced(fun() -> {spin(10, 0), body(3)} end, [{{?MODULE, spin, 2}, true},
                                                   {{?MODULE, body, 1}, MS}]),
     traced(fun() -> try add(a, 1) catch error:E -> E end end,
            [{{?MODULE, add, 2}, [{'_', [], [{exception_trace}]}]}])}.

call_trace() ->
    MS = [{[3, '_'], [], [{message, {{'$$'}}}]}, {['_', '_'], [{'>', 1, 0}], []}],
    {traced(fun() -> work(10, 0) end, [{{?MODULE, work, 2}, MS}]),
     traced(fun() -> lists:foldl(fun erlang:'+'/2, 0, lists:seq(1, 10)) end,
            [{{lists, foldl_1, 3}, true}, {{erlang, '+', 2}, true}])}.

%% Patterns set and cleared over and over while four processes run through the functions.
toggle() ->
    Loops = [start() || _ <- lists:seq(1, 4)],
    Kinds = [[local], [local, call_count], [local, call_time], [global]],
    Toggled = [begin
                   Fun = lists:nth(1 + I rem 2, [{?MODULE, spin, 2}, {?MODULE, work, 2}]),
                   Flags = lists:nth(1 + I rem length(Kinds), Kinds),
                   On = erlang:trace_pattern(Fun, true, Flags),
                   alive = probe(lists:nth(1 + I rem 4, Loops)),
                   Off = erlang:trace_pattern(Fun, false, Flags),
                   {On, Off, work(100, 0)}
               end || I <- lists:seq(1, 32)],
    {lists:usort(Toggled), [probe(L) || L <- Loops], [finish(L) || L <- Loops]}.

%% return_trace set and cleared under a traced process that keeps calling body/1. The
%% number of messages depends on timing; their shapes, and that none comes after the pattern
%% is off, do not.
toggle_return_trace() ->
    Self = self(),
    Tracer = spawn(fun() -> relay(Self) end),
    {P, Mon} = L = start(),
    1 = erlang:trace(P, true, [call, {tracer, Tracer}]),
    Rounds = [round_trip(Tracer, P) || _ <- lists:seq(1, 8)],
    {lists:usort(Rounds), probe(L), finish({P, Mon})}.

round_trip(Tracer, P) ->
    1 = erlang:trace_pattern({?MODULE, body, 1}, [{'_', [], [{return_trace}]}], [local]),
    Seen = shapes(P, 200, []),
    1 = erlang:trace_pattern({?MODULE, body, 1}, false, [local]),
    Ref = erlang:trace_delivered(P),
    receive {trace_delivered, P, Ref} -> ok end,
    Tracer ! {flush, self()},
    _ = drain(0),
    probe({P, none}),
    Tracer ! {flush, self()},
    %% Nothing more after the pattern is off and the loop has run again.
    {Seen, drain(0)}.

relay(Parent) ->
    receive
        {flush, From} -> From ! flushed;
        Msg -> Parent ! Msg
    end,
    relay(Parent).

shapes(_, 0, Acc) -> lists:usort(Acc);
shapes(P, N, Acc) ->
    receive
        {trace, P, call, {M, F, [A]}} when is_integer(A) ->
            shapes(P, N - 1, [{call, M, F} | Acc]);
        {trace, P, return_from, MFA, V} when is_list(V) ->
            shapes(P, N - 1, [{return_from, MFA} | Acc])
    after 5000 ->
        {missing, N, lists:usort(Acc)}
    end.

drain(N) ->
    receive
        flushed -> N;
        {trace, _, _, _} -> drain(N + 1);
        {trace, _, _, _, _} -> drain(N + 1)
    after 5000 -> no_flush
    end.
