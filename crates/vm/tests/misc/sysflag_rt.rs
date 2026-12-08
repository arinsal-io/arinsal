use arinsal_difftest::{CallResult, RefErl};
use std::sync::Mutex;

static FLAG_TEST_LOCK: Mutex<()> = Mutex::new(());

const SOURCE: &str = r#"
-module(sysflag_rt).
-export([online/0, heap_defaults/0, control_flags/0,
         topology/0, bind_type/0, allocator/0, invalid_topology/0,
         bind_default/0, bind_orderings/0, bind_defined_orderings/0,
         topology_round_trip/0, topology_legacy_form/0, topology_root_levels/0,
         topology_forms_and_errors/0,
         blocked_scheduler_run_queue/0,
         microstate_after_disable/0, blocker_exit/0, multi_blockers/0,
         block_normal_dirty/0, change_flags/0,
         runtime_defaults/0]).

%% erts_continue_exit_process releases the blocks an exiting process holds.
blocker_exit() ->
    S = self(),
    P = spawn(fun() ->
                  R = erlang:system_flag(multi_scheduling, block),
                  S ! {r, R},
                  receive stop -> ok end
              end),
    R1 = receive {r, R} -> R end,
    A = {R1, erlang:system_info(multi_scheduling),
         erlang:system_info(multi_scheduling_blockers) =:= [P],
         erlang:system_flag(multi_scheduling, unblock)},
    M = monitor(process, P),
    P ! stop,
    receive {'DOWN', M, _, _, _} -> ok end,
    B = {erlang:system_info(multi_scheduling),
         erlang:system_info(multi_scheduling_blockers)},
    C1 = erlang:system_flag(multi_scheduling, block),
    C2 = erlang:system_flag(multi_scheduling, block),
    C3 = erlang:system_flag(multi_scheduling, unblock),
    C4 = erlang:system_info(multi_scheduling_blockers) =:= [self()],
    C5 = erlang:system_flag(multi_scheduling, unblock),
    D1 = erlang:system_flag(multi_scheduling, block_normal),
    D2 = erlang:system_info(normal_multi_scheduling_blockers) =:= [self()],
    D3 = erlang:system_flag(multi_scheduling, block),
    D4 = erlang:system_flag(multi_scheduling, unblock_normal),
    D5 = erlang:system_flag(multi_scheduling, unblock),
    D6 = erlang:system_flag(multi_scheduling, unblock),
    E = spawn(fun() ->
                  blocked_normal = erlang:system_flag(multi_scheduling, block_normal),
                  exit(kill_me)
              end),
    EM = monitor(process, E),
    receive {'DOWN', EM, _, _, _} -> ok end,
    {A, B, {C1, C2, C3, C4, C5}, {D1, D2, D3, D4, D5, D6},
     erlang:system_info(multi_scheduling),
     erlang:system_info(normal_multi_scheduling_blockers)}.

multi_blockers() ->
    Parent = self(),
    A = spawn(fun() ->
                  R = erlang:system_flag(multi_scheduling, block),
                  Parent ! {blocked, a, R},
                  receive unblock ->
                      Parent ! {unblocked, a,
                                erlang:system_flag(multi_scheduling, unblock)}
                  end
              end),
    RA = receive {blocked, a, R1} -> R1 end,
    B = spawn(fun() ->
                  R = erlang:system_flag(multi_scheduling, block),
                  Parent ! {blocked, b, R},
                  receive unblock ->
                      Parent ! {unblocked, b,
                                erlang:system_flag(multi_scheduling, unblock)}
                  end
              end),
    RB = receive {blocked, b, R2} -> R2 end,
    BeforeOrder = erlang:system_info(multi_scheduling_blockers) =:= [B, A],
    A ! unblock,
    UA = receive {unblocked, a, R3} -> R3 end,
    Middle = {erlang:system_info(multi_scheduling),
              erlang:system_info(multi_scheduling_blockers) =:= [B]},
    B ! unblock,
    UB = receive {unblocked, b, R4} -> R4 end,
    {RA, RB, BeforeOrder, UA, Middle, UB,
     erlang:system_info(multi_scheduling),
     erlang:system_info(multi_scheduling_blockers) =:= []}.

block_normal_dirty() ->
    Previous = erlang:system_flag(multi_scheduling, block_normal),
    Parent = self(),
    P = spawn(fun() -> Parent ! {dirty_done, erts_debug:dirty_cpu(wait, 20)} end),
    Completed = receive {dirty_done, _} -> true after 5000 -> false end,
    State = erlang:system_info(multi_scheduling),
    Enabled = erlang:system_flag(multi_scheduling, unblock_normal),
    {Previous, State, is_pid(P), Completed, Enabled}.

