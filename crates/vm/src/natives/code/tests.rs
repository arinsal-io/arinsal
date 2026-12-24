//! Differential tests of the code BIFs against the reference `erl`.

use super::beamfile::{beamfile_chunk, beamfile_module_md5};
use super::debug_info::get_debug_info;
use super::load::prepare;
use super::make_list;
use super::module_info::module_info;
use crate::code_ix::erts_active_code_ix;
use crate::eval_carrier::Vm;
use crate::module::{Module, erts_get_module};
use crate::natives::erl_bif_coverage::coverage_mode_from;
use arinsal_beamops::CoverageMode;
use arinsal_difftest::{CallResult, CompareMode, RefErl, compare};
use arinsal_etf::OwnedTerm;
use arinsal_term::atoms;
use arinsal_term::{ProcessHeapHandle, Term, from_owned, to_owned};

/// `erlang:finish_loading/1` of `binaries` in a process of the node, which commits after
/// its code barrier.
fn loaded(vm: &mut Vm, bytes: &[u8]) -> OwnedTerm {
    let module = arinsal_beamops::disasm::read(bytes)
        .unwrap()
        .module()
        .to_owned();
    let mut owner = crate::boot::test_empty_process();
    let p = &mut owner.c_p();
    let binary = from_owned(
        &OwnedTerm::Binary(bytes.to_vec()),
        &mut ProcessHeapHandle(p.heap_mut()),
    )
    .unwrap();
    let result = vm
        .eval_scheduled(
            "erlang",
            "load_module",
            &[crate::atom_cache::put(&module), binary],
            1,
        )
        .unwrap()
        .term;
    // `load_module/2` reports `finish_loading/1`'s `{Reason,[Module]}` as `{error,Reason}`.
    match &result {
        OwnedTerm::Tuple(fields) => match fields.as_slice() {
            [OwnedTerm::Atom(tag), _] if tag == "module" => OwnedTerm::Atom("ok".into()),
            [OwnedTerm::Atom(tag), reason] if tag == "error" => OwnedTerm::Tuple(vec![
                reason.clone(),
                OwnedTerm::List {
                    elems: vec![OwnedTerm::Atom(module.clone())],
                    tail: Box::new(OwnedTerm::Nil),
                },
            ]),
            _ => panic!("load_module result: {fields:?}"),
        },
        other => panic!("load_module result: {other:?}"),
    }
}

fn value(vm: &mut Vm, module: &str) -> OwnedTerm {
    // Through a scheduler, which runs the module's native code: a module loaded by
    // `prepare_loading` has no interpreter form to run.
    vm.eval_scheduled(module, "value", &[], 1).unwrap().term
}

#[test]
fn code_bifs_beamfile_chunk_and_md5_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping code_bifs beamfile differential test");
        return;
    };
    let module = "code_bifs_beamfile";
    let beam = reference
        .compile_named(
            module,
            "-module(code_bifs_beamfile). -export([run/0]). run() -> ok.",
            &[],
        )
        .unwrap();
    let mut owner = crate::boot::test_empty_process();
    let p = &mut owner.c_p();
    let binary = from_owned(&OwnedTerm::Binary(beam.clone()), p.heap_mut()).unwrap();
    let chunk_id = make_list(
        p,
        b"Code"
            .iter()
            .map(|value| Term::small(i64::from(*value)).unwrap()),
    );
    let chunk = to_owned(beamfile_chunk(p, &[binary, chunk_id])).unwrap();
    let md5 = to_owned(beamfile_module_md5(p, binary)).unwrap();
    let path = std::env::temp_dir().join(format!("{module}-{}.beam", std::process::id()));
    std::fs::write(&path, beam).unwrap();
    let path = path.display().to_string();
    let expected = reference
        .eval(&format!(
            "begin {{ok,B}}=file:read_file(\"{path}\"), {{erts_internal:beamfile_chunk(B,\"Code\"),erts_internal:beamfile_module_md5(B)}} end"
        ))
        .unwrap();
    assert_eq!(
        OwnedTerm::Tuple(vec![chunk, md5]),
        expected,
        "beamfile BIF results"
    );
    drop(std::fs::remove_file(path));
}

#[test]
fn code_bifs_function_counters_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping code_bifs function coverage differential test");
        return;
    };
    let module = "code_bifs_function_cov";
    let beam = reference
        .compile_named(
            module,
            "-module(code_bifs_function_cov). -export([run/0,f/0]). run() -> f(), f(). f() -> ok.",
            &[],
        )
        .unwrap();
    assert_eq!(
        reference
            .eval("code:set_coverage_mode(function_counters)")
            .unwrap(),
        OwnedTerm::Atom("none".into())
    );
    reference.load(module, &beam).unwrap();
    reference.eval("code_bifs_function_cov:run()").unwrap();
    let expected = reference
        .eval("code:get_coverage(function, code_bifs_function_cov)")
        .unwrap();

    let mut vm = crate::boot::test_node();
    crate::erl_init::set_erts_coverage_mode(CoverageMode::FunctionCounters);
    loaded(&mut vm, &beam);
    vm.eval_scheduled(module, "run", &[], 1).unwrap();
    let actual = vm
        .eval_scheduled(
            "code",
            "get_coverage",
            &[
                Term::atom(arinsal_term::atoms::FUNCTION),
                crate::atom_cache::put(module),
            ],
            1,
        )
        .unwrap()
        .term;
    similar_asserts::assert_eq!(actual, expected);
}

