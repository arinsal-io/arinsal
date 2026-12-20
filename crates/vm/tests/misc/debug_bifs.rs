use arinsal_difftest::child::CommandExt as _;
use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use similar_asserts::assert_eq;

const SOURCE: &str = r#"
-module(debug_bifs_diff).
-export([map_layout/0, hash_children/0, bits/0, misc/0, errors/0, term_types/0,
         instructions/0, internal_state/0, monitor/0, monitor_large_heap/0,
         internal_state_gets/0, internal_state_sets/0, internal_state_errors/0,
         internal_state_get_tuples/0, internal_state_more_get_tuples/0,
         internal_state_ets_and_magic_ref/0,
         internal_state_set_remaining/0,
         internal_state_get_ported/0, internal_state_get_ported_tuples/0,
         internal_state_match_spec_node_references/0, internal_state_ets_node_references/0,
         internal_state_set_ported/0, internal_state_multizero_timer/0,
         internal_state_fill_heap/0,
         internal_state_get_remaining_tuples/0,
         internal_state_proc_sig_block/0,
         internal_state_inconsistent/0, internal_state_abort/0, internal_state_broken_halt/0,
         reader_group_maps/0,
         monitor_long_schedule/0, monitor_long_gc/0, monitor_long_message_queue/0,
         monitor_long_message_queue_cycle/0, monitor_long_message_queue_busy/0,
         allocator_info/0,
         internal_state_heap_terms/0, persistent_term_table/0]).

persistent_term_table() ->
    erts_debug:set_internal_state(available_internal_state, true),
    Before = erts_debug:get_internal_state(persistent_term),
    Indices = lists:seq(1, 128),
    lists:foreach(fun(I) -> persistent_term:put({debug_bifs_diff, I}, I) end, Indices),
    Grown = erts_debug:get_internal_state(persistent_term),
    lists:foreach(fun(I) -> persistent_term:erase({debug_bifs_diff, I}) end, Indices),
    Shrunk = erts_debug:get_internal_state(persistent_term),
    erts_debug:set_internal_state(available_internal_state, false),
    {Before, Grown, Shrunk}.

map_layout() ->
    Flat = #{1 => 1, 2 => 2, 3 => 3},
    Large = #{1 => 2, 2 => 4, 3 => 6, 4 => 8, 5 => 10, 6 => 12, 7 => 14, 8 => 16,
              9 => 18, 10 => 20, 11 => 22, 12 => 24, 13 => 26, 14 => 28, 15 => 30,
              16 => 32, 17 => 34, 18 => 36, 19 => 38, 20 => 40, 21 => 42, 22 => 44,
              23 => 46, 24 => 48, 25 => 50, 26 => 52, 27 => 54, 28 => 56, 29 => 58,
              30 => 60, 31 => 62, 32 => 64, 33 => 66, 34 => 68, 35 => 70, 36 => 72,
              37 => 74, 38 => 76, 39 => 78, 40 => 80},
    {erts_internal:term_type(Flat), erts_internal:map_to_tuple_keys(Flat),
     erts_internal:term_type(Large), erts_debug:map_info(Large)}.
%% The HAMT sub-nodes are classified inside the node: term_to_binary of a sub-node does not
%% round-trip in erts (it is not a whole map), so they cannot leave the node as terms.
hash_children() ->
    [case is_map(C) of true -> $M; false -> $L end || C <- hash_children_raw()].
hash_children_raw() -> erts_internal:map_hashmap_children(#{1 => 2, 2 => 4, 3 => 6, 4 => 8,
                                         5 => 10, 6 => 12, 7 => 14, 8 => 16, 9 => 18, 10 => 20,
                                         11 => 22, 12 => 24, 13 => 26, 14 => 28, 15 => 30,
                                         16 => 32, 17 => 34, 18 => 36, 19 => 38, 20 => 40,
                                         21 => 42, 22 => 44, 23 => 46, 24 => 48, 25 => 50,
                                         26 => 52, 27 => 54, 28 => 56, 29 => 58, 30 => 60,
                                         31 => 62, 32 => 64, 33 => 66, 34 => 68, 35 => 70,
                                         36 => 72, 37 => 74, 38 => 76, 39 => 78, 40 => 80}).

bits() -> erts_debug:unaligned_bitstring(<<101:13>>, 3).

misc() ->
    {erts_debug:interpreter_size(), erts_debug:disassemble({debug_bifs_diff, maps, 0}),
     erts_debug:lcnt_clear(), erts_debug:lcnt_collect(),
     erts_internal:system_check(schedulers), erts_internal:system_monitor(legacy),
     erts_debug:dirty(normal, scheduler, type),
     erts_debug:dirty_cpu(scheduler, type), erts_debug:dirty_io(scheduler, type)}.