%% Leaves every flag changed; a later runtime must not see these values.
change_flags() ->
    erlang:system_flag(fullsweep_after, 7),
    erlang:system_flag(min_heap_size, 1000),
    erlang:system_flag(min_bin_vheap_size, 100000),
    erlang:system_flag(trace_control_word, 5),
    erlang:system_flag(outstanding_system_requests_limit, 3),
    erlang:system_flag(schedulers_online, 1),
    erlang:system_flag(multi_scheduling, block_normal),
    ok.

runtime_defaults() ->
    {erlang:system_info(fullsweep_after), erlang:system_info(min_heap_size),
     erlang:system_info(min_bin_vheap_size),
     erlang:system_flag(trace_control_word, 0),
     erlang:system_flag(outstanding_system_requests_limit, 1 bsl 20),
     erlang:system_info(schedulers_online),
     erlang:system_info(dirty_cpu_schedulers_online),
     erlang:system_info(multi_scheduling),
     element(2, process_info(spawn(fun() -> receive _ -> ok end end),
                             min_bin_vheap_size))}.

online() ->
    Current = erlang:system_info(schedulers_online),
    Previous = erlang:system_flag(schedulers_online, Current),
    Blocked = erlang:system_flag(multi_scheduling, block),
    BlockedState = erlang:system_info(all_schedulers_state),
    Before = erlang:system_flag(schedulers_online, 1),
    Reduced = erlang:system_info(schedulers_state),
    1 = erlang:system_flag(schedulers_online, Current),
    Enabled = erlang:system_flag(multi_scheduling, unblock),
    {Current, Previous, erlang:system_info(schedulers_online),
     Blocked, BlockedState, Before, Reduced, Enabled}.

heap_defaults() ->
    Full = erlang:system_flag(fullsweep_after, 42),
    erlang:system_flag(fullsweep_after, Full),
    MinHeap = erlang:system_flag(min_heap_size, 377),
    erlang:system_flag(min_heap_size, MinHeap),
    MinBinaryHeap = erlang:system_flag(min_bin_vheap_size, 46422),
    erlang:system_flag(min_bin_vheap_size, MinBinaryHeap),
    {Full, MinHeap, MinBinaryHeap}.

control_flags() ->
    Trace = erlang:system_flag(trace_control_word, 3),
    erlang:system_flag(trace_control_word, Trace),
    Limit = erlang:system_flag(outstanding_system_requests_limit, 64),
    erlang:system_flag(outstanding_system_requests_limit, Limit),
    {Trace, Limit}.

topology() ->
    Old = erlang:system_flag(cpu_topology, undefined),
    {Old, erlang:system_info(cpu_topology),
     erlang:system_info({cpu_topology, defined}),
     erlang:system_info({cpu_topology, detected}),
     erlang:system_info({cpu_topology, used}),
     erlang:system_info(scheduler_bindings),
     erlang:system_info(scheduler_bind_type),
     erlang:system_info(logical_processors),
     erlang:system_info(logical_processors_available),
     erlang:system_info(logical_processors_online)}.

bind_type() ->
    {erlang:system_flag(scheduler_bind_type, unbound),
     outcome(fun() -> erlang:system_flag(scheduler_bind_type, invalid) end),
     outcome(fun() -> erlang:system_flag(scheduler_bind_type, spread) end)}.

bind_default() ->
    outcome(fun() -> erlang:system_flag(scheduler_bind_type, default_bind) end).

bind_orderings() ->
    Types = [default_bind, thread_spread, processor_spread, spread, no_spread,
             thread_no_node_processor_spread, no_node_processor_spread,
             no_node_thread_spread],
    Results = [begin
                   Old = outcome(fun() -> erlang:system_flag(scheduler_bind_type, Type) end),
                   await_schedulers(),
                   {Type, Old,
                    outcome(fun() -> erlang:system_info(scheduler_bind_type) end),
                    outcome(fun() -> erlang:system_info(scheduler_bindings) end)}
               end || Type <- Types],
    erlang:system_flag(scheduler_bind_type, unbound),
    Results.

