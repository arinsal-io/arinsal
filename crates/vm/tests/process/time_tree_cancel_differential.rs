use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;

const SOURCE: &str = r#"
-module(time_tree_cancel_diff).
-export([run/0]).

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
    vm.load_bytes(&beam)
        .expect("load high-level timer-tree differential");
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
