//! Call tracing of exports with global breakpoints, of trapping BIFs and the session form of
//! `system_monitor` behave like erts (differential against the reference `erl`).

use arinsal_difftest::child::{ChildExt as _, CommandExt as _, ReapedChild};
use arinsal_difftest::{CallResult, RefErl, ScratchDir};
use arinsal_etf::OwnedTerm;
use rustix::process::{Pid, Signal, kill_process_group};
use similar_asserts::assert_eq;
use std::fs::{self, File};
use std::io;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

const SOURCE: &str = r#"
-module(trace_compat_diff).
-compile(nowarn_unused_function).
-export([global_return/0, global_tail_call/0, global_session_local_return/0,
         trapped_bif_return/0, trapped_bif_exception/0, system_monitor_session/0,
         system_monitor_old_api/0, system_monitor_dispatch_owner/0,
         port_tracer_gone/0, seq_token_counters/0,
         call_match_self/0, seq_receive_states/0, call_match_set_seq_token/0,
         alias_reply_once/0, alias_reply_once_two_senders/0, big_call_message_tracer/0, new_tracing_dies_with_tracer/0,
         nocatch_stack_with_trace_frames/0, bif_session_global_destroyed/0,
         link_events_in_signal_order/0, native_badmatch_location/0,
         scheduler_trace_events/0, schedule_in_drops_tracer/0, send_receive_order/0]).
-export([d1/1, d2/1, id/1]).
-export([k/1, f/1, g/1, w/1]).
-export([global_export_frames/0, traced_export/1]).
-export([trace_control_yields/0]).
-export([receive_trace_pending/0, local_breakpoint_chain/0]).
-export([receive_trace_preserves_seq_token/0]).
-export([send_match_enable_receive/0]).
-export([spawn_trace_mfa/0, spawn_trace_child/2, trace_match_hashmap/0]).

spawn_trace_mfa() ->
    Parent = self(),
    Tracer = spawn(fun() -> spawn_trace_forward(Parent) end),
    Session = trace:session_create(spawn_trace_mfa, Tracer, []),
    1 = trace:process(Session, Parent, true, [procs, set_on_spawn]),
    Child = spawn(trace_compat_diff, spawn_trace_child, [Parent, {nested, [a,b]}]),
    Spawn = spawn_trace_mfa_event(Parent, spawn, Child, Parent),
    Spawned = spawn_trace_mfa_event(Child, spawned, Parent, Parent),
    true = trace:session_destroy(Session),
    Child ! stop,
    Tracer ! stop,
    [Spawn, Spawned].

spawn_trace_forward(Parent) ->
    receive
        stop -> ok;
        Event -> Parent ! Event, spawn_trace_forward(Parent)
    end.

spawn_trace_mfa_event(Tracee, What, Other, Parent) ->
    receive
        {trace, Tracee, What, Other, {M,F,[Parent,Arg]}} -> {M,F,Arg}
    after 2000 ->
        {missing, What}
    end.

spawn_trace_child(Parent, Arg) ->
    receive stop -> {Parent, Arg} end.

trace_match_hashmap() ->
    Elements = lists:seq(1, 33),
    Body = maps:from_list([{{element,N,'$1'},N} || N <- Elements]),
    Spec = [{['$1'],[{is_tuple,'$1'}],[{message,Body}]}],
    % The internal atom indices affect HAMT order. Rank the duplicate case in that order.
    Keys = [Key || {Key,_} <- maps:to_list(Body)],
    Ranked = maps:from_list(lists:zip(Keys, Elements)),
    DuplicateSpec = [{['$1'],[{is_tuple,'$1'}],[{message,Ranked}]}],
    [erlang:match_spec_test([list_to_tuple(Elements)],Spec,trace),
     erlang:match_spec_test([erlang:make_tuple(33,key)],DuplicateSpec,trace),
     erlang:match_spec_test([no_match],Spec,trace)].

k(X) -> [X].
f(X) -> g(X).
g(X) -> [X].
w(L) -> L ++ [a].

trace_control_yields() ->
    erts_debug:set_internal_state(available_internal_state, true),
    Self = self(),
    S = trace:session_create(r9_yield, Self, []),
    MFA = {trace_compat_diff, k, 1},
    [
        contended(fun() -> erlang:trace(self(), true, [call]) end),
        contended(fun() -> trace:process(S, self(), true, [procs]) end),
        contended(fun() -> erlang:trace_pattern(MFA, true, [call_count]) end),
        contended(fun() -> trace:function(S, MFA, true, [call_count]) end),
        contended(fun() -> erlang:trace_info(MFA, call_count) end),
        contended(fun() -> trace:info(S, MFA, call_count) end),
        contended(fun() -> trace:session_destroy(S) end),
        trace:session_destroy(S)
    ].

