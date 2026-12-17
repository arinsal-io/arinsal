use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::{Term, VecHeap, from_owned, global_atoms, to_owned};
use arinsal_vm::db::match_spec::{MatchDialect, MatchProgram, match_spec_test};
use similar_asserts::assert_eq;

fn atom(name: &str) -> OwnedTerm {
    OwnedTerm::atom(name)
}

fn int(value: i64) -> OwnedTerm {
    OwnedTerm::Int(value)
}

fn tuple(values: Vec<OwnedTerm>) -> OwnedTerm {
    OwnedTerm::Tuple(values)
}

fn list(values: Vec<OwnedTerm>) -> OwnedTerm {
    OwnedTerm::list(values)
}

#[cfg(miri)]
fn reference() -> Option<&'static RefErl> {
    eprintln!("skipping external erl reference under Miri isolation");
    None
}

#[cfg(not(miri))]
fn reference() -> Option<&'static RefErl> {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let erl = match RefErl::shared() {
        Ok(erl) => erl,
        Err(error) => {
            eprintln!("skipping differential test: {error}");
            return None;
        }
    };
    let beam = erl
        .compile_named("ets_ops", include_str!("ets_ops.erl"), &[])
        .unwrap();
    erl.load("ets_ops", &beam).unwrap();
    Some(erl)
}

#[test]
fn match_self_pushes_the_process_id() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let specification = list(vec![tuple(vec![
        atom("_"),
        list(vec![]),
        list(vec![tuple(vec![atom("self")])]),
    ])]);
    let mut source = VecHeap::new();
    let specification = from_owned(&specification, &mut source).unwrap();
    let program = MatchProgram::compile(specification).unwrap();
    let mut process = arinsal_vm::nif_test_support::new_test_process();
    let result = program
        .run(
            &mut arinsal_vm::nif_test_support::test_c_p(&mut process),
            Term::small(1).unwrap(),
        )
        .unwrap()
        .unwrap();
    // `self->common.id`: the empty process has the invalid pid.
    assert_eq!(
        result.word(),
        process
            .heap
            .abi
            .common
            .id
            .load(std::sync::atomic::Ordering::Relaxed)
    );
}

#[test]
fn match_spec_validation_and_lists_against_otp_29() {
    let Some(erl) = reference() else {
        return;
    };
    let a = atom("$1");
    let head = tuple(vec![a.clone()]);
    let clause = |guards: Vec<OwnedTerm>, body: Vec<OwnedTerm>| {
        list(vec![tuple(vec![head.clone(), list(guards), list(body)])])
    };
    let cases = vec![
        clause(vec![], vec![list(vec![a.clone()])]),
        clause(
            vec![],
            vec![tuple(vec![atom("element"), int(99), a.clone()])],
        ),
        clause(vec![], vec![tuple(vec![atom("foo"), a.clone()])]),
        clause(vec![], vec![atom("$2")]),
        clause(
            vec![tuple(vec![atom("element"), int(99), a.clone()])],
            vec![atom("true")],
        ),
        clause(
            vec![],
            vec![tuple(vec![atom("hd"), list(vec![atom("hello")])])],
        ),
        clause(
            vec![],
            vec![tuple(vec![
                atom("map_size"),
                OwnedTerm::Map(vec![(atom("a"), int(1))]),
            ])],
        ),
    ];
    let expected = erl.call("ets_ops", "run_specs", &[list(cases.clone())]);
    let mut source = VecHeap::new();
    let object = from_owned(&tuple(vec![int(1)]), &mut source).unwrap();
    let mut actual = Vec::new();
    for case in cases {
        let mut spec_heap = VecHeap::new();
        let specification = from_owned(&case, &mut spec_heap).unwrap();
        let outcome = match MatchProgram::compile(specification) {
            Ok(program) => {
                let mut process = arinsal_vm::nif_test_support::new_test_process();
                list(
                    program
                        .run(
                            &mut arinsal_vm::nif_test_support::test_c_p(&mut process),
                            object,
                        )
                        .unwrap()
                        .into_iter()
                        .map(|value| to_owned(value).unwrap())
                        .collect(),
                )
            }
            Err(_) => atom("badarg"),
        };
        actual.push(outcome);
    }
    assert_eq!(expected, CallResult::Ok(list(actual)));
}

