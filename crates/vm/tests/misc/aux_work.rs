use arinsal_difftest::child::CommandExt as _;
use arinsal_difftest::{CallOptions, CallResult, RefErl};
use arinsal_etf::{EncodeOptions, OwnedTerm, decode, encode};
use similar_asserts::assert_eq;

const DEBUG_WAIT_TEMPLATE: &str = r#"-module(aux_work_debug_wait).
        -export([run/0]).
        run() ->
            erts_debug:set_internal_state(available_internal_state, true),
            Parent = self(),
            _ = spawn(fun() ->
                Results = [erts_debug:set_internal_state(wait, Kind)
                           || Kind <- [aux_work, deallocations, timer_cancellations,
                                       thread_progress, aux_work]],
                Parent ! {wait_completed, Results}
            end),
            receive {wait_completed, Results} -> Results after 5000 -> timeout end."#;

/// The fixture with its hang limit stretched by the machine's emulation factor: it bounds a
/// wait that never completes, not a measured time.
fn debug_wait_source() -> String {
    DEBUG_WAIT_TEMPLATE.replace(
        "after 5000 ->",
        &format!("after {} ->", 5000 * arinsal_difftest::timeout_scale()),
    )
}

#[test]
fn aux_work_debug_wait_returns_after_scheduler_auxiliary_work() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping aux_work debug-wait differential test");
        return;
    };
    let beam = reference
        .compile_named("aux_work_debug_wait", &debug_wait_source(), &[])
        .unwrap();
    reference.load("aux_work_debug_wait", &beam).unwrap();
    let expected = reference.call("aux_work_debug_wait", "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("aux_work_debug_wait", "run", &[], 2)
        .unwrap();
    let canonical = decode(&encode(&actual.term, EncodeOptions::default())).unwrap();
    assert_eq!(expected, CallResult::Ok(canonical));
}

#[test]
fn aux_work_debug_wait_includes_dirty_allocator_threads() {
    let flags = ["+S", "2:2", "+SDcpu", "1", "+Mdai", "2"];
    let reference = RefErl::start_with_erl_args(&flags).expect("start OTP reference node");
    let beam = reference
        .compile_named("aux_work_debug_wait", &debug_wait_source(), &[])
        .unwrap();
    reference.load("aux_work_debug_wait", &beam).unwrap();
    let expected = reference.call("aux_work_debug_wait", "run", &[]);
    let completed = OwnedTerm::list(vec![OwnedTerm::Atom("ok".into()); 5]);
    assert_eq!(expected, CallResult::Ok(completed));
    let actual = crate::common::peer_eval(&flags, &[&beam], "aux_work_debug_wait:run()");
    assert_eq!(expected, CallResult::Ok(actual));
}

#[test]
fn aux_work_allocator_replies_match_erts_shapes() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping aux_work allocator differential test");
        return;
    };
    let source = r#"-module(aux_work_allocator).
        -export([run/0]).
        run() ->
            {lists:sort([K || {K, _} <- erlang:memory()]),
             lists:sort([K || {K, _} <- erlang:memory([total, processes, system, atom,
                                                       atom_used, binary, code, ets])])}."#;
    let beam = reference
        .compile_named("aux_work_allocator", source, &[])
        .unwrap();
    reference.load("aux_work_allocator", &beam).unwrap();
    let expected = reference.call("aux_work_allocator", "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("aux_work_allocator", "run", &[], 2)
        .unwrap();
    let canonical = decode(&encode(&actual.term, EncodeOptions::default())).unwrap();
    assert_eq!(expected, CallResult::Ok(canonical));
}