#[test]
fn code_bifs_line_counters_and_reset_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping code_bifs line coverage differential test");
        return;
    };
    let module = "code_bifs_line_cov";
    let beam = reference
        .compile_named(
            module,
            "-module(code_bifs_line_cov). -export([run/0]). run() -> ok.",
            &[OwnedTerm::Atom("line_coverage".into())],
        )
        .unwrap();
    reference
        .eval("code:set_coverage_mode(line_counters)")
        .unwrap();
    reference.load(module, &beam).unwrap();
    reference.eval("code_bifs_line_cov:run()").unwrap();
    let expected = reference
        .eval("{code:get_coverage(line, code_bifs_line_cov),code:get_coverage(cover_id_line, code_bifs_line_cov)}")
        .unwrap();

    let mut vm = crate::boot::test_node();
    crate::erl_init::set_erts_coverage_mode(CoverageMode::LineCounters);
    loaded(&mut vm, &beam);
    vm.eval_scheduled(module, "run", &[], 1).unwrap();
    let module = crate::atom_cache::put(module);
    let line = vm
        .eval_scheduled(
            "code",
            "get_coverage",
            &[Term::atom(atoms::LINE), module],
            1,
        )
        .unwrap()
        .term;
    let cover_id = vm
        .eval_scheduled(
            "code",
            "get_coverage",
            &[crate::atom_cache::put("cover_id_line"), module],
            1,
        )
        .unwrap()
        .term;
    let actual = OwnedTerm::Tuple(vec![line, cover_id]);
    similar_asserts::assert_eq!(actual, expected);
    similar_asserts::assert_eq!(
        vm.eval_scheduled("code", "reset_coverage", &[module], 1)
            .unwrap()
            .term,
        OwnedTerm::Atom("ok".into())
    );
}

#[test]
fn code_bifs_debug_info_without_debug_chunk_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping code_bifs debug info differential test");
        return;
    };
    let module = "code_bifs_debug_info";
    let beam = reference
        .compile_named(
            module,
            "-module(code_bifs_debug_info). -export([run/0]). run() -> ok.",
            &[],
        )
        .unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference
        .eval("code:get_debug_info(code_bifs_debug_info)")
        .unwrap();
    let mut vm = crate::boot::test_node();
    loaded(&mut vm, &beam);
    let actual = to_owned(get_debug_info(
        &mut crate::boot::test_empty_process().c_p(),
        crate::atom_cache::put(module),
    ))
    .unwrap();
    assert_eq!(actual, expected);

    let debug_module = "code_bifs_debug_chunk";
    let debug_beam = reference
        .compile_named(
            debug_module,
            "-module(code_bifs_debug_chunk). -export([run/1]). run(X) -> Y = X + 1, Y.",
            &[
                OwnedTerm::Atom("debug_info".into()),
                OwnedTerm::Atom("beam_debug_info".into()),
            ],
        )
        .unwrap();
    reference.load(debug_module, &debug_beam).unwrap();
    let expected = reference
        .eval("code:get_debug_info(code_bifs_debug_chunk)")
        .unwrap();
    loaded(&mut vm, &debug_beam);
    let actual = to_owned(get_debug_info(
        &mut crate::boot::test_empty_process().c_p(),
        crate::atom_cache::put(debug_module),
    ))
    .unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn code_bifs_function_flags_and_invalid_modes_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping code_bifs mode differential test");
        return;
    };
    let module = "code_bifs_function_flags";
    let beam = reference
        .compile_named(
            module,
            "-module(code_bifs_function_flags). -export([run/0,f/0]). run() -> f(). f() -> ok.",
            &[],
        )
        .unwrap();
    assert_eq!(
        reference.eval("code:set_coverage_mode(function)").unwrap(),
        OwnedTerm::Atom("none".into())
    );
    reference.load(module, &beam).unwrap();
    reference.eval("code_bifs_function_flags:run()").unwrap();
    let expected = reference
        .eval("code:get_coverage(function, code_bifs_function_flags)")
        .unwrap();
    let mut vm = crate::boot::test_node();
    crate::erl_init::set_erts_coverage_mode(CoverageMode::Function);
    loaded(&mut vm, &beam);
    vm.eval_scheduled(module, "run", &[], 1).unwrap();
    let actual = vm
        .eval_scheduled(
            "code",
            "get_coverage",
            &[
                Term::atom(arinsal_term::atoms::FUNCTION),
                crate::atom_cache::put(module),
            ],
            1,
        )
        .unwrap()
        .term;
    similar_asserts::assert_eq!(actual, expected);
    assert!(coverage_mode_from(crate::atom_cache::put("unknown_mode")).is_none());
}

