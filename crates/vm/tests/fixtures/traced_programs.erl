%% Random programs under call trace for `traced_programs.rs`: what a traced process does, as it can
%% be seen from outside.
-module(traced_programs).
-export([run/2, modes/0]).

%% `Module:main(N)` in each mode of tracing: the hash of its value, its reductions, minor
%% collections, heap size and the peak of it, the number and the hash of its trace events, and
%% what the counters of its functions say. The stacks that a match specification asks for are apart
%% from the events: erl has entries too many in them if trace frames are on the stack, as in
%% `stacktrace` and not in `stacktrace_alone` (`traced_programs.rs`).
run(Module, N) ->
    {module, Module} = code:ensure_loaded(Module),
    [{Name, run(Module, N, Flags, Sessions)}
     || {Name, Flags, Sessions} <- modes(), N < 1000 orelse lists:member(Name, long())].

%% The modes for programs of many time slices.
long() -> [none, local, return_trace_to, meta_return, counters].

%% `{Name, TraceFlags, [[{MatchSpec, PatternFlags}]]}`, one list of patterns for each session.
modes() ->
    Local = fun(Body) -> [[{[{'_', [], Body}], [local]}]] end,
    [{none, [], []},
     {local, [call], [[{true, [local]}]]},
     {arity, [call, arity], [[{true, [local]}]]},
     {global, [call], [[{true, [global]}]]},
     {return_to, [call, return_to], [[{true, [local]}]]},
     {return_trace, [call], Local([{return_trace}])},
     {return_trace_to, [call, return_to], Local([{return_trace}])},
     {exception_trace, [call], Local([{exception_trace}])},
     {exception_trace_to, [call, return_to], Local([{exception_trace}])},
     {caller, [call], Local([{return_trace}, {message, {caller}}])},
     {caller_line, [call, return_to], Local([{message, {caller_line}}])},
     {stacktrace, [call], Local([{exception_trace}, {message, {current_stacktrace, 3}}])},
     {stacktrace_alone, [call], Local([{message, {current_stacktrace, 3}}])},
     {message_args, [call], Local([{message, {{'$_', [{'self'}, '$_'], #{a => '$_'}}}}])},
     {message_false, [call, return_to], Local([{return_trace}, {message, false}])},
     {no_match, [call], [[{[{['_', '$1', '_'], [{is_tuple, '$1'}], [{return_trace}]}], [local]}]]},
     {silent, [call, return_to],
      [[{[{['$1' | '_'], [{'=:=', {'rem', '$1', 5}, 0}], [{silent, true}, {return_trace}]},
          {['$1' | '_'], [{'=:=', {'rem', '$1', 5}, 2}], [{silent, false}, {exception_trace}]},
          {'_', [], [{return_trace}]}], [local]}]]},
     {trace_off, [call, return_to],
      [[{[{['$1' | '_'], [{'=:=', {'rem', '$1', 7}, 3}], [{trace, [return_to, arity], []}]},
          {['$1' | '_'], [{'=:=', {'rem', '$1', 7}, 1}], [{trace, [], [return_to, arity]}]}],
         [local]}]]},
     {meta, [], [[{true, [meta]}]]},
     {meta_return, [], [[{[{'_', [], [{return_trace}, {message, {caller}}]}], [meta]}]]},
     {meta_local, [call, return_to],
      [[{[{'_', [], [{exception_trace}]}], [meta]}, {[{'_', [], [{return_trace}]}], [local]}]]},
     {call_count, [], [[{true, [call_count]}]]},
     {call_time, [call], [[{true, [call_time]}]]},
     {call_memory, [call], [[{true, [call_memory]}]]},
     {counters, [call, return_to],
      [[{true, [call_count, call_time, call_memory]}, {[{'_', [], [{return_trace}]}], [local]}]]},
     {sessions, [call, return_to],
      [[{true, [local]}], [{[{'_', [], [{exception_trace}, {message, {caller}}]}], [local]}],
       [{true, [call_memory]}]]},
     {sessions_meta, [call],
      [[{[{'_', [], [{return_trace}]}], [meta]}], [{true, [global]}],
       [{[{'_', [], [{return_trace}]}], [local]}]]}].

run(Module, N, Flags, Patterns) ->
    Me = self(),
    {Pid, Ref} = spawn_monitor(fun() -> traced(Me, Module, N) end),
    receive {Pid, ready} -> ok end,
    Sessions = [{trace:session_create(traced_programs, Me, []), P} || P <- Patterns],
    [begin
         [trace:function(S, {Module, '_', '_'}, Spec, How) || {Spec, How} <- P],
         Flags =:= [] orelse trace:process(S, Pid, true, Flags)
     end || {S, P} <- Sessions],
    Pid ! go,
    Result = receive {'DOWN', Ref, process, Pid, R} -> R end,
    [receive {trace_delivered, Pid, D} -> ok end || {S, _} <- Sessions, D <- [trace:delivered(S, Pid)]],
    Counters = [counters(S, Module) || {S, _} <- Sessions],
    [trace:session_destroy(S) || {S, _} <- Sessions],
    {Events, Stacks} = lists:mapfoldr(fun stack/2, [], events(Pid)),
    {Result, length(Events), erlang:phash2(Events), Counters, Stacks}.

stack({call, MFA, Stack}, Stacks) when is_list(Stack) ->
    {{call, MFA, stack}, [[erlang:phash2(Entry) || Entry <- Stack] | Stacks]};
stack(Event, Stacks) -> {Event, Stacks}.

%% The program starts with a new time slice: how a process waits for `go` costs reductions of its
%% own (docs/runtime/direct-signals.md).
traced(Parent, Module, N) ->
    Parent ! {self(), ready},
    receive go -> ok end,
    erlang:yield(),
    {reductions, R0} = process_info(self(), reductions),
    Value = try Module:main(N) catch Class:Reason -> {Class, Reason} end,
    [{reductions, R1}, {garbage_collection, GC}, {total_heap_size, Heap}] =
        process_info(self(), [reductions, garbage_collection, total_heap_size]),
    exit({erlang:phash2(Value), R1 - R0, proplists:get_value(minor_gcs, GC), Heap}).

counters(S, Module) ->
    [{F, A, count(trace:info(S, {Module, F, A}, call_count)),
      [{C, W} || {call_memory, [{_, C, W}]} <- [trace:info(S, {Module, F, A}, call_memory)]],
      [C || {call_time, [{_, C, _, _}]} <- [trace:info(S, {Module, F, A}, call_time)]]}
     || {F, A} <- lists:sort(Module:module_info(functions))].

count({call_count, Count}) -> Count.

%% The events in their order, without the process and the time of meta trace.
events(Pid) ->
    receive
        {trace, Pid, What, X} -> [{What, X} | events(Pid)];
        {trace, Pid, What, X, Y} -> [{What, X, nopid(Y, Pid)} | events(Pid)];
        {trace_ts, Pid, What, X, _} -> [{ts, What, X} | events(Pid)];
        {trace_ts, Pid, What, X, Y, _} -> [{ts, What, X, nopid(Y, Pid)} | events(Pid)]
    after 0 -> []
    end.

nopid({A, [Pid, B], C}, Pid) -> {A, [self, B], C};
nopid(Term, _) -> Term.