const ALLOC_INFO_SOURCE: &str = r#"
    -module(aux_work_alloc_info).
    -export([dispatch/0, shapes/1, mmap_info/0, dynamic_sbct/0, debug_memory/0]).

    dynamic_sbct() ->
        A = ets_alloc,
        TooSmall = erlang:system_flag(erts_alloc, {A, sbct, 100}),
        Changed = erlang:system_flag(erts_alloc, {A, sbct, 8192}),
        {TooSmall, Changed,
         [{Ix, proplists:get_value(sbct, proplists:get_value(options, Info))}
          || {instance, Ix, Info} <- erlang:system_info({allocator, A})]}.

    debug_memory() ->
        process_flag(scheduler, 1),
        erts_debug:set_internal_state(available_internal_state, true),
        Parent = self(),
        Pid = spawn_opt(fun() ->
            Bins = [binary:copy(<<1>>, 8192) || _ <- lists:seq(1, 128)],
            Parent ! ready,
            receive stop -> Parent ! {done, length(Bins)} end
        end, [{scheduler, 2}]),
        receive ready -> ok end,
        Memory = erts_debug:get_internal_state(memory),
        Pid ! stop,
        receive {done, 128} -> ok end,
        {lists:sort([Key || {Key, _} <- Memory]),
         proplists:get_value(binary, Memory) >= 128 * 8192}.

    mmap_info() ->
        {_, _, _, Options} = erlang:system_info(allocator),
        {erts_mmap, MmapOptions} = lists:keyfind(erts_mmap, 1, Options),
        {mmap_shape(erlang:system_info({allocator, erts_mmap})),
         erlang:system_info({allocator_sizes, erts_mmap}),
         mmap_shape(MmapOptions)}.

    mmap_shape({Key, Value}) -> {Key, mmap_shape(Value)};
    mmap_shape(Value) when is_list(Value) -> lists:map(fun mmap_shape/1, Value);
    mmap_shape(Value) when is_integer(Value) -> integer;
    mmap_shape(Value) -> Value.

    dispatch() ->
        process_flag(scheduler, 1),
        Ref = make_ref(),
        Names = [temp_alloc, sys_alloc, test_alloc],
        Accepted = erlang:system_info({allocator, Ref, Names}),
        Replies = lists:sort(collect(Ref, erts_internal:no_aux_work_threads() - 1)),
        Sizes = erlang:system_info({allocator_sizes, sys_alloc}),
        Trapped = erlang:system_info({allocator, Names}),
        Invalid = [query(S) || S <- [{allocator, unknown_round4_alloc}, {allocator, 42},
                  {allocator, []}, {allocator, Ref, [sys_alloc, sys_alloc]},
                  {allocator, Ref, [sys_alloc, 42]}, {allocator, Ref, [sys_alloc | bad_tail]},
                  {allocator, not_a_ref, [sys_alloc]}, {allocator, Ref, []}]],
        {Accepted, Replies, Sizes,
         [{A, instances(A, Infos, [])} || {A, Infos} <- Trapped], Invalid}.

    collect(_Ref, 0) -> [];
    collect(Ref, N) ->
        receive
            {Ref, Ix, Data} -> [{Ix, [entry_shape(E) || E <- Data]} | collect(Ref, N-1)]
        after 5000 -> error({allocator_replies_missing, N})
        end.

    entry_shape({A, Ix, Info}) -> {A, Ix, shape(A, Info)};
    entry_shape({A, false}) -> {A, false}.

    query(S) ->
        try erlang:system_info(S) of Result -> Result
        catch error:Reason -> Reason
        end.

    shapes(IsOtp) ->
        Names = erlang:system_info(alloc_util_allocators) ++ [mseg_alloc, sys_alloc, alloc_util],
        [{A, instances(A, erlang:system_info({allocator, A}), deferred(A, IsOtp))} || A <- Names].

    %% ALLOC-FIX-TYPES-1 is the only exception to comparing all section keys.
    deferred(fix_alloc, true) ->
        [receive_marker_block, nsched_magic_ref_entry, nsched_pid_ref_entry,
         driver_select_data_state, enif_select_data_state];
    deferred(_, _) -> [].

    instances(_A, false, _) -> false;
    instances(A, Infos, Deferred) ->
        lists:map(fun({instance, Ix, Info}) ->
            {instance, Ix, [section(A, S, Deferred) || S <- Info]}
        end, Infos).

    section(A, {fix_types, Types}, Deferred) ->
        {fix_types, shape(A, lists:filter(
            fun(T) -> not lists:member(element(1, T), Deferred) end, Types))};
    section(A, Section, _) -> shape(A, Section).

    %% The entries in a blocks list depend on the observed allocation history.
    %% Check each live entry's keys and tuple arities before comparing its enclosing section.
    shape(A, {blocks, Blocks}) ->
        lists:foreach(fun
            ({A0, [{count, N, NM, NE}, {size, B, BM, BE}]})
                    when A0 =:= A, is_integer(N), is_integer(NM), is_integer(NE),
                         is_integer(B), is_integer(BM), is_integer(BE) -> ok;
            ({A0, [{count, N}, {size, B}]})
                    when A0 =:= A, is_integer(N), is_integer(B) -> ok;
            (Other) -> error({unexpected_allocator_blocks, A, Other})
        end, Blocks),
        {blocks, allocation_history};
    shape(A, T) when is_tuple(T) -> list_to_tuple([shape(A, E) || E <- tuple_to_list(T)]);
    shape(A, [H|T]) -> [shape(A, H)|shape(A, T)];
    shape(_A, N) when is_number(N) -> number;
    shape(_A, T) -> T.