#[test]
fn two_versions_and_delete_match_erl() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping code version differential test");
        return;
    };
    let v1 = reference
        .compile_named(
            "arinsal_hot_versions",
            "-module(arinsal_hot_versions). -export([value/0]). value() -> v1.",
            &[],
        )
        .unwrap();
    let v2 = reference
        .compile_named(
            "arinsal_hot_versions",
            "-module(arinsal_hot_versions). -export([value/0]). value() -> v2.",
            &[],
        )
        .unwrap();
    let mut vm = crate::boot::test_node();
    assert_eq!(loaded(&mut vm, &v1), OwnedTerm::Atom("ok".into()));
    reference.load("arinsal_hot_versions", &v1).unwrap();
    assert_eq!(
        value(&mut vm, "arinsal_hot_versions"),
        OwnedTerm::Atom("v1".into())
    );
    assert_eq!(loaded(&mut vm, &v2), OwnedTerm::Atom("ok".into()));
    reference.load("arinsal_hot_versions", &v2).unwrap();
    assert_eq!(
        value(&mut vm, "arinsal_hot_versions"),
        OwnedTerm::Atom("v2".into())
    );
    assert_eq!(
        erts_get_module("arinsal_hot_versions", erts_active_code_ix())
            .is_some_and(|module| module.old().is_some()),
        reference.call(
            "erlang",
            "check_old_code",
            &[OwnedTerm::Atom("arinsal_hot_versions".into())]
        ) == CallResult::Ok(OwnedTerm::Atom("true".into()))
    );
    assert_eq!(
        loaded(&mut vm, &v1),
        OwnedTerm::Tuple(vec![
            OwnedTerm::Atom("not_purged".into()),
            OwnedTerm::List {
                elems: vec![OwnedTerm::Atom("arinsal_hot_versions".into())],
                tail: Box::new(OwnedTerm::Nil)
            }
        ])
    );

    let deletion = reference
        .compile_named(
            "arinsal_hot_delete",
            "-module(arinsal_hot_delete). -export([value/0]). value() -> ok.",
            &[],
        )
        .unwrap();
    assert_eq!(loaded(&mut vm, &deletion), OwnedTerm::Atom("ok".into()));
    reference.load("arinsal_hot_delete", &deletion).unwrap();
    let deleted = vm
        .eval_scheduled(
            "erlang",
            "delete_module",
            &[crate::atom_cache::put("arinsal_hot_delete")],
            1,
        )
        .unwrap()
        .term;
    assert_eq!(
        deleted,
        match reference.call(
            "erlang",
            "delete_module",
            &[OwnedTerm::Atom("arinsal_hot_delete".into())]
        ) {
            CallResult::Ok(term) => term,
            other => panic!("{other:?}"),
        }
    );
    assert!(
        erts_get_module("arinsal_hot_delete", erts_active_code_ix())
            .and_then(Module::curr)
            .is_none()
    );
}

#[test]
fn multi_module_finish_is_atomic_on_old_code_conflict() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping atomic loading test");
        return;
    };
    let compile = |name: &str, version: &str| {
        reference
            .compile_named(
                name,
                &format!("-module({name}). -export([value/0]). value() -> {version}."),
                &[],
            )
            .unwrap()
    };
    let a1 = compile("arinsal_atomic_a", "v1");
    let a2 = compile("arinsal_atomic_a", "v2");
    let a3 = compile("arinsal_atomic_a", "v3");
    let b1 = compile("arinsal_atomic_b", "v1");
    let b2 = compile("arinsal_atomic_b", "v2");
    let control = reference
        .compile_named(
            "arinsal_atomic_control",
            r#"
-module(arinsal_atomic_control).
-export([run/5]).
run(A1,A2,A3,B1,B2) ->
ok = load(A1,B1),
ok = load(A2,B2),
load(A3,B1).
load(A,B) ->
erlang:finish_loading([erlang:prepare_loading(arinsal_atomic_a,A),
                       erlang:prepare_loading(arinsal_atomic_b,B)]).
"#,
            &[],
        )
        .unwrap();
    reference.load("arinsal_atomic_control", &control).unwrap();
    let expected = reference.call(
        "arinsal_atomic_control",
        "run",
        &[&a1, &a2, &a3, &b1, &b2].map(|bytes| OwnedTerm::Binary(bytes.clone())),
    );
    let CallResult::Ok(expected) = expected else {
        panic!("OTP finish_loading result: {expected:?}");
    };
    let mut vm = crate::boot::test_node();
    assert_eq!(loaded(&mut vm, &control), OwnedTerm::Atom("ok".into()));
    let mut owner = crate::boot::test_empty_process();
    let p = &mut owner.c_p();
    let args = [&a1, &a2, &a3, &b1, &b2].map(|bytes| {
        from_owned(
            &OwnedTerm::Binary(bytes.clone()),
            &mut ProcessHeapHandle(p.heap_mut()),
        )
        .unwrap()
    });
    let actual = vm
        .eval_scheduled("arinsal_atomic_control", "run", &args, 1)
        .unwrap()
        .term;
    similar_asserts::assert_eq!(actual, expected);
    similar_asserts::assert_eq!(
        value(&mut vm, "arinsal_atomic_a"),
        OwnedTerm::Atom("v2".into())
    );
    similar_asserts::assert_eq!(
        value(&mut vm, "arinsal_atomic_b"),
        OwnedTerm::Atom("v2".into())
    );
}

#[test]
fn module_info_matches_erl() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping module info differential test");
        return;
    };
    let bytes = reference
        .compile_named(
            "arinsal_hot_info",
            "-module(arinsal_hot_info). -author(test). -export([value/0]). value() -> ok.",
            &[],
        )
        .unwrap();
    reference.load("arinsal_hot_info", &bytes).unwrap();
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &bytes).unwrap();
    let lists = Term::atom(arinsal_term::global_atoms().intern("lists").unwrap());
    similar_asserts::assert_eq!(
        vm.eval_scheduled("code", "ensure_loaded", &[lists], 1)
            .unwrap()
            .text(),
        "{module,lists}"
    );
    for module in ["arinsal_hot_info", "lists"] {
        for field in [
            None,
            Some("module"),
            Some("exports"),
            Some("functions"),
            Some("attributes"),
            Some("compile"),
            Some("md5"),
            Some("nifs"),
            Some("native"),
        ] {
            if module == "lists" && (field.is_none() || field == Some("exports")) {
                continue;
            }
            let mut args = vec![OwnedTerm::Atom(module.into())];
            if let Some(field) = field {
                args.push(OwnedTerm::Atom(field.into()));
            }
            let expected = reference.call("erlang", "get_module_info", &args);
            let mut owner = crate::boot::test_empty_process();
            let p = &mut owner.c_p();
            let terms: Vec<_> = args
                .iter()
                .map(|arg| {
                    let mut heap = ProcessHeapHandle(p.heap_mut());
                    from_owned(arg, &mut heap).unwrap()
                })
                .collect();
            let value = module_info(p, &terms);
            assert_ne!(value, Term::NON_VALUE);
            let actual = CallResult::Ok(to_owned(value).unwrap());
            compare(&actual, &expected, CompareMode::Exact)
                .unwrap_or_else(|error| panic!("{module} {field:?}: {error}"));
        }
    }
    let expected = reference.call("arinsal_hot_info", "module_info", &[]);
    let actual = vm
        .eval_scheduled("arinsal_hot_info", "module_info", &[], 1)
        .unwrap();
    compare(&CallResult::Ok(actual.term), &expected, CompareMode::Exact).unwrap();
}