#[test]
fn guard_bif_table_against_otp_29() {
    let Some(erl) = reference() else {
        return;
    };
    let binary = OwnedTerm::Binary(vec![1, 2, 3, 4]);
    let map = OwnedTerm::Map(vec![(atom("a"), int(7))]);
    let value_cases: &[(&str, Vec<OwnedTerm>)] = &[
        ("abs", vec![int(-7)]),
        ("element", vec![int(2), tuple(vec![atom("a"), int(8)])]),
        ("hd", vec![list(vec![int(1), int(2)])]),
        ("tl", vec![list(vec![int(1), int(2)])]),
        ("length", vec![list(vec![int(1), int(2)])]),
        ("map_get", vec![atom("a"), map.clone()]),
        ("map_size", vec![map.clone()]),
        ("is_map_key", vec![atom("a"), map.clone()]),
        ("is_atom", vec![atom("a")]),
        ("is_integer", vec![int(1)]),
        ("is_integer", vec![int(2), int(1), int(3)]),
        ("is_float", vec![OwnedTerm::Float(1.5)]),
        ("is_number", vec![int(1)]),
        ("is_tuple", vec![tuple(vec![int(1)])]),
        ("is_list", vec![list(vec![int(1)])]),
        ("is_map", vec![map.clone()]),
        ("is_binary", vec![binary.clone()]),
        ("is_bitstring", vec![binary.clone()]),
        ("is_boolean", vec![atom("true")]),
        ("is_reference", vec![int(1)]),
        ("is_pid", vec![int(1)]),
        ("is_port", vec![int(1)]),
        ("is_function", vec![int(1)]),
        ("is_function", vec![int(1), int(2)]),
        (
            "is_record",
            vec![tuple(vec![atom("tag"), int(3)]), atom("tag"), int(2)],
        ),
        ("bnot", vec![int(7)]),
        ("band", vec![int(7), int(3)]),
        ("bor", vec![int(7), int(8)]),
        ("bxor", vec![int(7), int(3)]),
        ("bsl", vec![int(7), int(2)]),
        ("bsr", vec![int(7), int(2)]),
        ("float", vec![int(7)]),
        ("round", vec![OwnedTerm::Float(2.5)]),
        ("trunc", vec![OwnedTerm::Float(-2.5)]),
        ("ceil", vec![OwnedTerm::Float(2.2)]),
        ("floor", vec![OwnedTerm::Float(-2.2)]),
        ("size", vec![tuple(vec![int(1)])]),
        ("byte_size", vec![binary.clone()]),
        ("bit_size", vec![binary.clone()]),
        ("binary_part", vec![binary.clone(), int(1), int(2)]),
        (
            "binary_part",
            vec![binary.clone(), tuple(vec![int(1), int(2)])],
        ),
        ("tuple_size", vec![tuple(vec![int(1), int(2)])]),
        ("+", vec![int(7)]),
        ("-", vec![int(7)]),
        ("+", vec![int(7), int(3)]),
        ("-", vec![int(7), int(3)]),
        ("*", vec![int(7), int(3)]),
        ("/", vec![int(7), int(2)]),
        ("div", vec![int(7), int(2)]),
        ("rem", vec![int(7), int(2)]),
        ("max", vec![int(7), int(3)]),
        ("min", vec![int(7), int(3)]),
        ("==", vec![int(1), OwnedTerm::Float(1.0)]),
        ("/=", vec![int(1), int(2)]),
        ("=:=", vec![int(1), OwnedTerm::Float(1.0)]),
        ("=/=", vec![int(1), OwnedTerm::Float(1.0)]),
        (">", vec![int(2), int(1)]),
        (">=", vec![int(2), int(2)]),
        ("<", vec![int(1), int(2)]),
        ("=<", vec![int(1), int(1)]),
        ("not", vec![atom("true")]),
        ("and", vec![atom("true"), atom("false")]),
        ("or", vec![atom("true"), atom("false")]),
        ("xor", vec![atom("true"), atom("false")]),
        (
            "andalso",
            vec![atom("false"), tuple(vec![atom("div"), int(1), int(0)])],
        ),
        (
            "orelse",
            vec![atom("true"), tuple(vec![atom("div"), int(1), int(0)])],
        ),
    ];
    let mut specs = Vec::new();
    for (name, args) in value_cases {
        let expression = tuple(
            std::iter::once(atom(name))
                .chain(args.iter().cloned())
                .collect(),
        );
        for guard in [false, true] {
            specs.push(list(vec![tuple(vec![
                tuple(vec![atom("$1")]),
                list(if guard {
                    vec![expression.clone()]
                } else {
                    Vec::new()
                }),
                list(vec![if guard {
                    atom("ok")
                } else {
                    expression.clone()
                }]),
            ])]));
        }
    }
    let expected = erl.call("ets_ops", "run_specs", &[list(specs.clone())]);
    let mut actual = Vec::new();
    let mut input = VecHeap::new();
    let object = from_owned(&tuple(vec![int(1)]), &mut input).unwrap();
    for (index, spec) in specs.iter().enumerate() {
        let mut source = VecHeap::new();
        let term = from_owned(spec, &mut source).unwrap();
        let result = match MatchProgram::compile(term) {
            Ok(program) => {
                let mut process = arinsal_vm::nif_test_support::new_test_process();
                list(
                    program
                        .run(
                            &mut arinsal_vm::nif_test_support::test_c_p(&mut process),
                            object,
                        )
                        .unwrap()
                        .into_iter()
                        .map(|value| to_owned(value).unwrap())
                        .collect(),
                )
            }
            Err(_) => atom("badarg"),
        };
        actual.push(result);
        let _ = index;
    }
    let CallResult::Ok(OwnedTerm::List {
        elems: ref expected_values,
        ..
    }) = expected
    else {
        panic!("reference failed");
    };
    for (index, (expected, actual)) in expected_values.iter().zip(actual.iter()).enumerate() {
        assert_eq!(expected, actual, "guard case {index}: {:?}", specs[index]);
    }
}