"#;

#[test]
fn aux_work_allocator_dispatch_matches_erts() {
    alloc_info_differential("dispatch", &[], &[]);
}

#[test]
fn aux_work_allocator_full_info_shapes_match_erts() {
    alloc_info_differential(
        "shapes",
        &[OwnedTerm::Atom("true".into())],
        &[arinsal_term::Term::atom(arinsal_term::atoms::FALSE)],
    );
}

#[test]
fn system_info_allocator_mmap_reply_shapes_match_erts() {
    alloc_info_differential("mmap_info", &[], &[]);
}

#[test]
fn aux_work_allocator_dynamic_sbct_matches_erts() {
    alloc_info_differential("dynamic_sbct", &[], &[]);
}

#[test]
fn aux_work_allocator_debug_memory_matches_erts() {
    alloc_info_differential("debug_memory", &[], &[]);
}

#[test]
fn aux_work_allocator_replies_include_dirty_allocator_instances() {
    let flags = ["+S", "2:2", "+SDcpu", "1", "+Mdai", "2"];
    let reference = RefErl::start_with_erl_args(&flags).expect("start OTP reference node");
    let module = "aux_work_alloc_info";
    let beam = reference
        .compile_named(module, ALLOC_INFO_SOURCE, &[])
        .unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, "dispatch", &[]);
    let actual = crate::common::peer_eval(&flags, &[&beam], "aux_work_alloc_info:dispatch()");
    assert_eq!(expected, CallResult::Ok(actual));
}

fn alloc_info_differential(function: &str, erl_args: &[OwnedTerm], args: &[arinsal_term::Term]) {
    let Ok(reference) = RefErl::start_with_erl_args(&["+S", "2:2"]) else {
        eprintln!("erl unavailable; skipping allocator info differential");
        return;
    };
    let module = "aux_work_alloc_info";
    let beam = reference
        .compile_named(module, ALLOC_INFO_SOURCE, &[])
        .unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, function, erl_args);
    assert!(matches!(expected, CallResult::Ok(_)), "{expected:?}");

    crate::common::Vm::request_eval_plus_s(2);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled(module, function, args, 2).unwrap();
    let canonical = decode(&encode(&actual.term, EncodeOptions::default())).unwrap();
    assert_eq!(expected, CallResult::Ok(canonical));
}

#[test]
fn aux_work_async_timer_cancel_reply_matches_erts() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping aux_work async-cancel differential test");
        return;
    };
    let source = r#"-module(aux_work_async_timer_cancel).
        -export([run/0]).
        run() ->
            process_flag(scheduler, 1),
            Ref = erlang:start_timer(10000, self(), timer_message),
            process_flag(scheduler, 2),
            ok = erlang:read_timer(Ref, [{async, true}]),
            ok = erlang:cancel_timer(Ref, [{async, true}, {info, true}]),
            ok = erlang:read_timer(Ref, [{async, true}]),
            First = receive {read_timer, Ref, V1} -> V1 after 5000 -> timeout end,
            Remaining = receive {cancel_timer, Ref, V2} -> V2 after 5000 -> timeout end,
            Last = receive {read_timer, Ref, V3} -> V3 after 5000 -> timeout end,
            ExpiredRef = erlang:start_timer(1, self(), expired_timer_message),
            receive {timeout, ExpiredRef, expired_timer_message} -> ok
            after 5000 -> timeout end,
            ok = erlang:cancel_timer(ExpiredRef, [{async, true}, {info, true}]),
            ExpiredReply = receive {cancel_timer, ExpiredRef, V4} -> V4
                           after 5000 -> timeout end,
            is_integer(First) andalso is_integer(Remaining) andalso Last =:= false
                andalso ExpiredReply =:= false
                andalso (First =:= Remaining orelse First =:= Remaining + 1)."#;
    let beam = reference
        .compile_named("aux_work_async_timer_cancel", source, &[])
        .unwrap();
    reference
        .load("aux_work_async_timer_cancel", &beam)
        .unwrap();
    let expected = reference.call("aux_work_async_timer_cancel", "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("aux_work_async_timer_cancel", "run", &[], 2)
        .unwrap();
    let canonical = decode(&encode(&actual.term, EncodeOptions::default())).unwrap();
    assert_eq!(expected, CallResult::Ok(canonical));
}

