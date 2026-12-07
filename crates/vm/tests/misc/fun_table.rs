use crate::common::Vm;
use arinsal_difftest::{CallResult, CompareMode, RefErl, compare};
use arinsal_etf::OwnedTerm;
use arinsal_term::{Term, VecHeap, exact_eq, from_owned, global_atoms, phash2};
use similar_asserts::assert_eq;
use std::sync::{Arc, Barrier};

fn call_vm(vm: &mut Vm, module: &str, function: &str, args: &[Term]) -> CallResult {
    match vm.eval_scheduled(module, function, args, 1) {
        Ok(result) => CallResult::Ok(result.term),
        Err(error) => CallResult::TransportError(error.to_string()),
    }
}

fn reload(vm: &mut Vm, module: &str, beam: &[u8]) {
    let mut heap = VecHeap::new();
    let module_atom = Term::atom(global_atoms().get(module).unwrap());
    let binary = from_owned(&OwnedTerm::Binary(beam.to_vec()), &mut heap).unwrap();
    let result = call_vm(vm, "erlang", "load_module", &[module_atom, binary]);
    assert_eq!(
        result,
        CallResult::Ok(OwnedTerm::Tuple(vec![
            OwnedTerm::Atom("module".into()),
            OwnedTerm::Atom(module.into()),
        ])),
    );
}

#[test]
fn fun_info_and_export_literals_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping fun table differential test");
        return;
    };
    let module = "vm_fun_table_info";
    let source = "-module(vm_fun_table_info). -export([local/1,external/0,literal/0]). \
        local(A) -> F = fun(X) -> X+A end, {erlang:fun_info(F,index),erlang:fun_info(F,uniq), \
        erlang:fun_info(F,new_index),erlang:fun_info(F,new_uniq),erlang:fun_info(F,env), \
        erlang:fun_info(F,pid),erlang:fun_info(F,arity),erlang:fun_info(F,module)}. \
        external() -> F = fun erlang:abs/1, erlang:fun_info(F). \
        literal() -> F = erlang:make_fun(erlang,abs,1), \
        {erts_debug:same(F,fun erlang:abs/1),erts_debug:same(F,erlang:make_fun(erlang,abs,1)), \
        erlang:fun_info(F,index),erlang:fun_info(F,uniq),erlang:fun_info(F,new_uniq), \
        erlang:fun_info(F,env),erlang:fun_info(F,pid)}.";
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();

    for (function, args) in [
        ("local", vec![OwnedTerm::Int(11)]),
        ("external", vec![]),
        ("literal", vec![]),
    ] {
        let expected = reference.call(module, function, &args);
        let actual_args = args
            .iter()
            .map(|arg| match arg {
                OwnedTerm::Int(value) => Term::small(*value).unwrap(),
                _ => unreachable!(),
            })
            .collect::<Vec<_>>();
        let actual = call_vm(&mut vm, module, function, &actual_args);
        compare(&expected, &actual, CompareMode::Exact)
            .unwrap_or_else(|error| panic!("{function}: {error}; {expected:?} != {actual:?}"));
    }
}

#[test]
fn fun_info_items_match_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for the fun_info differential");
    let module = "vm_fun_info_items";
    let source = r#"
        -module(vm_fun_info_items).
        -export([run/2]).

        run(A, B) ->
            Local = fun named/2,
            External = fun erlang:abs/1,
            Closure = fun() -> {A, B} end,
            {info(Local), info(External), info(Closure),
             item(Local, unsupported_item), item(Local, 0), item({not_a, fun_term}, arity)}.

        named(A, B) -> {A, B}.

        info(Fun) ->
            [item(Fun, Key) || Key <- [type, pid, module, new_index, new_uniq,
                                      index, uniq, env, refc, arity, name]].

        item(Fun, Key) ->
            try erlang:fun_info(Fun, Key)
            catch error:Reason -> {error, Reason}
            end.
    "#;
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();

    let expected = reference.call(module, "run", &[OwnedTerm::Int(11), OwnedTerm::Int(23)]);
    let actual = call_vm(
        &mut vm,
        module,
        "run",
        &[Term::make_small(11), Term::make_small(23)],
    );
    assert!(matches!(expected, CallResult::Ok(_)), "{expected:?}");
    compare(&expected, &actual, CompareMode::Exact)
        .unwrap_or_else(|error| panic!("{error}; {expected:?} != {actual:?}"));
}