#[test]
fn randomized_guard_expressions_against_otp_29() {
    let Some(erl) = reference() else {
        return;
    };
    let functions: &[(&str, usize)] = &[
        ("abs", 1),
        ("element", 2),
        ("hd", 1),
        ("tl", 1),
        ("length", 1),
        ("map_get", 2),
        ("map_size", 1),
        ("is_map_key", 2),
        ("is_atom", 1),
        ("is_integer", 1),
        ("is_float", 1),
        ("is_number", 1),
        ("is_tuple", 1),
        ("is_list", 1),
        ("is_map", 1),
        ("is_binary", 1),
        ("is_boolean", 1),
        ("is_reference", 1),
        ("is_pid", 1),
        ("is_port", 1),
        ("is_function", 1),
        ("is_function", 2),
        ("is_record", 3),
        ("is_bitstring", 1),
        ("is_integer", 3),
        ("bnot", 1),
        ("band", 2),
        ("bor", 2),
        ("bxor", 2),
        ("bsl", 2),
        ("bsr", 2),
        ("float", 1),
        ("round", 1),
        ("trunc", 1),
        ("ceil", 1),
        ("floor", 1),
        ("size", 1),
        ("byte_size", 1),
        ("bit_size", 1),
        ("tuple_size", 1),
        ("binary_part", 2),
        ("binary_part", 3),
        ("node", 0),
        ("node", 1),
        ("self", 0),
        ("+", 2),
        ("-", 2),
        ("*", 2),
        ("/", 2),
        ("div", 2),
        ("rem", 2),
        ("max", 2),
        ("min", 2),
        ("==", 2),
        ("/=", 2),
        ("=:=", 2),
        ("=/=", 2),
        (">", 2),
        (">=", 2),
        ("<", 2),
        ("=<", 2),
        ("not", 1),
        ("and", 2),
        ("or", 2),
        ("xor", 2),
        ("andalso", 2),
        ("andthen", 2),
        ("orelse", 2),
    ];
    let values = [
        int(0),
        int(-7),
        OwnedTerm::Float(2.5),
        atom("true"),
        atom("a"),
        list(vec![int(1), int(2)]),
        tuple(vec![int(1), int(2)]),
        OwnedTerm::Map(vec![(atom("a"), int(3))]),
        OwnedTerm::Binary(vec![1, 2, 3]),
    ];
    let mut seed = 0x913e_35ab_4d66_7d09_u64;
    let mut specs = Vec::new();
    for index in 0..5000 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let (name, arity) = functions[index % functions.len()];
        let arity = if index % 7 == 0 { arity + 1 } else { arity };
        let mut args = Vec::new();
        for offset in 0..arity {
            let choice = ((seed >> ((offset % 6) * 8)) as usize) % values.len();
            args.push(values[choice].clone());
        }
        let expression = tuple(std::iter::once(atom(name)).chain(args).collect());
        let guard = index % 2 == 0 || name == "self";
        specs.push(list(vec![tuple(vec![
            tuple(vec![atom("$1")]),
            list(if guard {
                vec![expression.clone()]
            } else {
                Vec::new()
            }),
            list(vec![if guard { atom("ok") } else { expression }]),
        ])]));
    }
    let expected = erl.call("ets_ops", "run_specs", &[list(specs.clone())]);
    let CallResult::Ok(OwnedTerm::List {
        elems: ref expected_values,
        ..
    }) = expected
    else {
        panic!("reference failed");
    };
    let mut input = VecHeap::new();
    let object = from_owned(&tuple(vec![int(1)]), &mut input).unwrap();
    for (index, spec) in specs.iter().enumerate() {
        let mut source = VecHeap::new();
        let term = from_owned(spec, &mut source).unwrap();
        let actual = match MatchProgram::compile(term) {
            Ok(program) => {
                let mut process = arinsal_vm::nif_test_support::new_test_process();
                list(
                    program
                        .run(
                            &mut arinsal_vm::nif_test_support::test_c_p(&mut process),
                            object,
                        )
                        .unwrap()
                        .into_iter()
                        .map(|result| to_owned(result).unwrap())
                        .collect(),
                )
            }
            Err(_) => atom("badarg"),
        };
        assert_eq!(
            expected_values[index], actual,
            "random spec {index}: {spec:?}"
        );
    }
}