#[test]
fn aux_work_bulk_cross_scheduler_timer_cancellation_matches_erts() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping aux_work bulk-cancel differential test");
        return;
    };
    let source = r#"-module(aux_work_bulk_timer_cancel).
        -export([run/0]).
        run() ->
            Refs = [begin
                process_flag(scheduler, (I rem 2) + 1),
                erlang:start_timer(10000, self(), I)
            end || I <- lists:seq(1, 2408)],
            process_flag(scheduler, 1),
            lists:foreach(fun(Ref) ->
                ok = erlang:cancel_timer(Ref, [{async, true}, {info, true}])
            end, Refs),
            collect(length(Refs), 0).
        collect(0, Count) -> Count;
        collect(N, Count) ->
            receive
                {cancel_timer, _Ref, Remaining} when is_integer(Remaining) ->
                    collect(N - 1, Count + 1)
            after 30000 -> timeout end."#;
    let beam = reference
        .compile_named("aux_work_bulk_timer_cancel", source, &[])
        .unwrap();
    reference.load("aux_work_bulk_timer_cancel", &beam).unwrap();
    let expected = reference.call("aux_work_bulk_timer_cancel", "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("aux_work_bulk_timer_cancel", "run", &[], 2)
        .unwrap();
    let canonical = decode(&encode(&actual.term, EncodeOptions::default())).unwrap();
    assert_eq!(expected, CallResult::Ok(canonical));
}

#[test]
fn aux_work_abs_timer_cancellation_at_deadline_matches_erts() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping aux_work deadline-cancel differential test");
        return;
    };
    let source = r#"-module(aux_work_deadline_timer_cancel).
        -export([run/0]).
        run() ->
            SchedulersOnline = erlang:system_info(schedulers_online),
            SchedulersToUse = erlang:max(1, erlang:min(8, SchedulersOnline) - 1),
            PerScheduler = (100 * 3 + 1),
            Count = PerScheduler * SchedulersToUse,
            TimeoutAt = erlang:monotonic_time(millisecond) + 3000,
            Refs = [begin
                SchedulerId = ((I div PerScheduler) rem SchedulersToUse) + 2,
                process_flag(scheduler, SchedulerId),
                erlang:start_timer(TimeoutAt, self(), timer_message, [{abs, true}])
            end || I <- lists:seq(1, Count)],
            process_flag(scheduler, 1),
            BeginCancel = TimeoutAt * 1000 - 500,
            busy_wait_until(fun() ->
                erlang:monotonic_time(microsecond) >= BeginCancel
            end),
            lists:foreach(fun(Ref) ->
                ok = erlang:cancel_timer(Ref, [{async, true}, {info, true}])
            end, Refs),
            collect(Count, 0, 0).
        busy_wait_until(Predicate) ->
            case Predicate() of true -> ok; false -> busy_wait_until(Predicate) end.
        collect(0, Timeouts, Cancels) -> {Timeouts, Cancels};
        collect(N, Timeouts, Cancels) ->
            receive
                {timeout, Ref, timer_message} ->
                    receive {cancel_timer, Ref, false} ->
                        collect(N - 1, Timeouts + 1, Cancels)
                    end;
                {cancel_timer, Ref, false} ->
                    receive {timeout, Ref, timer_message} ->
                        collect(N - 1, Timeouts + 1, Cancels)
                    end;
                {cancel_timer, Ref, Remaining} when is_integer(Remaining) ->
                    collect(N - 1, Timeouts, Cancels + 1)
            after 15000 -> timeout end."#;
    let beam = reference
        .compile_named("aux_work_deadline_timer_cancel", source, &[])
        .unwrap();
    reference
        .load("aux_work_deadline_timer_cancel", &beam)
        .unwrap();
    let expected = reference.call("aux_work_deadline_timer_cancel", "run", &[]);
    eprintln!("reference deadline-cancel result: {expected:?}");
    eprintln!("starting Arinsal deadline-cancel run");
    // Timer wheel latency depends on an idle node: a node of its own.
    let actual = crate::common::peer_eval(&[], &[&beam], "aux_work_deadline_timer_cancel:run()");
    let canonical = decode(&encode(&actual, EncodeOptions::default())).unwrap();
    // How many timers beat their cancellation depends on thread wake-up latency; erts and
    // Arinsal must agree that every timer ended exactly once, as a timeout or as a cancel.
    let total = |value: &OwnedTerm| match value {
        OwnedTerm::Tuple(parts) => parts
            .iter()
            .map(|part| match part {
                OwnedTerm::Int(count) => *count,
                _ => -1,
            })
            .sum::<i64>(),
        _ => -1,
    };
    let CallResult::Ok(expected_term) = &expected else {
        panic!("reference failed: {expected:?}");
    };
    assert!(total(expected_term) > 0);
    assert_eq!(total(expected_term), total(&canonical));
}