await_schedulers() ->
    Parent = self(),
    Ref = make_ref(),
    Schedulers = lists:seq(1, erlang:system_info(schedulers_online)),
    %% Yield so the scheduler checks its run queue again after the notification.
    [spawn_opt(fun() -> erlang:yield(), Parent ! {Ref, N} end, [{scheduler, N}])
     || N <- Schedulers],
    [receive {Ref, N} -> ok after 5000 -> error({scheduler_ack_timeout, N}) end
     || N <- Schedulers],
    ok.

bind_defined_orderings() ->
    Topology = [{processor, [{core, {logical, 0}}, {core, {logical, 1}}]},
                {processor, [{core, {logical, 2}}, {core, {logical, 3}}]}],
    Previous = erlang:system_flag(cpu_topology, Topology),
    Results = bind_orderings(),
    erlang:system_flag(cpu_topology, undefined),
    {Previous, Results}.

allocator() ->
    Allocators = [temp_alloc, sl_alloc, std_alloc, ll_alloc, eheap_alloc,
                  ets_alloc, fix_alloc, literal_alloc, binary_alloc,
                  driver_alloc, sys_alloc, test_alloc, mseg_alloc,
                  unknown_alloc],
    Results = [{Allocator,
        outcome(fun() -> erlang:system_flag(erts_alloc,
                                            {Allocator, sbct, 123}) end)}
       || Allocator <- Allocators],
    Dynamic = erlang:system_flag(erts_alloc, {eheap_alloc, sbct, 123456}),
    Instances = erlang:system_info({allocator, eheap_alloc}),
    DynamicThresholds = [proplists:get_value(sbct,
                         proplists:get_value(options, Options))
                         || {instance, _, Options} <- Instances],
    {Results, {Dynamic, DynamicThresholds},
      outcome(fun() -> erlang:system_flag(erts_alloc,
                                          {temp_alloc, other, 123}) end),
      outcome(fun() -> erlang:system_flag(erts_alloc,
                                          {temp_alloc, sbct, -1}) end),
      outcome(fun() -> erlang:system_flag(erts_alloc,
                                          {temp_alloc, sbct, not_integer}) end)}.

invalid_topology() ->
    outcome(fun() -> erlang:system_flag(cpu_topology, []) end).

topology_round_trip() ->
    Topology = [{processor, {logical, 0}}],
    Previous = erlang:system_flag(cpu_topology, Topology),
    Current = {erlang:system_info(cpu_topology),
               erlang:system_info({cpu_topology, defined}),
               erlang:system_info({cpu_topology, used}),
               erlang:system_info({cpu_topology, detected})},
    Restored = erlang:system_flag(cpu_topology, undefined),
    {Previous, Current, Restored, erlang:system_info(cpu_topology)}.

topology_legacy_form() ->
    Previous = erlang:system_flag(cpu_topology,
                                   [{processor, [], [{core, {logical, 0}}]}]),
    Current = {erlang:system_info(cpu_topology),
               erlang:system_info({cpu_topology, defined})},
    Restored = erlang:system_flag(cpu_topology, undefined),
    {Previous, Current, Restored}.

%% Root-level core lists and several nodes (uneven reader-group spreading).
topology_root_levels() ->
    L = fun(I) -> {logical, I} end,
    Old = erlang:system_info({cpu_topology, defined}),
    Groups = fun(Topology, N) ->
        erlang:system_flag(cpu_topology, Topology),
        erts_debug:set_internal_state(available_internal_state, true),
        lists:sort(erts_debug:get_internal_state({reader_groups_map, N}))
    end,
    Nodes = [{node, [{core, [{thread, L(T + 4 * C)} || T <- [0, 1, 2, 3]]}
                     || C <- [N * 3, N * 3 + 1, N * 3 + 2]]} || N <- [0, 1, 2, 3]],
    R = {Groups([{core, L(0)}, {core, L(65535)}], 10),
         Groups([{thread, L(0)}, {thread, L(1)}, {thread, L(2)}], 2),
         [Groups(Nodes, N) || N <- [1, 2, 3, 5, 7, 12, 40]]},
    erlang:system_flag(cpu_topology, Old),
    R.

