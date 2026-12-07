use crate::common::{EvalError, Vm};
use arinsal_difftest::{CallResult, CompareMode, RefErl, compare};
use arinsal_etf::OwnedTerm;
use arinsal_term::{Term, VecHeap, from_owned, global_atoms, to_owned};
use similar_asserts::assert_eq;

#[test]
fn direct_bif_raise_preserves_class_and_reason() {
    let mut vm = crate::common::node();
    let value = Term::atom(global_atoms().intern("direct_reason").unwrap());
    // The eval carrier applies the BIF inside `try ... catch Class:Reason:Stack`, so a throw is
    // caught as a throw: handle_error makes it `{nocatch, Reason}` only when `c_p->catches`
    // is 0 (beam_common.c:509-515).
    for (function, class) in [("error", "Error"), ("exit", "Exit"), ("throw", "Throw")] {
        let expected = OwnedTerm::Atom("direct_reason".into());
        let Err(EvalError::Raised(raised)) = vm.eval_exported("erlang", function, &[value]) else {
            panic!("{function}/1 did not raise a structured exception");
        };
        assert_eq!(format!("{:?}", raised.class), class);
        assert_eq!(raised.reason, expected);
    }
}

fn vm_call(vm: &mut Vm, function: &str, args: &[OwnedTerm], module: &str) -> CallResult {
    let mut heap = VecHeap::new();
    let inputs = args
        .iter()
        .map(|arg| from_owned(arg, &mut heap).expect("test argument"))
        .collect::<Vec<_>>();
    match vm.eval_exported(module, function, &inputs) {
        Ok(outcome) => CallResult::Ok(to_owned(outcome.term).expect("test result")),
        Err(EvalError::Raised(raised)) => CallResult::Exception {
            class: format!("{:?}", raised.class).to_lowercase(),
            reason: raised.reason,
            stack_top: Some(raised.stack),
        },
        Err(error) => CallResult::TransportError(error.to_string()),
    }
}

fn trim_harness(term: &OwnedTerm) -> OwnedTerm {
    match term {
        OwnedTerm::Tuple(items) => OwnedTerm::Tuple(items.iter().map(trim_harness).collect()),
        OwnedTerm::List { elems, tail } => {
            let trace = elems
                .first()
                .is_some_and(|term| matches!(term, OwnedTerm::Tuple(items) if items.len() == 4));
            let elems = if trace {
                elems
                    .iter()
                    .take_while(|term| {
                        matches!(term,
                            OwnedTerm::Tuple(items)
                                if matches!(&items[0], OwnedTerm::Atom(module)
                                    if module.starts_with("vm_exc_") || module == "erlang"))
                    })
                    .cloned()
                    .collect()
            } else {
                elems.iter().map(trim_harness).collect()
            };
            OwnedTerm::List {
                elems,
                tail: tail.clone(),
            }
        }
        other => other.clone(),
    }
}

#[test]
fn four_hundred_exception_snippets_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping exception differential test");
        return;
    };
    let beam = reference
        .compile_named(
            "vm_exc_400",
            include_str!("../fixtures/vm_exc_400.erl"),
            &[],
        )
        .unwrap();
    reference.load("vm_exc_400", &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    for function in ["run", "captured", "nested", "after_run", "rethrow"] {
        for n in 1..=400 {
            let args = [OwnedTerm::Int(n)];
            let expected = trim_result(reference.call("vm_exc_400", function, &args));
            let actual = trim_result(vm_call(&mut vm, function, &args, "vm_exc_400"));
            assert!(
                compare(&expected, &actual, CompareMode::Exact).is_ok(),
                "{function}({n}): expected {expected:?}, actual {actual:?}"
            );
        }
    }
}

/// Guard BIFs that fail in a body (`i_bif*_body_shared`) report only `freason`/`fvalue`:
/// `c_p->current` is not set on that path (erts names the BIF with `ubif2mfa`). Each call runs
/// in a fresh carrier process with the module already loaded, where `current` is unset.
#[test]
fn guard_bif_body_errors_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping guard BIF error differential test");
        return;
    };
    let source = r#"
