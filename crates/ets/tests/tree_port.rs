use arinsal_difftest::{CallResult, RefErl};
use arinsal_drv as _;
use arinsal_etf::OwnedTerm;
use arinsal_ets::{
    Protection, Registry, TableOptions, TableType, WriteConcurrency, match_spec::MatchProgram,
};
use arinsal_term::{Term, TermBuilder, VecHeap, from_owned, global_atoms, to_owned};
use arinsal_term_test_symbols as _;
use similar_asserts::assert_eq;

fn options() -> TableOptions {
    arinsal_difftest::start_nif_test_scheduler();
    options_with(WriteConcurrency::Disabled)
}

fn options_with(write_concurrency: WriteConcurrency) -> TableOptions {
    TableOptions {
        name: global_atoms().intern("ets_tree_port").unwrap(),
        named_table: false,
        table_type: TableType::OrderedSet,
        keypos: 1,
        protection: Protection::Protected,
        owner: Term::pid(1, 0).unwrap(),
        heir: None,
        read_concurrency: false,
        write_concurrency,
        decentralized_counters: false,
        compressed: false,
    }
}

fn atom(name: &str) -> OwnedTerm {
    OwnedTerm::atom(name)
}

fn tuple(values: Vec<OwnedTerm>) -> OwnedTerm {
    OwnedTerm::Tuple(values)
}

fn op(name: &str, argument: OwnedTerm) -> OwnedTerm {
    tuple(vec![atom(name), argument])
}

fn list(values: Vec<OwnedTerm>) -> OwnedTerm {
    OwnedTerm::list(values)
}

fn reference() -> Option<RefErl> {
    arinsal_difftest::start_nif_test_scheduler();
    let erl = match RefErl::start() {
        Ok(erl) => erl,
        Err(error) => {
            eprintln!("skipping differential test: {error}");
            return None;
        }
    };
    let beam = erl
        .compile_named("ets_ops", include_str!("fixtures/ets_ops.erl"), &[])
        .unwrap();
    erl.load("ets_ops", &beam).unwrap();
    Some(erl)
}

fn run_local(ops: &[OwnedTerm], write_concurrency: WriteConcurrency) -> Vec<OwnedTerm> {
    let mut registry = Registry::new();
    let tid = registry.create(options_with(write_concurrency)).unwrap();
    let mut table = registry.get_mut(&tid).unwrap();
    let mut results = Vec::new();
    for operation in ops {
        let OwnedTerm::Tuple(parts) = operation else {
            unreachable!()
        };
        let OwnedTerm::Atom(name) = &parts[0] else {
            unreachable!()
        };
        let mut input = VecHeap::new();
        let argument = from_owned(&parts[1], &mut input).unwrap();
        let mut output = VecHeap::new();
        let result = match name.as_str() {
            "insert" => {
                table.insert(&[argument]).unwrap();
                atom("true")
            }
            "delete" => {
                table.delete_key(argument);
                atom("true")
            }
            "first" => table
                .edge(false, &mut output)
                .unwrap()
                .map_or_else(|| atom("$end_of_table"), |term| to_owned(term).unwrap()),
            "last" => table
                .edge(true, &mut output)
                .unwrap()
                .map_or_else(|| atom("$end_of_table"), |term| to_owned(term).unwrap()),
            "walk_next" | "walk_prev" => {
                let reverse = name == "walk_prev";
                let mut current = table.edge(reverse, &mut output).unwrap();
                let mut keys = Vec::new();
                while let Some(key) = current {
                    keys.push(to_owned(key).unwrap());
                    current = if reverse {
                        table.prev(key, &mut output)
                    } else {
                        table.next(key, &mut output)
                    }
                    .unwrap();
                }
                list(keys)
            }
            "info_size" => OwnedTerm::Int(table.info().size as i64),
            "next" | "prev" => {
                let found = if name == "next" {
                    table.next(argument, &mut output)
                } else {
                    table.prev(argument, &mut output)
                }
                .unwrap();
                found.map_or_else(|| atom("$end_of_table"), |term| to_owned(term).unwrap())
            }
            "slot" => match argument
                .as_small()
                .and_then(|index| usize::try_from(index).ok())
            {
                Some(index) => match table.slot(index, &mut output) {
                    Ok(Some(term)) => to_owned(term).unwrap(),
                    Ok(None) => atom("$end_of_table"),
                    Err(_) => atom("badarg"),
                },
                None => atom("badarg"),
            },
            "select" => {
                let program = MatchProgram::compile(argument).unwrap();
                list(
                    table
                        .select(&program, false, &mut output)
                        .unwrap()
                        .into_iter()
                        .map(|term| to_owned(term).unwrap())
                        .collect(),
                )
            }
            _ => unreachable!(),
        };
        results.push(tuple(vec![result, OwnedTerm::Int(table.len() as i64)]));
    }
    results
}