#[test]
fn concurrent_export_fun_lookup_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping concurrent export fun differential test");
        return;
    };
    let module = "vm_fun_table_concurrent";
    let source = "-module(vm_fun_table_concurrent). -export([compare/2]). \
        compare(A,B) -> {A =:= B,erts_debug:same(A,B),erlang:fun_info(A,module), \
        erlang:fun_info(A,name),erlang:fun_info(A,arity)}.";
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();

    let target_module = "vm_fun_table_unloaded_target";
    let target_function = "missing";
    let target_args = [
        OwnedTerm::Atom(target_module.into()),
        OwnedTerm::Atom(target_function.into()),
        OwnedTerm::Int(1),
    ];
    let first_reference = match reference.call("erlang", "make_fun", &target_args) {
        CallResult::Ok(fun) => fun,
        other => panic!("first external fun construction failed: {other:?}"),
    };
    let second_reference = match reference.call("erlang", "make_fun", &target_args) {
        CallResult::Ok(fun) => fun,
        other => panic!("second external fun construction failed: {other:?}"),
    };
    let expected = reference.call(module, "compare", &[first_reference, second_reference]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let target_module = arinsal_term::global_atoms().intern(target_module).unwrap();
    let target_function = arinsal_term::global_atoms()
        .intern(target_function)
        .unwrap();
    let lookups = 16;
    let barrier = Arc::new(Barrier::new(lookups));
    let workers = (0..lookups)
        .map(|_| {
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                arinsal_term::export_lambda(target_module, target_function, 1)
            })
        })
        .collect::<Vec<_>>();
    let results = workers
        .into_iter()
        .map(|lookup| lookup.join().unwrap())
        .collect::<Vec<_>>();
    let actual = call_vm(&mut vm, module, "compare", &[results[0], results[1]]);
    compare(&expected, &actual, CompareMode::Exact)
        .unwrap_or_else(|error| panic!("concurrent external fun lookup: {error}"));
    assert!(results.iter().all(|fun| exact_eq(*fun, results[0])));
}

#[test]
fn local_funs_survive_same_code_reload_and_keep_equality_hash() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping fun reload differential test");
        return;
    };
    let module = "vm_fun_table_reload";
    let source = "-module(vm_fun_table_reload). -export([make/1,call/2,compare/2]). \
        make(A) -> fun(X) -> X+A end. call(F,X) -> F(X). \
        compare(A,B) -> {A =:= B,erlang:phash2(A),erlang:phash2(B)}.";
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let old_ref = match reference.call(module, "make", &[OwnedTerm::Int(17)]) {
        CallResult::Ok(fun) => fun,
        other => panic!("make before reload failed: {other:?}"),
    };

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let old_vm = vm
        .eval_exported(module, "make", &[Term::small(17).unwrap()])
        .unwrap();

    reference.load(module, &beam).unwrap();
    reload(&mut vm, module, &beam);
    let new_ref = match reference.call(module, "make", &[OwnedTerm::Int(17)]) {
        CallResult::Ok(fun) => fun,
        other => panic!("make after reload failed: {other:?}"),
    };
    let new_vm = vm
        .eval_exported(module, "make", &[Term::small(17).unwrap()])
        .unwrap();

    let expected = reference.call(module, "compare", &[old_ref.clone(), new_ref]);
    let actual = call_vm(&mut vm, module, "compare", &[old_vm.term, new_vm.term]);
    compare(&expected, &actual, CompareMode::Exact)
        .unwrap_or_else(|error| panic!("fun equality/hash after reload: {error}"));
    assert!(exact_eq(old_vm.term, new_vm.term));
    assert_eq!(phash2(old_vm.term), phash2(new_vm.term));

    let expected_call = reference.call(module, "call", &[old_ref, OwnedTerm::Int(25)]);
    let actual_call = call_vm(
        &mut vm,
        module,
        "call",
        &[old_vm.term, Term::small(25).unwrap()],
    );
    compare(&expected_call, &actual_call, CompareMode::Exact)
        .unwrap_or_else(|error| panic!("old fun after same-code reload: {error}"));
}

