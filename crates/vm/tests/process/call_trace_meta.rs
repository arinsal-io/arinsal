//! Meta call tracing, call_time/call_memory/call_count patterns and `trace_info` of local
//! breakpoints behave like erts (differential against the reference `erl`).

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;

const SOURCE: &str = r#"
-module(call_trace_meta_diff).
-export([meta_calls/0, meta_info/0, call_time_info/0, timem_all_snapshot/0, bif_local/0, on_load_info/0,
         call_memory_info/0, timestamps/0, set_on_link_ordering/0, set_on_first_link_sessions/0,
         trace_info_killed/0]).
-export([tik_foo/0, breakpoint_payload_lifecycle/0]).
-export([outer/1, inner/1]).

outer(X) -> inner(X) + 1.
inner(X) -> X * 2.

rep(S, S) -> self;
rep(S, T) when is_tuple(T) -> list_to_tuple([rep(S, E) || E <- tuple_to_list(T)]);
rep(S, [H | T]) -> [rep(S, H) | rep(S, T)];
rep(_, T) -> T.

collect(Acc) ->
    receive M -> collect([M | Acc]) after 200 -> lists:reverse(Acc) end.

strip(T) ->
    L = tuple_to_list(T),
    L1 = case hd(L) of trace_ts -> lists:droplast(L); trace -> L end,
    list_to_tuple(tl(tl(L1))).

meta_calls() ->
    Self = self(),
    Worker = spawn_link(fun() -> receive go -> outer(3), Self ! done end end),
    1 = erlang:trace_pattern({call_trace_meta_diff, outer, 1}, [{'_', [], [{return_trace}]}],
                             [{meta, Self}]),
    1 = erlang:trace_pattern({call_trace_meta_diff, inner, 1}, true, [{meta, Self}]),
    Worker ! go,
    Result = [strip(M) || M <- collect([]), M =/= done],
    erlang:trace_pattern({call_trace_meta_diff, '_', '_'}, false, [meta]),
    Result.

meta_info() ->
    Self = self(),
    Ms = [{'_', [], [{return_trace}]}],
    erlang:trace_pattern({call_trace_meta_diff, outer, 1}, Ms, [{meta, Self}]),
    R = {erlang:trace_info({call_trace_meta_diff, outer, 1}, meta),
         erlang:trace_info({call_trace_meta_diff, outer, 1}, meta_match_spec),
         erlang:trace_info({call_trace_meta_diff, outer, 1}, traced),
         erlang:trace_info({call_trace_meta_diff, inner, 1}, meta),
         erlang:trace_info({call_trace_meta_diff, inner, 1}, call_time),
         element(2, lists:keyfind(meta, 1,
                  element(2, erlang:trace_info({call_trace_meta_diff, outer, 1}, all))))},
    erlang:trace_pattern({call_trace_meta_diff, '_', '_'}, false, [meta]),
    rep(Self, R).

call_time_info() ->
    Self = self(),
    erlang:trace_pattern({call_trace_meta_diff, outer, 1}, true, [call_time]),
    erlang:trace_pattern({call_trace_meta_diff, inner, 1}, true, [call_time, call_count]),
    1 = erlang:trace(Self, true, [call]),
    outer(1), outer(2), inner(3),
    erlang:trace(Self, false, [call]),
    {call_time, TimeOuter} = erlang:trace_info({call_trace_meta_diff, outer, 1}, call_time),
    {call_time, TimeInner} = erlang:trace_info({call_trace_meta_diff, inner, 1}, call_time),
    Counts = {erlang:trace_info({call_trace_meta_diff, inner, 1}, call_count),
              erlang:trace_info({call_trace_meta_diff, outer, 1}, call_count)},
    erlang:trace_pattern({call_trace_meta_diff, '_', '_'}, pause, [call_time]),
    outer(1),
    {call_time, Paused} = erlang:trace_info({call_trace_meta_diff, outer, 1}, call_time),
    erlang:trace_pattern({call_trace_meta_diff, '_', '_'}, false, [call_time, call_count]),
    rep(Self,
        {[{P, C, is_integer(S), is_integer(U)} || {P, C, S, U} <- TimeOuter] =:=
             [{Self, 2, true, true}],
         [{P, C} || {P, C, _, _} <- TimeInner],
         Counts,
         [{P, C} || {P, C, _, _} <- Paused],
         erlang:trace_info({call_trace_meta_diff, outer, 1}, call_time)}).

