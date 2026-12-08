//! Differential tests for dirty CPU and dirty I/O schedulers (task dirty_sched).

use arinsal_difftest::{CallOptions, CallResult, RefErl};
use arinsal_etf::OwnedTerm;

const SOURCE: &str = r##"
-module(dirty_sched).
-export([run/1]).

err(F) ->
    try F() of
        Value -> {ok, Value}
    catch
        Class:Reason -> {Class, Reason}
    end.

run(0) ->
    {erts_debug:dirty_cpu(scheduler, type),
     erts_debug:dirty_io(scheduler, type),
     erts_debug:dirty(normal, scheduler, type),
     erts_debug:dirty(dirty_cpu, scheduler, type),
     erts_debug:dirty(dirty_io, scheduler, type),
     erlang:apply(erts_debug, dirty_cpu, [scheduler, type]),
     erlang:apply(erts_debug, dirty_io, [scheduler, type]),
     [erts_debug:dirty_io(scheduler, type) || _ <- lists:seq(1, 3)]};

run(1) ->
    {erlang:system_info(dirty_cpu_schedulers),
     erlang:system_info(dirty_cpu_schedulers_online),
     erlang:system_info(dirty_io_schedulers)};

run(2) ->
    Me = self(),
    P = spawn(fun() -> erts_debug:dirty_cpu(alive_waitexitingonly, Me) end),
    receive {alive, P} -> ok end,
    Dirty = erts_internal:is_process_executing_dirty(P),
    M = monitor(process, P),
    exit(P, kill),
    Down = receive {'DOWN', M, process, P, R} -> R after 5000 -> timeout end,
    {Dirty, Down, is_process_alive(P), erts_internal:is_process_executing_dirty(self())};

run(3) ->
    Me = self(),
    GL = group_leader(),
    Init = spawn(fun() -> receive stop -> ok end end),
    P = spawn(fun() -> erts_debug:dirty_io(alive_waitexiting, Me) end),
    receive {alive, P} -> ok end,
    Set1 = group_leader(Init, P),
    {group_leader, G1} = process_info(P, group_leader),
    Set2 = group_leader(GL, P),
    {group_leader, G2} = process_info(P, group_leader),
    M = monitor(process, P),
    exit(P, bang),
    Late = err(fun() -> group_leader(Init, P) end),
    Down = receive {'DOWN', M, process, P, R} -> R after 5000 -> timeout end,
    {Set1, G1 =:= Init, Set2, G2 =:= GL, Late, Down};

run(4) ->
    Me = self(),
    {erts_debug:dirty_cpu(wait, 10),
     erts_debug:dirty_io(wait, 10),
     err(fun() -> erts_debug:dirty_io(error, badarith) end),
     err(fun() -> erts_debug:dirty_cpu(error, notsup) end),
     err(fun() -> erts_debug:dirty_cpu(bogus, 1) end),
     length(erts_debug:dirty_cpu(copy, {a, [b]})),
     erts_debug:dirty_io(send, Me),
     receive {ok, Me} -> got after 1000 -> timeout end};

run(5) ->
    Online = erlang:system_info(dirty_cpu_schedulers_online),
    % erts applies the change asynchronously, so system_info may still show the old count.
    Prev = erlang:system_flag(dirty_cpu_schedulers_online, 1),
    % Until every newly offline scheduler has left the sleeper list, one of them can take
    % the wakeup of a new dirty job and suspend, and the job never runs (erts too:
    % erl_process.c wake_dirty_scheduler). A multi-scheduling block returns only when all
    % dirty schedulers are suspended.
    blocked = erlang:system_flag(multi_scheduling, block),
    enabled = erlang:system_flag(multi_scheduling, unblock),
    Type = erts_debug:dirty_cpu(scheduler, type),
    Bad = err(fun() -> erlang:system_flag(dirty_cpu_schedulers_online, 0) end),
    Back = erlang:system_flag(dirty_cpu_schedulers_online, Online),
    {Prev =:= Online, Type, Bad, Back};

