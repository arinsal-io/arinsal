//! `+S` scheduler counts: system_info and the scheduler bind checks match erl for the same flags.
use arinsal_difftest::{CallResult, RefErl};

const SOURCE: &str = r#"
-module(sched_online).
-export([counts/0, spawn_order/0, wake_bound_schedulers/0, balance_busy_queues/0]).

%% A child spawned before a process the parent then wakes runs first (FIFO run queue), so the
%% child has blocked in its receive before the woken process traces it.
spawn_order() ->
    lists:sum([spawn_order_one() || _ <- lists:seq(1, 100)]).

spawn_order_one() ->
    Me = self(),
    Tr = spawn(fun L() -> receive {apply, From, F} -> From ! {r, F()}, L() end end),
    timer:sleep(1),
    P = spawn_link(erlang, apply, [fun() -> receive _ -> ok end end, []]),
    Tr ! {apply, Me, fun() -> erlang:trace(P, true, [running, {tracer, Me}]) end},
    receive {r, _} -> ok end,
    P ! hi,
    R = receive {trace, P, in, {erlang, apply, 2}} -> 1; {trace, P, in, _} -> 0
        after 1000 -> 0 end,
    unlink(P), exit(P, kill), exit(Tr, kill), R.

counts() ->
    Self = self(),
    Total = erlang:system_info(schedulers),
    Spawn = fun(N) ->
        try spawn_opt(fun() -> Self ! {done, N} end, [{scheduler, N}]) of
            _ -> receive {done, N} -> ok after 5000 -> timeout end
        catch error:R -> R end
    end,
    {[erlang:system_info(K) || K <- [schedulers, schedulers_online,
                                     dirty_cpu_schedulers, dirty_cpu_schedulers_online,
                                     dirty_io_schedulers]],
     [Spawn(N) || N <- [0, 1, Total, Total + 1]]}.

wake_bound_schedulers() ->
    process_flag(scheduler, 1),
    Parent = self(),
    Children = [spawn_opt(fun() ->
        Parent ! {ready, self()},
        receive wake -> Parent ! {done, N, erlang:system_info(scheduler_id)} end
    end, [{scheduler, N}]) || N <- [2, 3, 4]],
    [receive {ready, Pid} -> ok end || Pid <- Children],
    Before = erlang:system_flag(schedulers_online, 1),
    [Pid ! wake || Pid <- Children],
    Offline = erlang:system_info(schedulers_online),
    Previous = erlang:system_flag(schedulers_online, Before),
    Results = [receive {done, N, Scheduler} -> Scheduler end || N <- [2, 3, 4]],
    {Before, Offline, Previous, Results}.

balance_busy_queues() ->
    process_flag(scheduler, 1),
    erts_debug:set_internal_state(available_internal_state, true),
    Before = erts_debug:get_internal_state(nbalance),
    Parent = self(),
    Children = [spawn_link(fun() ->
        spin(250000),
        Parent ! {done, self()}
    end) || _ <- lists:seq(1, 32)],
    spin(12000000),
    [receive {done, Pid} -> ok end || Pid <- Children],
    erts_debug:get_internal_state(nbalance) > Before.

spin(0) -> ok;
spin(N) -> spin(N - 1).
"#;

#[test]
fn sched_online_spawned_child_runs_before_a_later_woken_process() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping spawn order test");
        return;
    };
    let beam = reference
        .compile_named("sched_online", SOURCE, &[])
        .expect("compile fixture");
    reference
        .load("sched_online", &beam)
        .expect("load reference");
    let expected = reference.call("sched_online", "spawn_order", &[]);
    let actual = crate::common::peer_eval(&[], &[&beam], "sched_online:spawn_order()");
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
}

#[test]
fn wake_bound_schedulers_after_online_change_matches_erts() {
    let flags = ["+S", "4:4", "+swt", "very_low", "+sws", "legacy"];
    let reference = RefErl::start_with_erl_args(&flags).expect("OTP 29.1.1 reference");
    let beam = reference
        .compile_named("sched_online", SOURCE, &[])
        .unwrap();
    reference.load("sched_online", &beam).unwrap();
    let expected = reference.call("sched_online", "wake_bound_schedulers", &[]);
    let actual = crate::common::peer_eval(&flags, &[&beam], "sched_online:wake_bound_schedulers()");
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
}

#[test]
fn balance_busy_run_queues_matches_erts() {
    for (flags, balances) in [
        (&["+S", "1:1"][..], "false"),
        (&["+S", "4:4"][..], "true"),
        (&["+S", "4:4", "+sub", "true"][..], "true"),
        (&["+S", "4:4", "+sfwi", "1"][..], "true"),
    ] {
        let reference = RefErl::start_with_erl_args(flags).expect("OTP 29.1.1 reference");
        let beam = reference
            .compile_named("sched_online", SOURCE, &[])
            .unwrap();
        reference.load("sched_online", &beam).unwrap();
        let expected = reference.call("sched_online", "balance_busy_queues", &[]);
        similar_asserts::assert_eq!(
            expected,
            CallResult::Ok(arinsal_etf::OwnedTerm::Atom(balances.into()))
        );
        let actual =
            crate::common::peer_eval(flags, &[&beam], "sched_online:balance_busy_queues()");
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
    }
}
