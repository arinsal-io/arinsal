use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::{VecHeap, from_owned, to_owned};
use arinsal_vm::db::match_spec::{MatchDialect, MatchProgram, match_spec_test};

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

fn string(value: &str) -> OwnedTerm {
    list(value.bytes().map(|byte| int(i64::from(byte))).collect())
}

fn ref_erl() -> Option<RefErl> {
    match RefErl::start() {
        Ok(erl) => Some(erl),
        Err(error) => {
            eprintln!("skipping OTP differential test: {error}");
            None
        }
    }
}

#[test]
fn test_ms_results_vs_erl() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let Some(erl) = ref_erl() else { return };
    for seed in 0..200 {
        let value = seed - 100;
        let object = tuple(vec![int(seed), tuple(vec![atom("value"), int(value)])]);
        let head = tuple(vec![atom("$1"), tuple(vec![atom("value"), atom("$2")])]);
        let guards = match seed % 5 {
            0 => vec![tuple(vec![atom(">="), atom("$2"), int(0)])],
            1 => vec![tuple(vec![atom("is_integer"), atom("$1")])],
            2 => vec![tuple(vec![atom("=:="), atom("$2"), int(value)])],
            3 => vec![tuple(vec![
                atom("is_map"),
                OwnedTerm::Map(vec![(atom("a"), int(1))]),
            ])],
            _ => vec![],
        };
        let body = if seed == 199 {
            vec![atom("$2")]
        } else {
            match seed % 5 {
                0 => vec![atom("$_")],
                1 => vec![atom("$$")],
                2 => vec![tuple(vec![atom("+"), atom("$2"), int(1)])],
                3 => vec![OwnedTerm::Map(vec![(atom("a"), atom("$2"))])],
                _ => vec![tuple(vec![
                    atom("const"),
                    OwnedTerm::Binary(vec![0, 1, 255]),
                ])],
            }
        };
        let spec = list(vec![tuple(vec![head, list(guards), list(body)])]);
        let expected = erl.call(
            "erlang",
            "match_spec_test",
            &[object.clone(), spec.clone(), atom("table")],
        );
        let mut heap = VecHeap::new();
        let mut process = arinsal_vm::nif_test_support::new_test_process();
        let actual = match_spec_test(
            &mut arinsal_vm::nif_test_support::test_c_p(&mut process),
            from_owned(&object, &mut heap).unwrap(),
            from_owned(&spec, &mut heap).unwrap(),
            MatchDialect::Table,
        );
        match expected {
            CallResult::Ok(expected) => similar_asserts::assert_eq!(
                actual.map(|term| to_owned(term).unwrap()),
                Ok(expected),
                "seed {seed}"
            ),
            CallResult::Exception { .. } => {
                assert!(actual.is_err(), "seed {seed}: expected compiler error")
            }
            result => panic!("unexpected OTP result for seed {seed}: {result:?}"),
        }
    }
}

#[test]
fn map_guard_sorts_evaluated_keys_like_otp() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let Some(erl) = ref_erl() else { return };
    let object = tuple(vec![
        int(11),
        OwnedTerm::Map(vec![(int(20), int(1)), (atom("b"), int(2))]),
    ]);
    let head = tuple(vec![atom("$1"), atom("$2")]);
    let computed_key = tuple(vec![atom("+"), atom("$1"), int(9)]);
    let computed_value = tuple(vec![atom("-"), atom("$1"), int(10)]);
    let guard_map = OwnedTerm::Map(vec![
        (computed_key, computed_value),
        (atom("b"), tuple(vec![atom("const"), int(2)])),
    ]);
    let guard = tuple(vec![atom("=="), atom("$2"), guard_map]);
    let spec = list(vec![tuple(vec![
        head,
        list(vec![guard]),
        list(vec![atom("$2")]),
    ])]);
    let expected = match erl.call(
        "erlang",
        "match_spec_test",
        &[object.clone(), spec.clone(), atom("table")],
    ) {
        CallResult::Ok(value) => value,
        other => panic!("OTP match_spec_test failed: {other:?}"),
    };
    let mut heap = VecHeap::new();
    let mut process = arinsal_vm::nif_test_support::new_test_process();
    let actual = match_spec_test(
        &mut arinsal_vm::nif_test_support::test_c_p(&mut process),
        from_owned(&object, &mut heap).unwrap(),
        from_owned(&spec, &mut heap).unwrap(),
        MatchDialect::Table,
    )
    .map(|term| to_owned(term).unwrap());
    similar_asserts::assert_eq!(actual, Ok(expected));
}