fn assert_reference(ops: Vec<OwnedTerm>) {
    assert_reference_with_concurrency(ops, WriteConcurrency::Disabled);
}

fn assert_reference_with_concurrency(ops: Vec<OwnedTerm>, write_concurrency: WriteConcurrency) {
    let Some(erl) = reference() else { return };
    let _registration = arinsal_difftest::register_ets_test_thread();
    let write_enabled = write_concurrency != WriteConcurrency::Disabled;
    let write_concurrency_term = atom(if write_enabled { "true" } else { "false" });
    let expected = erl.call(
        "ets_ops",
        "run_ordered",
        &[write_concurrency_term, list(ops.clone())],
    );
    let CallResult::Ok(OwnedTerm::List { ref elems, .. }) = expected else {
        panic!("reference ETS call failed: {expected:?}");
    };
    assert_eq!(
        run_local(
            &ops,
            if write_enabled {
                WriteConcurrency::Enabled
            } else {
                WriteConcurrency::Disabled
            }
        )
        .as_slice(),
        elems.as_slice()
    );
}

#[test]
fn avl_balance_invariant() {
    arinsal_difftest::start_nif_test_scheduler();
    let mut registry = Registry::new();
    let tid = registry.create(options()).unwrap();
    let mut table = registry.get_mut(&tid).unwrap();
    let mut seed = 0x7a3d_19b6_d201_4f85_u64;
    let mut heap = VecHeap::new();
    for index in 0..100_000 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let key = Term::small((seed % 8192) as i64).unwrap();
        if seed & 3 == 0 {
            table.delete_key(key);
        } else {
            if index % 1024 == 0 {
                heap = VecHeap::new();
            }
            let object = TermBuilder::new(&mut heap)
                .tuple(&[key, Term::small(index).unwrap()])
                .unwrap();
            table.insert(&[object]).unwrap();
        }
        assert!(
            table.avl_invariants_hold(),
            "AVL invariant failed after op {index}"
        );
    }
}

#[test]
fn next_prev_order_vs_erl() {
    let mut ops: Vec<_> = (1..=100)
        .map(|key| {
            tuple(vec![
                atom("insert"),
                tuple(vec![OwnedTerm::Int(key), OwnedTerm::Int(-key)]),
            ])
        })
        .collect();
    for key in -1..=102 {
        ops.push(tuple(vec![atom("next"), OwnedTerm::Int(key)]));
        ops.push(tuple(vec![atom("prev"), OwnedTerm::Int(key)]));
    }
    assert_reference(ops);
}

#[test]
fn next_prev_stack_reuse_and_mutation_invalidation_vs_erl() {
    let mut ops = vec![
        op("first", atom("none")),
        op("last", atom("none")),
        op("walk_next", atom("none")),
        op("walk_prev", atom("none")),
        op("next", OwnedTerm::Int(5)),
        op("prev", OwnedTerm::Int(5)),
    ];
    for key in [10, 30, 20] {
        ops.push(op(
            "insert",
            tuple(vec![OwnedTerm::Int(key), OwnedTerm::Int(-key)]),
        ));
    }
    ops.extend([
        op("first", atom("none")),
        op("next", OwnedTerm::Int(10)),
        op("next", OwnedTerm::Int(20)),
        op("prev", OwnedTerm::Int(30)),
        op("prev", OwnedTerm::Int(20)),
        op("next", OwnedTerm::Int(25)),
        op("prev", OwnedTerm::Int(25)),
        op("walk_next", atom("none")),
        op("walk_prev", atom("none")),
        op("delete", OwnedTerm::Int(20)),
        op("next", OwnedTerm::Int(10)),
        op("prev", OwnedTerm::Int(30)),
        op(
            "insert",
            tuple(vec![OwnedTerm::Int(25), OwnedTerm::Int(-25)]),
        ),
        op("next", OwnedTerm::Int(20)),
        op("prev", OwnedTerm::Int(30)),
        op("last", atom("none")),
        op("next", OwnedTerm::Int(25)),
        op("prev", OwnedTerm::Int(30)),
        op("delete", OwnedTerm::Int(10)),
        op("delete", OwnedTerm::Int(25)),
        op("delete", OwnedTerm::Int(30)),
        op("first", atom("none")),
        op("last", atom("none")),
        op("walk_next", atom("none")),
        op("walk_prev", atom("none")),
    ]);
    assert_reference_with_concurrency(ops.clone(), WriteConcurrency::Disabled);
    assert_reference_with_concurrency(ops, WriteConcurrency::Enabled);
}