contended(Fun) ->
    Parent = self(),
    Job = spawn_link(fun() ->
        receive go -> Parent ! {self(), Fun()} end
    end),
    true = erts_debug:set_internal_state(code_mod_permission, true),
    Job ! go,
    try wait_for_trace_yield(Job, 1000)
    after true = erts_debug:set_internal_state(code_mod_permission, false)
    end,
    receive {Job, Result} -> Result after 5000 -> error(trace_bif_did_not_resume) end.

wait_for_trace_yield(_, 0) -> error(trace_bif_did_not_suspend);
wait_for_trace_yield(Job, Remaining) ->
    case process_info(Job, status) of
        {status, suspended} -> ok;
        _ -> receive after 1 -> wait_for_trace_yield(Job, Remaining - 1) end
    end.

%% The final case clause raises at its own line even when its return PC shares an offset with the
%% following line marker.
native_badmatch_location() ->
    try deep_4({'=', [a, b]})
    catch error:{badmatch, _}:Stack ->
        [{trace_compat_diff, deep_4, 1, Location} | _] = Stack,
        Location
    end.

id(Value) -> Value.

deep_4(CR) ->
    case trace_compat_diff:id(CR) of
        {exit, [Reason]} -> erlang:exit(Reason);
        {throw, [Reason]} -> erlang:throw(Reason);
        {error, [Reason, Arglist]} -> erlang:error(Reason, Arglist);
        {error, [Reason]} -> erlang:error(Reason);
        {id, [Reason]} -> Reason;
        {reverse, [A, B]} -> lists:reverse(A, B);
        {append, [A, B]} -> A ++ B;
        {apply, [Fun, Args]} -> erlang:apply(Fun, Args);
        {apply, [M, F, Args]} -> erlang:apply(M, F, Args);
        {deep_5, [A, B]} -> trace_compat_diff:deep_5(A, B);
        {deep_5, [A]} -> trace_compat_diff:deep_5(A);
        {'=', [A, B]} -> A = B
    end.

deep_5(A) when is_integer(A) -> A.
deep_5(A, B) -> {A, B}.

collect(Acc) ->
    receive M -> collect([M | Acc]) after 300 -> lists:reverse(Acc) end.

%% Trace messages of `Worker` without its pid.
messages(Worker) ->
    [list_to_tuple([trace | tl(tl(tuple_to_list(M)))]) || M <- collect([]),
                                                        element(2, M) =:= Worker].

traced(Fun, Flags) ->
    Self = self(),
    Worker = spawn_link(fun() -> receive go -> Self ! {done, catch Fun()} end end),
    erlang:trace(Worker, true, Flags),
    {Worker, fun() -> Worker ! go, receive {done, R} -> R end end}.

run_traced(Fun, Flags) ->
    {Worker, Go} = traced(Fun, Flags),
    R = Go(),
    {R, messages(Worker)}.

off(Kind) ->
    erlang:trace_pattern({trace_compat_diff, '_', '_'}, false, [Kind]),
    erlang:trace_pattern({erlang, '++', 2}, false, [Kind]).

global_return() ->
    Ms = [{'_', [], [{return_trace}]}],
    1 = erlang:trace_pattern({trace_compat_diff, k, 1}, Ms, [global]),
    R = run_traced(fun() -> k(1) end, [call]),
    R2 = run_traced(fun() -> trace_compat_diff:k(1) end, [call, return_to]),
    off(global),
    {R, R2}.

traced_export(return) -> returned;
traced_export(raise) -> erlang:error(export_error).

global_export_frames() ->
    MFA = {trace_compat_diff, traced_export, 1},
    1 = erlang:trace_pattern(MFA, [{'_', [], [{exception_trace}]}], [global]),
    {Worker, Go} = traced(fun() ->
        R = trace_compat_diff:traced_export(return),
        E = try trace_compat_diff:traced_export(raise) catch error:Reason -> Reason end,
        {R, E}
    end, [call]),
    Result = Go(),
    Events = [list_to_tuple([trace | Payload]) ||
                 Message <- collect([]), is_tuple(Message),
                 [trace, Pid | Payload] <- [tuple_to_list(Message)], Pid =:= Worker],
    1 = erlang:trace_pattern(MFA, false, [global]),
    [{trace, call, {trace_compat_diff, traced_export, [return]}},
     {trace, return_from, MFA, returned},
     {trace, call, {trace_compat_diff, traced_export, [raise]}},
     {trace, exception_from, MFA, {error, export_error}}] = Events,
    {Result, Events}.

%% An export with a global breakpoint that tail calls a local function.
global_tail_call() ->
    Ms = [{'_', [], [{return_trace}]}],
    1 = erlang:trace_pattern({trace_compat_diff, f, 1}, Ms, [global]),
    R = run_traced(fun() -> trace_compat_diff:f(1) end, [call, return_to]),
    off(global),
    R.