fn rewrite_beam_chunk(beam: &[u8], tag: &[u8; 4], replacement: Option<&[u8]>) -> Vec<u8> {
    assert_eq!(&beam[0..4], b"FOR1");
    assert_eq!(&beam[8..12], b"BEAM");
    let mut out = Vec::with_capacity(beam.len());
    out.extend_from_slice(&beam[0..12]);
    let mut at = 12;
    while at + 8 <= beam.len() {
        let chunk_tag = &beam[at..at + 4];
        let len = u32::from_be_bytes(beam[at + 4..at + 8].try_into().unwrap()) as usize;
        let padded = (len + 3) & !3;
        let body = &beam[at + 8..at + 8 + len];
        if chunk_tag == tag {
            if let Some(new_body) = replacement {
                out.extend_from_slice(chunk_tag);
                out.extend_from_slice(&(new_body.len() as u32).to_be_bytes());
                out.extend_from_slice(new_body);
                let pad = ((new_body.len() + 3) & !3) - new_body.len();
                out.resize(out.len() + pad, 0);
            }
        } else {
            out.extend_from_slice(chunk_tag);
            out.extend_from_slice(&(len as u32).to_be_bytes());
            out.extend_from_slice(body);
            let pad = padded - len;
            out.resize(out.len() + pad, 0);
        }
        at += 8 + padded;
    }
    let form_len = (out.len() - 8) as u32;
    out[4..8].copy_from_slice(&form_len.to_be_bytes());
    out
}

#[test]
fn module_info_attr_and_compile_sizes_in_code_header() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping code header attr/compile size test");
        return;
    };
    let bytes = reference
        .compile_named(
            "arinsal_hdr_sizes",
            concat!(
                "-module(arinsal_hdr_sizes). ",
                "-rich({1.5, <<1,2,3,4>>, #{k => [1, 2, 1000000000000000000000000]}}). ",
                "-export([value/0]). ",
                "value() -> ok."
            ),
            &[],
        )
        .unwrap();
    reference.load("arinsal_hdr_sizes", &bytes).unwrap();
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &bytes).unwrap();
    let mod_atom = arinsal_term::global_atoms()
        .intern("arinsal_hdr_sizes")
        .unwrap();
    let instance = erts_get_module(&mod_atom, erts_active_code_ix())
        .and_then(Module::curr)
        .expect("loaded module");
    let chunks = crate::code_ix::raw::code_header_chunks(instance.code_hdr());
    let (attr_bytes, attr_words) = chunks.attr.expect("attr chunk present");
    let (compile_bytes, compile_words) = chunks.compile.expect("compile chunk present");
    assert_eq!(
        attr_words,
        arinsal_external::external_dec_size::erts_decode_ext_size(attr_bytes)
            .unwrap()
            .0
    );
    assert_eq!(
        compile_words,
        arinsal_external::external_dec_size::erts_decode_ext_size(compile_bytes)
            .unwrap()
            .0
    );
    for field in [None, Some("attributes"), Some("compile")] {
        let mut args = vec![OwnedTerm::Atom("arinsal_hdr_sizes".into())];
        if let Some(field) = field {
            args.push(OwnedTerm::Atom(field.into()));
        }
        let expected = reference.call("erlang", "get_module_info", &args);
        let mut owner = crate::boot::test_empty_process();
        let p = &mut owner.c_p();
        let terms: Vec<_> = args
            .iter()
            .map(|arg| {
                let mut heap = ProcessHeapHandle(p.heap_mut());
                from_owned(arg, &mut heap).unwrap()
            })
            .collect();
        let value = module_info(p, &terms);
        assert_ne!(value, Term::NON_VALUE);
        compare(
            &CallResult::Ok(to_owned(value).unwrap()),
            &expected,
            CompareMode::Exact,
        )
        .unwrap();
    }
}

