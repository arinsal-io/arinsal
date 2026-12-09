use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

/// bif.c monitor: `{Name, Node}` of a node other than `nonode@nohost` is badarg while this node
/// is not alive, and no dist entry is created for it (`nodes(known)` stays `[nonode@nohost]`).
#[test]
fn monitor_name_node_of_a_dead_node_leaves_no_dist_entry_as_otp() {
    let reference = RefErl::start().expect("OTP 29 reference");
    let source = r#"
-module(monitor_name_node_differential).
-export([run/0]).
f(F) -> try F() catch C:R -> {C, R} end.
run() ->
    Before = nodes(known),
    R = [f(fun() -> erlang:monitor(process, {a, 'x@y'}) end),
         f(fun() -> erlang:monitor(process, {a, 'x@y'}, [{tag, t}]) end),
         f(fun() -> {is_reference(erlang:monitor(process, {nosuch, 'nonode@nohost'})), receive {'DOWN', _, process, {nosuch, 'nonode@nohost'}, Why} -> Why end} end),
         f(fun() -> erlang:monitor(process, {a, 1}) end),
         f(fun() -> erlang:monitor(process, {a, b, c}) end),
         f(fun() -> erlang:monitor(process, {1, 'x@y'}) end)],
    {R, Before, nodes(known)}.
"#;
    let beam = reference
        .compile_named("monitor_name_node_differential", source, &[])
        .unwrap();
    reference
        .load("monitor_name_node_differential", &beam)
        .unwrap();
    let expected = reference.call("monitor_name_node_differential", "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("monitor_name_node_differential", "run", &[], 1)
        .unwrap();
    assert_eq!(expected, CallResult::Ok(actual.term));
}