call_memory_info() ->
    Self = self(),
    erlang:trace_pattern({call_trace_meta_diff, inner, 1}, true, [call_memory]),
    1 = erlang:trace(Self, true, [call]),
    inner(1),
    erlang:trace(Self, false, [call]),
    R = case erlang:trace_info({call_trace_meta_diff, inner, 1}, call_memory) of
            {call_memory, [{Self, 1, W}]} when is_integer(W) -> ok;
            Other -> Other
        end,
    erlang:trace_pattern({call_trace_meta_diff, '_', '_'}, false, [call_memory]),
    {R, erlang:trace_info({call_trace_meta_diff, inner, 1}, call_memory)}.

timem_all_snapshot() ->
    Worker = spawn_link(fun() -> receive go -> timem_busy_loop() end end),
    1 = erlang:trace_pattern({call_trace_meta_diff, inner, 1}, true,
                             [call_time, call_memory]),
    1 = erlang:trace(Worker, true, [call]),
    Worker ! go,
    timer:sleep(10),
    {all, Info} = erlang:trace_info({call_trace_meta_diff, inner, 1}, all),
    {value, {call_time, Time}} = lists:keysearch(call_time, 1, Info),
    {value, {call_memory, Memory}} = lists:keysearch(call_memory, 1, Info),
    TimeCounts = lists:sort([{Pid, Count} || {Pid, Count, _, _} <- Time]),
    MemoryCounts = lists:sort([{Pid, Count} || {Pid, Count, _} <- Memory]),
    erlang:trace(Worker, false, [call]),
    Worker ! stop,
    erlang:trace_pattern({call_trace_meta_diff, inner, 1}, false,
                         [call_time, call_memory]),
    TimeCounts =:= MemoryCounts.

timem_busy_loop() ->
    receive stop -> ok
    after 0 -> inner(1), timem_busy_loop()
    end.

breakpoint_payload_lifecycle() ->
    Self = self(),
    Other = spawn_link(fun() -> receive stop -> ok end end),
    MFA = {call_trace_meta_diff, inner, 1},
    1 = erlang:trace_pattern(MFA, true, [call_count, call_time, call_memory, {meta, Self}]),
    1 = erlang:trace_pattern(MFA, true, [{meta, Other}]),
    {meta, Other} = erlang:trace_info(MFA, meta),
    1 = erlang:trace_pattern(MFA, false, [meta]),
    {meta, false} = erlang:trace_info(MFA, meta),
    1 = erlang:trace(Self, true, [call]),
    2 = inner(1),
    {call_time, [{Self, 1, _, _}]} = erlang:trace_info(MFA, call_time),
    {call_memory, [{Self, 1, _}]} = erlang:trace_info(MFA, call_memory),
    1 = erlang:trace_pattern(MFA, pause, [call_count, call_time, call_memory]),
    4 = inner(2),
    {call_count, 1} = erlang:trace_info(MFA, call_count),
    {call_time, [{Self, 1, _, _}]} = erlang:trace_info(MFA, call_time),
    {call_memory, [{Self, 1, _}]} = erlang:trace_info(MFA, call_memory),
    1 = erlang:trace_pattern(MFA, restart, [call_count, call_time, call_memory]),
    6 = inner(3),
    {call_count, 1} = erlang:trace_info(MFA, call_count),
    {call_memory, [{Self, 1, _}]} = erlang:trace_info(MFA, call_memory),
    {call_time, [{Self, 1, _, _}]} = erlang:trace_info(MFA, call_time),
    1 = erlang:trace_pattern(MFA, false, [call_count, call_time, call_memory]),
    Other ! stop,
    [erlang:trace_info(MFA, K) || K <- [call_count, call_time, call_memory, meta]].