%% A session breakpoint on an export beside a legacy local return_trace on its callee.
global_session_local_return() ->
    Tracer = spawn_link(fun() -> receive stop -> ok end end),
    S = trace:session_create(compat, Tracer, []),
    1 = trace:function(S, {trace_compat_diff, f, 1}, true, [global]),
    Ms = [{'_', [], [{return_trace}]}],
    1 = erlang:trace_pattern({trace_compat_diff, g, 1}, Ms, [local]),
    R = run_traced(fun() -> trace_compat_diff:f(1) end, [call]),
    off(local),
    trace:session_destroy(S),
    R.

%% erlang:'++'/2 traps for long lists; its return and exception belong to the last slice.
trapped_bif_return() ->
    Ms = [{'_', [], [{exception_trace}]}],
    1 = erlang:trace_pattern({erlang, '++', 2}, Ms, [local]),
    1 = erlang:trace_pattern({trace_compat_diff, w, 1}, Ms, [local]),
    L = lists:seq(1, 200000),
    {R, Msgs} = run_traced(fun() -> w(L) end, [call, return_to]),
    off(local),
    {length(R), [shorten(M) || M <- Msgs]}.

trapped_bif_exception() ->
    Ms = [{'_', [], [{exception_trace}]}],
    1 = erlang:trace_pattern({erlang, '++', 2}, Ms, [local]),
    1 = erlang:trace_pattern({trace_compat_diff, w, 1}, Ms, [local]),
    L = lists:seq(1, 199999) ++ 200000,
    {R, Msgs} = run_traced(fun() -> w(L) end, [call, return_to]),
    off(local),
    {element(1, R), [shorten(M) || M <- Msgs]}.

shorten({trace, call, {M, F, Args}}) -> {trace, call, {M, F, length(Args)}};
shorten({trace, return_from, MFA, V}) when is_list(V) -> {trace, return_from, MFA, length(V)};
shorten(M) -> M.

system_monitor_session() ->
    S = trace:session_create(sysmon, undefined, []),
    Me = self(),
    A = erts_internal:system_monitor(S),
    B = erts_internal:system_monitor(S, Me, [{long_gc, 500}]),
    C = erts_internal:system_monitor(S),
    D = erts_internal:system_monitor(S, Me, [{long_schedule, 500}, busy_port]),
    E = erts_internal:system_monitor(S),
    F = erts_internal:system_monitor(S, Me, [{long_message_queue, {10, 20}}]),
    G = erts_internal:system_monitor(S),
    H = catch erts_internal:system_monitor(S, Me, [{long_message_queue, {20, 10}}]),
    I = erts_internal:system_monitor(S, undefined, []),
    J = erts_internal:system_monitor(S),
    trace:session_destroy(S),
    rep(Me, {A, B, C, D, E, F, G, element(1, element(2, H)), I, J}).

system_monitor_old_api() ->
    Me = self(),
    Old = erlang:system_monitor(),
    A = erlang:system_monitor(Me, [{large_heap, 0}, {long_gc, 0}, busy_dist_port]),
    B = erlang:system_monitor(),
    C = catch erlang:system_monitor(Me, [{long_message_queue, disabled}]),
    D = catch erlang:system_monitor(Me, [{long_gc, a}]),
    E = erlang:system_monitor(undefined),
    F = erlang:system_monitor(),
    case Old of
        undefined -> ok;
        {OldPid, OldOpts} -> erlang:system_monitor(OldPid, OldOpts)
    end,
    rep(Me, {Old, A, B, element(1, C), element(1, D), E, F}).

system_monitor_dispatch_owner() ->
    {Receiver, Monitor} = spawn_monitor(fun() -> receive stop -> ok end end),
    Low = trace:session_create(sysmon_low, Receiver, []),
    High = trace:session_create(sysmon_high, Receiver, []),
    ok = trace:system(Low, large_heap, 16384),
    ok = trace:system(High, large_heap, 1000000000),
    Receiver ! stop,
    receive {'DOWN', Monitor, process, Receiver, normal} -> ok end,
    Before = {trace:info(Low, system, all), trace:info(High, system, all)},
    Values = lists:seq(1, 50000),
    true = erlang:garbage_collect(),
    50000 = length(Values),
    Ref = erlang:trace_delivered(all),
    receive {trace_delivered, all, Ref} -> ok end,
    After = {trace:info(Low, system, all), trace:info(High, system, all)},
    trace:session_destroy(Low),
    trace:session_destroy(High),
    {Before, After}.