#[test]
fn trace_operations_are_validated_and_run_on_c_p() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let forms: &[(&str, usize)] = &[
        ("message", 1),
        ("return_trace", 0),
        ("exception_trace", 0),
        ("process_dump", 0),
        ("enable_trace", 1),
        ("disable_trace", 1),
        ("trace", 2),
        ("display", 1),
        ("caller", 0),
        ("caller_line", 0),
        ("current_stacktrace", 0),
        ("set_seq_token", 2),
        ("get_seq_token", 0),
        ("silent", 1),
        ("is_seq_trace", 0),
    ];
    for &(name, arity) in forms {
        let expression = tuple(
            std::iter::once(atom(name))
                .chain((0..arity).map(|_| int(1)))
                .collect(),
        );
        let spec = list(vec![tuple(vec![
            atom("$1"),
            list(vec![]),
            list(vec![expression]),
        ])]);
        let mut source = VecHeap::new();
        let term = from_owned(&spec, &mut source).unwrap();
        assert!(MatchProgram::compile(term).is_err(), "ETS accepted {name}");
        let mut process = arinsal_vm::nif_test_support::new_test_process();
        let program =
            MatchProgram::erts_match_set_compile_trace(&mut process.heap, term, 0, Term::NIL)
                .unwrap_or_else(|error| panic!("{name}: {error:?}"));
        // The opcodes that need no session or stack run against the test process.
        let (expected, expected_flags) = match name {
            "message" => (Term::small(1).unwrap(), 0),
            "return_trace" => (Term::atom(global_atoms().intern("true").unwrap()), 0x1),
            "exception_trace" => (Term::atom(global_atoms().intern("true").unwrap()), 0x4),
            "is_seq_trace" => (Term::atom(global_atoms().intern("true").unwrap()), 0),
            _ => continue,
        };
        let mut return_flags = 0;
        let result = program.run_trace(
            &mut arinsal_vm::nif_test_support::test_c_p(&mut process),
            &[Term::small(1).unwrap()],
            0,
            &mut return_flags,
        );
        similar_asserts::assert_eq!(return_flags, expected_flags, "{name}");
        similar_asserts::assert_eq!(result, expected, "{name}");
    }
}

#[test]
fn valid_match_spec_test_against_otp_29() {
    let Some(erl) = reference() else {
        return;
    };
    let cases = [
        list(vec![tuple(vec![
            tuple(vec![atom("$1")]),
            list(vec![]),
            list(vec![atom("$1")]),
        ])]),
        list(vec![tuple(vec![
            tuple(vec![atom("different")]),
            list(vec![]),
            list(vec![atom("ok")]),
        ])]),
        list(vec![tuple(vec![
            tuple(vec![atom("$1")]),
            list(vec![]),
            list(vec![tuple(vec![atom("element"), int(99), atom("$1")])]),
        ])]),
    ];
    let against = tuple(vec![int(1)]);
    for spec in cases {
        let expected = erl.call(
            "erlang",
            "match_spec_test",
            &[against.clone(), spec.clone(), atom("table")],
        );
        let mut input = VecHeap::new();
        let object = from_owned(&against, &mut input).unwrap();
        let specification = from_owned(&spec, &mut input).unwrap();
        let mut process = arinsal_vm::nif_test_support::new_test_process();
        let actual = match_spec_test(
            &mut arinsal_vm::nif_test_support::test_c_p(&mut process),
            object,
            specification,
            MatchDialect::Table,
        );
        let actual = actual.unwrap();
        assert_eq!(expected, CallResult::Ok(to_owned(actual).unwrap()));
    }
}