-module(vm_exc_guard_body).
-export([run/2]).
run(N, A) -> try trigger(N, A) catch C:R:S -> {C,R,S} end.
trigger(1, _) -> erlang:map_get(k, #{});
trigger(2, _) -> erlang:map_get(k, [not_a_map]);
trigger(3, M) -> erlang:map_get(k, M);
trigger(4, _) -> erlang:map_size([not_a_map]);
trigger(5, A) -> erlang:map_size(A);
trigger(6, _) -> erlang:is_map_key(k, [not_a_map]);
trigger(7, A) -> erlang:binary_part(A, {5, 5});
trigger(8, A) -> erlang:binary_part(A, 5, 5);
trigger(9, A) -> erlang:binary_part(A, {0, -1});
trigger(10, A) -> maps:get(k, A);
trigger(11, A) -> binary:part(A, 9, 1).
"#;
    let beam = reference
        .compile_named("vm_exc_guard_body", source, &[])
        .unwrap();
    reference.load("vm_exc_guard_body", &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let map = OwnedTerm::Map(vec![(OwnedTerm::Atom("a".into()), OwnedTerm::Int(1))]);
    let binary = OwnedTerm::Binary(vec![1, 2]);
    let cases = [
        (1, OwnedTerm::Nil),
        (2, OwnedTerm::Nil),
        (3, map.clone()),
        (3, OwnedTerm::Int(1)),
        (4, OwnedTerm::Nil),
        (5, OwnedTerm::Int(1)),
        (6, OwnedTerm::Nil),
        (7, binary.clone()),
        (8, binary.clone()),
        (9, binary.clone()),
        (10, map),
        (11, binary),
    ];
    for (n, arg) in cases {
        let args = [OwnedTerm::Int(n), arg];
        let expected = trim_result(reference.call("vm_exc_guard_body", "run", &args));
        let actual = trim_result(vm_call(&mut vm, "run", &args, "vm_exc_guard_body"));
        assert!(
            compare(&expected, &actual, CompareMode::Exact).is_ok(),
            "run({args:?}): expected {expected:?}, actual {actual:?}"
        );
        assert!(matches!(actual, CallResult::Ok(_)));
    }
}

/// `bif_table` BIF bodies of every family fail with `BIF_ERROR`: only `freason`/`fvalue`
/// (`c_p->current` is not looked up). Each call is the first one in a fresh carrier process
/// with the module already loaded.
#[test]
fn bif_family_errors_in_fresh_process_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping BIF family error differential test");
        return;
    };
    let source = r#"