%% The tracer of a port is gone once its process exits, whatever the exit order.
port_tracer_gone() ->
    Tracer = spawn(fun() -> receive stop -> ok end end),
    Ref = erlang:monitor(process, Tracer),
    P1 = open_port({spawn, "cat"}, [binary]),
    _ = erlang:trace(new_ports, true, ['receive', {tracer, Tracer}]),
    P2 = open_port({spawn, "cat"}, [binary]),
    Before = {erlang:trace_info(P1, tracer), erlang:trace_info(P1, flags),
              erlang:trace_info(P2, flags)},
    Tracer ! stop,
    receive {'DOWN', Ref, process, Tracer, normal} -> ok end,
    After = {erlang:trace_info(P1, tracer), erlang:trace_info(P2, tracer),
             erlang:trace_info(P2, flags)},
    port_close(P1),
    port_close(P2),
    erlang:trace(new_ports, false, [all]),
    {Before, After}.

relay(To) -> receive M -> To ! {ts, M}, relay(To) end.

%% The serial counters of a process survive unsetting its token.
seq_token_counters() ->
    Self = self(),
    seq_trace:reset_trace(),
    A = seq_trace:get_token(),
    B = seq_trace:set_token(label, {my_label, 1}),
    C = seq_trace:set_token(send, true),
    D = seq_trace:set_token(serial, {3, 5}),
    E = seq_trace:get_token(),
    F = seq_trace:set_token([]),
    G = seq_trace:set_token(label, 17),
    H = seq_trace:get_token(),
    I = catch seq_trace:set_token(bogus, true),
    seq_trace:reset_trace(),
    J = seq_trace:get_token(),
    rep(Self, {A, B, C, D, E, F, G, H, element(1, I), J}).

%% A tokenless process message clears the receiver's token; a port message leaves it.
seq_receive_states() ->
    Me = self(),
    seq_trace:reset_trace(),
    seq_trace:set_token(label, 5),
    spawn(fun() -> seq_trace:set_token([]), Me ! plain end),
    receive plain -> ok end,
    A = seq_trace:get_token(label),
    seq_trace:set_token(label, 6),
    P = open_port({spawn, "cat"}, [binary]),
    P ! {Me, {command, <<"x">>}},
    receive {P, {data, _}} -> ok end,
    B = seq_trace:get_token(label),
    port_close(P),
    seq_trace:reset_trace(),
    {A, B}.

%% `{set_seq_token, Item, Value}` in a trace match specification edits the tracee's token.
call_match_set_seq_token() ->
    Ms = [{'_', [], [{set_seq_token, label, 17}, {message, {get_seq_token}}]}],
    1 = erlang:trace_pattern({trace_compat_diff, k, 1}, Ms, [local]),
    {R, Msgs} = run_traced(fun() -> k(1), seq_trace:get_token(label) end, [call]),
    off(local),
    {R, [setelement(4, element(4, M), pid) || M <- Msgs, tuple_size(M) =:= 4]}.

%% A `reply` alias is dead after the first message through it.
alias_reply_once() ->
    Me = self(),
    R = spawn(fun() ->
                      A = alias([reply]),
                      Me ! {alias, A},
                      receive M1 -> Me ! {got, M1} end,
                      receive M2 -> Me ! {got, M2} end
              end),
    A = receive {alias, X} -> X end,
    A ! one,
    A ! two,
    R ! three,
    collect([]).

%% Two processes send through a `reply` alias before its owner receives anything: only the
%% first message gets through, whatever else arrives in the same batch.
alias_reply_once_two_senders() ->
    Me = self(),
    R = spawn(fun() ->
                      A = alias([reply]),
                      Me ! {alias, A},
                      receive go -> ok end,
                      receive M1 -> Me ! {got, M1} end,
                      receive M2 -> Me ! {got, M2} end
              end),
    A = receive {alias, X} -> X end,
    Second = spawn(fun() -> receive first_sent -> A ! two, Me ! second_sent end end),
    spawn(fun() -> A ! one, Second ! first_sent end),
    receive second_sent -> ok end,
    R ! go,
    R ! three,
    collect([]).

%% `{self}` in a trace match specification is the tracee.
call_match_self() ->
    Ms = [{'_', [], [{message, {{{self}, {get_seq_token}, {const, x}}}}]}],
    1 = erlang:trace_pattern({trace_compat_diff, k, 1}, Ms, [local]),
    {R, Msgs} = run_traced(fun() -> k(1) end, [call]),
    off(local),
    {R, [{element(2, M), {is_pid(P), T, X}} || M <- Msgs, tuple_size(M) =:= 4,
                                              {P, T, X} <- [element(4, M)]]}.

%% The tracer prints a large call message while the tracee unwinds through a traced BIF; the
%% tracer's collection goes to a dirty scheduler, so the traced call keeps its arguments live.
big_call_message_tracer() ->
    Me = self(),
    Fd = spawn_link(fun io_device/0),
    Imp = lists:foldl(fun(X, Acc) -> [X | Acc] end, 5, lists:seq(1, 200000)),
    erlang:trace_pattern({lists, reverse, 2}, [{'_', [], [{exception_trace}]}], [local]),
    P = spawn(fun() ->
                      receive go -> ok end,
                      _ = (catch lists:reverse(Imp, [])),
                      Me ! done
              end),
    erlang:trace(P, true, [call, return_to, {tracer, Me}]),
    P ! go,
    R = big_loop(Fd, []),
    erlang:trace_pattern({lists, reverse, 2}, false, [local]),
    unlink(Fd),
    exit(Fd, kill),
    R.