bif_local() ->
    Self = self(),
    Tracer = spawn_link(fun() -> relay(Self) end),
    erlang:trace_pattern({erlang, phash2, 2}, [{'_', [], [{return_trace}]}], [local]),
    1 = erlang:trace(Self, true, [call, return_to, {tracer, Tracer}]),
    erlang:phash2(a, 100),
    erlang:trace(Self, false, [call, return_to]),
    erlang:trace_pattern({erlang, phash2, 2}, false, [local]),
    [strip(M) || {ts, M} <- collect([])].

timestamps() ->
    Self = self(),
    Tracer = spawn_link(fun() -> relay(Self) end),
    erlang:trace_pattern({call_trace_meta_diff, inner, 1}, true, [local]),
    Flags = [[timestamp], [monotonic_timestamp], [strict_monotonic_timestamp],
             [timestamp, strict_monotonic_timestamp, monotonic_timestamp]],
    Shapes = [begin
                  1 = erlang:trace(Self, true, [call, {tracer, Tracer} | F]),
                  inner(1),
                  erlang:trace(Self, false, [call | F]),
                  receive {ts, {trace_ts, _, call, _, Ts}} -> shape(Ts) after 1000 -> none end
              end || F <- Flags],
    erlang:trace_pattern({call_trace_meta_diff, '_', '_'}, false, [local]),
    Shapes.

relay(To) -> receive M -> To ! {ts, M}, relay(To) end.

shape({A, B, C}) when is_integer(A), is_integer(B), is_integer(C) -> now_tuple;
shape({A, B}) when is_integer(A), is_integer(B) -> strict_pair;
shape(T) when is_integer(T) -> monotonic.

on_load_info() ->
    Self = self(),
    0 = erlang:trace_pattern(on_load, true, [call_time, call_memory]),
    A = erlang:trace_info(on_load, all),
    0 = erlang:trace_pattern(on_load, [{'_', [], []}], [local, {meta, Self}]),
    B = erlang:trace_info(on_load, all),
    {call_time, CallTime} = erlang:trace_info(on_load, call_time),
    erlang:trace_pattern(on_load, false, [local, meta, call_time, call_memory]),
    C = erlang:trace_info(on_load, traced),
    rep(Self, {A, B, CallTime, C}).

set_on_link_ordering() ->
    Parent = self(),
    Tracer = spawn_link(fun() -> trace_relay(Parent) end),
    Session = trace:session_create(link_order, Tracer, []),
    1 = trace:process(Session, Parent, true, [procs, set_on_link]),
    Child = spawn(fun() -> receive stop -> ok end end),
    true = link(Child),
    Disabled = trace:process(Session, Child, false, [procs, set_on_link]),
    %% `getting_linked` waits for the child to run, which the quiet window of `collect/1`
    %% does not bound. A missing event still fails the comparison.
    Linked = receive {trace, Child, getting_linked, Parent} = L -> [L] after 3000 -> [] end,
    Events = lists:sort([link_event(Parent, Child, Event) || Event <- Linked ++ collect([])]),
    unlink(Child),
    exit(Child, kill),
    true = trace:session_destroy(Session),
    {Disabled, Events}.

trace_relay(Parent) ->
    receive Event -> Parent ! Event, trace_relay(Parent) end.

set_on_first_link_sessions() ->
    Parent = self(),
    Tracer = spawn(fun() -> trace_relay(Parent) end),
    First = trace:session_create(first_link, Tracer, []),
    Every = trace:session_create(every_link, Tracer, []),
    1 = trace:process(First, Parent, true, [procs, set_on_first_link]),
    1 = trace:process(Every, Parent, true, [procs, set_on_link]),
    C1 = spawn(fun() -> receive stop -> ok end end),
    C2 = spawn(fun() -> receive stop -> ok end end),
    M = monitor(process, C1),
    true = link(C1),
    true = link(C2),
    Flags = [trace:info(S, P, flags) || S <- [First, Every], P <- [Parent, C1, C2]],
    true = demonitor(M, [flush]),
    true = trace:session_destroy(First),
    true = trace:session_destroy(Every),
    C1 ! stop,
    C2 ! stop,
    exit(Tracer, kill),
    Flags.