errors() ->
    {caught(fun() -> erts_debug:copy_shared(a, not_valid) end),
     caught(fun() -> erts_debug:lcnt_control(unknown) end),
     caught(fun() -> erts_internal:map_hashmap_children(not_a_map) end),
     caught(fun() -> erts_internal:map_to_tuple_keys(#{a => 1}) end),
     caught(fun() -> erts_internal:system_check(no_such_check) end)}.

term_types() ->
    {erts_internal:term_type(self()),
     erts_internal:term_type(open_port),
     erts_internal:term_type(fun erlang:abs/1),
     erts_internal:term_type(fun(X) -> X end)}.

instructions() -> erts_debug:instructions().

internal_state() ->
    erts_debug:set_internal_state(available_internal_state, true),
    Values = {erts_debug:get_internal_state(available_internal_state),
              erts_debug:get_internal_state(force_heap_frags),
              erts_debug:get_internal_state(scheduler_dump),
              erts_debug:get_internal_state(lc_graph),
              erts_debug:get_internal_state(flxctr_memory_usage),
              erts_debug:get_internal_state(re_yield_coverage),
              erts_debug:get_internal_state(debugger_support),
              erts_debug:get_internal_state(dirty_gc_limit),
              erts_debug:get_internal_state(hashmap_collision_bonanza),
              erts_debug:get_internal_state(process_info_args)},
    {Values, ok}.

internal_state_gets() ->
    erts_debug:set_internal_state(available_internal_state, true),
    Result = {erts_debug:get_internal_state(mmap),
              erts_debug:get_internal_state(unique_monotonic_integer_state),
              erts_debug:get_internal_state(min_unique_monotonic_integer),
              erts_debug:get_internal_state(min_unique_integer),
              stack_check_in_scheduler_stack(erts_debug:get_internal_state(stack_check)),
              erts_debug:get_internal_state({check_time_config, true, multi_time_warp}),
              erts_debug:get_internal_state(max_atom_out_cache_index),
              erts_debug:get_internal_state(scheduler_dump),
              erts_debug:get_internal_state(lc_graph),
              erts_debug:get_internal_state('flxctr_memory_usage')},
    Result.

%% The free native stack depends on the caller's depth; it stays inside the default 128 kilo
%% word scheduler stack.
stack_check_in_scheduler_stack(Size) ->
    is_integer(Size) andalso Size > 0 andalso Size =< 128 * 1024 * 8.

internal_state_get_tuples() ->
    erts_debug:set_internal_state(available_internal_state, true),
    {erts_debug:get_internal_state({reader_groups_map, 1}),
              erts_debug:get_internal_state({atom_out_cache_index, true}),
              erts_debug:get_internal_state({atom, 3}),
              erts_debug:get_internal_state({make_unique_integer, 0, 1}),
              erts_debug:get_internal_state({term_to_binary, abc, []}),
     caught(fun() -> erts_debug:get_internal_state({connection_id, foo}) end)}.

reader_group_maps() ->
    erts_debug:set_internal_state(available_internal_state, true),
    Topology = [p([c(l(0)),c(l(1)),c(l(2)),c(l(3)),c(l(4))]),
                p([t(l(5)),t(l(6)),t(l(7)),t(l(8)),t(l(9))]),
                p([t(l(10))]),
                p([c(l(11)),c(l(12)),c(l(13))]),
                p([c(l(14)),c(l(15))])],
    erlang:system_flag(cpu_topology, Topology),
    Result1 = [erts_debug:get_internal_state({reader_groups_map, N}) || N <- [2,5,6,7,8,9,10,100]],
    Topology2 = [{processor,[{node,[{core,l(20)},{core,l(21)}]},
                             {node,[{core,l(22)},{core,l(23)}]},
                             {node,[{core,l(24)},{core,l(25)}]}]}],
    erlang:system_flag(cpu_topology, Topology2),
    Result2 = [erts_debug:get_internal_state({reader_groups_map, N}) || N <- [2,3,5]],
    Topology3 = [p([t(l(0)),t(l(1)),t(l(2)),t(l(3)),t(l(4))]),
                 p([t(l(5))]),
                 p([c(l(6)),c(l(7)),c(l(8))]),
                 p([c(l(9)),c(l(10))]),
                 p([c(l(11)),c(l(12)),c(l(13)),c(l(14)),c(l(15))])],
    erlang:system_flag(cpu_topology, Topology3),
    Result3 = [erts_debug:get_internal_state({reader_groups_map, N}) || N <- [6,7]],
    erlang:system_flag(cpu_topology, undefined),
    {Result1, Result2, Result3}.

p(Children) -> {processor, Children}.
c(Child) -> {core, Child}.
t(Child) -> {thread, Child}.
l(Id) -> {logical, Id}.

internal_state_more_get_tuples() ->
    erts_debug:set_internal_state(available_internal_state, true),
    {erts_debug:get_internal_state({make_unique_integer, 0, 0}),
     erts_debug:get_internal_state({magic_ref, not_a_reference}),
     erts_debug:set_internal_state(colliding_names, {foo, 0}),
     caught(fun() -> erts_debug:set_internal_state(colliding_names, invalid) end)}.

internal_state_ets_and_magic_ref() ->
    erts_debug:set_internal_state(available_internal_state, true),
    Tab = ets:new(internal_state_catree, [ordered_set, {write_concurrency, auto}]),
    Split = erts_debug:set_internal_state(ets_force_split, {Tab, true}),
    Random = erts_debug:set_internal_state(ets_debug_random_split_join, {Tab, true}),
    {MagicRef, Address} = erts_debug:set_internal_state(make, magic_ref),
    ets:delete(Tab),
    {Split, Random, is_reference(MagicRef), is_integer(Address)}.

internal_state_set_remaining() ->
    erts_debug:set_internal_state(available_internal_state, true),
    Self = self(),
    {erts_debug:set_internal_state(force_gc, Self),
     erts_debug:set_internal_state(force_gc, make_ref()),
     erts_debug:set_internal_state(mbuf, {a, b}),
     erts_debug:set_internal_state(remove_dflags, 0),
     erts_debug:set_internal_state(node_tab_delayed_delete, 0),
     erts_debug:set_internal_state(code_mod_permission, true),
     erts_debug:set_internal_state(code_mod_permission, false),
     erts_debug:set_internal_state(node_tab_delayed_delete, -1),
     erts_debug:set_internal_state(multizero_timeout_in_timeout, 0),
     erts_debug:set_internal_state(process_uniq_counter, 17),
     erts_debug:set_internal_state(wait, deallocations),
     erts_debug:set_internal_state(wait, timer_cancellations),
     erts_debug:set_internal_state(wait, aux_work),
     erts_debug:set_internal_state(wait, thread_progress),
     erts_debug:set_internal_state(proc_sig_block, {Self, 0}),
     erts_debug:set_internal_state(kill_dist_connection, internal_state_no_node)}.

internal_state_fill_heap() ->
    erts_debug:set_internal_state(available_internal_state, true),
    erts_debug:set_internal_state(fill_heap, false).

internal_state_get_remaining_tuples() ->
    erts_debug:set_internal_state(available_internal_state, true),
    Parent = self(),
    Probe = spawn(fun() -> Parent ! ready, receive stop -> ok end end),
    receive ready -> ok end,
    Result = {erts_debug:get_internal_state({process_status, Probe}),
     erts_debug:get_internal_state({link_list, Probe}),
     erts_debug:get_internal_state({monitor_list, Probe}),
     erts_debug:get_internal_state({channel_number, nonode@nohost}),
     erts_debug:get_internal_state({dist_ctrl, nonode@nohost}),
     erts_debug:get_internal_state({binary_info, <<1>>}),
     erts_debug:get_internal_state({fake_scheduler_bindings, default_bind}),
     caught(fun() -> erts_debug:get_internal_state({fake_scheduler_bindings, invalid}) end)},
    Probe ! stop,
    Result.

internal_state_get_ported() ->
    erts_debug:set_internal_state(available_internal_state, true),
    Memory = erts_debug:get_internal_state(memory),
    Processes = erts_debug:get_internal_state(processes),
    Nodes = erts_debug:get_internal_state(monitoring_nodes),
    References = erts_debug:get_internal_state(node_and_dist_references),
    {lists:sort([K || {K, _} <- Memory]),
     lists:member(self(), Processes), is_list(Nodes), References}.

internal_state_get_ported_tuples() ->
    erts_debug:set_internal_state(available_internal_state, true),
    Binary = binary:copy(<<7>>, 128),
    Refc = erts_debug:get_internal_state({binary_info, Binary}),
    _ = erlang:system_flag(multi_scheduling, block),
    BlockedReferences = try
        erts_debug:get_internal_state({node_and_dist_references, blocked})
    after
        erlang:system_flag(multi_scheduling, unblock)
    end,
    {{erts_debug:get_internal_state({process_status, self()}),
      is_list(erts_debug:get_internal_state({link_list, self()})),
      is_list(erts_debug:get_internal_state({monitor_list, self()})),
      erts_debug:get_internal_state({dist_ctrl, nonode@nohost})},
     {element(1, Refc), element(2, Refc), element(3, Refc), element(4, Refc)},
     caught(fun() -> erts_debug:get_internal_state({node_and_dist_references, blocked}) end),
     BlockedReferences}.

%% A compiled match specification holding an external pid as a constant: its node is referenced
%% from the caller's heap and from the program's own heap, reported as `{match_spec, Id}`. The
%% plain query traps to a full multi-scheduling block; the `blocked` one wants a full block.
internal_state_match_spec_node_references() ->
    erts_debug:set_internal_state(available_internal_state, true),
    Self = self(),
    Name = <<"debug_bifs_lluvia@localhost">>,
    Ext = binary_to_term(<<131, 88, 118, (byte_size(Name)):16, Name/binary,
                           4711:32, 0:32, 1:32>>),
    MS = ets:match_spec_compile([{'_', [], [{const, Ext}]}]),
    %% An on_load trace pattern with a match specification is walked too, and adds nothing.
    _ = erlang:trace_pattern(on_load, [{'_', [], [true]}], [local]),
    {{node_references, Nodes}, {dist_references, _}} =
        erts_debug:get_internal_state(node_and_dist_references),
    _ = erlang:trace_pattern(on_load, false, [local]),
    Node = binary_to_atom(Name),
    [{_, Refc, Referrers}] = [N || {{Nd, 1}, _, _} = N <- Nodes, Nd =:= Node],
    Shape = lists:sort([{case Id of
                             {match_spec, I} when is_integer(I) -> match_spec;
                             {process, Self} -> self;
                             Other -> Other
                         end, Counts} || {Id, Counts} <- Referrers]),
    _ = erlang:system_flag(multi_scheduling, block_normal),
    NormalBlocked = try
        caught(fun() -> erts_debug:get_internal_state({node_and_dist_references, blocked}) end)
    after
        erlang:system_flag(multi_scheduling, unblock_normal)
    end,
    {Refc, Shape, NormalBlocked, is_reference(MS), node(Ext)}.

internal_state_ets_node_references() ->
    erts_debug:set_internal_state(available_internal_state, true),
    Name = <<"debug_bifs_ets@localhost">>,
    Ext = binary_to_term(<<131, 88, 118, (byte_size(Name)):16, Name/binary,
                           4711:32, 0:32, 1:32>>),
    Hash = ets:new(debug_bifs_hash_refs, [named_table, set, compressed]),
    Tree = ets:new(debug_bifs_tree_refs, [named_table, ordered_set]),
    true = ets:insert(Hash, [{live_key, [9, Ext, Ext]}, {deleted_key, [Ext]}]),
    true = ets:safe_fixtable(Hash, true),
    true = ets:delete(Hash, deleted_key),
    true = ets:insert(Tree, {key, fun() -> Ext end}),
    {{node_references, Nodes}, _} = erts_debug:get_internal_state(node_and_dist_references),
    Node = binary_to_atom(Name),
    [Referrers] = [Refs || {{Nd, 1}, _, Refs} <- Nodes, Nd =:= Node],
    lists:sort([{Id, Counts} || {{ets, Id}, Counts} <- Referrers]).

internal_state_set_ported() ->
    %% The minor_gcs delta of a forced GC depends on the heap history of the calling process
    %% (erl gives 1 in an -eval process and 0 in a process that already received a message), so
    %% the body runs in a process of its own shape on both nodes.
    Parent = self(),
    {Pid, Ref} = spawn_monitor(fun() ->
        receive go -> ok end,
        erts_debug:set_internal_state(available_internal_state, true),
        {garbage_collection, Before} = process_info(self(), garbage_collection),
        Gc = erts_debug:set_internal_state(force_gc, self()),
        {garbage_collection, After} = process_info(self(), garbage_collection),
        Parent ! {self(), {Gc, proplists:get_value(minor_gcs, After)
                                - proplists:get_value(minor_gcs, Before)}}
    end),
    Pid ! go,
    receive {Pid, Result} -> erlang:demonitor(Ref, [flush]), Result
    after 5000 -> timeout end.

internal_state_multizero_timer() ->
    erts_debug:set_internal_state(available_internal_state, true),
    ok = erts_debug:set_internal_state(multizero_timeout_in_timeout, 0),
    receive multizero_timeout_in_timeout_done -> ok
    after 1000 -> timeout
    end.

internal_state_proc_sig_block() ->
    erts_debug:set_internal_state(available_internal_state, true),
    Parent = self(),
    {Probe, Monitor} = spawn_monitor(fun() -> Parent ! ready, receive stop -> ok end end),
    receive ready -> ok end,
    Accepted = erts_debug:set_internal_state(proc_sig_block, {Probe, 50}),
    Probe ! stop,
    {Accepted, receive {'DOWN', Monitor, process, Probe, _} -> done after 1000 -> timeout end}.

internal_state_sets() ->
    erts_debug:set_internal_state(available_internal_state, true),
    Result = {erts_debug:set_internal_state(reds_left, 1000),
              erts_debug:set_internal_state(block, -1),
              erts_debug:set_internal_state(block, 1),
              erts_debug:set_internal_state(sleep, 0),
              erts_debug:set_internal_state(sleep, 1),
              erts_debug:set_internal_state(block_scheduler, 0),
              erts_debug:set_internal_state(block_scheduler, 1),
              erts_debug:set_internal_state(test_long_gc_sleep, 0),
              erts_debug:set_internal_state(jit_asm_dump, false),
              erts_debug:set_internal_state(proc_sig_buffers, true),
              erts_debug:set_internal_state(ets_force_trap, true),
              erts_debug:set_internal_state(binary_loop_limit, default),
              erts_debug:set_internal_state(re_loop_limit, default),
              erts_debug:set_internal_state(unicode_loop_limit, default),
              erts_debug:set_internal_state(binary, 0),
              erts_debug:set_internal_state(binary, 3),
              {erts_debug:set_internal_state(gc_state, false),
               erts_debug:set_internal_state(gc_state, true)},
              erts_debug:set_internal_state(proc_sig_block, {self(), 0}),
              erts_debug:set_internal_state(process_uniq_counter, 17),
              erts_debug:set_internal_state(unique_monotonic_integer_state,
                  erts_debug:get_internal_state(unique_monotonic_integer_state))},
    Result.

internal_state_errors() ->
    erts_debug:set_internal_state(available_internal_state, true),
    Result = {caught(fun() -> erts_debug:get_internal_state(no_such_internal_state) end),
              caught(fun() -> erts_debug:set_internal_state(reds_left, invalid) end),
              caught(fun() -> erts_debug:set_internal_state(gc_state, invalid) end),
              caught(fun() -> erts_debug:set_internal_state(test_long_gc_sleep, invalid) end)},
    erts_debug:set_internal_state(available_internal_state, false),
    Result.

internal_state_inconsistent() ->
    erts_debug:set_internal_state(available_internal_state, true),
    Broken = erts_debug:set_internal_state(inconsistent_heap, start),
    erts_debug:set_internal_state(inconsistent_heap, Broken).

internal_state_abort() ->
    erts_debug:set_internal_state(available_internal_state, true),
    erts_debug:set_internal_state(abort, why).

internal_state_broken_halt() ->
    erts_debug:set_internal_state(available_internal_state, true),
    erts_debug:set_internal_state(broken_halt, why).

monitor() ->
    Cleared = erlang:system_monitor(undefined),
    Old = erlang:system_monitor({self(), [busy_port, busy_dist_port,
        {long_gc, 0}, {long_schedule, 0}, {large_heap, 0},
        {long_message_queue, {0, 5}}]}),
    Current = erlang:system_monitor(),
    Removed = erlang:system_monitor(undefined),
    {Cleared, monitor_view(Old), monitor_view(Current), monitor_view(Removed)}.

monitor_large_heap() ->
    Parent = self(),
    Receiver = spawn(fun() -> receive M -> Parent ! {monitor_event, M} end end),
    erlang:system_monitor(Receiver, [{large_heap, 16384}]),
    spawn(fun() -> L = lists:seq(1, 25000), erlang:garbage_collect(), Parent ! {finished, length(L)} end),
    Result = receive {monitor_event, {monitor, _, large_heap, _}} -> large_heap
    after 1000 -> no_event
    end,
    erlang:system_monitor(undefined),
    Result.

monitor_long_schedule() ->
    Parent = self(),
    Receiver = spawn(fun() -> receive M -> Parent ! {monitor_event, M} end end),
    erlang:system_monitor(Receiver, [{long_schedule, 1}]),
    spawn(fun() -> erts_debug:dirty(normal, wait, 20) end),
    Result = receive {monitor_event, {monitor, _, long_schedule, _}} -> long_schedule
    after 1000 -> no_event
    end,
    erlang:system_monitor(undefined),
    Result.

monitor_long_gc() ->
    erts_debug:set_internal_state(available_internal_state, true),
    erts_debug:set_internal_state(test_long_gc_sleep, 10),
    Parent = self(),
    Receiver = spawn(fun() -> receive M -> Parent ! {monitor_event, M} end end),
    erlang:system_monitor(Receiver, [{long_gc, 1}]),
    spawn(fun() -> erlang:garbage_collect() end),
    Result = receive {monitor_event, {monitor, _, long_gc, _}} -> long_gc
    after 1000 -> no_event
    end,
    erlang:system_monitor(undefined),
    erts_debug:set_internal_state(test_long_gc_sleep, 0),
    erts_debug:set_internal_state(available_internal_state, false),
    Result.

monitor_long_message_queue() ->
    Parent = self(),
    Receiver = spawn(fun() -> receive M -> Parent ! {monitor_event, M} end end),
    erlang:system_monitor(Receiver, [{long_message_queue, {0, 5}}]),
    Target = spawn(fun() -> receive stop -> ok end end),
    [Target ! {data, N} || N <- lists:seq(1, 10)],
    Result = receive {monitor_event, {monitor, _, long_message_queue, true}} -> long_message_queue
    after 1000 -> no_event
    end,
    erlang:system_monitor(undefined),
    Result.

%% A target that never receives: only the schedule-out fetch of a monitored process
%% (erl_process.c FS_NON_FETCH_CNT) moves its outer queue where the monitor sees it.
monitor_long_message_queue_busy() ->
    Parent = self(),
    Receiver = spawn(fun() -> receive M -> Parent ! {monitor_event, M} end end),
    erlang:system_monitor(Receiver, [{long_message_queue, {10, 50}}]),
    Target = spawn(fun() -> busy_loop(0) end),
    [Target ! {data, N} || N <- lists:seq(1, 100)],
    Result = receive {monitor_event, {monitor, Target, long_message_queue, true}} -> long_message_queue
    after 2000 -> no_event
    end,
    erlang:system_monitor(undefined),
    exit(Target, kill),
    Result.

busy_loop(N) -> busy_loop(N + 1).

%% Up past the upper limit, down to the lower one, twice; then no event while the monitor is
%% off, and the cycle again once it is back. The monitor is system wide: only the events of
%% `Target` are kept, the harness processes of the two nodes differ.
monitor_long_message_queue_cycle() ->
    Collector = spawn(fun() -> msgq_collect([]) end),
    erlang:system_monitor(Collector, [{long_message_queue, {2, 5}}]),
    Target = spawn(fun msgq_target/0),
    Fill = fun() ->
        [Target ! {data, N} || N <- lists:seq(1, 10)],
        timer:sleep(50),
        Target ! go,
        Target ! {sync, self()},
        receive synced -> ok end
    end,
    Fill(),
    Fill(),
    erlang:system_monitor(undefined),
    Fill(),
    erlang:system_monitor(Collector, [{long_message_queue, {2, 5}}]),
    Fill(),
    erlang:system_monitor(undefined),
    timer:sleep(100),
    Collector ! {get, self()},
    receive {events, Events} -> [V || {P, V} <- Events, P =:= Target] end.

msgq_collect(Acc) ->
    receive
        {get, From} -> From ! {events, lists:reverse(Acc)};
        {monitor, P, long_message_queue, V} -> msgq_collect([{P, V} | Acc])
    end.

msgq_target() -> receive go -> msgq_drain() end.

msgq_drain() ->
    receive
        {data, _} -> msgq_drain();
        {sync, From} -> From ! synced, msgq_target()
    end.

monitor_view(undefined) -> undefined;
monitor_view({Pid, Options}) -> {is_pid(Pid), Options}.

allocator_info() ->
    Ref1 = make_ref(),
    Count1 = erts_internal:gather_alloc_histograms({std_alloc, 0, 18, 128, 0, Ref1}),
    Hist = receive {Ref1, Start, Values} -> {Start, Values} end,
    Ref2 = make_ref(),
    Count2 = erts_internal:gather_carrier_info({ets_alloc, 0, 18, 128, 0, Ref2}),
    Carriers = receive {Ref2, Values2} -> Values2 end,
    {Count1, Hist, Count2, Carriers}.

internal_state_heap_terms() ->
    erts_debug:set_internal_state(available_internal_state, true),
    Pt = erts_debug:get_internal_state(persistent_term),
    DrvBin = erts_debug:set_internal_state(binary, 10),
    DrvBinInfo = erts_debug:get_internal_state({binary_info, DrvBin}),
    {MRef, MAddr} = erts_debug:set_internal_state(make, magic_ref),
    {MAddr2, MRefc, MEmpty} = erts_debug:get_internal_state({magic_ref, MRef}),
    Atomics = atomics:new(1, []),
    {_, _, AtomicsEmpty} = erts_debug:get_internal_state({magic_ref, Atomics}),
    Colliding = erts_debug:set_internal_state(colliding_names, {foo, 3}),
    Parent = self(),
    Peer = spawn(fun() ->
        register(debug_bifs_mon_peer, self()),
        Parent ! peer_ready,
        receive stop -> ok end
    end),
    receive peer_ready -> ok end,
    true = link(Peer),
    Mon = monitor(process, debug_bifs_mon_peer),
    Links = [begin {erl_link, Type, is_pid(P), State, is_integer(Id)} end
             || {erl_link, Type, P, State, Id} <- erts_debug:get_internal_state({link_list, self()}),
                P =:= Peer],
    OriginMons = [{Type, Dir, is_reference(R), P =:= Peer, Extra}
                  || {erl_monitor, Type, Dir, R, P, Extra} <- erts_debug:get_internal_state({monitor_list, self()}),
                     R =:= Mon],
    TargetMons = [{Type, Dir, is_reference(R), P =:= self(), Extra}
                  || {erl_monitor, Type, Dir, R, P, Extra} <- erts_debug:get_internal_state({monitor_list, Peer}),
                     R =:= Mon],
    true = demonitor(Mon, [flush]),
    true = unlink(Peer),
    Peer ! stop,
    ok = erts_debug:set_internal_state(fill_heap, true),
    AfterFill = lists:sum(lists:seq(1, 50)),
    {Pt, DrvBinInfo, MAddr =:= MAddr2, MRefc, MEmpty, AtomicsEmpty,
     length(Colliding), lists:all(fun is_atom/1, Colliding),
     Links, OriginMons, TargetMons, AfterFill}.

caught(F) -> try F() of V -> {ok, V} catch error:R -> {error, R} end.
"#;

fn run(reference: &RefErl, function: &str) -> (CallResult, OwnedTerm) {
    let beam = reference
        .compile_named("debug_bifs_diff", SOURCE, &[])
        .expect("compile debug BIF fixture");
    reference
        .load("debug_bifs_diff", &beam)
        .expect("load reference");
    let expected = reference.call("debug_bifs_diff", function, &[]);
    // The fixtures flip erts_debug internal state: a node of its own.
    let actual = crate::common::peer_eval(&[], &[&beam], &format!("debug_bifs_diff:{function}()"));
    (expected, actual)
}

fn assert_reference(expected: CallResult, actual: OwnedTerm) {
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
}

fn run_vm(beam: &[u8], function: &str) -> OwnedTerm {
    // Used by the cases that re-exec this test binary as the node to abort or halt.
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, beam).expect("load VM fixture");
    vm.eval_scheduled("debug_bifs_diff", function, &[], 1)
        .unwrap_or_else(|error| panic!("{function}: {error}"))
        .term
}

#[test]
fn debug_bifs_hashmap_children_match_one_shot_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping debug BIF HAMT child test");
        return;
    };
    let beam = reference
        .compile_named("debug_bifs_diff", SOURCE, &[])
        .expect("compile map children fixture");
    // The reference runs before the node boots: the node ignores SIGCHLD (erts sys.c).
    let expression = "M=#{1=>2,2=>4,3=>6,4=>8,5=>10,6=>12,7=>14,8=>16,9=>18,10=>20,11=>22,12=>24,13=>26,14=>28,15=>30,16=>32,17=>34,18=>36,19=>38,20=>40,21=>42,22=>44,23=>46,24=>48,25=>50,26=>52,27=>54,28=>56,29=>58,30=>60,31=>62,32=>64,33=>66,34=>68,35=>70,36=>72,37=>74,38=>76,39=>78,40=>80}, io:put_chars([case is_map(C) of true->$M; false->$L end || C <- erts_internal:map_hashmap_children(M)]), halt().";
    let output = std::process::Command::new("erl")
        .args(["-noshell", "-eval", expression])
        .output_polled()
        .expect("run one-shot OTP map child probe");
    assert!(
        output.status.success(),
        "erl failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected = output.stdout;
    let actual = run_vm(&beam, "hash_children");
    let OwnedTerm::List { elems, tail } = &actual else {
        panic!("expected hashmap child kind string, got {actual:?}");
    };
    assert_eq!(**tail, OwnedTerm::Nil);
    let actual_kinds: Vec<_> = elems
        .iter()
        .map(|kind| match kind {
            OwnedTerm::Int(kind) => u8::try_from(*kind).expect("kind character"),
            other => panic!("unexpected HAMT child kind {other:?}"),
        })
        .collect();
    assert_eq!(expected, actual_kinds);
}

