use arinsal_difftest::{CallResult, Error as RefError, RefErl};
use arinsal_etf::OwnedTerm as O;
use arinsal_re::*;
use arinsal_term::{ProcessHeap, from_owned, to_owned};
use arinsal_term::{ProcessHeapHandle, Term, TermError, atoms};
use similar_asserts::assert_eq;

fn test_heap(words: usize) -> ProcessHeap {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    ProcessHeap::with_words(words)
}

fn reference() -> Option<&'static RefErl> {
    match RefErl::shared() {
        Ok(r) => Some(r),
        Err(RefError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("skipping OTP differential: erl or erlc not found");
            None
        }
        Err(e) => panic!("reference failed: {e}"),
    }
}

fn run_local(args: &[O]) -> CallResult {
    let mut heap = test_heap(8192);
    let mut alloc = ProcessHeapHandle(&mut heap);
    let terms: Vec<Term> = args
        .iter()
        .map(|arg| from_owned(arg, &mut alloc).expect("test arg"))
        .collect();
    let mut state = None;
    loop {
        match run_slice(
            &mut alloc,
            "run",
            &terms,
            state.take(),
            loop_limit_for_reductions(4_000),
        ) {
            Ok((Progress::Done(value), _)) => {
                return CallResult::Ok(to_owned(value).expect("convert result"));
            }
            Ok((Progress::Yield(next), _)) => state = Some(next),
            Err(TermError::BadArg) => {
                return CallResult::Exception {
                    class: "error".into(),
                    reason: O::atom("badarg"),
                    stack_top: None,
                };
            }
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }
}

#[test]
fn re_run_capture_types_and_specs_differential() {
    let Some(erl) = reference() else {
        return;
    };

    let small_subject = O::Binary(b"xxab123yy".to_vec());
    let large_subject =
        O::Binary(format!("{}ab123{}", "x".repeat(80), "y".repeat(80)).into_bytes());
    let pattern = O::Binary(b"(?<word>ab)(?<digits>[0-9]+)(?<opt>z)?".to_vec());

    let specs = [
        O::atom("all"),
        O::atom("all_but_first"),
        O::atom("first"),
        O::atom("none"),
        O::atom("all_names"),
        O::list(vec![
            O::atom("word"),
            O::Binary(b"digits".to_vec()),
            O::atom("opt"),
            O::atom("missing"),
        ]),
        O::list(vec![O::Int(0), O::Int(2), O::Int(3), O::Int(9)]),
    ];
    let types = [O::atom("index"), O::atom("list"), O::atom("binary")];

    for subject in [&small_subject, &large_subject] {
        for spec in &specs {
            for ty in &types {
                let opts = O::list(vec![O::Tuple(vec![
                    O::atom("capture"),
                    spec.clone(),
                    ty.clone(),
                ])]);
                let args = [subject.clone(), pattern.clone(), opts];
                let actual = run_local(&args);
                let expected = erl.call("re", "run", &args);
                assert_eq!(
                    actual, expected,
                    "subject={subject:?} spec={spec:?} ty={ty:?}"
                );
            }
        }
    }

    // Dupnames + named capture resolution across alternatives.
    let dup_pattern = O::Binary(b"(?:(?<k>foo)|(?<k>bar))".to_vec());
    for subject in [b"bar".as_slice(), b"foo".as_slice(), b"baz".as_slice()] {
        for ty in &types {
            let opts = O::list(vec![
                O::atom("dupnames"),
                O::Tuple(vec![
                    O::atom("capture"),
                    O::list(vec![O::atom("k")]),
                    ty.clone(),
                ]),
            ]);
            let args = [O::Binary(subject.to_vec()), dup_pattern.clone(), opts];
            let actual = run_local(&args);
            let expected = erl.call("re", "run", &args);
            assert_eq!(actual, expected, "dupnames subject={subject:?} ty={ty:?}");
        }
    }

    // Unicode subject & pattern with index, binary, and list captures.
    let uni_subject = O::Binary("αβγ-123".as_bytes().to_vec());
    let uni_pattern = O::Binary("(?<greek>\\p{L}+)-(?<num>\\d+)".as_bytes().to_vec());
    for ty in &types {
        let opts = O::list(vec![
            O::atom("unicode"),
            O::Tuple(vec![O::atom("capture"), O::atom("all_names"), ty.clone()]),
        ]);
        let args = [uni_subject.clone(), uni_pattern.clone(), opts];
        let actual = run_local(&args);
        let expected = erl.call("re", "run", &args);
        assert_eq!(actual, expected, "unicode ty={ty:?}");
    }
}

#[test]
fn re_compile_export_import_inspect_and_errors_differential() {
    let Some(erl) = reference() else {
        return;
    };

    // Compile error in both compile/2 and run/3 with report_errors.
    let bad_pattern = O::Binary(b"(unclosed".to_vec());
    {
        let mut heap = test_heap(4096);
        let mut alloc = ProcessHeapHandle(&mut heap);
        let pat = from_owned(&bad_pattern, &mut alloc).unwrap();
        let opts = parse_options_term(Term::NIL).unwrap();
        let compiled = compile(&mut alloc, &[pat, Term::NIL], opts).unwrap();
        let actual = CallResult::Ok(to_owned(compiled).unwrap());
        let expected = erl.call("re", "compile", &[bad_pattern.clone(), O::Nil]);
        assert_eq!(actual, expected);
    }
    {
        let args = [
            O::Binary(b"abc".to_vec()),
            bad_pattern.clone(),
            O::list(vec![O::atom("report_errors")]),
        ];
        assert_eq!(run_local(&args), erl.call("re", "run", &args));
    }

    // Export -> import -> inspect -> run with HAlloc builders.
    let mut heap = test_heap(8192);
    let mut alloc = ProcessHeapHandle(&mut heap);
    let pat_term = from_owned(&O::Binary(b"(?<a>foo)(?<b>bar)".to_vec()), &mut alloc).unwrap();
    let exp_opts_term = from_owned(&O::list(vec![O::atom("export")]), &mut alloc).unwrap();
    let parsed = parse_options_term(exp_opts_term).unwrap();
    let exported_tuple = compile(&mut alloc, &[pat_term, exp_opts_term], parsed).unwrap();
    let exported = arinsal_term::erl_term::tuple_element(exported_tuple, 1).unwrap();
    let imported = import(&mut alloc, &[exported]).unwrap();
    let namelist_atom = Term::atom(atoms::NAMELIST);
    let inspected = inspect(&mut alloc, &[imported, namelist_atom]).unwrap();
    assert_eq!(
        to_owned(inspected).unwrap(),
        O::Tuple(vec![
            O::atom("namelist"),
            O::list(vec![O::Binary(b"a".to_vec()), O::Binary(b"b".to_vec())]),
        ])
    );
    let subj = from_owned(&O::Binary(b"xxfoobar".to_vec()), &mut alloc).unwrap();
    let run_opts = from_owned(
        &O::list(vec![O::Tuple(vec![
            O::atom("capture"),
            O::atom("all_names"),
            O::atom("binary"),
        ])]),
        &mut alloc,
    )
    .unwrap();
    let (Progress::Done(res), _) = run_slice(
        &mut alloc,
        "run",
        &[subj, imported, run_opts],
        None,
        loop_limit_for_reductions(4_000),
    )
    .unwrap() else {
        panic!("expected single-slice match");
    };
    assert_eq!(
        to_owned(res).unwrap(),
        O::Tuple(vec![
            O::atom("match"),
            O::list(vec![O::Binary(b"foo".to_vec()), O::Binary(b"bar".to_vec())]),
        ])
    );
}