#[test]
fn map_head_bindings_against_otp_29() {
    let Some(erl) = reference() else {
        return;
    };
    let object = OwnedTerm::Map((0..40).map(|index| (int(index), int(index * 3))).collect());
    let pattern = OwnedTerm::Map(vec![(int(30), atom("$1"))]);
    let spec = list(vec![tuple(vec![
        pattern,
        list(vec![]),
        list(vec![atom("$1")]),
    ])]);
    let expected = erl.call("ets_ops", "run_map_specs", &[object.clone(), spec.clone()]);
    let mut source = VecHeap::new();
    let value = from_owned(&object, &mut source).unwrap();
    let spec_term = from_owned(&spec, &mut source).unwrap();
    let program = MatchProgram::compile(spec_term).unwrap();
    let mut process = arinsal_vm::nif_test_support::new_test_process();
    let actual = list(
        program
            .run_many(
                &mut arinsal_vm::nif_test_support::test_c_p(&mut process),
                &[value],
            )
            .unwrap()
            .into_iter()
            .map(|term| to_owned(term).unwrap())
            .collect(),
    );
    assert_eq!(expected, CallResult::Ok(actual));
}

#[test]
fn map_body_expressions_against_otp_29() {
    let Some(erl) = reference() else {
        return;
    };
    let object = tuple(vec![int(7)]);
    let mut large = (0..40)
        .map(|index| (int(index), int(index)))
        .collect::<Vec<_>>();
    large[30].1 = atom("$1");
    for body in [
        OwnedTerm::Map(vec![(atom("a"), atom("$1"))]),
        OwnedTerm::Map(vec![(atom("$1"), int(5))]),
        OwnedTerm::Map(large),
    ] {
        let spec = list(vec![tuple(vec![
            tuple(vec![atom("$1")]),
            list(vec![]),
            list(vec![body]),
        ])]);
        let expected = erl.call("ets_ops", "run_map_specs", &[object.clone(), spec.clone()]);
        let mut source = VecHeap::new();
        let value = from_owned(&object, &mut source).unwrap();
        let spec_term = from_owned(&spec, &mut source).unwrap();
        let program = MatchProgram::compile(spec_term).unwrap();
        let mut process = arinsal_vm::nif_test_support::new_test_process();
        let actual = list(
            program
                .run_many(
                    &mut arinsal_vm::nif_test_support::test_c_p(&mut process),
                    &[value],
                )
                .unwrap()
                .into_iter()
                .map(|term| to_owned(term).unwrap())
                .collect(),
        );
        let CallResult::Ok(OwnedTerm::List {
            elems: ref expected_rows,
            ..
        }) = expected
        else {
            panic!("reference failed");
        };
        let OwnedTerm::List {
            elems: actual_rows, ..
        } = &actual
        else {
            unreachable!()
        };
        let OwnedTerm::Map(expected_pairs) = &expected_rows[0] else {
            unreachable!()
        };
        let OwnedTerm::Map(actual_pairs) = &actual_rows[0] else {
            unreachable!()
        };
        // ETF map entry order follows each runtime's HAMT layout; map equality ignores it.
        assert_eq!(expected_pairs.len(), actual_pairs.len());
        for pair in expected_pairs {
            assert!(actual_pairs.contains(pair), "missing map entry {pair:?}");
        }
    }
}

#[test]
fn empty_trace_body_against_otp_29() {
    let Some(erl) = reference() else {
        return;
    };
    let against = list(vec![int(1)]);
    for (head, body) in [
        (list(vec![atom("$1")]), list(vec![])),
        (list(vec![atom("$1")]), list(vec![atom("$1")])),
        (tuple(vec![atom("$1")]), list(vec![atom("$1")])),
        (
            list(vec![atom("$1")]),
            list(vec![
                tuple(vec![atom("message"), atom("$1")]),
                tuple(vec![atom("return_trace")]),
                tuple(vec![atom("exception_trace")]),
            ]),
        ),
    ] {
        let spec = list(vec![tuple(vec![head, list(vec![]), body])]);
        let expected = erl.call(
            "erlang",
            "match_spec_test",
            &[against.clone(), spec.clone(), atom("trace")],
        );
        let mut input = VecHeap::new();
        let against_term = from_owned(&against, &mut input).unwrap();
        let spec_term = from_owned(&spec, &mut input).unwrap();
        let mut process = arinsal_vm::nif_test_support::new_test_process();
        let actual = match_spec_test(
            &mut arinsal_vm::nif_test_support::test_c_p(&mut process),
            against_term,
            spec_term,
            MatchDialect::Trace,
        )
        .unwrap();
        assert_eq!(
            expected,
            CallResult::Ok(to_owned(actual).unwrap()),
            "trace spec {spec:?}"
        );
    }
}