#[test]
fn debug_bifs_map_layout_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping debug BIF map layout test");
        return;
    };
    let (expected, actual) = run(&reference, "map_layout");
    assert_reference(expected, actual);
    let (expected, actual) = run(&reference, "bits");
    assert_reference(expected, actual);
    let (expected, actual) = run(&reference, "term_types");
    assert_reference(expected, actual);
    let (expected, actual) = run(&reference, "instructions");
    assert_reference(expected, actual);
}

#[test]
fn debug_bifs_feature_defaults_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping debug BIF feature test");
        return;
    };
    let (expected, actual) = run(&reference, "misc");
    assert_reference(expected, actual);
}

#[test]
fn debug_bifs_errors_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping debug BIF error test");
        return;
    };
    let (expected, actual) = run(&reference, "errors");
    assert_reference(expected, actual);
}

#[test]
fn debug_bifs_internal_state_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping debug BIF internal-state test");
        return;
    };
    let (expected, actual) = run(&reference, "internal_state");
    assert_reference(expected, actual);
}

#[test]
fn internal_state_get_dispatch_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping internal-state get test");
        return;
    };
    let (expected, actual) = run(&reference, "internal_state_gets");
    assert_reference(expected, actual);
}

#[test]
fn internal_state_set_dispatch_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping internal-state set test");
        return;
    };
    let (expected, actual) = run(&reference, "internal_state_sets");
    assert_reference(expected, actual);
}

