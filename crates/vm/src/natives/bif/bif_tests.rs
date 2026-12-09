//! Differential tests of `system_flag/2`, the display BIFs and `erts_internal:garbage_collect/1`
//! against the reference `erl`.

use super::{display_string_2, erts_internal_garbage_collect_1};
use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::{Term, global_atoms};
use arinsal_term::{VecHeap, from_owned, to_owned};
use arinsal_test_child::CommandExt as _;
use similar_asserts::assert_eq;

#[test]
fn changing_online_scheduler_count_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping scheduler-count differential test");
        return;
    };
    let source = concat!(
        "-module(scheduler_count_probe). -export([run/0]).\n",
        "run() -> Previous=erlang:system_flag(schedulers_online,1), ",
        "Current=erlang:system_info(schedulers_online), ",
        "erlang:system_flag(schedulers_online,Previous), {Previous,Current}."
    );
    let beam = reference
        .compile_named("scheduler_count_probe", source, &[])
        .unwrap();
    reference.load("scheduler_count_probe", &beam).unwrap();
    let expected = reference.call("scheduler_count_probe", "run", &[]);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("scheduler_count_probe", "run", &[], 10)
        .unwrap_or_else(|error| panic!("scheduler-count VM error: {error:?}"));
    assert_eq!(expected, CallResult::Ok(actual.term));
}

/// The atom dispatch of `system_flag_2`, `system_info_1` and `statistics_1`: an unknown
/// `system_flag` option raises `badopt`, a known one with a bad value plain `badarg`.
#[test]
fn atom_dispatch_errors_and_items_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping atom dispatch differential test");
        return;
    };
    let source = concat!(
        "-module(atom_dispatch_probe). -export([run/0]).\n",
        "f(G) -> try G() catch error:R:S -> {R, case S of ",
        "[{_,_,_,[{error_info,M}|_]}|_] -> M; _ -> none end} end.\n",
        "run() -> [f(fun() -> erlang:system_flag(foo, 1) end), ",
        "f(fun() -> erlang:system_flag(\"x\", 1) end), ",
        "f(fun() -> erlang:system_flag(time_offset, foo) end), ",
        "f(fun() -> erlang:system_flag(multi_scheduling, foo) end), ",
        "f(fun() -> erlang:system_flag(scheduler_wall_time, foo) end), ",
        "f(fun() -> erlang:system_flag(microstate_accounting, foo) end), ",
        "f(fun() -> erlang:system_flag(scheduling_statistics, foo) end), ",
        "f(fun() -> erlang:system_flag(scheduling_statistics, clear) end), ",
        "f(fun() -> erlang:system_flag(erts_alloc, {foo_alloc, sbct, 1}) end), ",
        "f(fun() -> erlang:system_flag(erts_alloc, {ets_alloc, foo, 1}) end), ",
        "f(fun() -> erlang:system_info(foo) end), ",
        "f(fun() -> erlang:system_info(tolerant_timeofday) end), ",
        "f(fun() -> erlang:system_info({memory_checker, test_leak}) end), ",
        "f(fun() -> erlang:system_info({wordsize, foo}) end), ",
        "f(fun() -> erlang:system_info(multi_scheduling) end), ",
        "f(fun() -> erlang:statistics(foo) end), ",
        "f(fun() -> erlang:statistics(context_switches) =/= x end)].",
    );
    let beam = reference
        .compile_named("atom_dispatch_probe", source, &[])
        .unwrap();
    reference.load("atom_dispatch_probe", &beam).unwrap();
    let expected = reference.call("atom_dispatch_probe", "run", &[]);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("atom_dispatch_probe", "run", &[], 10)
        .unwrap_or_else(|error| panic!("atom dispatch VM error: {error:?}"));
    assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn garbage_collect_result_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping garbage_collect differential test");
        return;
    };
    let _node = crate::boot::test_node();
    for mode in ["major", "minor"] {
        let expected = reference.call("erts_internal", "garbage_collect", &[OwnedTerm::atom(mode)]);
        let mut process = crate::boot::test_empty_process();
        let term = Term::atom(global_atoms().intern(mode).unwrap());
        let mut regs = [crate::native_hooks::raw(term)];
        let raw = erts_internal_garbage_collect_1(
            std::ptr::from_mut::<crate::Process>(&mut process).cast(),
            regs.as_mut_ptr(),
            0,
        );
        let actual = crate::native_hooks::from_raw(raw);
        assert_eq!(expected, CallResult::Ok(to_owned(actual).unwrap()));
    }
    let mut process = crate::boot::test_empty_process();
    let term = Term::atom(global_atoms().intern("other").unwrap());
    let mut regs = [crate::native_hooks::raw(term)];
    let raw = erts_internal_garbage_collect_1(
        std::ptr::from_mut::<crate::Process>(&mut process).cast(),
        regs.as_mut_ptr(),
        0,
    );
    assert_eq!(raw, arinsal_term::THE_NON_VALUE);
    assert_eq!(process.heap.abi.exc.freason, arinsal_term::exc::EXC_BADARG);
}