-module(vm_exc_bif_families).
-export([run/2]).
run(N, A) -> try trigger(N, A) catch C:R:S -> {C,R,S} end.
trigger(1, A) -> erlang:atom_to_list(A);
trigger(2, A) -> erlang:list_to_atom(A);
trigger(3, A) -> erlang:binary_to_list(A);
trigger(4, A) -> erlang:list_to_binary(A);
trigger(5, A) -> erlang:iolist_size(A);
trigger(6, A) -> erlang:iolist_to_binary(A);
trigger(7, A) -> binary:at(A, 9);
trigger(8, A) -> binary:encode_unsigned(A);
trigger(9, A) -> binary:decode_unsigned(A);
trigger(10, A) -> binary:referenced_byte_size(A);
trigger(11, A) -> unicode:characters_to_binary(A);
trigger(12, A) -> erlang:atom_to_binary(A, utf8);
trigger(13, A) -> erlang:binary_to_term(A);
trigger(14, A) -> erlang:term_to_binary(a, A);
trigger(15, A) -> erlang:phash2(a, A);
trigger(16, A) -> os:getenv(A);
trigger(17, A) -> erlang:whereis(A);
trigger(18, A) -> erlang:register(A, b);
trigger(19, A) -> erlang:process_info(A);
trigger(20, A) -> erlang:system_info(A);
trigger(21, A) -> ets:new(A, []);
trigger(22, A) -> ets:insert(A, {a});
trigger(23, A) -> ets:lookup(A, a);
trigger(24, A) -> lists:reverse(A, []);
trigger(25, A) -> lists:member(a, A);
trigger(26, A) -> lists:keyfind(a, 1, A);
trigger(27, A) -> maps:merge(A, #{});
trigger(28, A) -> maps:from_list(A);
trigger(29, A) -> math:log(A);
trigger(30, A) -> erlang:element(5, A);
trigger(31, A) -> erlang:tuple_size(A);
trigger(32, A) -> erlang:hd(A);
trigger(33, A) -> erlang:length(A);
trigger(34, A) -> erlang:byte_size(A);
trigger(35, A) -> erlang:integer_to_list(A);
trigger(36, A) -> erlang:list_to_integer(A);
trigger(37, A) -> erlang:monitor(A, b);
trigger(38, A) -> erlang:send_after(A, b, m);
trigger(39, A) -> erlang:make_tuple(A, a);
trigger(40, A) -> erlang:setelement(5, A, b);
trigger(41, A) -> erlang:crc32(A);
trigger(42, A) -> erlang:unique_integer(A);
trigger(43, A) -> erlang:port_info(A);
trigger(44, A) -> erlang:open_port(A, []);
trigger(45, A) -> re:run(A, "a");
trigger(46, A) -> math:acos(A);
trigger(47, A) -> math:log(A);
trigger(48, A) -> erlang:send(receiver, msg, A);
trigger(49, A) -> erlang:decode_packet(raw, <<1>>, A);
trigger(50, A) -> erlang:module_loaded(A);
trigger(51, A) -> code:get_coverage_mode(A);
trigger(52, A) -> erlang:read_timer(A, A);
trigger(53, A) -> erlang:start_timer(1, receiver, msg, A);
trigger(54, A) -> erlang:spawn_opt(vm_exc_bif_families, run, [1, A], A);
trigger(55, _) ->
    Previous = process_flag(trap_exit, false),
    try erlang:link(list_to_pid("<0.32000.0>"))
    after process_flag(trap_exit, Previous)
    end.
"#;
    let beam = reference
        .compile_named("vm_exc_bif_families", source, &[])
        .unwrap();
    reference.load("vm_exc_bif_families", &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    for n in 1..=55 {
        let arg = match n {
            1 | 3 | 12 | 13 | 19 | 29 | 30 | 34 | 35 | 39 | 40 => OwnedTerm::Int(-1),
            21 | 37 | 42 | 44 => OwnedTerm::Int(1),
            46 => OwnedTerm::Int(2),
            47 => OwnedTerm::Int(-1),
            _ => OwnedTerm::Tuple(vec![OwnedTerm::Atom("bad".into())]),
        };
        let args = [OwnedTerm::Int(n), arg];
        let expected = trim_result(reference.call("vm_exc_bif_families", "run", &args));
        let actual = trim_result(vm_call(&mut vm, "run", &args, "vm_exc_bif_families"));
        assert!(
            compare(&expected, &actual, CompareMode::Exact).is_ok(),
            "run({args:?}): expected {expected:?}, actual {actual:?}"
        );
        assert!(matches!(actual, CallResult::Ok(_)));
    }
}

/// Failing BIFs whose helpers carry the erts `freason` (ETS, ...): the body stores it in
/// `p->freason` and returns THE_NON_VALUE. Each call is the first one in a fresh carrier
/// process with the module already loaded; the spawned cases fail in a process that has run
/// nothing else.
#[test]
fn freason_family_errors_in_fresh_process_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping freason family error differential test");
        return;
    };
    let source = r#"
-module(vm_exc_freason).
-export([run/1]).
run(N) -> try trigger(N) catch C:R:S -> {C,R,S} end.
other(F) ->
    {_, Ref} = spawn_monitor(fun() -> exit(try F() catch C:R:S -> {C,R,S} end) end),
    receive {'DOWN', Ref, _, _, X} -> X end.