#[test]
fn internal_state_tuple_get_dispatch_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping internal-state tuple-get test");
        return;
    };
    let (expected, actual) = run(&reference, "internal_state_get_tuples");
    assert_reference(expected, actual);
}

#[test]
fn debug_reader_group_maps_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping reader-group map differential test");
        return;
    };
    let (expected, actual) = run(&reference, "reader_group_maps");
    assert_reference(expected, actual);
}

#[test]
fn internal_state_remaining_tuple_dispatch_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping remaining internal-state tuple test");
        return;
    };
    let (expected, actual) = run(&reference, "internal_state_more_get_tuples");
    assert_reference(expected, actual);
}

#[test]
fn internal_state_get_ported_dispatch_matches_otp() {
    let reference = RefErl::start().expect("reference Erlang runtime");
    let (expected, actual) = run(&reference, "internal_state_get_ported");
    assert_reference(expected, actual);
}

#[test]
fn internal_state_get_ported_tuples_match_otp() {
    let reference = RefErl::start().expect("reference Erlang runtime");
    let (expected, actual) = run(&reference, "internal_state_get_ported_tuples");
    assert_reference(expected, actual);
}

#[test]
fn internal_state_match_spec_node_references_match_otp() {
    let reference = RefErl::start().expect("reference Erlang runtime");
    let (expected, actual) = run(&reference, "internal_state_match_spec_node_references");
    assert_reference(expected, actual);
}