#[test]
fn aux_work_short_bif_timers_are_outside_fix_alloc() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping aux_work short-timer differential test");
        return;
    };
    // A BIF timer under 5 s is a `bif_timer_pre` block; fix_alloc only counts the others.
    let source = r#"-module(aux_work_short_timers).
        -export([run/0]).
        run() ->
            erts_debug:set_internal_state(available_internal_state, true),
            _ = mem(),
            Base = mem(),
            First = erlang:start_timer(100000000, self(), x),
            One = mem() - Base,
            Short = [erlang:start_timer(T, self(), x) || T <- [1000, 4000, 4999]],
            AfterShort = (mem() - Base) div One,
            Long = [erlang:start_timer(T, self(), x) || T <- [5000, 60000, 100000]],
            AfterLong = (mem() - Base) div One,
            _ = [erlang:cancel_timer(R) || R <- [First | Short ++ Long]],
            {One > 0, AfterShort, AfterLong, mem() - Base}.
        mem() ->
            erts_debug:set_internal_state(wait, timer_cancellations),
            erts_debug:set_internal_state(wait, deallocations),
            Ref = make_ref(),
            erlang:system_info({memory_internal, Ref, [fix_alloc]}),
            mem_recv(erts_internal:no_aux_work_threads() - 1, Ref, 0).
        mem_recv(0, _Ref, Used) -> Used;
        mem_recv(N, Ref, Used) ->
            receive {Ref, _, Instances} ->
                mem_recv(N - 1, Ref, lists:foldl(fun mem_instance/2, Used, Instances))
            after 5000 -> exit(memory_internal_timeout) end.
        mem_instance({fix_alloc, _, Info}, Used) ->
            case lists:keyfind(fix_types, 1, Info) of
                {fix_types, Types} -> Used + mem_types(Types);
                {fix_types, Mask, Types} -> (Used + mem_types(Types)) band Mask
            end.
        mem_types(Types) ->
            lists:sum([Used || {bif_timer, _Allocated, Used} <- Types])."#;
    let beam = reference
        .compile_named("aux_work_short_timers", source, &[])
        .unwrap();
    reference.load("aux_work_short_timers", &beam).unwrap();
    let expected = reference.call("aux_work_short_timers", "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("aux_work_short_timers", "run", &[], 2)
        .unwrap();
    let canonical = decode(&encode(&actual.term, EncodeOptions::default())).unwrap();
    assert_eq!(expected, CallResult::Ok(canonical));
}