trigger(1) -> ets:lookup(no_such_table, a);
trigger(2) -> ets:insert(no_such_table, {a});
trigger(3) -> ets:insert(ets:new(t, []), foo);
trigger(4) -> ets:insert(ets:new(t, []), [{a}, foo]);
trigger(5) -> ets:update_counter(ets:new(t, []), k, 1);
trigger(6) -> ets:lookup_element(ets:new(t, []), k, 2);
trigger(7) -> ets:info(ets:new(t, []), bogus);
trigger(8) -> ets:select(ets:new(t, []), bad_ms);
trigger(9) -> ets:delete(no_such_table);
trigger(10) -> ets:setopts(ets:new(t, []), bogus);
trigger(11) -> ets:new(t, [bogus]);
trigger(12) -> ets:update_element(ets:new(t, []), k, {2, a});
trigger(13) -> T = ets:new(t, [protected]), other(fun() -> ets:insert(T, {a}) end);
trigger(14) -> T = ets:new(t, [private]), other(fun() -> ets:lookup(T, a) end);
trigger(15) -> other(fun() -> ets:member(no_such_table, a) end);
trigger(16) -> other(fun() -> ets:select_count(no_such_table, []) end);
trigger(17) -> other(fun() -> ets:match_object(ets:new(t, []), {a}, 0) end);
trigger(18) -> T = ets:new(t, []), ets:delete(T), ets:lookup(T, a);
trigger(19) -> ets:first(no_such_table);
trigger(20) -> ets:give_away(ets:new(t, []), self(), x);
trigger(21) -> ets:update_counter(ets:new(t, []), k, 1, bad_default);
trigger(22) -> ets:delete_object(no_such_table, {a});
trigger(23) -> ets:slot(ets:new(t, []), -1);
trigger(24) -> ets:match_spec_compile(bad).
"#;
    let beam = reference
        .compile_named("vm_exc_freason", source, &[])
        .unwrap();
    reference.load("vm_exc_freason", &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    for n in 1..=24 {
        let args = [OwnedTerm::Int(n)];
        let expected = trim_result(reference.call("vm_exc_freason", "run", &args));
        let actual = trim_result(vm_call(&mut vm, "run", &args, "vm_exc_freason"));
        assert!(
            compare(&expected, &actual, CompareMode::Exact).is_ok(),
            "run({args:?}): expected {expected:?}, actual {actual:?}"
        );
        assert!(matches!(actual, CallResult::Ok(_)));
    }
}

fn trim_result(result: CallResult) -> CallResult {
    match result {
        CallResult::Ok(term) => CallResult::Ok(trim_harness(&term)),
        other => other,
    }
}

#[test]
fn exception_smoke_against_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping exception differential test");
        return;
    };
    let source = r#"
-module(vm_exc_smoke).
-export([run/1, captured/1, native/1, depth/1, gc_catch/1, failed_clause/1,
         error_info_invalid/0, bif_error_info/1, class_change/0, bs_invalid_size/1]).
run(N) -> try trigger(N) catch C:R:S -> {C,R,S} end.
captured(N) -> catch trigger(N).
native(X) -> try helper(X) catch C:R:S -> {C,R,S} end.
helper(X) -> X + 1.
depth(N) -> Old = erlang:system_flag(backtrace_depth,N), try run(4) after erlang:system_flag(backtrace_depth,Old) end.
gc_catch(N) -> try gc_allocate(N,[]) catch C:R:S -> {C,R,S} end.
gc_allocate(0,_) -> erlang:error(gc);
gc_allocate(N,Acc) -> gc_allocate(N-1,[{N,N,N}|Acc]).
failed_clause(0) -> zero.
trigger(1) -> erlang:error(oops);
trigger(2) -> erlang:exit(why);
trigger(3) -> erlang:throw(value);
trigger(4) -> erlang:element(10, {});
trigger(5) -> 1 div 0;
trigger(6) -> case 5 of 1 -> ok end;
trigger(7) -> if 1 =:= 2 -> ok end;
trigger(8) -> failed_clause(1);
trigger(9) -> element(1, erlang:make_tuple(0, ok)).
error_info_invalid() ->
    try erlang:error(reason, [], [{error_info, not_map}])
    catch error:reason:Stack -> lists:keyfind(error_info, 1, element(4, hd(Stack)))
    end.
bif_error_info(Bad) ->
    Plain = try erlang:element(Bad, {})
            catch error:badarg:Stack1 -> error_info_after_gc(Stack1) end,
    Extended = try erlang:register(Bad, self())
               catch error:badarg:Stack2 -> error_info_after_gc(Stack2) end,
    {Plain, Extended}.
error_info_after_gc([{_, _, _, Location} | _]) ->
    erlang:garbage_collect(),
    lists:keyfind(error_info, 1, Location).
class_change() ->
    try
        try throw(arne)
        catch throw:InnerReason:Stacktrace ->
            erlang:raise(error, InnerReason, Stacktrace)
        end
    catch error:arne -> ok;
          CaughtClass:CaughtReason -> {CaughtClass, CaughtReason}
    after ok
    end.
bs_invalid_size(Size) ->
    try <<0:Size>>
    catch error:badarg:Stack -> hd(Stack)
    end.