#[test]
fn internal_state_ets_node_references_match_otp() {
    let reference = RefErl::start().expect("reference Erlang runtime");
    let (expected, actual) = run(&reference, "internal_state_ets_node_references");
    assert_reference(expected, actual);
}

#[test]
fn internal_state_set_ported_dispatch_matches_otp() {
    let reference = RefErl::start().expect("reference Erlang runtime");
    let (expected, actual) = run(&reference, "internal_state_set_ported");
    assert_reference(expected, actual);
}

#[test]
fn internal_state_multizero_timer_callbacks_match_otp() {
    let reference = RefErl::start().expect("reference Erlang runtime");
    let (expected, actual) = run(&reference, "internal_state_multizero_timer");
    assert_reference(expected, actual);
}

#[test]
fn internal_state_proc_sig_block_runs_on_target() {
    let reference = RefErl::start().expect("reference Erlang runtime");
    let (expected, actual) = run(&reference, "internal_state_proc_sig_block");
    assert_reference(expected, actual);
}

#[test]
fn internal_state_ets_and_magic_ref_dispatch_matches_otp() {
    let reference = RefErl::start().expect("reference Erlang runtime");
    let (expected, actual) = run(&reference, "internal_state_ets_and_magic_ref");
    assert_reference(expected, actual);
}