#[test]
fn tuple_construction_evaluates_nested_matchspec_expressions_like_otp() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let Some(erl) = ref_erl() else { return };
    let factor = 0x0fff_ffff;
    let beam = erl
        .compile_named(
            "ms_tuple_expression_fixture",
            r#"
                -module(ms_tuple_expression_fixture).
                -export([run/0]).
                run() ->
                  Values = [{1},{2},{3}],
                  Spec = [{{'$1'},[{'>','$1',1}],[{{{'*','$1',268435455}}}]}],
                  ets:match_spec_run(Values,ets:match_spec_compile(Spec)).
            "#,
            &[],
        )
        .unwrap();
    erl.load("ms_tuple_expression_fixture", &beam).unwrap();
    let expected = erl.call("ms_tuple_expression_fixture", "run", &[]);

    let expression = tuple(vec![atom("*"), atom("$1"), int(factor)]);
    let tuple_expression = tuple(vec![tuple(vec![expression])]);
    let spec = list(vec![tuple(vec![
        tuple(vec![atom("$1")]),
        list(vec![tuple(vec![atom(">"), atom("$1"), int(1)])]),
        list(vec![tuple_expression]),
    ])]);
    let objects = [int(1), int(2), int(3)]
        .into_iter()
        .map(|value| tuple(vec![value]))
        .collect::<Vec<_>>();
    let mut heap = VecHeap::new();
    let program = MatchProgram::compile(from_owned(&spec, &mut heap).unwrap()).unwrap();
    let input = objects
        .iter()
        .map(|object| from_owned(object, &mut heap).unwrap())
        .collect::<Vec<_>>();
    let mut process = arinsal_vm::nif_test_support::new_test_process();
    let actual = program
        .run_many(
            &mut arinsal_vm::nif_test_support::test_c_p(&mut process),
            &input,
        )
        .unwrap()
        .into_iter()
        .map(|term| to_owned(term).unwrap())
        .collect::<Vec<_>>();
    similar_asserts::assert_eq!(expected, CallResult::Ok(list(actual)));
}

#[test]
fn tuple_construction_in_guard_matches_otp() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let Some(erl) = ref_erl() else { return };
    let beam = erl
        .compile_named(
            "ms_guard_tuple_fixture",
            r#"
                -module(ms_guard_tuple_fixture).
                -export([run/0]).
                run() ->
                  Term = atom,
                  Objects = [{[{second,Term},'and',"tail"],Term,['and',"tail"]}],
                  Spec = [{{'$1','$2','$3'},
                    [{'=:=','$1',[{{second,'$2'}}|'$3']}],
                    [{{"Building guard"}}]}],
                  ets:match_spec_run(Objects,ets:match_spec_compile(Spec)).
            "#,
            &[],
        )
        .unwrap();
    erl.load("ms_guard_tuple_fixture", &beam).unwrap();
    let expected = erl.call("ms_guard_tuple_fixture", "run", &[]);

    let term = atom("atom");
    let string_tail = string("tail");
    let object = tuple(vec![
        list(vec![
            tuple(vec![atom("second"), term.clone()]),
            atom("and"),
            string_tail.clone(),
        ]),
        term,
        list(vec![atom("and"), string_tail]),
    ]);
    let tuple_expression = tuple(vec![tuple(vec![atom("second"), atom("$2")])]);
    let guard_list = OwnedTerm::List {
        elems: vec![tuple_expression],
        tail: Box::new(atom("$3")),
    };
    let spec = list(vec![tuple(vec![
        tuple(vec![atom("$1"), atom("$2"), atom("$3")]),
        list(vec![tuple(vec![atom("=:="), atom("$1"), guard_list])]),
        list(vec![tuple(vec![tuple(vec![string("Building guard")])])]),
    ])]);
    let mut heap = VecHeap::new();
    let program = MatchProgram::compile(from_owned(&spec, &mut heap).unwrap()).unwrap();
    let object = from_owned(&object, &mut heap).unwrap();
    let mut process = arinsal_vm::nif_test_support::new_test_process();
    let actual = program
        .run(
            &mut arinsal_vm::nif_test_support::test_c_p(&mut process),
            object,
        )
        .unwrap()
        .map(|term| to_owned(term).unwrap());
    similar_asserts::assert_eq!(expected, CallResult::Ok(list(actual.into_iter().collect())));
}