#[test]
fn local_fun_from_purged_old_code_raises_badfun() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping fun purge differential test");
        return;
    };
    let module = "vm_fun_table_purge";
    let old_source = "-module(vm_fun_table_purge). -export([make/0,call/1,decode/1]). \
        make() -> fun() -> old end. call(F) -> try F() catch error:{badfun,_} -> badfun end. \
        decode(B) -> binary_to_term(B).";
    let new_source = "-module(vm_fun_table_purge). -export([make/0,call/1,decode/1]). \
        make() -> fun() -> new end. call(F) -> try F() catch error:{badfun,_} -> badfun end. \
        decode(B) -> binary_to_term(B).";
    let old_beam = reference.compile_named(module, old_source, &[]).unwrap();
    let new_beam = reference.compile_named(module, new_source, &[]).unwrap();
    let purge_module = "vm_fun_table_purge_helper";
    let purge_source = "-module(vm_fun_table_purge_helper). -export([run/0]). \
        run() -> case whereis(erts_code_purger) of \
        undefined -> register(erts_code_purger,self()), \
        Prep=erts_internal:purge_module(vm_fun_table_purge,prepare), \
        Complete=erts_internal:purge_module(vm_fun_table_purge,complete), {Prep,Complete}; \
        _ -> {Old,_Killed}=erts_code_purger:purge(vm_fun_table_purge), {Old,Old} end.";
    let purge_beam = reference
        .compile_named(purge_module, purge_source, &[])
        .unwrap();

    reference.load(module, &old_beam).unwrap();
    let old_ref = match reference.call(module, "make", &[]) {
        CallResult::Ok(fun) => fun,
        other => panic!("make before purge failed: {other:?}"),
    };
    let old_external =
        match reference.call("erlang", "term_to_binary", std::slice::from_ref(&old_ref)) {
            CallResult::Ok(term) if matches!(term, OwnedTerm::Binary(_)) => {
                let OwnedTerm::Binary(bytes) = &term else {
                    unreachable!()
                };
                OwnedTerm::Binary(bytes.clone())
            }
            other => panic!("term_to_binary before purge failed: {other:?}"),
        };
    reference.load(module, &new_beam).unwrap();
    reference.load(purge_module, &purge_beam).unwrap();
    let purge_expected = reference.call(purge_module, "run", &[]);
    let actual_expected = CallResult::Ok(OwnedTerm::Tuple(vec![
        OwnedTerm::Atom("true".into()),
        OwnedTerm::Atom("true".into()),
    ]));
    compare(&purge_expected, &actual_expected, CompareMode::Exact)
        .unwrap_or_else(|error| panic!("reference purge setup: {error}"));

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &old_beam).unwrap();
    let old_vm = vm.eval_exported(module, "make", &[]).unwrap();
    let mut input_heap = VecHeap::new();
    let encoded = from_owned(&old_external, &mut input_heap).unwrap();
    let decoded_vm = vm.eval_exported(module, "decode", &[encoded]).unwrap();
    reload(&mut vm, module, &new_beam);
    crate::common::load_fixture(&mut vm, &purge_beam).unwrap();
    let purge_actual = call_vm(&mut vm, purge_module, "run", &[]);
    compare(&purge_expected, &purge_actual, CompareMode::Exact)
        .unwrap_or_else(|error| panic!("VM purge setup: {error}"));

    let expected = reference.call(module, "call", &[old_ref]);
    let actual = call_vm(&mut vm, module, "call", &[old_vm.term]);
    compare(&expected, &actual, CompareMode::Exact)
        .unwrap_or_else(|error| panic!("purged old fun: {error}; {expected:?} != {actual:?}"));
    let actual = call_vm(&mut vm, module, "call", &[decoded_vm.term]);
    compare(&expected, &actual, CompareMode::Exact)
        .unwrap_or_else(|error| panic!("purged decoded fun: {error}; {expected:?} != {actual:?}"));
}
