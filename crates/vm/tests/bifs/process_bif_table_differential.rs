//! JIT-path check that the former process_bif_light MFAs run as table bodies.
//!
//! x86 boot is still blocked by `yield_executor_bif` (`persistent_term:put/2` reads
//! `c_p->current`, which x86 `call_light_bif_shared` never sets). The scheduled
//! fixture therefore runs on aarch64, where the ARM fragment stores current.

#![cfg(target_arch = "aarch64")]

use arinsal_difftest::{CallResult, RefErl};

const SOURCE: &str = r#"
-module(process_bif_table_diff).
-export([run/0]).

run() ->
    Dt = {erlang:dt_get_tag(), erlang:dt_get_tag_data(),
          erlang:dt_put_tag(42),
          erlang:dt_spread_tag(true), erlang:dt_spread_tag(false),
          erlang:dt_restore_tag(true),
          erlang:dt_prepend_vm_tag_data(foo),
          erlang:dt_append_vm_tag_data(foo),
          try erlang:dt_spread_tag(undefined) catch error:badarg -> badarg end,
          try erlang:dt_restore_tag(false) catch error:badarg -> badarg end},
    Nodes = nodes(),
    Self = self(),
    PidRound = list_to_pid(pid_to_list(Self)) =:= Self,
    PidBad = try list_to_pid("nope") catch error:badarg -> badarg end,
    PidRemote = try list_to_pid("<1.0.0>") catch error:badarg -> badarg end,
    Gc = {erts_internal:garbage_collect(major),
          erts_internal:garbage_collect(minor),
          try erts_internal:garbage_collect(other) catch error:badarg -> badarg end},
    Target = spawn_link(fun() -> receive stop -> ok end end),
    true = erts_internal:suspend_process(Target, []),
    false = erts_internal:suspend_process(Target, [unless_suspending]),
    true = erlang:resume_process(Target),
    SelfBad = erts_internal:suspend_process(Self, []),
    NotPid = erts_internal:suspend_process(atom, []),
    BadOpt = erts_internal:suspend_process(Target, [nope]),
    Target ! stop,
    PidChars = os:getpid(),
    PidOk = is_list(PidChars) andalso PidChars =/= []
        andalso lists:all(fun(C) -> C >= $0 andalso C =< $9 end, PidChars),
    {Dt, Nodes, PidRound, PidBad, PidRemote, Gc, SelfBad, NotPid, BadOpt, PidOk}.
"#;

#[test]
fn dt_nodes_list_to_pid_suspend_process_garbage_collect_getpid_match_erts() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping process BIF table differential");
        return;
    };
    let beam = reference
        .compile_named("process_bif_table_diff", SOURCE, &[])
        .expect("compile fixture");
    reference
        .load("process_bif_table_diff", &beam)
        .expect("load reference");
    let expected = reference.call("process_bif_table_diff", "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load VM fixture");
    let actual = vm
        .eval_scheduled("process_bif_table_diff", "run", &[], 1)
        .unwrap_or_else(|error| panic!("run: {error}"));
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}