topology_forms_and_errors() ->
    Valid = [
        {logical, 0},
        [{processor, [{node, {logical, 0}}]}],
        [{node, [{processor, {logical, 0}}]}, {node, [{processor, {logical, 1}}]}],
        [{processor, [{node, {logical, 0}}]}, {node, [{processor, {logical, 1}}]}],
        [{core, {logical, 0}}, {core, {logical, 65535}}],
        [{processor, [{core, [{thread, {logical, 0}}, {thread, {logical, 1}}]}]}],
        [{node, [{core, [{thread, {logical, 0}}, {thread, {logical, 1}}]},
                 {core, [{thread, {logical, 2}}, {thread, {logical, 3}}]}]},
         {node, [{core, [{thread, {logical, 4}}, {thread, {logical, 5}}]}]}],
        [{processor, [{core, [], {logical, 0}}, {core, [], {logical, 1}}]}]
    ],
    _ = erlang:system_flag(cpu_topology, undefined),
    ValidResults = [begin
                        Prev = erlang:system_flag(cpu_topology, T),
                        {Prev,
                         erlang:system_info(cpu_topology),
                         erlang:system_info({cpu_topology, defined}),
                         erlang:system_info({cpu_topology, used})}
                    end || T <- Valid],
    Invalid = [
        [{logical, 0}],
        [{processor, []}],
        [{processor, [{core, {logical, 0}}, {thread, {logical, 1}}]}],
        [{processor, {logical, 0}}, {processor, {logical, 0}}],
        [{processor, {logical, -1}}],
        [{processor, {logical, 65536}}],
        [{processor, [{node, {logical, 0}}]}, {processor, {logical, 1}}],
        [{processor, [bad_info], {logical, 0}}],
        [{processor, {logical, 0}} | bad_tail]
    ],
    InvalidResults = [outcome(fun() -> erlang:system_flag(cpu_topology, T) end)
                      || T <- Invalid],
    BadSelectors = [outcome(fun() -> erlang:system_info({cpu_topology, bogus}) end),
                    outcome(fun() -> erlang:system_info({cpu_topology, 123}) end)],
    _ = erlang:system_flag(cpu_topology, undefined),
    {ValidResults, InvalidResults, BadSelectors}.

blocked_scheduler_run_queue() ->
    Previous = erlang:system_flag(multi_scheduling, block),
    Pid = spawn(fun Hog() -> Hog() end),
    receive after 20 -> ok end,
    Queue = erlang:statistics(run_queue),
    exit(Pid, kill),
    Enabled = erlang:system_flag(multi_scheduling, unblock),
    {Previous, Queue > 0, Enabled}.

microstate_after_disable() ->
    Previous = erlang:system_flag(microstate_accounting, true),
    WasEnabled = is_list(erlang:statistics(microstate_accounting)),
    Stopped = erlang:system_flag(microstate_accounting, false),
    IsRetained = is_list(erlang:statistics(microstate_accounting)),
    Reset = erlang:system_flag(microstate_accounting, reset),
    ResetIsZero = lists:all(
        fun(#{counters := Counters}) ->
            lists:all(fun(Value) -> Value =:= 0 end, maps:values(Counters))
        end,
        erlang:statistics(microstate_accounting)),
    {Previous, WasEnabled, Stopped, IsRetained, Reset, ResetIsZero}.

outcome(Fun) ->
    try Fun() catch
        Class:Reason:Stack ->
            {Class, Reason,
             proplists:get_value(error_info, element(3, hd(Stack)), undefined)}
    end.
"#;

fn compare(function: &str) {
    let _lock = FLAG_TEST_LOCK.lock().expect("system flag test lock");
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping system flag differential test");
        return;
    };
    let beam = reference
        .compile_named("sysflag_rt", SOURCE, &[])
        .expect("compile system flag fixture");
    reference.load("sysflag_rt", &beam).expect("load reference");
    let expected = reference.call("sysflag_rt", function, &[]);
    // The fixtures change scheduler flags and the CPU topology of the node.
    let actual = crate::common::peer_eval(&[], &[&beam], &format!("sysflag_rt:{function}()"));
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual), "{function}");
}

#[test]
fn sysflag_rt_scheduler_and_blocking_round_trip_matches_otp() {
    compare("online");
}

#[test]
fn sysflag_rt_microstate_counters_remain_readable_after_disable() {
    compare("microstate_after_disable");
}

#[test]
fn sysflag_rt_heap_defaults_round_trip_matches_otp() {
    compare("heap_defaults");
}

#[test]
fn sysflag_rt_control_flags_round_trip_matches_otp() {
    compare("control_flags");
}