#[test]
fn persistent_term_active_table_capacity_matches_otp() {
    let reference = RefErl::start().expect("reference Erlang runtime");
    let (expected, actual) = run(&reference, "persistent_term_table");
    assert_reference(expected, actual);
}

#[test]
fn internal_state_set_remaining_dispatch_matches_otp() {
    let reference = RefErl::start().expect("reference Erlang runtime");
    let (expected, actual) = run(&reference, "internal_state_set_remaining");
    assert_reference(expected, actual);
}

#[test]
fn internal_state_fill_heap_dispatch_matches_otp() {
    let reference = RefErl::start().expect("reference Erlang runtime");
    let (expected, actual) = run(&reference, "internal_state_fill_heap");
    assert_reference(expected, actual);
}

#[test]
fn internal_state_get_remaining_tuples_dispatch_matches_otp() {
    let reference = RefErl::start().expect("reference Erlang runtime");
    let (expected, actual) = run(&reference, "internal_state_get_remaining_tuples");
    assert_reference(expected, actual);
}

#[test]
fn internal_state_invalid_arguments_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping internal-state error test");
        return;
    };
    let (expected, actual) = run(&reference, "internal_state_errors");
    assert_reference(expected, actual);
}

#[test]
fn internal_state_inconsistent_heap_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping inconsistent-heap test");
        return;
    };
    let (expected, actual) = run(&reference, "internal_state_inconsistent");
    assert_reference(expected, actual);
}