#[test]
fn aux_work_process_exit_cancels_owned_timer_memory() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping aux_work timer memory differential test");
        return;
    };
    let source = r#"-module(aux_work_timer_memory).
        -export([run/0]).
        run() ->
            erts_debug:set_internal_state(available_internal_state, true),
            %% One whole owner cycle before the baseline.
            warm_up(),
            Baseline = mem(),
            Parent = self(),
            Pid = spawn(fun() -> start_owner(Parent) end),
            receive timers_started -> ok after 30000 -> exit(start_timeout) end,
            During = mem(),
            Larger = During > Baseline,
            stop_owner(Pid),
            RestoreDeadline = erlang:monotonic_time(millisecond) + 60000,
            Restored = wait_until(fun() -> mem() =:= Baseline end, RestoreDeadline),
            {Larger, Restored}.
        warm_up() ->
            Parent = self(),
            Pid = spawn(fun() -> start_owner(Parent) end),
            receive timers_started -> ok after 30000 -> exit(warmup_start_timeout) end,
            stop_owner(Pid),
            _ = mem(),
            ok.
        start_owner(Parent) ->
            Online = 2,
            lists:foreach(fun(I) ->
                process_flag(scheduler, (I rem Online) + 1),
                erlang:start_timer((1 bsl 28) + I * 10, self(), timer_message)
            end, lists:seq(1, 301 * Online)),
            Parent ! timers_started,
            receive after infinity -> ok end.
        stop_owner(Pid) ->
            Monitor = erlang:monitor(process, Pid),
            exit(Pid, kill),
            receive {'DOWN', Monitor, process, Pid, killed} -> ok
            after 30000 -> exit(process_exit_timeout) end.
        %% erts/emulator/test/timer_bif_SUITE.erl mem/0: the used bytes of every
        %% allocator instance. The requesting scheduler's reply also holds the
        %% global instance; allocated bytes include the free fix-block cache.
        mem() ->
            erts_debug:set_internal_state(wait, timer_cancellations),
            erts_debug:set_internal_state(wait, deallocations),
            Ref = make_ref(),
            erlang:system_info({memory_internal, Ref, [fix_alloc]}),
            mem_recv(erts_internal:no_aux_work_threads() - 1, Ref, 0).
        mem_recv(0, _Ref, Used) -> Used;
        mem_recv(N, Ref, Used) ->
            receive {Ref, _, Instances} ->
                mem_recv(N - 1, Ref, lists:foldl(fun mem_instance/2, Used, Instances))
            after 5000 -> exit(memory_internal_timeout) end.
        mem_instance({fix_alloc, _, Info}, Used) ->
            case lists:keyfind(fix_types, 1, Info) of
                {fix_types, Types} -> Used + mem_types(Types);
                {fix_types, Mask, Types} -> (Used + mem_types(Types)) band Mask
            end.
        mem_types(Types) ->
            lists:sum([Used || {Type, _Allocated, Used} <- Types,
                Type =:= bif_timer orelse Type =:= accessor_bif_timer]).
        wait_until(Predicate, Deadline) ->
            case catch Predicate() of
                true -> true;
                _ ->
                    case erlang:monotonic_time(millisecond) >= Deadline of
                        true -> false;
                        false -> timer:sleep(5), wait_until(Predicate, Deadline)
                    end
            end."#;
    let beam = reference
        .compile_named("aux_work_timer_memory", source, &[])
        .unwrap();
    reference.load("aux_work_timer_memory", &beam).unwrap();
    let expected = reference
        .call_opts(
            "aux_work_timer_memory",
            "run",
            &[],
            &CallOptions {
                timeout_ms: Some(120_000),
                ..CallOptions::default()
            },
        )
        .result;
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("aux_work_timer_memory", "run", &[], 2)
        .unwrap();
    let canonical = decode(&encode(&actual.term, EncodeOptions::default())).unwrap();
    assert_eq!(expected, CallResult::Ok(canonical));
}

