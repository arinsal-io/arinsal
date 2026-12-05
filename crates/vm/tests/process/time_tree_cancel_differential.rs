use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;

const SOURCE: &str = r#"
-module(time_tree_cancel_diff).
-export([run/0, reference_words/0]).

run() ->
    Deadline = erlang:monotonic_time(millisecond) + 134217728 + 60000,
    Timers = [erlang:send_after(Deadline, self(), N, [{abs, true}]) || N <- lists:seq(1, 205)],
    Future = lists:all(fun(Timer) ->
        case erlang:read_timer(Timer) of
            Remaining when is_integer(Remaining) -> Remaining > 134217728;
            _ -> false
        end
    end, Timers),
    [Representative | SameTime] = Timers,
    RepresentativeCanceled = is_integer(erlang:cancel_timer(Representative)),
    SameTimeCanceled = lists:all(fun(Timer) -> is_integer(erlang:cancel_timer(Timer)) end, SameTime),
    {length(Timers), Future, RepresentativeCanceled, SameTimeCanceled}.

reference_words() ->
    process_flag(scheduler, 1),
    Ref = erlang:send_after(60000, unregistered_timer_receiver, tick),
    Binary = term_to_binary(Ref),
    PrefixSize = byte_size(Binary) - 4,
    <<Prefix:PrefixSize/binary, High:32>> = Binary,
    OtherRef = binary_to_term(<<Prefix/binary, (High bxor 16#80000000):32>>),
    Local = erlang:read_timer(OtherRef),
    process_flag(scheduler, 2),
    receive after 1 -> ok end,
    Remote = erlang:read_timer(OtherRef),
    ok = erlang:cancel_timer(OtherRef, [{async, true}]),
    Async = receive {cancel_timer, OtherRef, Left} -> Left after 5000 -> timeout end,
    {Ref =/= OtherRef, Local, Remote, Async, is_integer(erlang:cancel_timer(Ref))}.
"#;

#[test]
fn same_deadline_high_level_timers_cancel_like_erts() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping high-level timer-tree differential");
        return;
    };
    let beam = reference
        .compile_named("time_tree_cancel_diff", SOURCE, &[])
        .expect("compile high-level timer-tree differential");
    reference
        .load("time_tree_cancel_diff", &beam)
        .expect("load high-level timer-tree differential");
    let expected = reference.call("time_tree_cancel_diff", "run", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load high-level timer-tree differential");
    let actual = vm
        .eval_scheduled("time_tree_cancel_diff", "run", &[], 2)
        .expect("run high-level timer-tree differential")
        .term;

    let result = OwnedTerm::Tuple(vec![
        OwnedTerm::Int(205),
        OwnedTerm::atom("true"),
        OwnedTerm::atom("true"),
        OwnedTerm::atom("true"),
    ]);
    similar_asserts::assert_eq!(expected, CallResult::Ok(result.clone()));
    similar_asserts::assert_eq!(
        expected,
        CallResult::Ok(actual),
        "high-level timer-tree cancellation"
    );
}

#[test]
fn bif_timer_reference_lookup_and_remote_reply_preserve_all_words() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping timer reference differential");
        return;
    };
    let beam = reference
        .compile_named("time_tree_cancel_diff", SOURCE, &[])
        .expect("compile timer reference differential");
    reference
        .load("time_tree_cancel_diff", &beam)
        .expect("load timer reference differential");
    let expected = reference.call("time_tree_cancel_diff", "reference_words", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load timer reference differential");
    let actual = vm
        .eval_scheduled("time_tree_cancel_diff", "reference_words", &[], 2)
        .expect("run timer reference differential")
        .term;

    let result = OwnedTerm::Tuple(
        ["true", "false", "false", "false", "true"]
            .into_iter()
            .map(OwnedTerm::atom)
            .collect(),
    );
    similar_asserts::assert_eq!(expected, CallResult::Ok(result));
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
}