#[test]
fn sysflag_rt_system_flag_request_limit_and_async_pool_match_otp() {
    let flags = ["+S", "2:2", "+A", "3", "+zosrl", "13"];
    let Ok(reference) = RefErl::start_with_erl_args(&flags) else {
        eprintln!("erl unavailable; skipping request limit and async pool differential test");
        return;
    };
    let expr = r#"begin
        Initial = erlang:system_info(outstanding_system_requests_limit),
        Previous = erlang:system_flag(outstanding_system_requests_limit, 8),
        OutOfRange = try erlang:system_flag(outstanding_system_requests_limit, 1 bsl 40)
                     catch error:Reason -> Reason end,
        Current = erlang:system_info(outstanding_system_requests_limit),
        {Initial, Previous, OutOfRange, Current, erlang:system_info(thread_pool_size)}
    end"#;
    let expected = reference
        .eval(expr)
        .expect("evaluate OTP request limit and async pool");
    let actual = crate::common::peer_eval(&flags, &[], expr);
    similar_asserts::assert_eq!(actual, expected);
}

/// erl_async.c (erts_init_async, async_thread_init): `+A` async threads with a `+a` stack,
/// each counted in microstate accounting as `{async, no}` with the zero-based `no` of its
/// initialization.
#[test]
fn sysflag_rt_async_threads_and_their_msacc_ids_match_otp() {
    let flags = ["+A", "4", "+a", "32"];
    let Ok(reference) = RefErl::start_with_erl_args(&flags) else {
        eprintln!("erl unavailable; skipping async thread differential test");
        return;
    };
    let expr = r#"begin
        erlang:system_flag(microstate_accounting, true),
        Stats = erlang:statistics(microstate_accounting),
        erlang:system_flag(microstate_accounting, false),
        {erlang:system_info(thread_pool_size),
         lists:sort([Id || #{type := async, id := Id} <- Stats])}
    end"#;
    let expected = reference.eval(expr).expect("evaluate OTP async threads");
    let actual = crate::common::peer_eval(&flags, &[], expr);
    similar_asserts::assert_eq!(actual, expected);
}

#[test]
fn sysflag_rt_cpu_topology_and_system_info_match_otp() {
    compare("topology");
}

#[test]
fn sysflag_rt_scheduler_bind_type_matches_otp() {
    compare("bind_type");
}

#[test]
fn sysflag_rt_scheduler_bind_default_matches_otp() {
    compare("bind_default");
}

#[test]
fn sysflag_rt_scheduler_bind_orderings_match_otp() {
    compare("bind_orderings");
}

#[test]
fn sysflag_rt_scheduler_bind_defined_orderings_match_otp() {
    compare("bind_defined_orderings");
}

#[test]
fn sysflag_rt_allocator_results_match_otp() {
    compare("allocator");
}

#[test]
fn sysflag_rt_invalid_cpu_topology_matches_otp() {
    compare("invalid_topology");
}

#[test]
fn sysflag_rt_user_cpu_topology_round_trip_matches_otp() {
    compare("topology_round_trip");
}

#[test]
fn sysflag_rt_cpu_topology_legacy_nested_form_matches_otp() {
    compare("topology_legacy_form");
}

#[test]
fn sysflag_rt_cpu_topology_root_levels_and_reader_groups_match_otp() {
    compare("topology_root_levels");
}

#[test]
fn sysflag_rt_cpu_topology_forms_and_errors_match_otp() {
    compare("topology_forms_and_errors");
}

#[test]
fn sysflag_rt_blocked_scheduler_keeps_the_caller_runnable() {
    compare("blocked_scheduler_run_queue");
}

#[test]
fn sysflag_rt_exiting_blocker_releases_multi_scheduling() {
    compare("blocker_exit");
}

#[test]
fn sysflag_rt_multiple_blockers_preserve_order_and_release_independently() {
    compare("multi_blockers");
}

#[test]
fn sysflag_rt_block_normal_keeps_dirty_cpu_work_running() {
    compare("block_normal_dirty");
}

/// Several runtimes share this OS process; erts keeps these flags per emulator.
#[test]
fn sysflag_rt_flags_are_per_runtime() {
    let _lock = FLAG_TEST_LOCK.lock().expect("system flag test lock");
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping per-runtime system flag test");
        return;
    };
    let beam = reference
        .compile_named("sysflag_rt", SOURCE, &[])
        .expect("compile system flag fixture");
    reference.load("sysflag_rt", &beam).expect("load reference");
    let expected = reference.call("sysflag_rt", "runtime_defaults", &[]);
    // Two nodes: the flags one node changes are not seen by the other.
    let changed = crate::common::peer_eval(&[], &[&beam], "sysflag_rt:change_flags()");
    similar_asserts::assert_eq!(changed, arinsal_etf::OwnedTerm::Atom("ok".into()));
    let actual = crate::common::peer_eval(&[], &[&beam], "sysflag_rt:runtime_defaults()");
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
}
