use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_ets::raw::ProcessFixations;
use arinsal_ets::{Protection, Registry, TableOptions, TableType, WriteConcurrency};
use arinsal_term::{Term, TermBuilder, VecHeap, from_owned, global_atoms, to_owned};
use arinsal_term_test_symbols as _;
use similar_asserts::assert_eq;
use std::thread;

fn options(table_type: TableType, write_concurrency: WriteConcurrency) -> TableOptions {
    arinsal_difftest::start_nif_test_scheduler();
    TableOptions {
        name: global_atoms().intern("ets_hash_port").unwrap(),
        named_table: false,
        table_type,
        keypos: 1,
        protection: Protection::Public,
        owner: Term::pid(1, 0).unwrap(),
        heir: None,
        read_concurrency: true,
        write_concurrency,
        decentralized_counters: false,
        compressed: false,
    }
}

fn object(heap: &mut VecHeap, key: i64, value: i64) -> Term {
    TermBuilder::new(heap)
        .tuple(&[Term::small(key).unwrap(), Term::small(value).unwrap()])
        .unwrap()
}

fn lookup_values(registry: &Registry, tid: arinsal_ets::Tid, key: i64) -> Vec<OwnedTerm> {
    let mut heap = VecHeap::new();
    registry
        .get(&tid)
        .unwrap()
        .lookup(Term::small(key).unwrap(), &mut heap)
        .unwrap()
        .into_iter()
        .map(|term| to_owned(term).unwrap())
        .collect()
}

#[test]
fn grow_and_shrink() {
    arinsal_difftest::start_nif_test_scheduler();
    let mut registry = Registry::new();
    let tid = registry
        .create(options(TableType::Set, WriteConcurrency::Disabled))
        .unwrap();
    let mut heap = VecHeap::new();
    for key in 0..6000 {
        if key % 1024 == 0 {
            heap = VecHeap::new();
        }
        let item = object(&mut heap, key, key);
        registry.get_mut(&tid).unwrap().insert(&[item]).unwrap();
    }
    assert!(
        registry
            .get(&tid)
            .unwrap()
            .slot(5000, &mut VecHeap::new())
            .is_ok()
    );
    assert_eq!(registry.get(&tid).unwrap().len(), 6000);
    for key in 0..5900 {
        registry
            .get_mut(&tid)
            .unwrap()
            .delete_key(Term::small(key).unwrap());
    }
    assert!(
        registry
            .get(&tid)
            .unwrap()
            .slot(3000, &mut VecHeap::new())
            .is_err()
    );
    assert_eq!(registry.get(&tid).unwrap().len(), 100);
}

#[test]
fn bag_semantics_vs_erl() {
    let Some(erl) = reference() else { return };
    let expected = erl.call("ets_hash_port_fixture", "bag", &[]);
    let CallResult::Ok(OwnedTerm::List { ref elems, .. }) = expected else {
        panic!("OTP bag lookup failed")
    };
    let expected = elems.clone();
    let mut registry = Registry::new();
    let tid = registry
        .create(options(TableType::Bag, WriteConcurrency::Disabled))
        .unwrap();
    let mut heap = VecHeap::new();
    for value in [10, 10, 20] {
        let item = object(&mut heap, 1, value);
        registry.get_mut(&tid).unwrap().insert(&[item]).unwrap();
    }
    assert_eq!(lookup_values(&registry, tid.clone(), 1), expected);
}

