//! Differential tests of `has_prepared_code_on_load/1` and `finish_loading/1` of several modules.

use super::load::{has_prepared_code_on_load, prepare};
use crate::code_ix::erts_active_code_ix;
use crate::module::{Module, erts_get_module};
use arinsal_difftest::RefErl;
use arinsal_difftest::{CallResult, CompareMode, compare};
use arinsal_etf::OwnedTerm;
use arinsal_term::{VecHeap, from_owned, to_owned};
use similar_asserts::assert_eq;

#[test]
fn prepared_code_on_load_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping prepared code differential test");
        return;
    };
    for (module, on_load) in [("boot_loop1_plain", false), ("boot_loop1_on_load", true)] {
        let source = if on_load {
            format!("-module({module}). -on_load(init/0). -export([init/0]). init() -> ok.")
        } else {
            format!("-module({module}). -export([run/0]). run() -> ok.")
        };
        let beam = reference.compile_named(module, &source, &[]).unwrap();
        let path =
            std::env::temp_dir().join(format!("arinsal-{module}-{}.beam", std::process::id()));
        std::fs::write(&path, &beam).unwrap();
        let expression = format!(
            "begin {{ok,B}}=file:read_file(\"{}\"), erlang:has_prepared_code_on_load(erlang:prepare_loading({module},B)) end",
            path.display()
        );
        let expected = reference.eval(&expression).unwrap();
        let node = crate::boot::test_node();
        let mut input_heap = VecHeap::new();
        let name = crate::atom_cache::put(module);
        let binary = from_owned(&OwnedTerm::Binary(beam), &mut input_heap).unwrap();
        let mut owner = crate::boot::test_empty_process();
        let p = &mut owner.c_p();
        let prepared = prepare(p, &[name, binary]);
        drop(node);
        let actual = has_prepared_code_on_load(prepared).unwrap();
        assert_eq!(to_owned(actual).unwrap(), expected, "{module}");
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn finish_loading_accepts_multiple_modules() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping finish_loading differential test");
        return;
    };
    let compile = |name: &str, source: &str| reference.compile_named(name, source, &[]).unwrap();
    let [a, b] = ["boot_loop1_batch_a", "boot_loop1_batch_b"].map(|module| {
        compile(
            module,
            &format!("-module({module}). -export([run/0]). run() -> ok."),
        )
    });
    let control = compile(
        "boot_loop1_batch_control",
        r#"
-module(boot_loop1_batch_control).
-export([run/2]).
run(A,B) ->
erlang:finish_loading([erlang:prepare_loading(boot_loop1_batch_a,A),
                       erlang:prepare_loading(boot_loop1_batch_b,B)]).
"#,
    );
    let args = [&a, &b].map(|bytes| OwnedTerm::Binary(bytes.clone()));
    reference
        .load("boot_loop1_batch_control", &control)
        .unwrap();
    let expected = reference.call("boot_loop1_batch_control", "run", &args);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &control).unwrap();
    let mut owner = crate::boot::test_empty_process();
    let p = &mut owner.c_p();
    let args = args.map(|arg| from_owned(&arg, p.heap_mut()).unwrap());
    let actual = vm
        .eval_scheduled("boot_loop1_batch_control", "run", &args, 1)
        .unwrap();
    compare(&CallResult::Ok(actual.term), &expected, CompareMode::Exact).unwrap();
    for module in ["boot_loop1_batch_a", "boot_loop1_batch_b"] {
        assert!(
            erts_get_module(module, erts_active_code_ix())
                .and_then(Module::curr)
                .is_some()
        );
    }
}