#[test]
fn module_info_stripped_and_corrupt_attr_compile_chunks_match_erl() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping stripped/corrupt attr/compile chunk test");
        return;
    };
    let base = reference
        .compile_named(
            "arinsal_chunk_edge",
            "-module(arinsal_chunk_edge). -author(test). -export([v/0]). v() -> ok.",
            &[],
        )
        .unwrap();

    // Stripped Attr and CInf chunks load cleanly and yield [] for attributes and compile.
    let stripped = rewrite_beam_chunk(&rewrite_beam_chunk(&base, b"Attr", None), b"CInf", None);
    reference.load("arinsal_chunk_edge", &stripped).unwrap();
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &stripped).unwrap();
    let mod_atom = arinsal_term::global_atoms()
        .intern("arinsal_chunk_edge")
        .unwrap();
    let instance = erts_get_module(&mod_atom, erts_active_code_ix())
        .and_then(Module::curr)
        .expect("loaded module");
    let chunks = crate::code_ix::raw::code_header_chunks(instance.code_hdr());
    assert!(chunks.attr.is_none());
    assert!(chunks.compile.is_none());
    for field in ["attributes", "compile"] {
        let args = [
            OwnedTerm::Atom("arinsal_chunk_edge".into()),
            OwnedTerm::Atom(field.into()),
        ];
        let expected = reference.call("erlang", "get_module_info", &args);
        let mut owner = crate::boot::test_empty_process();
        let p = &mut owner.c_p();
        let terms: Vec<_> = args
            .iter()
            .map(|arg| {
                let mut heap = ProcessHeapHandle(p.heap_mut());
                from_owned(arg, &mut heap).unwrap()
            })
            .collect();
        let value = module_info(p, &terms);
        assert_eq!(value, Term::NIL);
        compare(
            &CallResult::Ok(to_owned(value).unwrap()),
            &expected,
            CompareMode::Exact,
        )
        .unwrap();
    }

    // Corrupted Attr or CInf chunks fail prepare_loading with {error, badfile} as in erts.
    for (tag, bad_bytes) in [
        (b"Attr", &[131u8, 255u8][..]),
        (b"Attr", &[130u8, 106u8][..]),
        (b"CInf", &[131u8, 255u8][..]),
    ] {
        let corrupt = rewrite_beam_chunk(&base, tag, Some(bad_bytes));
        let expected = reference.call(
            "erlang",
            "prepare_loading",
            &[
                OwnedTerm::Atom("arinsal_chunk_edge".into()),
                OwnedTerm::Binary(corrupt.clone()),
            ],
        );
        let mut owner = crate::boot::test_empty_process();
        let p = &mut owner.c_p();
        let bin = {
            let mut heap = ProcessHeapHandle(p.heap_mut());
            from_owned(&OwnedTerm::Binary(corrupt), &mut heap).unwrap()
        };
        let result = prepare(p, &[Term::atom(mod_atom), bin]);
        compare(
            &CallResult::Ok(to_owned(result).unwrap()),
            &expected,
            CompareMode::Exact,
        )
        .unwrap();
    }
}

#[test]
fn on_load_stays_pending_until_commit() {
    use similar_asserts::assert_eq;

    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping on_load differential test");
        return;
    };
    let bytes = reference.compile_named("arinsal_hot_onload", "-module(arinsal_hot_onload). -on_load(init/0). -export([value/0,init/0]). init() -> ok. value() -> loaded.", &[]).unwrap();
    let mut vm = crate::boot::test_node();
    assert_eq!(
        loaded(&mut vm, &bytes),
        OwnedTerm::Tuple(vec![
            OwnedTerm::Atom("on_load".into()),
            OwnedTerm::List {
                elems: vec![OwnedTerm::Atom("arinsal_hot_onload".into())],
                tail: Box::new(OwnedTerm::Nil)
            }
        ])
    );
    assert!(
        erts_get_module("arinsal_hot_onload", erts_active_code_ix())
            .and_then(Module::curr)
            .is_none()
    );
    // Running the on_load code itself goes through erlang:call_on_load_function/1
    // (covered by tests/nif_dynamic.rs); here only the pending/commit protocol is checked.
    vm.eval_scheduled(
        "erlang",
        "finish_after_on_load",
        &[
            crate::atom_cache::put("arinsal_hot_onload"),
            Term::atom(atoms::TRUE),
        ],
        1,
    )
    .unwrap();
    reference.load("arinsal_hot_onload", &bytes).unwrap();
    let expected = reference.call("arinsal_hot_onload", "value", &[]);
    let actual = CallResult::Ok(value(&mut vm, "arinsal_hot_onload"));
    compare(&actual, &expected, CompareMode::Exact).unwrap();
    // The module has no interpreter form: a scheduler runs its native code.
    let init = vm
        .eval_scheduled("arinsal_hot_onload", "init", &[], 1)
        .unwrap();
    compare(
        &CallResult::Ok(init.term),
        &reference.call("arinsal_hot_onload", "init", &[]),
        CompareMode::Exact,
    )
    .unwrap();
}

#[test]
fn check_process_code_wrappers_match_erl() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping purge differential test");
        return;
    };
    let v1 = reference.compile_named("arinsal_hot_loop", "-module(arinsal_hot_loop). -export([value/0,loop/1]). value() -> v1. loop(Parent) -> Parent ! {ready,self()}, wait(). wait() -> receive stop -> ok after 10 -> wait() end.", &[]).unwrap();
    let v2 = reference.compile_named("arinsal_hot_loop", "-module(arinsal_hot_loop). -export([value/0,loop/1]). value() -> v2. loop(Parent) -> Parent ! {ready,self()}, wait(). wait() -> receive stop -> ok after 10 -> wait() end.", &[]).unwrap();
    let control = reference.compile_named("arinsal_hot_control", "-module(arinsal_hot_control). -export([run/1]). run(Bin) -> process_flag(trap_exit,true), Pid=spawn_link(arinsal_hot_loop,loop,[self()]), receive {ready,Pid} -> ok end, Prep=erlang:prepare_loading(arinsal_hot_loop,Bin), ok=erlang:finish_loading([Prep]), Old=erlang:check_old_code(arinsal_hot_loop), New=arinsal_hot_loop:value(), Check2=erlang:check_process_code(Pid,arinsal_hot_loop), Check3=erlang:check_process_code(Pid,arinsal_hot_loop,[{allow_gc,true}]), Pid ! stop, Exit=receive {'EXIT',Pid,Reason} -> Reason after 2000 -> timeout end, {Old,New,Check2,Check3,Exit}.", &[]).unwrap();
    reference.load("arinsal_hot_loop", &v1).unwrap();
    reference.load("arinsal_hot_control", &control).unwrap();
    let expected = reference.call(
        "arinsal_hot_control",
        "run",
        &[OwnedTerm::Binary(v2.clone())],
    );
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &v1).unwrap();
    crate::fixture_code::load(&mut vm, &control).unwrap();
    let mut heap = arinsal_term::VecHeap::new();
    let binary = from_owned(&OwnedTerm::Binary(v2), &mut heap).unwrap();
    let result = vm
        .eval_scheduled("arinsal_hot_control", "run", &[binary], 2)
        .unwrap();
    compare(&CallResult::Ok(result.term), &expected, CompareMode::Exact).unwrap();
}