io_device() ->
    receive {io_request, From, Ref, _} -> From ! {io_reply, Ref, ok}, io_device() end.

big_loop(Fd, Acc) ->
    receive
        done -> lists:reverse(Acc);
        M ->
            [io:format(Fd, "~w ~w~n", [element(3, M), N]) || N <- lists:seq(1, 50)],
            big_loop(Fd, [element(3, M) | Acc])
    end.

d1(X) -> trace_compat_diff:d2(X).
d2(X) -> erlang:throw(X).

%% Trace frames are not frames of the exit reason's stack trace.
nocatch_stack_with_trace_frames() ->
    Ms = [{'_', [], [{exception_trace}]}],
    erlang:trace_pattern({trace_compat_diff, d1, 1}, Ms, [global]),
    erlang:trace_pattern({trace_compat_diff, d2, 1}, Ms, [global]),
    Go = make_ref(),
    P = spawn(fun() -> receive Go -> trace_compat_diff:d1(42) end end),
    erlang:trace(P, true, [call, return_to, procs, {tracer, self()}]),
    P ! Go,
    R = nocatch_exit(P),
    erlang:trace_pattern({trace_compat_diff, d1, 1}, false, [global]),
    erlang:trace_pattern({trace_compat_diff, d2, 1}, false, [global]),
    R.

nocatch_exit(P) ->
    receive
        {trace, P, exit, Reason} -> Reason;
        _ -> nocatch_exit(P)
    after 2000 -> timeout
    end.

%% A BIF traced locally by one session stays traced when another session's global trace of it
%% is destroyed.
bif_session_global_destroyed() ->
    Me = self(),
    Relay = fun F() -> receive M -> Me ! {relayed, self(), M} end, F() end,
    T2 = spawn_link(Relay),
    S2 = trace:session_create(two, T2, []),
    trace:function(S2, {erlang, phash2, 1}, true, [global]),
    trace:process(S2, self(), true, [call]),
    T3 = spawn_link(Relay),
    S3 = trace:session_create(three, T3, []),
    trace:function(S3, {erlang, phash2, 1}, true, [local]),
    trace:process(S3, self(), true, [call]),
    erlang:phash2("a"),
    A = bif_drain(),
    trace:session_destroy(S2),
    erlang:phash2("b"),
    B = bif_drain(),
    trace:session_destroy(S3),
    erlang:phash2("c"),
    C = bif_drain(),
    {length(A), length(B), length(C)}.

bif_drain() -> receive M -> [M | bif_drain()] after 100 -> [] end.

%% getting_linked and getting_unlinked are reported in order with the traced messages.
link_events_in_signal_order() ->
    Receiver = spawn(fun F() -> receive stop -> ok; _ -> F() end end),
    process_flag(trap_exit, true),
    1 = erlang:trace(Receiver, true, ['receive', procs, timestamp]),
    [begin
         if N rem 2 == 0 -> link(Receiver); true -> unlink(Receiver) end,
         Receiver ! N
     end || N <- lists:seq(20, 1, -1)],
    Receiver ! stop,
    Ref = erlang:monitor(process, Receiver),
    receive {'DOWN', Ref, _, _, _} -> ok end,
    T = erlang:trace_delivered(Receiver),
    receive {trace_delivered, _, T} -> ok end,
    [case M of
         {trace_ts, _, 'receive', Msg, _} -> {'receive', Msg};
         {trace_ts, _, Event, _, _} -> Event
     end || M <- collect([]), element(3, M) =/= exit].

scheduler_trace_events() ->
    Parent = self(),
    {Pid, Mon} = spawn_monitor(fun() ->
        Tab = ets:new(exit_trace, []),
        [ets:insert(Tab, {N, N}) || N <- lists:seq(1, 100000)],
        1 = erlang:trace(self(), true, [running_procs, exiting, {tracer, Parent}]),
        erlang:yield()
    end),
    receive {'DOWN', Mon, process, Pid, normal} -> ok end,
    Ref = erlang:trace_delivered(Pid),
    receive {trace_delivered, Pid, Ref} -> ok end,
    Events = [{Tag, Mfa} || {trace, P, Tag, Mfa} <- collect([]), P =:= Pid],
    Runnings = [{Tag, Mfa} || {Tag, Mfa} <- Events, Tag =:= in orelse Tag =:= out],
    ExitEvents = [{Tag, Mfa} || {Tag, Mfa} <- Events, Tag =/= in, Tag =/= out],
    {lists:any(fun({in, {_, _, _}}) -> true; (_) -> false end, Runnings),
     lists:any(fun({out, {_, _, _}}) -> true; (_) -> false end, Runnings),
     lists:member({in_exiting, 0}, ExitEvents),
     lists:member({out_exiting, 0}, ExitEvents),
     lists:last(ExitEvents)}.