#[test]
fn select_partly_bound_vs_erl() {
    let mut ops: Vec<_> = (1..=80)
        .map(|key| {
            tuple(vec![
                atom("insert"),
                tuple(vec![
                    tuple(vec![OwnedTerm::Int(key % 8), OwnedTerm::Int(key)]),
                    OwnedTerm::Int(key * 2),
                ]),
            ])
        })
        .collect();
    let spec = list(vec![tuple(vec![
        tuple(vec![tuple(vec![OwnedTerm::Int(3), atom("$1")]), atom("$2")]),
        list(vec![]),
        list(vec![atom("$_")]),
    ])]);
    ops.push(tuple(vec![atom("select"), spec]));
    assert_reference(ops);
}

#[test]
fn slot_vs_erl() {
    arinsal_difftest::start_nif_test_scheduler();
    let mut registry = Registry::new();
    let tid = registry.create(options()).unwrap();
    let mut table = registry.get_mut(&tid).unwrap();
    let mut heap = VecHeap::new();
    for key in (1..=1000).rev() {
        if key % 128 == 0 {
            heap = VecHeap::new();
        }
        let key_term = Term::small(key).unwrap();
        let value = Term::small(key * 2).unwrap();
        let object = TermBuilder::new(&mut heap)
            .tuple(&[key_term, value])
            .unwrap();
        table.insert(&[object]).unwrap();
    }
    let queries: Vec<_> = (0..=1000).map(OwnedTerm::Int).collect();
    let Some(erl) = reference() else { return };
    let expected = erl.call("ets_ops", "run_slots", &[list(queries)]);
    let CallResult::Ok(expected) = expected else {
        panic!("reference slot call failed: {expected:?}");
    };
    let mut output = VecHeap::new();
    let actual = list(
        (0..=1000)
            .map(|index| {
                table
                    .slot(index as usize, &mut output)
                    .unwrap()
                    .map_or_else(|| atom("$end_of_table"), |term| to_owned(term).unwrap())
            })
            .collect(),
    );
    assert_eq!(actual, expected);
}

#[test]
fn slot_stack_history_and_size_vs_erl() {
    let mut ops = vec![];
    for key in [7, 2, 5, 9] {
        ops.push(op(
            "insert",
            tuple(vec![OwnedTerm::Int(key), OwnedTerm::Int(key * 10)]),
        ));
    }
    ops.extend([
        op("slot", OwnedTerm::Int(0)),
        op("slot", OwnedTerm::Int(3)),
        op("info_size", OwnedTerm::Int(0)),
        op("delete", OwnedTerm::Int(2)),
        op("slot", OwnedTerm::Int(0)),
        op("slot", OwnedTerm::Int(1)),
        op("slot", OwnedTerm::Int(2)),
        op("info_size", OwnedTerm::Int(0)),
        op("insert", tuple(vec![OwnedTerm::Int(1), OwnedTerm::Int(10)])),
        op("slot", OwnedTerm::Int(2)),
        op("slot", OwnedTerm::Int(0)),
        op("slot", OwnedTerm::Int(3)),
        op("delete", OwnedTerm::Int(9)),
        op("slot", OwnedTerm::Int(0)),
        op("slot", OwnedTerm::Int(2)),
        op("first", OwnedTerm::Int(0)),
        op("next", OwnedTerm::Int(5)),
        op("prev", OwnedTerm::Int(5)),
        op("info_size", OwnedTerm::Int(0)),
        op("slot", OwnedTerm::Int(-1)),
        op("slot", atom("not_an_index")),
        op("slot", OwnedTerm::Int(100)),
    ]);

    assert_reference_with_concurrency(ops.clone(), WriteConcurrency::Disabled);
    assert_reference_with_concurrency(ops, WriteConcurrency::Enabled);
}

#[test]
fn delete_rebalance() {
    arinsal_difftest::start_nif_test_scheduler();
    let mut registry = Registry::new();
    let tid = registry.create(options()).unwrap();
    let mut table = registry.get_mut(&tid).unwrap();
    let mut heap = VecHeap::new();
    for key in 0..30_000 {
        if key % 1024 == 0 {
            heap = VecHeap::new();
        }
        let key = Term::small(key).unwrap();
        let object = TermBuilder::new(&mut heap).tuple(&[key, key]).unwrap();
        table.insert(&[object]).unwrap();
    }
    for key in (0..30_000).step_by(2) {
        table.delete_key(Term::small(key).unwrap());
        assert!(
            table.avl_invariants_hold(),
            "deletion failed to rebalance at key {key}"
        );
    }
}