#[test]
fn cpc_finds_old_return_address_on_target_stack() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping CPC return-address differential test");
        return;
    };
    let wait = reference
        .compile_named(
            "arinsal_cpc_wait",
            "-module(arinsal_cpc_wait). -export([wait/1]). wait(Parent) -> Parent ! {ready,self()}, receive continue -> ok end.",
            &[],
        )
        .unwrap();
    let old = reference
        .compile_named(
            "arinsal_cpc_return",
            "-module(arinsal_cpc_return). -export([hold/1]). hold(Parent) -> arinsal_cpc_wait:wait(Parent), old_return(). old_return() -> old.",
            &[],
        )
        .unwrap();
    let new = reference
        .compile_named(
            "arinsal_cpc_return",
            "-module(arinsal_cpc_return). -export([hold/1]). hold(Parent) -> Parent ! {new,self()}, ok. old_return() -> new.",
            &[],
        )
        .unwrap();
    let control = reference
        .compile_named(
            "arinsal_cpc_control",
            "-module(arinsal_cpc_control). -export([run/1]). run(Bin) -> process_flag(trap_exit,true), Pid=spawn_link(arinsal_cpc_return,hold,[self()]), receive {ready,Pid} -> ok end, Prep=erlang:prepare_loading(arinsal_cpc_return,Bin), ok=erlang:finish_loading([Prep]), Check=erlang:check_process_code(Pid,arinsal_cpc_return), Pid ! continue, Exit=receive {'EXIT',Pid,Reason} -> Reason after 2000 -> timeout end, {Check,Exit}.",
            &[],
        )
        .unwrap();
    reference.load("arinsal_cpc_wait", &wait).unwrap();
    reference.load("arinsal_cpc_return", &old).unwrap();
    reference.load("arinsal_cpc_control", &control).unwrap();
    let expected = reference.call(
        "arinsal_cpc_control",
        "run",
        &[OwnedTerm::Binary(new.clone())],
    );

    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &wait).unwrap();
    crate::fixture_code::load(&mut vm, &old).unwrap();
    crate::fixture_code::load(&mut vm, &control).unwrap();
    let mut heap = arinsal_term::VecHeap::new();
    let binary = from_owned(&OwnedTerm::Binary(new), &mut heap).unwrap();
    let result = vm
        .eval_scheduled("arinsal_cpc_control", "run", &[binary], 2)
        .unwrap();
    compare(&CallResult::Ok(result.term), &expected, CompareMode::Exact).unwrap();
}

/// A process whose native code is inside a BIF that handles signals (demonitor with
/// flush) still references its module: erts runs check_process_code only at the
/// process' scheduling point.
#[test]
fn cpc_sees_process_inside_signal_handling_bif() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping CPC mid-BIF differential test");
        return;
    };
    let busy_source = "-module(arinsal_cpc_busy). -export([loop/1]). loop(0) -> done; loop(N) -> erlang:demonitor(make_ref(), [flush]), loop(N - 1).";
    let old = reference
        .compile_named("arinsal_cpc_busy", busy_source, &[])
        .unwrap();
    let control = reference
        .compile_named(
            "arinsal_cpc_busy_control",
            "-module(arinsal_cpc_busy_control). -export([run/1]). run(Bin) -> Pid = spawn(arinsal_cpc_busy, loop, [1 bsl 40]), receive after 20 -> ok end, Prep = erlang:prepare_loading(arinsal_cpc_busy, Bin), ok = erlang:finish_loading([Prep]), Res = check(Pid, 300, {0, 0}), exit(Pid, kill), Res. check(_, 0, Acc) -> Acc; check(Pid, N, {T, F}) -> case erlang:check_process_code(Pid, arinsal_cpc_busy) of true -> check(Pid, N - 1, {T + 1, F}); false -> check(Pid, N - 1, {T, F + 1}) end.",
            &[],
        )
        .unwrap();
    reference.load("arinsal_cpc_busy", &old).unwrap();
    reference
        .load("arinsal_cpc_busy_control", &control)
        .unwrap();
    let expected = reference.call(
        "arinsal_cpc_busy_control",
        "run",
        &[OwnedTerm::Binary(old.clone())],
    );

    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &old).unwrap();
    crate::fixture_code::load(&mut vm, &control).unwrap();
    let mut heap = arinsal_term::VecHeap::new();
    let binary = from_owned(&OwnedTerm::Binary(old), &mut heap).unwrap();
    let result = vm
        .eval_scheduled("arinsal_cpc_busy_control", "run", &[binary], 2)
        .unwrap();
    compare(&CallResult::Ok(result.term), &expected, CompareMode::Exact).unwrap();
}