#[test]
fn internal_state_abort_matches_otp_in_child_process() {
    if std::env::var_os("ARINSAL_INTERNAL_STATE_ABORT_CHILD").is_some() {
        let Ok(reference) = RefErl::start() else {
            panic!("erl unavailable for abort child");
        };
        let beam = reference
            .compile_named("debug_bifs_diff", SOURCE, &[])
            .expect("compile abort child fixture");
        let _ = run_vm(&beam, "internal_state_abort");
        panic!("abort BIF returned");
    }
    use std::os::unix::process::ExitStatusExt;
    let output = arinsal_difftest::child::timeout()
        .args([
            "90",
            &std::env::current_exe().unwrap().display().to_string(),
            "internal_state_abort_matches_otp_in_child_process",
            "--nocapture",
        ])
        .env("ARINSAL_INTERNAL_STATE_ABORT_CHILD", "1")
        .output_polled()
        .expect("run abort child");
    assert_eq!(output.status.signal(), Some(6), "{output:?}");
    let reference = arinsal_difftest::child::timeout()
        .args(["90", "erl", "-noshell", "+S", "1", "-eval",
            "erts_debug:set_internal_state(available_internal_state,true),erts_debug:set_internal_state(abort,why)."])
        .output_polled()
        .expect("run OTP abort child");
    assert_eq!(reference.status.signal(), Some(6), "{reference:?}");
}