#[test]
fn no_aux_work_threads_is_schedulers_plus_one_without_mdai() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping no_aux default differential");
        return;
    };
    let source = r#"-module(no_aux_default).
        -export([run/0]).
        run() ->
            erts_internal:no_aux_work_threads() =:= erlang:system_info(schedulers) + 1."#;
    let beam = reference
        .compile_named("no_aux_default", source, &[])
        .unwrap();
    reference.load("no_aux_default", &beam).unwrap();
    let expected = reference.call("no_aux_default", "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled("no_aux_default", "run", &[], 1).unwrap();
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn no_aux_work_threads_counts_dirty_alloc_instances() {
    let flags: &[&str] = &["+S", "2", "+SDcpu", "1", "+Mdai", "2"];
    let Some(want) = no_aux_probe("erl", flags) else {
        eprintln!("erl unavailable; skipping no_aux +Mdai differential");
        return;
    };
    let Some(got) = no_aux_probe("arinsal", flags) else {
        eprintln!("arinsal CLI not built; skipping no_aux +Mdai differential");
        return;
    };
    similar_asserts::assert_eq!(got, want, "+S 2 +SDcpu 1 +Mdai 2");
}

fn no_aux_probe(runtime: &str, flags: &[&str]) -> Option<String> {
    use std::path::Path;
    let mut command = if runtime == "erl" {
        arinsal_difftest::reference::erl()?
    } else {
        let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/arinsal");
        if !bin.is_file() {
            return None;
        }
        let mut command = arinsal_difftest::child::timeout();
        command.arg("30").arg(bin);
        command
    };
    let output = command
        .arg("-noshell")
        .args(flags)
        .args([
            "-eval",
            "io:format(\"~p\", [erts_internal:no_aux_work_threads()]), halt().",
        ])
        .env("ERL_AFLAGS", "")
        .env("ERL_FLAGS", "")
        .env("ERL_ZFLAGS", "")
        .env("ERL_OTP29_FLAGS", "")
        .env("ERL_CRASH_DUMP", "/dev/null")
        .output_polled()
        .ok()?;
    if !output.status.success() {
        eprintln!(
            "{runtime} {flags:?} exited {:?}: {}{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// `erts_allocator_options` and the `options` section of every instance, as the `+M` switches
/// left them.
const ALLOC_OPTIONS_SOURCE: &str = r#"-module(alloc_options).
    -export([run/0]).
    run() ->
        {_, _, Features, Settings} = erlang:system_info(allocator),
        {Features, Settings,
         [{A, [{Ix, proplists:get_value(options, I)} || {instance, Ix, I} <- Infos]}
          || A <- erlang:system_info(alloc_util_allocators),
             Infos <- [erlang:system_info({allocator, A})], is_list(Infos)]}."#;

fn allocator_options_differential(flags: &[&str]) {
    let reference = RefErl::start_with_erl_args(flags).expect("start OTP reference node");
    let beam = reference
        .compile_named("alloc_options", ALLOC_OPTIONS_SOURCE, &[])
        .unwrap();
    reference.load("alloc_options", &beam).unwrap();
    let expected = reference.call("alloc_options", "run", &[]);
    assert!(matches!(expected, CallResult::Ok(_)), "{expected:?}");
    let actual = crate::common::peer_eval(flags, &[&beam], "alloc_options:run()");
    assert_eq!(expected, CallResult::Ok(actual));
}

#[test]
fn system_info_allocator_options_match_erts() {
    allocator_options_differential(&["+S", "2:2"]);
}

#[test]
fn system_info_allocator_options_follow_switches_like_erts() {
    allocator_options_differential(&[
        "+S",
        "4:4",
        "+MEmmbcs",
        "64",
        "+MBlmbcs",
        "1000",
        "+MTas",
        "bf",
        "+MHas",
        "af",
        "+MZe",
        "true",
        "+MEmmmbc",
        "5",
        "+MEasbcst",
        "18014398509481984",
        "+MBatags",
        "code",
        "+MTramv",
        "true",
        "+MSmbsd",
        "7",
        "+MDt",
        "false",
        "+MEcp",
        "@",
        "+MBacul",
        "30",
        "+MBacnl",
        "5",
        "+MRe",
        "false",
        "+MLas",
        "gf",
        "+MFas",
        "aoffcaobf",
    ]);
}

#[test]
fn system_info_allocator_options_after_mea_match_erts() {
    allocator_options_differential(&["+S", "2:2", "+Mea", "max", "+MIas", "bf"]);
}

#[test]
fn system_info_allocator_options_ageff_and_chaosff_match_erts() {
    allocator_options_differential(&[
        "+S",
        "4:4",
        "+MZe",
        "true",
        "+MZas",
        "chaosff",
        "+MEas",
        "ageffcaoff",
        "+MBas",
        "ageffcaobf",
        "+MHas",
        "ageffcbf",
    ]);
}