#[test]
fn code_load_binary_on_load_success_and_failure_match_erl() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping on_load differential test");
        return;
    };
    let ok = reference.compile_named("arinsal_onload_ok", "-module(arinsal_onload_ok). -on_load(init/0). -export([value/0]). init() -> ok. value() -> ok.", &[]).unwrap();
    let bad = reference.compile_named("arinsal_onload_bad", "-module(arinsal_onload_bad). -on_load(init/0). -export([value/0]). init() -> error. value() -> bad.", &[]).unwrap();
    let control = reference.compile_named("arinsal_onload_control", "-module(arinsal_onload_control). -export([run/2]). run(Ok,Bad) -> A=load(arinsal_onload_ok,Ok), B=erlang:module_loaded(arinsal_onload_ok), C=load(arinsal_onload_bad,Bad), D=erlang:module_loaded(arinsal_onload_bad), {A,B,C,D}. load(M,Bin) -> case erlang:prepare_loading(M,Bin) of {error,_}=Error -> Error; Prep -> case erlang:finish_loading([Prep]) of ok -> {module,M}; {on_load,[M]} -> Keep=erlang:call_on_load_function(M)=:=ok, true=erlang:finish_after_on_load(M,Keep), case Keep of true -> {module,M}; false -> {error,on_load_failure} end; {Reason,_} -> {error,Reason} end end.", &[]).unwrap();
    reference.load("arinsal_onload_control", &control).unwrap();
    let expected = reference.call(
        "arinsal_onload_control",
        "run",
        &[
            OwnedTerm::Binary(ok.clone()),
            OwnedTerm::Binary(bad.clone()),
        ],
    );
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &control).unwrap();
    let mut heap = arinsal_term::VecHeap::new();
    let args = [ok, bad].map(|bytes| from_owned(&OwnedTerm::Binary(bytes), &mut heap).unwrap());
    let result = vm
        .eval_scheduled("arinsal_onload_control", "run", &args, 2)
        .unwrap();
    compare(&CallResult::Ok(result.term), &expected, CompareMode::Exact).unwrap();
}

#[test]
fn rejected_batches_preserve_prepared_references_and_bind_local_funs() {
    let reference = RefErl::start().expect("OTP 29.1.1");
    let module = "arinsal_prepared_owner";
    let beam = reference
        .compile_named(
            module,
            r#"
-module(arinsal_prepared_owner).
-export([funs/1]).
funs(N) -> {fun(X) -> X + 1 end, fun(X) -> X + N end}.
"#,
            &[],
        )
        .unwrap();
    let control_module = "arinsal_prepared_owner_control";
    let control = reference
        .compile_named(
            control_module,
            r#"
-module(arinsal_prepared_owner_control).
-export([run/1]).
run(Bin) ->
M = arinsal_prepared_owner,
P = erlang:prepare_loading(M, Bin),
Q = erlang:prepare_loading(M, Bin),
Before = erlang:function_exported(M, funs, 1),
Invalid = finish([P, not_prepared]),
Improper = finish([P | not_a_list]),
DuplicateRef = finish([P, P]),
DuplicateModule = finish([P, Q]),
Loaded = finish([P]),
Consumed = finish([P]),
{Plain, Captured} = M:funs(9),
{Before, Invalid, Improper, DuplicateRef, DuplicateModule, Loaded, Consumed,
 erlang:fun_info(Plain, arity), Plain(2),
 erlang:fun_info(Captured, arity), Captured(2), finish([Q])}.
finish(Refs) ->
try erlang:finish_loading(Refs) catch error:Reason -> Reason end.
"#,
            &[],
        )
        .unwrap();
    reference.load(control_module, &control).unwrap();
    let expected = reference.call(control_module, "run", &[OwnedTerm::Binary(beam.clone())]);
    assert!(matches!(expected, CallResult::Ok(_)), "{expected:?}");
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &control).unwrap();
    let mut heap = arinsal_term::VecHeap::new();
    let binary = from_owned(&OwnedTerm::Binary(beam), &mut heap).unwrap();
    let result = vm
        .eval_scheduled(control_module, "run", &[binary], 1)
        .unwrap();
    compare(&CallResult::Ok(result.term), &expected, CompareMode::Exact).unwrap();
}

#[test]
fn unknown_bs_match_subcommand_is_a_badfile_like_erl() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping malformed bit-match differential test");
        return;
    };
    let mut beam = reference
        .compile_named(
            "arinsal_bad_bs_match",
            "-module(arinsal_bad_bs_match). -export([f/1]). f(<<X:16,_/binary>>) -> X.",
            &[],
        )
        .unwrap();
    let command = b"ensure_at_least";
    let replacement = b"future_cool_cmd";
    assert_eq!(command.len(), replacement.len());
    let offset = beam
        .windows(command.len())
        .position(|window| window == command)
        .expect("compiled binary match contains ensure_at_least");
    beam[offset..offset + command.len()].copy_from_slice(replacement);
    let control = reference
        .compile_named(
            "arinsal_bad_bs_match_control",
            "-module(arinsal_bad_bs_match_control). -export([run/1]). run(Bin) -> case erlang:prepare_loading(arinsal_bad_bs_match,Bin) of {error,_}=Error -> Error; Prep -> erlang:finish_loading([Prep]) end.",
            &[],
        )
        .unwrap();
    reference
        .load("arinsal_bad_bs_match_control", &control)
        .unwrap();
    let expected = reference.call(
        "arinsal_bad_bs_match_control",
        "run",
        &[OwnedTerm::Binary(beam.clone())],
    );

    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &control).unwrap();
    let mut heap = arinsal_term::VecHeap::new();
    let binary = from_owned(&OwnedTerm::Binary(beam), &mut heap).unwrap();
    let result = vm
        .eval_scheduled("arinsal_bad_bs_match_control", "run", &[binary], 1)
        .unwrap();
    compare(&CallResult::Ok(result.term), &expected, CompareMode::Exact).unwrap();
}