"#;
    let beam = reference
        .compile_named("vm_exc_smoke", source, &[])
        .unwrap();
    reference.load("vm_exc_smoke", &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    for function in ["run", "captured"] {
        for n in 1..=9 {
            let args = [OwnedTerm::Int(n)];
            let expected = trim_result(reference.call("vm_exc_smoke", function, &args));
            let actual = trim_result(vm_call(&mut vm, function, &args, "vm_exc_smoke"));
            assert!(
                compare(&expected, &actual, CompareMode::Exact).is_ok(),
                "{function}({n}): expected {expected:?}, actual {actual:?}"
            );
            assert!(matches!(actual, CallResult::Ok(_)));
        }
    }
    let args = [OwnedTerm::Atom("wrong".into())];
    let expected = trim_result(reference.call("vm_exc_smoke", "native", &args));
    let actual = trim_result(vm_call(&mut vm, "native", &args, "vm_exc_smoke"));
    assert!(
        compare(&expected, &actual, CompareMode::Exact).is_ok(),
        "native/1: expected {expected:?}, actual {actual:?}"
    );
    for depth in [0, 1, 2, 8, 64, 70] {
        let args = [OwnedTerm::Int(depth)];
        let expected = trim_result(reference.call("vm_exc_smoke", "depth", &args));
        let actual = trim_result(vm_call(&mut vm, "depth", &args, "vm_exc_smoke"));
        assert!(
            compare(&expected, &actual, CompareMode::Exact).is_ok(),
            "depth({depth}): expected {expected:?}, actual {actual:?}"
        );
    }
    let args = [OwnedTerm::Int(5000)];
    let expected = trim_result(reference.call("vm_exc_smoke", "gc_catch", &args));
    let actual = trim_result(vm_call(&mut vm, "gc_catch", &args, "vm_exc_smoke"));
    assert!(
        compare(&expected, &actual, CompareMode::Exact).is_ok(),
        "gc_catch/1: expected {expected:?}, actual {actual:?}"
    );
    for function in ["error_info_invalid", "class_change"] {
        let expected = reference.call("vm_exc_smoke", function, &[]);
        let actual = vm_call(&mut vm, function, &[], "vm_exc_smoke");
        assert_eq!(expected, actual, "{function}");
    }
    let args = [OwnedTerm::Int(42)];
    let expected = reference.call("vm_exc_smoke", "bif_error_info", &args);
    let actual = vm_call(&mut vm, "bif_error_info", &args, "vm_exc_smoke");
    assert_eq!(expected, actual, "bif_error_info");
    let args = [OwnedTerm::Atom("bad_size".into())];
    let expected = reference.call("vm_exc_smoke", "bs_invalid_size", &args);
    let actual = vm_call(&mut vm, "bs_invalid_size", &args, "vm_exc_smoke");
    assert_eq!(expected, actual, "bs_invalid_size");
}

#[test]
fn tail_apply_exception_stacktrace_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping tail apply exception differential test");
        return;
    };
    let source = r#"
-module(vm_exc_apply).
-export([run/1, stack/2, fail/1, export_apply/0, export_apply2/0, fixed_badarg/0,
         fixed_badargs/0]).
run(Type) -> stack([], Type).
stack([_|Rest], Type) -> stack(Rest, Type), ok;
stack([], Type) -> fail(Type).
fail(apply_last) -> apply(erlang, error, [oops, [apply_last]]);
fail(double_apply_last) ->
    apply(id(erlang), id(apply), [id(erlang), id(error), id([oops, [double_apply_last]])]);
fail(multi_apply_last) ->
    apply(id(erlang), id(apply), [id(erlang), id(apply),
          [id(erlang), id(apply), [id(erlang), id(error), id([oops, [multi_apply_last]])]]]).
id(Value) -> Value.
export_apply() ->
    Apply = fun erlang:apply/3,
    Apply(erlang, apply, [erlang, error, [oops, [export_apply]]]).
export_apply2() ->
    apply(fun erlang:apply/3, [erlang, error, [oops, [export_apply2]]]).
fixed_badarg() ->
    Bad = {},
    try Bad:baz(a,b) catch C:R:S -> {C,R,S} end.
fixed_badargs() ->
    Bad = id({}),
    [(catch Bad:baz(a,b)), (catch baz:Bad(c,d)),
     (catch apply(Bad,baz,[e,f])), (catch apply(baz,Bad,[g,h]))].