schedule_in_drops_tracer() ->
    {Tracer, Mon} = spawn_monitor(fun() -> receive stop -> ok end end),
    Dead = trace:session_create(dead, Tracer, []),
    Live = trace:session_create(live, self(), []),
    1 = trace:process(Dead, self(), true, [call]),
    1 = trace:process(Live, self(), true, [procs]),
    Tracer ! stop,
    receive {'DOWN', Mon, process, Tracer, normal} -> ok end,
    erlang:yield(),
    Sessions = [Name || {Name, _} <- trace:session_info(self())],
    trace:session_destroy(Dead),
    trace:session_destroy(Live),
    lists:sort(Sessions).

send_receive_order() ->
    {Dead, Ref} = spawn_monitor(fun() -> ok end),
    receive {'DOWN', Ref, process, Dead, normal} -> ok end,
    Parent = self(),
    {Pid, Mon} = spawn_monitor(fun() ->
        1 = erlang:trace(self(), true, [send, 'receive', {tracer, Parent}]),
        self() ! first,
        receive first -> ok end,
        Dead ! second,
        self() ! third,
        receive third -> ok end
    end),
    receive {'DOWN', Mon, process, Pid, normal} -> ok end,
    Barrier = erlang:trace_delivered(Pid),
    receive {trace_delivered, Pid, Barrier} -> ok end,
    [{element(3, M), element(4, M)} || M <- collect([]), element(2, M) =:= Pid].

send_match_enable_receive() ->
    Parent = self(),
    Session = trace:session_create(send_match, Parent, []),
    1 = erlang:trace_pattern(send, [{['_', legacy], [], [{enable_trace, 'receive'}]}], []),
    1 = trace:send(Session, [{['$1', session], [], [{enable_trace, '$1', 'receive'},
                                                  {message, false}]}], []),
    1 = trace:recv(Session, [{['_', '_', session], [], [{message, from_session}]}], []),
    {Legacy, LegacyMon} = spawn_monitor(fun() ->
        1 = erlang:trace(self(), true, [send, {tracer, Parent}]),
        self() ! legacy,
        receive legacy -> ok end
    end),
    receive {'DOWN', LegacyMon, process, Legacy, normal} -> ok end,
    {Receiver, ReceiveMon} = spawn_monitor(fun() -> receive session -> ok end end),
    {Sender, SendMon} = spawn_monitor(fun() ->
        1 = trace:process(Session, self(), true, [send]),
        Receiver ! session
    end),
    receive {'DOWN', SendMon, process, Sender, normal} -> ok end,
    receive {'DOWN', ReceiveMon, process, Receiver, normal} -> ok end,
    Barrier = erlang:trace_delivered(all),
    receive {trace_delivered, all, Barrier} -> ok end,
    true = trace:session_destroy(Session),
    Events = collect([]),
    {[{element(3, M), element(4, M)} || M <- Events, element(2, M) =:= Legacy],
     [{Msg, Extra} || {trace, Pid, 'receive', Msg, Extra} <- Events, Pid =:= Receiver],
     [element(3, M) || M <- Events, element(2, M) =:= Sender]}.

receive_trace_pending() ->
    [receive_trace_pending(Selector) || Selector <- [pid, existing]].

receive_trace_pending(Selector) ->
    Parent = self(),
    S = trace:session_create(receive_pending, Parent, []),
    {Pid, Mon} = spawn_monitor(fun() ->
        Parent ! {self(), ready},
        receive pending -> ok end
    end),
    receive {Pid, ready} -> ok end,
    true = erlang:suspend_process(Pid),
    Pid ! pending,
    Tracee = case Selector of pid -> Pid; existing -> existing end,
    true = trace:process(S, Tracee, true, ['receive']) > 0,
    true = erlang:resume_process(Pid),
    receive {'DOWN', Mon, process, Pid, normal} -> ok end,
    Ref = erlang:trace_delivered(Pid),
    receive {trace_delivered, Pid, Ref} -> ok end,
    true = trace:session_destroy(S),
    [Msg || {trace, From, 'receive', Msg} <- collect([]), From =:= Pid].

receive_trace_preserves_seq_token() ->
    Parent = self(),
    Child = spawn(fun() -> receive ping -> receive stop -> ok end end end),
    1 = erlang:trace(Child, true, ['receive', {tracer, Parent}]),
    seq_trace:set_token(label, retained),
    Child ! ping,
    Result = receive
        {trace, Child, 'receive', ping} -> seq_trace:get_token(label)
    after 5000 -> timed_out
    end,
    Child ! stop,
    Result.