#[test]
fn unsigned_bit_match_sizes_beyond_u64_match_erl() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping wide bit-size differential test");
        return;
    };
    let source = "-module(arinsal_wide_bs_match). -export([run/1]). run(<<Byte:8, _:18446744073709551616>>) -> Byte; run(_) -> no.";
    let beam = reference
        .compile_named("arinsal_wide_bs_match", source, &[])
        .unwrap();
    reference.load("arinsal_wide_bs_match", &beam).unwrap();
    let input = OwnedTerm::Binary(vec![42]);
    let expected = reference.call("arinsal_wide_bs_match", "run", std::slice::from_ref(&input));

    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &beam).unwrap();
    let mut heap = arinsal_term::VecHeap::new();
    let input = from_owned(&input, &mut heap).unwrap();
    let result = vm
        .eval_scheduled("arinsal_wide_bs_match", "run", &[input], 1)
        .unwrap();
    compare(&CallResult::Ok(result.term), &expected, CompareMode::Exact).unwrap();
}

#[test]
fn process_holding_old_fun_allows_soft_purge() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping old fun purge differential test");
        return;
    };
    let v1 = reference
        .compile_named(
            "arinsal_fun_purge",
            "-module(arinsal_fun_purge). -export([make/0]). make() -> fun() -> v1 end.",
            &[],
        )
        .unwrap();
    let v2 = reference
        .compile_named(
            "arinsal_fun_purge",
            "-module(arinsal_fun_purge). -export([make/0]). make() -> fun() -> v2 end.",
            &[],
        )
        .unwrap();
    let control = reference.compile_named("arinsal_fun_purge_control", "-module(arinsal_fun_purge_control). -export([run/1]). run(Bin) -> HasPurger=whereis(erts_code_purger)=/=undefined, case HasPurger of true -> ok; false -> register(erts_code_purger,self()) end, process_flag(trap_exit,true), F=arinsal_fun_purge:make(), Parent=self(), Pid=spawn_link(fun() -> Parent ! {ready,self()}, receive stop -> ok end, F end), receive {ready,Pid} -> ok end, Prep=erlang:prepare_loading(arinsal_fun_purge,Bin), ok=erlang:finish_loading([Prep]), Check=erlang:check_process_code(Pid,arinsal_fun_purge), Soft=case HasPurger of true -> erts_code_purger:soft_purge(arinsal_fun_purge); false -> case erlang:check_process_code(Pid,arinsal_fun_purge) of true -> false; false -> case erts_internal:purge_module(arinsal_fun_purge,prepare) of true -> erts_internal:purge_module(arinsal_fun_purge,complete); false -> false end end end, Purged=case HasPurger of true -> case erts_code_purger:purge(arinsal_fun_purge) of {_Old,Killed} -> Killed end; false -> erlang:check_old_code(arinsal_fun_purge) end, Pid ! stop, Exit=receive {'EXIT',Pid,R} -> R after 2000 -> timeout end, {Check,Soft,Purged,Exit}.", &[]).unwrap();
    reference.load("arinsal_fun_purge", &v1).unwrap();
    reference
        .load("arinsal_fun_purge_control", &control)
        .unwrap();
    let expected = reference.call(
        "arinsal_fun_purge_control",
        "run",
        &[OwnedTerm::Binary(v2.clone())],
    );
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &v1).unwrap();
    crate::fixture_code::load(&mut vm, &control).unwrap();
    let mut heap = arinsal_term::VecHeap::new();
    let binary = from_owned(&OwnedTerm::Binary(v2), &mut heap).unwrap();
    let result = vm
        .eval_scheduled("arinsal_fun_purge_control", "run", &[binary], 2)
        .unwrap();
    compare(&CallResult::Ok(result.term), &expected, CompareMode::Exact).unwrap();
}

#[test]
fn delete_module_makes_external_call_undef() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping delete differential test");
        return;
    };
    let target = reference
        .compile_named(
            "arinsal_delete_target",
            "-module(arinsal_delete_target). -export([value/0]). value() -> ok.",
            &[],
        )
        .unwrap();
    let control = reference.compile_named("arinsal_delete_control", "-module(arinsal_delete_control). -export([run/0]). run() -> Deleted=erlang:delete_module(arinsal_delete_target), Call=try arinsal_delete_target:value() catch error:undef -> undef end, {Deleted,Call}.", &[]).unwrap();
    reference.load("arinsal_delete_target", &target).unwrap();
    reference.load("arinsal_delete_control", &control).unwrap();
    let expected = reference.call("arinsal_delete_control", "run", &[]);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &target).unwrap();
    crate::fixture_code::load(&mut vm, &control).unwrap();
    let result = vm
        .eval_scheduled("arinsal_delete_control", "run", &[], 1)
        .unwrap();
    compare(&CallResult::Ok(result.term), &expected, CompareMode::Exact).unwrap();
}

#[test]
fn code_loading_argument_errors_match_erl() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping code argument differential test");
        return;
    };
    let control = reference.compile_named("arinsal_code_errors", "-module(arinsal_code_errors). -export([run/0]). run() -> A=code:load_binary(arinsal_missing,[bad],<<>>), B=try code:load_binary(arinsal_missing,42,<<>>) catch error:R1 -> R1 end, C=try erlang:prepare_loading(arinsal_missing,bad) catch error:R2 -> R2 end, D=try erlang:finish_loading(bad) catch error:R3 -> R3 end, E=try erlang:check_old_code(42) catch error:R4 -> R4 end, F=try erlang:delete_module(42) catch error:R5 -> R5 end, G=try erlang:check_process_code(42,arinsal_missing) catch error:R6 -> R6 end, H=try erts_internal:purge_module(arinsal_missing,prepare) catch error:R7 -> R7 end, {A,B,C,D,E,F,G,H}.", &[]).unwrap();
    reference.load("arinsal_code_errors", &control).unwrap();
    let expected = reference.call("arinsal_code_errors", "run", &[]);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &control).unwrap();
    let result = vm
        .eval_scheduled("arinsal_code_errors", "run", &[], 1)
        .unwrap();
    compare(&CallResult::Ok(result.term), &expected, CompareMode::Exact).unwrap();
}