#[test]
fn display_string_empty_matches_otp() {
    let Ok(reference) = std::process::Command::new("erl")
        .args([
            "-noshell",
            "-eval",
            "io:format(\"~p~n\", [erlang:display_string(stderr, [])]), halt().",
        ])
        .output_polled()
    else {
        eprintln!("erl unavailable; skipping display_string differential test");
        return;
    };
    assert!(reference.status.success());
    let mut process = crate::boot::test_empty_process();
    let mut regs = [
        crate::native_hooks::raw(Term::atom(global_atoms().intern("stderr").unwrap())),
        crate::native_hooks::raw(Term::NIL),
    ];
    let actual = display_string_2(
        std::ptr::from_mut::<crate::Process>(&mut process).cast(),
        regs.as_mut_ptr(),
        0,
    );
    similar_asserts::assert_eq!(reference.stdout, b"true\n");
    similar_asserts::assert_eq!(
        crate::native_hooks::from_raw(actual),
        Term::atom(arinsal_term::atoms::TRUE)
    );
}

#[test]
fn display_string_and_erts_alloc_flag_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping display_string/erts_alloc differential test");
        return;
    };
    let mut vm = crate::boot::test_node();
    let module = "sys_display_alloc_diff";
    let source = r#"
-module(sys_display_alloc_diff).
-export([run/0]).

catch_err(Fun) ->
try Fun() of
    V -> {ok, V}
catch
    C:R -> {C, R}
end.

run() ->
<<_:1, UnalignedEmpty:0/bits, _:7>> = <<0>>,
Display = [
    catch_err(fun() -> erlang:display_string(stderr, []) end),
    catch_err(fun() -> erlang:display_string(stderr, <<>>) end),
    catch_err(fun() -> erlang:display_string(stderr, UnalignedEmpty) end),
    catch_err(fun() -> erlang:display_string(stderr, ["a", "b"]) end),
    catch_err(fun() -> erlang:display_string(stderr, [65 | 66]) end),
    catch_err(fun() -> erlang:display_string(stderr, [16#D800]) end),
    catch_err(fun() -> erlang:display_string(stderr, [-1]) end),
    catch_err(fun() -> erlang:display_string(stderr, <<1:3>>) end),
    catch_err(fun() -> erlang:display_string(bogus, []) end)
],
AllocFlag = [
    catch_err(fun() -> erlang:system_flag(erts_alloc, {sys_alloc, sbct, 1024}) end),
    catch_err(fun() -> erlang:system_flag(erts_alloc, {eheap_alloc, bogus, -1}) end),
    catch_err(fun() -> erlang:system_flag(erts_alloc, {eheap_alloc, sbct, -1}) end),
    catch_err(fun() -> erlang:system_flag(erts_alloc, {eheap_alloc, bogus, foo}) end),
    catch_err(fun() -> erlang:system_flag(erts_alloc, {bogus_alloc, sbct, 1024}) end),
    catch_err(fun() -> erlang:system_flag(erts_alloc, {eheap_alloc, sbct}) end),
    catch_err(fun() -> erlang:system_flag(erts_alloc, not_a_tuple) end)
],
{Display, AllocFlag}.
"#;
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, "run", &[]);
    let name = Term::atom(global_atoms().intern(module).unwrap());
    let mut heap = VecHeap::new();
    let code = from_owned(&OwnedTerm::Binary(beam), &mut heap).unwrap();
    vm.eval_scheduled("erlang", "load_module", &[name, code], 1)
        .unwrap();
    let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap().term;
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
}