"#;
    let beam = reference
        .compile_named("vm_exc_apply", source, &[])
        .unwrap();
    reference.load("vm_exc_apply", &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();

    for type_name in ["apply_last", "double_apply_last", "multi_apply_last"] {
        let args = [OwnedTerm::atom(type_name)];
        let expected = trim_result(reference.call("vm_exc_apply", "run", &args));
        let actual = trim_result(vm_call(&mut vm, "run", &args, "vm_exc_apply"));
        assert!(
            compare(&expected, &actual, CompareMode::Exact).is_ok(),
            "{type_name}: expected {expected:?}, actual {actual:?}"
        );
    }

    let expected = trim_result(reference.call("vm_exc_apply", "fixed_badarg", &[]));
    let actual = trim_result(vm_call(&mut vm, "fixed_badarg", &[], "vm_exc_apply"));
    assert!(
        compare(&expected, &actual, CompareMode::Exact).is_ok(),
        "fixed_badarg: expected {expected:?}, actual {actual:?}"
    );
    let expected = trim_result(reference.call("vm_exc_apply", "fixed_badargs", &[]));
    let actual = trim_result(vm_call(&mut vm, "fixed_badargs", &[], "vm_exc_apply"));
    assert!(
        compare(&expected, &actual, CompareMode::Exact).is_ok(),
        "fixed_badargs: expected {expected:?}, actual {actual:?}"
    );
    for function in ["export_apply", "export_apply2"] {
        let expected = trim_result(reference.call("vm_exc_apply", function, &[]));
        let actual = trim_result(vm_call(&mut vm, function, &[], "vm_exc_apply"));
        assert!(
            compare(&expected, &actual, CompareMode::Exact).is_ok(),
            "{function}: expected {expected:?}, actual {actual:?}"
        );
    }
}

#[test]
fn ets4_return_to_trace_preserves_heap_terms_like_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping ets4 return_to trace differential test");
        return;
    };
    let beam = reference
        .compile_named("ets4", include_str!("../fixtures/ets4.erl"), &[])
        .unwrap();
    reference.load("ets4", &beam).unwrap();
    let expected = reference.call("ets4", "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let outcome = vm.eval_scheduled("ets4", "run", &[], 1).unwrap();
    let actual = CallResult::Ok(outcome.term);
    assert_eq!(expected, actual);
}

#[test]
fn traced_error_stack_growth_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping traced error stack growth differential test");
        return;
    };
    let beam = reference
        .compile_named(
            "trace_error_stack_reserve",
            include_str!("../fixtures/trace_error_stack_reserve.erl"),
            &[],
        )
        .unwrap();
    reference.load("trace_error_stack_reserve", &beam).unwrap();
    let expected = reference.call("trace_error_stack_reserve", "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("trace_error_stack_reserve", "run", &[], 1)
        .map(|outcome| CallResult::Ok(outcome.term))
        .unwrap_or_else(|error| CallResult::TransportError(error.to_string()));
    assert_eq!(expected, actual);
}

#[test]
fn lazy_stacktraces_match_otp_at_handler_and_rethrow() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping lazy stacktrace differential test");
        return;
    };
    let source = r#"
-module(vm_exc_lazy).
-export([caught/2, catch_expr/2, rethrow/2, limited/3, nested/0,
         traced_stacktrace/2,
         after_nested/1, after_nested_badarg/0, after_nested_clause/0,
         after_nested_explicit/0]).
caught(Class, Depth) ->
    try descend(Depth, Class) catch C:R:S -> {C,R,S} end.
catch_expr(Class, Depth) -> catch descend(Depth, Class).
rethrow(Class, Depth) ->
    try
        try descend(Depth, Class)
        catch InnerClass:InnerReason:InnerStack ->
            erlang:raise(InnerClass, InnerReason, InnerStack)
        end
    catch OuterClass:OuterReason:OuterStack ->
        {OuterClass,OuterReason,OuterStack}
    end.
limited(Limit, Class, Depth) ->
    Old = erlang:system_flag(backtrace_depth, Limit),
    try caught(Class, Depth)
    after erlang:system_flag(backtrace_depth, Old)
    end.
traced_stacktrace(Class, Depth) ->
    Tracer = spawn(fun() -> receive after infinity -> ok end end),
    1 = erlang:trace_pattern({vm_exc_lazy, even, 2}, [{'_', [], [{exception_trace}]}], [local]),
    1 = erlang:trace(self(), true, [call, return_to, {tracer, Tracer}]),
    try caught(Class, Depth)
    after
        erlang:trace(self(), false, [call, return_to]),
        erlang:trace_pattern({vm_exc_lazy, even, 2}, false, [local]),
        exit(Tracer, kill)
    end.