#[test]
fn internal_state_broken_halt_matches_otp_in_child_process() {
    if std::env::var_os("ARINSAL_INTERNAL_STATE_BROKEN_HALT_CHILD").is_some() {
        let Ok(reference) = RefErl::start() else {
            panic!("erl unavailable for broken-halt child");
        };
        let beam = reference
            .compile_named("debug_bifs_diff", SOURCE, &[])
            .expect("compile broken-halt child fixture");
        let _ = run_vm(&beam, "internal_state_broken_halt");
        panic!("broken_halt BIF returned");
    }
    let output = arinsal_difftest::child::timeout()
        .args([
            "90",
            &std::env::current_exe().unwrap().display().to_string(),
            "internal_state_broken_halt_matches_otp_in_child_process",
            "--nocapture",
        ])
        .env("ARINSAL_INTERNAL_STATE_BROKEN_HALT_CHILD", "1")
        .output_polled()
        .expect("run broken-halt child");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let reference = arinsal_difftest::child::timeout()
        .args(["90", "erl", "-noshell", "+S", "1", "-eval",
            "erts_debug:set_internal_state(available_internal_state,true),erts_debug:set_internal_state(broken_halt,why)."])
        .output_polled()
        .expect("run OTP broken-halt child");
    assert_eq!(reference.status.code(), Some(1), "{reference:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr).lines().next(),
        String::from_utf8_lossy(&reference.stderr).lines().next()
    );
}

#[test]
fn debug_bifs_system_monitor_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping debug BIF system-monitor test");
        return;
    };
    let (expected, actual) = run(&reference, "monitor");
    assert_reference(expected, actual);
    let (expected, actual) = run(&reference, "monitor_large_heap");
    assert_reference(expected, actual);
    let (expected, actual) = run(&reference, "monitor_long_schedule");
    assert_reference(expected, actual);
    let (expected, actual) = run(&reference, "monitor_long_gc");
    assert_reference(expected, actual);
    let (expected, actual) = run(&reference, "monitor_long_message_queue");
    assert_reference(expected, actual);
    let (expected, actual) = run(&reference, "monitor_long_message_queue_cycle");
    assert_reference(expected, actual);
    let (expected, actual) = run(&reference, "monitor_long_message_queue_busy");
    assert_reference(expected, actual);
}

#[test]
fn debug_bifs_allocator_info_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping debug BIF allocator-info test");
        return;
    };
    let (expected, actual) = run(&reference, "allocator_info");
    assert_reference(expected, actual);
}

#[test]
fn internal_state_heap_terms_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping internal-state heap-terms test");
        return;
    };
    let (expected, actual) = run(&reference, "internal_state_heap_terms");
    assert_reference(expected, actual);
}

/// Beyond erts: `erts_debug:get_internal_state(tier2)` reads the optimizing tier's counters,
/// created at boot by `erl_init` (`erts_tier2_init`). The loaded modules hold their image
/// sources (`image_bytes`); no region exists yet, so the region counters are zero. Like the
/// sampling counters, `compile_pending` depends on the hot sampling and is not compared.
#[test]
fn internal_state_tier2_counters_after_boot() {
    let actual = crate::common::peer_eval(
        &[],
        &[],
        "begin false = erts_debug:set_internal_state(available_internal_state, true), \
         C = erts_debug:get_internal_state(tier2), \
         {[K || {K, _} <- C], proplists:get_value(image_bytes, C) > 0, \
          proplists:get_value(compiled, C), proplists:get_value(installed, C), \
          list_to_binary(io_lib:format(\"~w\", [lists:nthtail(5, C)]))} end",
    );
    let keys = [
        "sampled",
        "hot",
        "images",
        "image_bytes",
        "compile_pending",
        "compiled",
        "excluded",
        "installed",
        "unlinks",
    ];
    let expected_keys = OwnedTerm::List {
        elems: keys.iter().map(|&k| OwnedTerm::atom(k)).collect(),
        tail: Box::new(OwnedTerm::Nil),
    };
    similar_asserts::assert_eq!(
        actual,
        OwnedTerm::Tuple(vec![
            expected_keys,
            OwnedTerm::atom("true"),
            OwnedTerm::Int(0),
            OwnedTerm::Int(0),
            OwnedTerm::Binary(
                b"[{compiled,0},{excluded,0},{installed,0},\
                  {unlinks,[{purge,0},{breakpoint,0},{nif,0},{exit_storm,0}]}]"
                    .to_vec()
            ),
        ])
    );
}