#[test]
fn compressed_lookup_list_matches_otp() {
    let Some(erl) = reference() else { return };
    for (name, table_type) in [
        ("set", TableType::Set),
        ("bag", TableType::Bag),
        ("duplicate_bag", TableType::DuplicateBag),
        ("ordered_set", TableType::OrderedSet),
    ] {
        let expected = erl.call(
            "ets_hash_port_fixture",
            "compressed_lookup",
            &[OwnedTerm::atom(name)],
        );
        let mut table_options = options(table_type, WriteConcurrency::Disabled);
        table_options.compressed = true;
        table_options.keypos = 2;
        let mut registry = Registry::new();
        let tid = registry.create(table_options).unwrap();
        for (payload, value) in [
            (compressed_payload(1), 10),
            (compressed_payload(2), 11),
            (compressed_payload(1), 10),
        ] {
            let object = OwnedTerm::Tuple(vec![
                payload,
                OwnedTerm::atom("lookup_key"),
                OwnedTerm::Int(value),
            ]);
            let mut input = VecHeap::new();
            let object = from_owned(&object, &mut input).unwrap();
            registry.get_mut(&tid).unwrap().insert(&[object]).unwrap();
        }
        let mut output = VecHeap::new();
        let actual = to_owned(
            registry
                .get(&tid)
                .unwrap()
                .lookup_list(
                    Term::atom(global_atoms().intern("lookup_key").unwrap()),
                    &mut output,
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(expected, CallResult::Ok(actual), "compressed {name}");
    }
}

fn compressed_payload(value: i64) -> OwnedTerm {
    OwnedTerm::Tuple(vec![
        OwnedTerm::atom("payload"),
        OwnedTerm::List {
            elems: (1..=40).map(OwnedTerm::Int).collect(),
            tail: Box::new(OwnedTerm::Nil),
        },
        OwnedTerm::Map(vec![(
            OwnedTerm::atom("nested"),
            OwnedTerm::Tuple(vec![
                OwnedTerm::Int(value),
                OwnedTerm::Binary((value as u16).to_be_bytes().to_vec()),
            ]),
        )]),
    ])
}

#[test]
fn duplicate_bag_semantics_vs_erl() {
    let Some(erl) = reference() else { return };
    let CallResult::Ok(OwnedTerm::List { ref elems, .. }) =
        erl.call("ets_hash_port_fixture", "duplicate_bag", &[])
    else {
        panic!("OTP duplicate_bag lookup failed")
    };
    let expected = elems.clone();
    let mut registry = Registry::new();
    let tid = registry
        .create(options(TableType::DuplicateBag, WriteConcurrency::Disabled))
        .unwrap();
    let mut heap = VecHeap::new();
    for value in [10, 10, 20] {
        let item = object(&mut heap, 1, value);
        registry.get_mut(&tid).unwrap().insert(&[item]).unwrap();
    }
    assert_eq!(lookup_values(&registry, tid.clone(), 1), expected);
}

#[test]
fn iteration_order_vs_erl() {
    let Some(erl) = reference() else { return };
    for (table_type, function) in [
        (TableType::Set, "iteration_set"),
        (TableType::Bag, "iteration_bag"),
        (TableType::DuplicateBag, "iteration_duplicate_bag"),
    ] {
        let CallResult::Ok(OwnedTerm::List { ref elems, .. }) =
            erl.call("ets_hash_port_fixture", function, &[])
        else {
            panic!("OTP iteration order failed for {table_type:?}")
        };
        let expected = elems.clone();
        let mut registry = Registry::new();
        let tid = registry
            .create(options(table_type, WriteConcurrency::Disabled))
            .unwrap();
        let mut heap = VecHeap::new();
        for index in 1..=1000_i64 {
            if index % 256 == 0 {
                heap = VecHeap::new();
            }
            let value = Term::small(index).unwrap();
            let key = match index % 4 {
                0 => value,
                1 => TermBuilder::new(&mut heap)
                    .tuple(&[Term::small(-index).unwrap(), value])
                    .unwrap(),
                2 => Term::atom(global_atoms().intern(&format!("hash_key_{index}")).unwrap()),
                _ => TermBuilder::new(&mut heap).float(index as f64 + 0.5),
            };
            let object = TermBuilder::new(&mut heap).tuple(&[key, value]).unwrap();
            registry.get_mut(&tid).unwrap().insert(&[object]).unwrap();
        }
        let actual = registry
            .get(&tid)
            .unwrap()
            .tab2list(&mut VecHeap::new())
            .unwrap()
            .into_iter()
            .map(|term| to_owned(term).unwrap())
            .collect::<Vec<_>>();
        let mismatch = actual
            .iter()
            .zip(&expected)
            .position(|(actual, expected)| actual != expected);
        assert!(
            mismatch.is_none(),
            "tab2list order for {table_type:?} first differs at {:?}: expected {:?}, got {:?}",
            mismatch,
            mismatch.map(|index| &expected[index]),
            mismatch.map(|index| &actual[index]),
        );
    }
}

#[test]
fn safe_fixtable_iteration() {
    arinsal_difftest::start_nif_test_scheduler();
    let mut registry = Registry::new();
    let tid = registry
        .create(options(TableType::Set, WriteConcurrency::Disabled))
        .unwrap();
    let mut heap = VecHeap::new();
    for key in 0..16 {
        let item = object(&mut heap, key, key);
        registry.get_mut(&tid).unwrap().insert(&[item]).unwrap();
    }
    let mut table = registry.get_mut(&tid).unwrap();
    let mut process_fixations = ProcessFixations::new();
    let pid = Term::pid(1, 0).unwrap();
    table
        .safe_fixtable_for_at(pid, true, Term::NIL, Term::NIL, &mut process_fixations)
        .unwrap();
    for key in 0..16 {
        let key = Term::small(key).unwrap();
        table.delete_key(key);
        let _ = table.next(key, &mut VecHeap::new()).unwrap();
    }
    table
        .safe_fixtable_for_at(pid, false, Term::NIL, Term::NIL, &mut process_fixations)
        .unwrap();
    assert_eq!(table.len(), 0);
}

#[test]
fn concurrent_insert_lookup() {
    arinsal_difftest::start_nif_test_scheduler();
    let mut registry = Registry::new();
    let tid = registry
        .create(options(TableType::Set, WriteConcurrency::Enabled))
        .unwrap();
    let table = registry.shared(&tid).unwrap().clone();
    let mut workers = Vec::new();
    for worker in 0..8_i64 {
        let table = table.clone();
        workers.push(thread::spawn(move || {
            let mut heap = VecHeap::new();
            for offset in 0..1000_i64 {
                let key = worker * 1000 + offset;
                let item = object(&mut heap, key, key * 2);
                table.read().insert_term_shared(item, false).unwrap();
            }
        }));
    }
    for worker in workers {
        worker.join().unwrap();
    }
    for key in 0..8000_i64 {
        let found = table
            .read()
            .lookup(Term::small(key).unwrap(), &mut VecHeap::new())
            .unwrap();
        assert_eq!(found.len(), 1, "missing key {key}");
    }
}

#[cfg(not(miri))]
fn reference() -> Option<&'static RefErl> {
    arinsal_difftest::start_nif_test_scheduler();
    let erl = RefErl::shared().ok()?;
    let beam = erl
        .compile_named(
            "ets_hash_port_fixture",
            include_str!("fixtures/ets_hash_port.erl"),
            &[],
        )
        .ok()?;
    erl.load("ets_hash_port_fixture", &beam).ok()?;
    Some(erl)
}

#[cfg(miri)]
fn reference() -> Option<RefErl> {
    None
}

#[test]
fn lookup_list_matches_lookup_order() {
    arinsal_difftest::start_nif_test_scheduler();
    for table_type in [
        TableType::Set,
        TableType::Bag,
        TableType::DuplicateBag,
        TableType::OrderedSet,
    ] {
        let mut registry = Registry::new();
        let tid = registry
            .create(options(table_type, WriteConcurrency::Disabled))
            .unwrap();
        let mut heap = VecHeap::new();
        for (key, value) in [(1, 10), (1, 11), (1, 10), (2, 20), (3, 30), (1, 12)] {
            let item = object(&mut heap, key, value);
            registry.get_mut(&tid).unwrap().insert(&[item]).unwrap();
        }
        for key in [1, 2, 4] {
            let table = registry.get(&tid).unwrap();
            let mut out = VecHeap::new();
            let expected = table.lookup(Term::small(key).unwrap(), &mut out).unwrap();
            let expected: Vec<_> = expected.into_iter().map(|t| to_owned(t).unwrap()).collect();
            let list = table
                .lookup_list(Term::small(key).unwrap(), &mut out)
                .unwrap();
            let expected = if expected.is_empty() {
                OwnedTerm::Nil
            } else {
                OwnedTerm::List {
                    elems: expected,
                    tail: Box::new(OwnedTerm::Nil),
                }
            };
            let actual = to_owned(list).unwrap();
            assert_eq!(actual, expected, "{table_type:?} key {key}");
        }
    }
}

#[test]
fn lookup_element_list_matches_lookup_element_order() {
    arinsal_difftest::start_nif_test_scheduler();
    for table_type in [TableType::Bag, TableType::DuplicateBag] {
        let mut registry = Registry::new();
        let tid = registry
            .create(options(table_type, WriteConcurrency::Disabled))
            .unwrap();
        let mut heap = VecHeap::new();
        for (key, value) in [(1, 10), (1, 11), (1, 10), (2, 20), (1, 12)] {
            let item = object(&mut heap, key, value);
            registry.get_mut(&tid).unwrap().insert(&[item]).unwrap();
        }
        let table = registry.get(&tid).unwrap();
        let mut out = VecHeap::new();
        let key = Term::small(1).unwrap();
        let expected: Vec<_> = table
            .lookup_element(key, 2, &mut out)
            .unwrap()
            .into_iter()
            .map(|t| to_owned(t).unwrap())
            .collect();
        let list = table.lookup_element_list(key, 2, &mut out).unwrap();
        assert_eq!(
            to_owned(list).unwrap(),
            OwnedTerm::List {
                elems: expected,
                tail: Box::new(OwnedTerm::Nil)
            },
            "{table_type:?}"
        );
        assert!(
            table
                .lookup_element_list(Term::small(9).unwrap(), 2, &mut out)
                .is_err()
        );
        assert!(table.lookup_element_list(key, 0, &mut out).is_err());
    }
}

#[test]
fn tid_term_is_the_tables_magic_reference() {
    arinsal_difftest::start_nif_test_scheduler();
    let mut registry = Registry::new();
    let tid = registry
        .create(options(TableType::Set, WriteConcurrency::Disabled))
        .unwrap();
    let other = registry
        .create(options(TableType::Set, WriteConcurrency::Disabled))
        .unwrap();
    let mut heap = VecHeap::new();
    let first = registry.tid_term(&tid, &mut heap).unwrap();
    let again = registry.tid_term(&tid, &mut heap).unwrap();
    let second = registry.tid_term(&other, &mut heap).unwrap();
    assert!(first.is_magic_ref());
    // The reference resolves to its table without a registry lookup.
    assert_eq!(arinsal_ets::Tid::from_term(first), Some(tid.clone()));
    assert_eq!(arinsal_ets::Tid::from_term(second), Some(other));
    // Every handle of one table is the same reference; tables differ.
    assert!(arinsal_term::exact_eq(first, again));
    assert!(!arinsal_term::exact_eq(first, second));
    // Anything that is not an ETS magic reference is no table handle.
    let plain = TermBuilder::new(&mut heap).local_ref([1, 2, 3]);
    assert_eq!(arinsal_ets::Tid::from_term(plain), None);
    assert_eq!(arinsal_ets::Tid::from_term(Term::small(1).unwrap()), None);
    // A deleted table's reference still names its identity, but the registry no longer has it.
    registry.delete(&tid).unwrap();
    assert_eq!(arinsal_ets::Tid::from_term(first), Some(tid.clone()));
    assert!(registry.shared(&tid).is_err());
}