#[test]
fn ets_test_ms_errors_vs_erl() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let Some(erl) = ref_erl() else { return };
    let object = tuple(vec![int(1)]);
    let spec = list(vec![tuple(vec![
        tuple(vec![atom("$1")]),
        list(vec![]),
        list(vec![atom("$2")]),
    ])]);
    let expected = erl.call("ets", "test_ms", &[object.clone(), spec.clone()]);
    let mut heap = VecHeap::new();
    let mut process = arinsal_vm::nif_test_support::new_test_process();
    let actual = match_spec_test(
        &mut arinsal_vm::nif_test_support::test_c_p(&mut process),
        from_owned(&object, &mut heap).unwrap(),
        from_owned(&spec, &mut heap).unwrap(),
        MatchDialect::Table,
    )
    .map(|term| to_owned(term).unwrap());
    similar_asserts::assert_eq!(
        actual,
        match expected {
            CallResult::Ok(value) => Ok(value),
            other => panic!("OTP ets:test_ms failed: {other:?}"),
        }
    );
}

#[test]
fn match_spec_run_vs_erl() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let Some(erl) = ref_erl() else { return };
    let objects = list((0..20).map(|n| tuple(vec![int(n), atom("item")])).collect());
    let spec = list(vec![tuple(vec![
        tuple(vec![atom("$1"), atom("_")]),
        list(vec![tuple(vec![atom("is_integer"), atom("$1")])]),
        list(vec![tuple(vec![atom("+"), atom("$1"), int(10)])]),
    ])]);
    let expected = match erl.call("ets", "match_spec_compile", std::slice::from_ref(&spec)) {
        CallResult::Ok(compiled) => erl.call("ets", "match_spec_run", &[objects.clone(), compiled]),
        other => panic!("OTP compile failed: {other:?}"),
    };
    let mut heap = VecHeap::new();
    let object_terms = (0..20)
        .map(|n| from_owned(&tuple(vec![int(n), atom("item")]), &mut heap).unwrap())
        .collect::<Vec<_>>();
    let program = MatchProgram::compile(from_owned(&spec, &mut heap).unwrap()).unwrap();
    let mut process = arinsal_vm::nif_test_support::new_test_process();
    let actual = OwnedTerm::list(
        program
            .run_many(
                &mut arinsal_vm::nif_test_support::test_c_p(&mut process),
                &object_terms,
            )
            .unwrap()
            .iter()
            .map(|term| to_owned(*term).unwrap())
            .collect(),
    );
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
}

/// A program whose variables and stack exceed the pseudo process's default run heap
/// (`ERTS_DEFAULT_MS_HEAP_SIZE`, so `get_match_pseudo_process` allocates a
/// `DB_MS_RUN_HEAP`), whose first clause builds a bignum on the pseudo process before it
/// fails (the restart cleans the pseudo process up), run repeatedly on one thread.
#[test]
fn wide_program_and_clause_restart_match_erl() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let Some(erl) = ref_erl() else { return };
    let width = 150;
    let var = |n: usize| atom(&format!("${n}"));
    let head = tuple((1..=width).map(var).collect());
    // 1 bsl 70.
    let big = OwnedTerm::integer(arinsal_etf::BigInt::from_digits(vec![0, 1 << 6], false));
    let failing = tuple(vec![
        head.clone(),
        list(vec![tuple(vec![
            atom("=:="),
            tuple(vec![atom("+"), var(1), big.clone()]),
            int(0),
        ])]),
        list(vec![atom("$_")]),
    ]);
    let matching = tuple(vec![
        head,
        list(vec![tuple(vec![atom(">"), var(width), var(1)])]),
        list(vec![tuple(vec![tuple(vec![
            var(width),
            var(1),
            tuple(vec![atom("+"), var(2), big]),
        ])])]),
    ]);
    let spec = list(vec![failing, matching]);
    for seed in 0..8_i64 {
        let object = tuple((0..width as i64).map(|n| int(n * seed - 3)).collect());
        let expected = erl.call(
            "erlang",
            "match_spec_test",
            &[object.clone(), spec.clone(), atom("table")],
        );
        let mut heap = VecHeap::new();
        let mut process = arinsal_vm::nif_test_support::new_test_process();
        let actual = match_spec_test(
            &mut arinsal_vm::nif_test_support::test_c_p(&mut process),
            from_owned(&object, &mut heap).unwrap(),
            from_owned(&spec, &mut heap).unwrap(),
            MatchDialect::Table,
        );
        match expected {
            CallResult::Ok(expected) => similar_asserts::assert_eq!(
                actual.map(|term| to_owned(term).unwrap()),
                Ok(expected),
                "seed {seed}"
            ),
            result => panic!("unexpected OTP result for seed {seed}: {result:?}"),
        }
    }
}