local_breakpoint_chain() ->
    First = trace:session_create(first_counter, self(), []),
    Second = trace:session_create(second_counter, self(), []),
    MFA = {trace_compat_diff, k, 1},
    1 = trace:function(First, MFA, true, [call_count]),
    1 = trace:function(Second, MFA, true, [call_count]),
    [first] = k(first),
    A = trace:info(First, MFA, call_count),
    B = trace:info(Second, MFA, call_count),
    true = trace:session_destroy(Second),
    [second] = k(second),
    C = trace:info(First, MFA, call_count),
    1 = trace:function(First, MFA, false, [call_count]),
    D = trace:info(First, MFA, call_count),
    true = trace:session_destroy(First),
    {A, B, C, D}.

%% Tracing of new processes ends when its tracer exits.
new_tracing_dies_with_tracer() ->
    Tracer = spawn(fun() -> receive stop -> ok end end),
    0 = erlang:trace(new, true, [send, {tracer, Tracer}]),
    A = {erlang:trace_info(new, flags), erlang:trace_info(new, tracer)},
    Ref = erlang:monitor(process, Tracer),
    exit(Tracer, done),
    receive {'DOWN', Ref, _, _, _} -> ok end,
    B = {erlang:trace_info(new, flags), erlang:trace_info(new, tracer)},
    rep(Tracer, {A, B}).

rep(S, S) -> self;
rep(S, T) when is_tuple(T) -> list_to_tuple([rep(S, E) || E <- tuple_to_list(T)]);
rep(S, [H | T]) -> [rep(S, H) | rep(S, T)];
rep(_, T) -> T.
"#;

fn run(reference: &RefErl, function: &str) -> (CallResult, OwnedTerm) {
    let beam = reference
        .compile_named("trace_compat_diff", SOURCE, &[])
        .expect("compile fixture");
    reference
        .load("trace_compat_diff", &beam)
        .expect("load reference");
    let expected = reference.call("trace_compat_diff", function, &[]);
    let actual = {
        let mut vm = crate::common::node();
        crate::common::load_fresh(&mut vm, &beam);
        vm.eval_scheduled("trace_compat_diff", function, &[], 1)
            .unwrap_or_else(|error| panic!("{function}: {error}"))
            .term
    };
    (expected, actual)
}

fn check(function: &str) {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping trace_compat test");
        return;
    };
    let (expected, actual) = run(&reference, function);
    assert_eq!(expected, CallResult::Ok(actual), "{function}");
}

#[test]
fn trace_control_bifs_resume_after_code_permission_handoff() {
    check("trace_control_yields");
}

struct TraceChild {
    child: ReapedChild,
    finished: bool,
}

impl Drop for TraceChild {
    fn drop(&mut self) {
        if !self.finished {
            let pid = self.child.id();
            let group = Pid::from_raw(pid as i32).expect("child process group");
            if let Err(error) = kill_process_group(group, Signal::KILL) {
                eprintln!("signal trace process group {pid}: {error}");
            }
            if let Err(error) = self.child.wait_polled() {
                eprintln!("reap trace process {pid}: {error}");
            }
        }
    }
}

fn trace_command_output(command: &mut Command, scratch: &Path) -> io::Result<Output> {
    let stdout = scratch.join("stdout");
    let stderr = scratch.join("stderr");
    // Files let the runtime write freely while the reaper waits for its exit status.
    let mut group = TraceChild {
        child: command
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(File::create(&stdout)?)
            .stderr(File::create(&stderr)?)
            .spawn_reaped()?,
        finished: false,
    };
    let status = group.child.wait_timeout_polled(Duration::from_secs(60))?;
    group.finished = status.is_some();
    drop(group);
    let stdout = fs::read(stdout)?;
    let stderr = fs::read(stderr)?;
    let status = status.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "{command:?} timed out after 60s\n{}{}",
                String::from_utf8_lossy(&stdout),
                String::from_utf8_lossy(&stderr),
            ),
        )
    })?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