run(6) ->
    ensure_kernel_refc(),
    Before = statistics(scheduler_wall_time_all),
    false = erlang:system_flag(scheduler_wall_time, true),
    erts_debug:dirty_io(wait, 50),
    All = statistics(scheduler_wall_time_all),
    Normal = statistics(scheduler_wall_time),
    erlang:system_flag(scheduler_wall_time, false),
    Total = erlang:system_info(schedulers)
        + erlang:system_info(dirty_cpu_schedulers)
        + erlang:system_info(dirty_io_schedulers),
    {Before,
     lists:sort([Id || {Id, _, _} <- All]) =:= lists:seq(1, Total),
     length(Normal) =:= erlang:system_info(schedulers)
         + erlang:system_info(dirty_cpu_schedulers),
     lists:all(fun({_, A, T}) -> A =< T end, All)};

run(7) ->
    Old = erlang:system_flag(microstate_accounting, true),
    erts_debug:dirty_cpu(wait, 20),
    erts_debug:dirty_io(wait, 20),
    Stats = erlang:statistics(microstate_accounting),
    erlang:system_flag(microstate_accounting, Old),
    Rows = lists:sort([{T, I} || #{type := T, id := I} <- Stats,
                                 T =:= dirty_cpu_scheduler orelse T =:= dirty_io_scheduler]),
    Busy = [T || #{type := T, counters := #{emulator := E}} <- Stats,
                 T =:= dirty_cpu_scheduler orelse T =:= dirty_io_scheduler, E > 0],
    {Rows, lists:usort(Busy)};

run(8) ->
    Me = self(),
    {P, M} = spawn_monitor(fun() ->
        receive start -> erts_debug:dirty_io(ready_wait6_done, Me) end
    end),
    1 = erlang:trace(P, true, [exiting]),
    P ! start,
    receive {ready, P} -> ok after 5000 -> exit(no_dirty_start) end,
    exit(P, {forced, exit, reason}),
    %% Both exit events must precede completion of the still-running dirty BIF.
    dirty_exit_events(P, M, [], undefined).

dirty_exit_events(P, M, Trace, Down) ->
    receive
        {trace, P, Event, 0} when Event =:= in_exiting; Event =:= out_exited ->
            dirty_exit_events(P, M, [Event | Trace], Down);
        {'DOWN', M, process, P, Reason} ->
            dirty_exit_events(P, M, Trace, Reason);
        {done, P} ->
            {lists:reverse(Trace), Down, is_process_alive(P)}
    after 10000 -> exit(no_dirty_completion)
    end.

ensure_kernel_refc() ->
    case whereis(kernel_refc) of
        undefined -> {ok, _} = kernel_refc:start_link(), ok;
        _Pid -> ok
    end.
"##;

fn assert_scenario(reference: &RefErl, scenario: i64, options: &CallOptions) {
    let beam = reference
        .compile_named("dirty_sched", SOURCE, &[])
        .expect("compile dirty_sched");
    reference.load("dirty_sched", &beam).expect("load into erl");
    let expected = reference
        .call_opts("dirty_sched", "run", &[OwnedTerm::Int(scenario)], options)
        .result;
    let actual = crate::common::peer_eval(&[], &[&beam], &format!("dirty_sched:run({scenario})"));
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual), "scenario {scenario}");
}

macro_rules! scenario {
    ($name:ident, $index:expr) => {
        #[test]
        fn $name() {
            let Ok(reference) = RefErl::start() else {
                eprintln!("erl unavailable; skipping {}", stringify!($name));
                return;
            };
            assert_scenario(&reference, $index, &CallOptions::default());
        }
    };
}

scenario!(dirty_sched_scheduler_type, 0);
scenario!(dirty_sched_system_info_counts, 1);
scenario!(dirty_sched_kill_while_dirty, 2);
scenario!(dirty_sched_signals_while_dirty, 3);
scenario!(dirty_sched_wait_errors_send, 4);
scenario!(dirty_sched_cpu_online_flag, 5);
scenario!(dirty_sched_wall_time_rows, 6);
scenario!(dirty_sched_msacc_rows, 7);

#[test]
fn dirty_sched_forced_exit_before_dirty_completion() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping forced dirty exit comparison");
        return;
    };
    // beam_debug.c (dirty_bif): ready_wait6_done holds the dirty job for six seconds.
    let options = CallOptions {
        timeout_ms: Some(15_000),
        ..CallOptions::default()
    };
    assert_scenario(&reference, 8, &options);
}
