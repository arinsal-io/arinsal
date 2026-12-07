-module(trace_terms).
-export([run/1, f/1]).
-export([seq_terms/0, spawn_events/0, spawn_serial/0, match_actions/0, ms_source/0,
         profile_args/0, profile_port/0, delivered/0, cpu_timestamp/0,
         session_info/0, flag_lists/0]).

%% Each scenario runs in a fresh process, so its seq_trace counters start at zero.
run(Scenario) ->
    {Pid, Mon} = spawn_monitor(fun() -> exit({ok, trace_terms:Scenario()}) end),
    receive
        {'DOWN', Mon, process, Pid, {ok, Result}} -> Result;
        {'DOWN', Mon, process, Pid, Reason} -> {crashed, Reason}
    after 20000 -> timeout
    end.

f(X) -> X.

collector() ->
    Parent = self(),
    spawn(fun() -> collect(Parent, []) end).

collect(Parent, Acc) ->
    receive
        done -> Parent ! {events, lists:reverse(Acc)};
        Event -> collect(Parent, [Event | Acc])
    end.

%% A tracer module's messages are only known to be in the tracer's queue once
%% trace_delivered answers: `done` alone can overtake them.
events(Collector) ->
    Ref = erlang:trace_delivered(all),
    receive {trace_delivered, all, Ref} -> ok end,
    Collector ! done,
    receive {events, Events} -> Events end.