#[test]
fn trace_self_toggle_and_flush_finish_under_send_contention() {
    let otp = arinsal_difftest::reference::otp_root().expect("OTP 29.1.1 is required");
    let code = ScratchDir::new("arinsal-trace-toggle-flush");
    let vm_crate = Path::new(env!("CARGO_MANIFEST_DIR"));
    let compiler = trace_command_output(
        Command::new(otp.join("bin/erlc"))
            .arg("-o")
            .arg(code.path())
            .arg(vm_crate.join("tests/fixtures/trace_toggle_flush.erl")),
        code.path(),
    )
    .expect("run erlc");
    assert!(compiler.status.success(), "{compiler:?}");

    let arinsal = vm_crate.join("../../target/release/arinsal");
    assert!(arinsal.is_file(), "build target/release/arinsal first");
    let run_fixture = |runtime: &Path| {
        let output = trace_command_output(
            Command::new("bash")
                .args(["-c", "ulimit -c 0 && ulimit -v 8388608 && exec \"$@\"", "trace-toggle-flush"])
                .arg(runtime)
                .args(["+S", "6:6", "-noshell", "-noinput", "-pa"])
                .arg(code.path())
                .args([
                    "-eval",
                    "{ok, Count} = trace_toggle_flush:run(), io:format(\"trace_toggle_flush_ok ~B~n\", [Count]), halt().",
                ])
                .env("ARINSAL_OTP_ROOT", &otp),
            code.path(),
        )
        .unwrap_or_else(|error| panic!("{}: {error}", runtime.display()));
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        eprintln!("{}\n{stdout}{stderr}", runtime.display());
        assert!(
            output.status.success(),
            "{} exited {}",
            runtime.display(),
            output.status,
        );
        stdout
            .lines()
            .find_map(|line| line.strip_prefix("trace_toggle_flush_ok "))
            .unwrap_or_else(|| panic!("{} did not report a message count", runtime.display()))
            .to_owned()
    };
    let expected = run_fixture(&otp.join("bin/erl"));
    assert_eq!(expected, "4096000");
    assert_eq!(run_fixture(&arinsal), expected);
}

#[test]
fn global_return_trace_returns_to_the_caller() {
    check("global_return");
}

#[test]
fn global_export_trace_frames_report_the_export_mfa() {
    check("global_export_frames");
}

#[test]
fn global_breakpoint_tail_call_keeps_trace_frames() {
    check("global_tail_call");
}

#[test]
fn session_global_with_legacy_local_return_trace() {
    check("global_session_local_return");
}

#[test]
fn trapped_bif_reports_return_from() {
    check("trapped_bif_return");
}

#[test]
fn trapped_bif_reports_exception_from() {
    check("trapped_bif_exception");
}

#[test]
fn session_system_monitor_returns_the_old_state() {
    check("system_monitor_session");
}

#[test]
fn system_monitor_dispatch_clears_only_the_emitting_session() {
    check("system_monitor_dispatch_owner");
}

#[test]
fn dead_port_tracer_is_dropped_by_trace_info() {
    check("port_tracer_gone");
}

#[test]
fn seq_trace_counters_survive_unset_token() {
    check("seq_token_counters");
}

#[test]
fn match_spec_self_is_the_tracee() {
    check("call_match_self");
}

#[test]
fn trace_spawn_mfa_is_emitted_for_parent_and_child() {
    check("spawn_trace_mfa");
}

#[test]
fn trace_match_spec_builds_a_hashmap_and_compacts_duplicate_keys() {
    check("trace_match_hashmap");
}

#[test]
fn seq_trace_receive_states() {
    check("seq_receive_states");
}

#[test]
fn match_spec_sets_the_seq_token() {
    check("call_match_set_seq_token");
}

#[test]
fn reply_alias_dies_with_its_first_message() {
    check("alias_reply_once");
}

#[test]
fn reply_alias_drops_the_second_of_two_senders_in_one_batch() {
    check("alias_reply_once_two_senders");
}

#[test]
fn big_call_message_survives_a_dirty_collection_of_the_tracer() {
    check("big_call_message_tracer");
}

#[test]
fn new_process_tracing_is_cleared_when_the_tracer_exits() {
    check("new_tracing_dies_with_tracer");
}

#[test]
fn trace_frames_are_not_stack_trace_frames() {
    check("nocatch_stack_with_trace_frames");
}

#[test]
fn bif_stays_traced_when_only_the_global_session_is_destroyed() {
    check("bif_session_global_destroyed");
}

#[test]
fn link_events_follow_message_order() {
    check("link_events_in_signal_order");
}

#[test]
fn running_procs_reports_mfa_and_exit_trace_events() {
    check("scheduler_trace_events");
}

#[test]
fn schedule_in_drops_a_dead_call_only_tracer() {
    check("schedule_in_drops_tracer");
}

#[test]
fn trace_send_precedes_receive_and_classifies_missing_destination() {
    check("send_receive_order");
}

#[test]
fn trace_send_match_enables_receive_in_its_session() {
    check("send_match_enable_receive");
}

#[test]
fn trace_receive_can_be_enabled_with_a_pending_message() {
    check("receive_trace_pending");
}

#[test]
fn trace_local_breakpoint_chain_survives_removal_of_its_head() {
    check("local_breakpoint_chain");
}

#[test]
fn trace_receive_event_preserves_the_receivers_seq_trace_token() {
    check("receive_trace_preserves_seq_token");
}

#[test]
fn native_badmatch_location_uses_the_failing_case_clause_line() {
    check("native_badmatch_location");
}

#[test]
fn legacy_system_monitor_replaces_the_state() {
    check("system_monitor_old_api");
}