link_event(Parent, Child, {trace, Parent, link, Child}) -> parent_link;
link_event(Parent, Child, {trace, Child, getting_linked, Parent}) -> child_linked;
link_event(_, _, _) -> unexpected.
%% Port of erts/emulator/test/trace_call_time_SUITE.erl (trace_info_killed), OTP-29.1.1:
%% the caller of trace_info is killed while it waits between the finisher's barriers.
trace_info_killed() ->
    [tik_run(Type) || Type <- [call_time, call_memory]].

tik_foo() -> ok.

tik_run(Type) ->
    Tester = self(),
    MFA = {call_trace_meta_diff, tik_foo, 0},
    1 = erlang:trace_pattern(MFA, true, [local, Type]),
    {Victim, MRef} = spawn_opt(fun() ->
                                       Tester ! {self(), ready},
                                       receive go1 -> ok end,
                                       call_trace_meta_diff:tik_foo(),
                                       receive go2 -> ok end,
                                       erlang:trace_info(MFA, Type),
                                       never_reached
                               end, [monitor]),
    receive {Victim, ready} -> ok end,
    1 = erlang:trace(Victim, true, [call]),
    Bifs = [{erlang, trace_info, 2}, {erts_internal, trace_info, 3}],
    [1 = erlang:trace_pattern(B, true, [local]) || B <- Bifs],
    Victim ! go1,
    receive {trace, Victim, call, {call_trace_meta_diff, tik_foo, []}} -> ok end,
    Victim ! go2,
    receive {trace, Victim, call, {_, trace_info, _}} -> ok end,
    exit(Victim, abort),
    receive {'DOWN', MRef, process, Victim, abort} -> ok end,
    {Type, Info} = erlang:trace_info(MFA, Type),
    [1 = erlang:trace_pattern(B, false, [local]) || B <- Bifs],
    1 = erlang:trace_pattern(MFA, false, [Type]),
    {Type, [{P =:= Victim, element(2, E)} || {P, _, _} = E <- Info]}.
"#;

fn run(reference: &RefErl, function: &str) -> (CallResult, OwnedTerm) {
    let beam = reference
        .compile_named("call_trace_meta_diff", SOURCE, &[])
        .expect("compile fixture");
    reference
        .load("call_trace_meta_diff", &beam)
        .expect("load reference");
    let expected = reference.call("call_trace_meta_diff", function, &[]);
    let actual = {
        let mut vm = crate::common::node();
        crate::common::load_fresh(&mut vm, &beam);
        vm.eval_scheduled("call_trace_meta_diff", function, &[], 1)
            .unwrap_or_else(|error| panic!("{function}: {error}"))
            .term
    };
    (expected, actual)
}

fn check(function: &str) {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping call_trace_meta test");
        return;
    };
    let (expected, actual) = run(&reference, function);
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual), "{function}");
}

#[test]
fn meta_trace_reports_calls_and_returns() {
    check("meta_calls");
}

#[test]
fn meta_trace_info() {
    check("meta_info");
}

#[test]
fn call_time_and_call_count_info() {
    check("call_time_info");
}

#[test]
fn call_memory_info() {
    check("call_memory_info");
}

#[test]
fn active_call_time_and_memory_share_one_snapshot() {
    check("timem_all_snapshot");
}

#[test]
fn breakpoint_payload_replacement_restart_and_clear() {
    check("breakpoint_payload_lifecycle");
}

#[test]
fn local_bif_trace_with_return_to() {
    check("bif_local");
}

#[test]
fn timestamp_flag_priority() {
    check("timestamps");
}

#[test]
fn on_load_pattern_flags() {
    check("on_load_info");
}

#[test]
fn set_on_link_trace_state_precedes_the_link_signal() {
    check("set_on_link_ordering");
}

#[test]
fn trace_first_link_with_a_pending_monitor_and_multiple_sessions() {
    check("set_on_first_link_sessions");
}

#[test]
fn trace_info_caller_killed_between_barriers() {
    check("trace_info_killed");
}