%% The tracer gets the label, the message and the receiver themselves, whatever their type.
seq_terms() ->
    Self = self(),
    Tracer = collector(),
    seq_trace:set_system_tracer(Tracer),
    Bin = binary:copy(<<7>>, 100),
    Label = {label, Bin, 1 bsl 70},
    Msg = {fun lists:map/2, fun(X) -> {X, Bin} end, 1 bsl 80, Bin, make_ref(),
           #{k => [1.5, Self]}, ets:new(t, [])},
    seq_trace:set_token(label, Label),
    seq_trace:set_token(send, true),
    seq_trace:set_token('receive', true),
    seq_trace:set_token(print, true),
    Self ! Msg,
    receive Msg -> ok end,
    ok = seq_trace:print(Label, Msg),
    ok = seq_trace:print(Msg),
    seq_trace:set_token([]),
    Events = events(Tracer),
    seq_trace:set_system_tracer(false),
    [{L =:= Label, Type, Serial, From =:= Self, To =:= Self orelse To, Info =:= Msg}
     || {seq_trace, L, {Type, Serial, From, To, Info}} <- Events].

%% The simulated spawn_request and spawn_reply messages.
spawn_events() ->
    Self = self(),
    Tracer = collector(),
    seq_trace:set_system_tracer(Tracer),
    seq_trace:set_token(label, 3),
    seq_trace:set_token(send, true),
    seq_trace:set_token('receive', true),
    A = spawn(fun() -> receive stop -> ok end end),
    B = spawn_link(fun() -> receive stop -> ok end end),
    R = spawn_request(erlang, apply, [fun() -> receive stop -> ok end end, []],
                      [{reply_tag, my_tag}]),
    C = receive {my_tag, R, ok, Pid} -> Pid end,
    seq_trace:set_token([]),
    Events = events(Tracer),
    seq_trace:set_system_tracer(false),
    unlink(B),
    [exit(P, kill) || P <- [A, B, C]],
    Norm = fun({spawn_request, Ref, From, GL, {M, F, N}, Opts, Tag, Args}) ->
                   {spawn_request, is_reference(Ref), From =:= Self,
                    GL =:= group_leader(), {M, F, N}, Opts, Tag, length(Args)};
              ({Tag, Ref, ok, P}) -> {Tag, is_reference(Ref), is_pid(P)};
              (Other) -> {other, Other}
           end,
    [{Type, Serial, From =:= Self, To =:= Self, Norm(Info)}
     || {seq_trace, 3, {Type, Serial, From, To, Info}} <- Events].

%% After a synchronous spawn the parent's counters hold the tagged serial word.
spawn_serial() ->
    seq_trace:set_token(send, true),
    _ = spawn(fun() -> ok end),
    {serial, AfterSpawn} = seq_trace:get_token(serial),
    self() ! x,
    {serial, AfterSend} = seq_trace:get_token(serial),
    receive x -> ok end,
    seq_trace:set_token([]),
    {AfterSpawn, AfterSend}.

%% `get_proc` and `erts_trace_flags` of the trace actions of a match specification.
match_actions() ->
    Self = self(),
    Tracer = collector(),
    register(trace_terms_self, Self),
    S = trace:session_create(trace_terms, Tracer, []),
    1 = trace:process(S, Self, true, [call]),
    Bodies = [{trace, self, [], [procs]},
              {trace, {self}, [], [procs]},
              {trace, trace_terms_self, [], [procs]},
              {trace, no_such_name, [], [procs]},
              {trace, [], procs},
              {trace, all, []},
              {trace, [], [procs]},
              {trace, [procs], []},
              {trace, [], [procs, cpu_timestamp]},
              {trace, [], [bogus]},
              {trace, [], [procs | x]},
              {trace, [], [{const, {tracer, Self}}]},
              {enable_trace, self, procs},
              {enable_trace, trace_terms_self, procs},
              {disable_trace, {self}, procs},
              {enable_trace, bogus}],
    Results =
        [begin
             1 = trace:function(S, {trace_terms, f, 1},
                                [{'_', [], [{message, Body}]}], [local]),
             trace_terms:f(1),
             trace:function(S, {trace_terms, f, 1}, false, [local]),
             ok
         end || Body <- Bodies],
    true = trace:session_destroy(S),
    unregister(trace_terms_self),
    Calls = [case E of
                 {trace, Self, call, _} -> ok;
                 {trace, Self, call, _, Extra} -> Extra
             end || E <- events(Tracer), element(3, E) =:= call],
    {length(Results), Calls}.

%% trace_info copies the specification the program keeps.
ms_source() ->
    Big = binary:copy(<<1>>, 200),
    MS = [{['$1'], [{is_integer, '$1'}],
           [{message, {const, {Big, 1 bsl 70, #{a => b}, 1.5}}}]}],
    SendMS = [{['_', Big], [], []}],
    RecvMS = [{['_', '_', {Big, 1 bsl 90}], [], []}],
    S = trace:session_create(trace_terms_ms, self(), []),
    MFA = {trace_terms, f, 1},
    1 = trace:function(S, MFA, MS, [local]),
    0 = trace:function(S, on_load, MS, [local]),
    1 = trace:send(S, SendMS, []),
    1 = trace:recv(S, RecvMS, []),
    erlang:garbage_collect(),
    Local = {trace:info(S, MFA, match_spec) =:= {match_spec, MS},
             lists:keyfind(match_spec, 1, element(2, trace:info(S, MFA, all)))
                 =:= {match_spec, MS}},
    1 = trace:function(S, MFA, false, [local]),
    1 = trace:function(S, MFA, MS, [meta]),
    Meta = trace:info(S, MFA, meta_match_spec) =:= {meta_match_spec, MS},
    OnLoad = {trace:info(S, on_load, match_spec) =:= {match_spec, MS},
              trace:info(S, on_load, meta_match_spec),
              lists:keyfind(match_spec, 1, element(2, trace:info(S, on_load, all)))
                  =:= {match_spec, MS}},
    Events = {trace:info(S, send, match_spec) =:= {match_spec, SendMS},
              trace:info(S, 'receive', match_spec) =:= {match_spec, RecvMS}},
    BadFlags = [try trace:send(S, true, F) catch error:E -> E end
                || F <- [[local], [global], x, [x]]],
    true = trace:session_destroy(S),
    {Local, Meta, OnLoad, Events, BadFlags}.

profile_args() ->
    {Dead, Mon} = spawn_monitor(fun() -> ok end),
    receive {'DOWN', Mon, _, _, _} -> ok end,
    Try = fun(P, O) ->
                  try erlang:system_profile(P, O) catch error:E -> E end
          end,
    Self = self(),
    Get = fun() ->
                  case erlang:system_profile() of
                      {Self, Flags} -> {self, Flags};
                      Other -> Other
                  end
          end,
    [Get(),
     Try(Dead, [scheduler]),
     Try(self(), [bogus]),
     Try(self(), foo),
     Try(self(), [exclusive | x]),
     Try(foo, [exclusive]),
     Get(),
     Try(self(), [exclusive]),
     Get(),
     case Try(undefined, []) of {Self, F} -> {self, F} end,
     Get()].

%% A port as profiler gets each message in the external term format.
profile_port() ->
    Port = open_port({spawn, "cat"}, [binary, {packet, 4}]),
    undefined = erlang:system_profile(Port, [runnable_procs, strict_monotonic_timestamp]),
    Worker = spawn(fun() -> receive go -> ok end end),
    Worker ! go,
    Result = receive
                 {Port, {data, Data}} ->
                     case binary_to_term(Data) of
                         {profile, P, State, _Where, {T, U}}
                           when is_pid(P), is_integer(T), is_integer(U) ->
                             {profile, State =:= active orelse State =:= inactive};
                         Other -> Other
                     end
             after 5000 -> timeout
             end,
    _ = erlang:system_profile(undefined, []),
    port_close(Port),
    Result.

delivered() ->
    Self = self(),
    R1 = erlang:trace_delivered(all),
    All = receive {trace_delivered, all, R1} -> ok after 5000 -> timeout end,
    R2 = erlang:trace_delivered(Self),
    One = receive {trace_delivered, Self, R2} -> ok after 5000 -> timeout end,
    <<131, Node/binary>> = term_to_binary(node()),
    <<131, Elsewhere/binary>> = term_to_binary('elsewhere@invalid'),
    ExtPid = binary_to_term(<<131, 88, Node/binary, 99:32, 0:32, 99:32>>),
    Bad = [try erlang:trace_delivered(T) catch error:E -> E end || T <- [ExtPid, foo]],
    OldPort = binary_to_term(<<131, 89, Node/binary, 99:32, 99:32>>),
    Down = erlang:monitor(port, OldPort),
    Old = receive {'DOWN', Down, port, OldPort, Why} -> Why after 5000 -> timeout end,
    FarPort = binary_to_term(<<131, 89, Elsewhere/binary, 99:32, 99:32>>),
    Far = try erlang:monitor(port, FarPort) catch error:E2 -> E2 end,
    {All, One, Bad, Old, Far}.

%% cpu_timestamp is a switch of the whole node that only trace(all, ...) turns: `timestamp`
%% is then the CPU time, whose megaseconds are zero.
cpu_timestamp() ->
    Try = fun(S, H, F) -> try erlang:trace(S, H, F) catch error:E -> E end end,
    Idle = spawn(fun() -> receive stop -> ok end end),
    Bad = [Try(S, true, [cpu_timestamp]) || S <- [Idle, existing, new, processes]],
    BadHow = Try(all, perhaps, [cpu_timestamp]),
    BadOpt = [error_info(Idle, H, F) || {H, F} <- [{true, [bogus]}, {perhaps, [bogus]},
                                                   {true, x}, {perhaps, []}]],
    Action = cpu_timestamp_action(),
    On = Try(all, true, [cpu_timestamp]),
    OnCpu = {send_stamp_is_cpu(), profile_stamp_is_cpu()},
    Kept = {Try(all, false, []), send_stamp_is_cpu()},
    Off = Try(all, false, [cpu_timestamp]),
    OffCpu = {send_stamp_is_cpu(), profile_stamp_is_cpu()},
    exit(Idle, kill),
    {Bad, BadHow, BadOpt, Action, On, OnCpu, Kept, Off, OffCpu}.

%% A bad flag list is reported as `badopt`, before `How` is looked at.
error_info(Tracee, How, Flags) ->
    try erlang:trace(Tracee, How, Flags)
    catch error:badarg:Stack ->
              [{erlang, trace, _, Extra} | _] = Stack,
              lists:keyfind(error_info, 1, Extra)
    end.

send_stamp_is_cpu() ->
    W = spawn(fun() -> receive {go, To} -> To ! gone end end),
    1 = erlang:trace(W, true, [send, timestamp]),
    W ! {go, self()},
    receive {trace_ts, W, send, gone, _, {Mega, _, _}} -> Mega =:= 0
    after 5000 -> timeout
    end.

profile_stamp_is_cpu() ->
    undefined = erlang:system_profile(self(), [runnable_procs, timestamp]),
    W = spawn(fun() -> ok end),
    Result = receive {profile, W, _, _, {Mega, _, _}} -> Mega =:= 0
             after 5000 -> timeout
             end,
    _ = erlang:system_profile(undefined, []),
    Result.

%% A trace action naming cpu_timestamp fails.
cpu_timestamp_action() ->
    Tracer = collector(),
    MS = [{'_', [], [{message, {trace, [], [cpu_timestamp]}}]}],
    1 = erlang:trace_pattern({trace_terms, f, 1}, MS, [local]),
    {W, Mon} = spawn_monitor(fun() -> receive go -> trace_terms:f(1) end end),
    1 = erlang:trace(W, true, [call, {tracer, Tracer}]),
    W ! go,
    receive {'DOWN', Mon, process, W, _} -> ok end,
    Ref = erlang:trace_delivered(W),
    receive {trace_delivered, W, Ref} -> ok end,
    1 = erlang:trace_pattern({trace_terms, f, 1}, false, [local]),
    [{trace, call, MFA, Result} || {trace, _, call, MFA, Result} <- events(Tracer)].

%% The weak refs come in the order erts conses them while it walks the session list, the
%% tracee's refs or the function's breakpoints.
session_info() ->
    [A, B, C] = [trace:session_create(N, self(), []) || N <- [a, b, c]],
    W = spawn(fun() -> receive stop -> ok end end),
    Port = open_port({spawn, "cat"}, []),
    MFA = {trace_terms, f, 1},
    _ = [begin
             1 = trace:process(S, W, true, [send]),
             1 = trace:port(S, Port, true, [send]),
             trace:function(S, MFA, true, [])
         end || S <- [B, C, A]],
    1 = trace:function(B, MFA, true, [local]),
    true = trace:function(C, MFA, [], [meta]) =:= 1,
    _ = trace:process(B, new_processes, true, [send]),
    _ = trace:port(A, new_ports, true, [send]),
    _ = trace:send(C, false, []),
    _ = trace:function(B, on_load, true, [local]),
    Names = fun(What) ->
                    try trace:session_info(What) of
                        List when is_list(List) -> [element(2, R) || R <- List];
                        Other -> Other
                    catch error:E -> E
                    end
            end,
    <<131, Node/binary>> = term_to_binary('elsewhere@invalid'),
    FarPid = binary_to_term(<<131, 88, Node/binary, 99:32, 0:32, 99:32>>),
    Whats = [all, any, send, 'receive', new, new_processes, new_ports, on_load, bogus, W, Port,
             MFA, {trace_terms, nope, 0}, 7, FarPid],
    Result = [Names(What) || What <- Whats],
    _ = [trace:session_destroy(S) || S <- [A, B, C]],
    port_close(Port),
    exit(W, kill),
    Result.

%% A tracee keeps every flag it was given, whatever its kind; only the defaults for new
%% processes and ports are masked.
flag_lists() ->
    T = collector(),
    All = [send, 'receive', set_on_spawn, call, procs, set_on_first_spawn, set_on_link,
           set_on_first_link, running, exiting, garbage_collection, arity, return_to, silent,
           scheduler_id, ports, running_ports, running_procs, timestamp, monotonic_timestamp,
           strict_monotonic_timestamp],
    W = spawn(fun() -> receive stop -> ok end end),
    Port = open_port({spawn, "cat"}, []),
    1 = erlang:trace(W, true, [{tracer, T} | All]),
    1 = erlang:trace(Port, true, [{tracer, T} | All]),
    Single = {erlang:trace_info(W, flags), erlang:trace_info(Port, flags)},
    1 = erlang:trace(W, false, All),
    1 = erlang:trace(Port, false, All),
    _ = erlang:trace(existing, true, [{tracer, T}, ports, running_ports, send]),
    Existing = {erlang:trace_info(W, flags), erlang:trace_info(Port, flags)},
    _ = erlang:trace(existing, false, All),
    _ = erlang:trace(new, true, [{tracer, T} | All]),
    New = {erlang:trace_info(new_processes, flags), erlang:trace_info(new_ports, flags)},
    _ = erlang:trace(new, false, All),
    port_close(Port),
    exit(W, kill),
    {Single, Existing, New}.