nested() ->
    try
        try descend(2, error)
        catch error:InnerReason:InnerStack ->
            _ = catch descend(1, throw),
            erlang:raise(error, InnerReason, InnerStack)
        end
    catch OuterClass:OuterReason:OuterStack ->
        {OuterClass,OuterReason,OuterStack}
    end.
after_nested(Class) ->
    try
        try descend(2, Class)
        after _ = catch descend(1, throw)
        end
    catch C:R:S -> {C,R,S}
    end.
after_nested_badarg() ->
    try
        try erlang:element(10, {})
        after _ = catch descend(1, throw)
        end
    catch C:R:S -> {C,R,S}
    end.
after_nested_clause() ->
    try
        try only(ok)
        after _ = catch descend(1, throw)
        end
    catch C:R:S -> {C,R,S}
    end.
after_nested_explicit() ->
    try
        try erlang:raise(exit, mark, [])
        after _ = catch descend(1, throw)
        end
    catch C:R:S -> {C,R,S}
    end.
only(other) -> ok.
descend(0, Class) -> trigger(Class);
descend(N, Class) ->
    case N rem 2 of
        0 -> even(N - 1, Class);
        1 -> odd(N - 1, Class)
    end.
even(N, Class) -> descend(N, Class), ok.
odd(N, Class) -> descend(N, Class), ok.
trigger(throw) -> erlang:throw(mark);
trigger(error) -> erlang:error(mark);
trigger(exit) -> erlang:exit(mark).
"#;
    let beam = reference.compile_named("vm_exc_lazy", source, &[]).unwrap();
    reference.load("vm_exc_lazy", &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    for class in ["throw", "error", "exit"] {
        for depth in [0, 1, 2, 4, 10] {
            let args = [OwnedTerm::Atom(class.into()), OwnedTerm::Int(depth)];
            for function in ["caught", "catch_expr", "rethrow", "traced_stacktrace"] {
                let expected = trim_result(reference.call("vm_exc_lazy", function, &args));
                let actual = trim_result(vm_call(&mut vm, function, &args, "vm_exc_lazy"));
                assert!(
                    compare(&expected, &actual, CompareMode::Exact).is_ok(),
                    "{function}({class},{depth}): expected {expected:?}, actual {actual:?}"
                );
            }
        }
        for limit in [0, 1, 2, 4, 8, 64] {
            let args = [
                OwnedTerm::Int(limit),
                OwnedTerm::Atom(class.into()),
                OwnedTerm::Int(10),
            ];
            let expected = trim_result(reference.call("vm_exc_lazy", "limited", &args));
            let actual = trim_result(vm_call(&mut vm, "limited", &args, "vm_exc_lazy"));
            assert!(
                compare(&expected, &actual, CompareMode::Exact).is_ok(),
                "limited({limit},{class}): expected {expected:?}, actual {actual:?}"
            );
        }
    }
    let expected = trim_result(reference.call("vm_exc_lazy", "nested", &[]));
    let actual = trim_result(vm_call(&mut vm, "nested", &[], "vm_exc_lazy"));
    assert!(
        compare(&expected, &actual, CompareMode::Exact).is_ok(),
        "nested: expected {expected:?}, actual {actual:?}"
    );
    for class in ["throw", "error", "exit"] {
        let args = [OwnedTerm::Atom(class.into())];
        let expected = trim_result(reference.call("vm_exc_lazy", "after_nested", &args));
        let actual = trim_result(vm_call(&mut vm, "after_nested", &args, "vm_exc_lazy"));
        assert!(
            compare(&expected, &actual, CompareMode::Exact).is_ok(),
            "after_nested({class}): expected {expected:?}, actual {actual:?}"
        );
    }
    for function in [
        "after_nested_badarg",
        "after_nested_clause",
        "after_nested_explicit",
    ] {
        let expected = trim_result(reference.call("vm_exc_lazy", function, &[]));
        let actual = trim_result(vm_call(&mut vm, function, &[], "vm_exc_lazy"));
        assert!(
            compare(&expected, &actual, CompareMode::Exact).is_ok(),
            "{function}: expected {expected:?}, actual {actual:?}"
        );
    }
}
