//! Differential coverage for ETS storage through the normal-scheduler BIF entry points.
use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::{Term, VecHeap, from_owned, global_atoms, to_owned};
use similar_asserts::assert_eq;

const OPS: &str = "ets_ops";
const HASH: &str = "ets_hash_port_fixture";
const STORAGE: &str = "ets_storage_fixture";
const TYPES: [&str; 4] = ["set", "ordered_set", "bag", "duplicate_bag"];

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

fn op(name: &str, argument: OwnedTerm) -> OwnedTerm {
    tuple(vec![atom(name), argument])
}

fn fixture(module: &str, schedulers: usize) -> RefErl {
    let source = match module {
        OPS => include_str!("ets_ops.erl"),
        HASH => include_str!("ets_hash_port.erl"),
        STORAGE => include_str!("ets_storage_fixture.erl"),
        _ => unreachable!(),
    };
    crate::common::Vm::request_eval_plus_s(schedulers);
    let count = schedulers.to_string();
    let erl = RefErl::start_with_erl_args(&["+S", &count]).expect("OTP 29 reference runtime");
    let beam = erl.compile_named(module, source, &[]).unwrap();
    erl.load(module, &beam).unwrap();
    crate::common::load_fixture(&mut crate::common::node(), &beam).unwrap();
    erl
}

fn actual(module: &str, function: &str, args: &[OwnedTerm], schedulers: usize) -> CallResult {
    let mut heap = VecHeap::new();
    let args: Vec<_> = args
        .iter()
        .map(|arg| from_owned(arg, &mut heap).unwrap())
        .collect();
    let result = crate::common::node()
        .eval_scheduled(module, function, &args, schedulers)
        .unwrap_or_else(|error| panic!("{module}:{function}: {error}"));
    CallResult::Ok(result.term)
}

fn compare(erl: &RefErl, module: &str, function: &str, args: &[OwnedTerm], schedulers: usize) {
    assert_eq!(
        erl.call(module, function, args),
        actual(module, function, args, schedulers),
        "{module}:{function}/{}, {args:?}",
        args.len()
    );
}

#[test]
fn compressed_updates_and_memory_match_otp_29() {
    let erl = fixture(STORAGE, 8);
    for kind in ["set", "ordered_set"] {
        compare(&erl, STORAGE, "compressed_updates", &[atom(kind)], 8);
    }
}

#[test]
fn compressed_nested_binaries_and_memory_match_otp_29() {
    let erl = fixture(STORAGE, 8);
    for kind in ["set", "ordered_set"] {
        compare(
            &erl,
            STORAGE,
            "compressed_nested_binaries",
            &[atom(kind)],
            8,
        );
    }
}

#[test]
fn compressed_atoms_and_floats_match_otp_29() {
    let erl = fixture(STORAGE, 8);
    for kind in TYPES {
        compare(
            &erl,
            STORAGE,
            "compressed_atoms_and_floats",
            &[atom(kind)],
            8,
        );
    }
}

fn key(seed: u64) -> OwnedTerm {
    let n = ((seed >> 16) % 40) as i64;
    if seed & 8 == 0 {
        int(n)
    } else {
        OwnedTerm::Float(n as f64)
    }
}

fn reply_list<'a>(reply: &'a CallResult, context: &str) -> &'a [OwnedTerm] {
    let CallResult::Ok(OwnedTerm::List { elems, tail }) = reply else {
        panic!("{context}: {reply:?}");
    };
    assert_eq!(**tail, OwnedTerm::Nil);
    elems
}

fn operations(count: usize) -> Vec<OwnedTerm> {
    operations_from_seed(count, 0x9169_13db_74f0_00a1_u64)
}

fn operations_from_seed(count: usize, mut seed: u64) -> Vec<OwnedTerm> {
    (0..count)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let k = key(seed);
            let value = tuple(vec![k.clone(), int(((seed >> 24) % 100) as i64)]);
            match seed % 24 {
                0 | 1 => tuple(vec![atom("insert"), value]),
                2 => tuple(vec![atom("insert_new"), value]),
                3 => tuple(vec![atom("lookup"), k]),
                4 => tuple(vec![atom("member"), k]),
                5 => tuple(vec![atom("delete"), k]),
                6 => tuple(vec![atom("take"), k]),
                7 => tuple(vec![atom("slot"), int(((seed >> 12) % 40) as i64)]),
                8 => tuple(vec![atom("first"), atom("none")]),
                9 => tuple(vec![atom("next"), k]),
                10 => tuple(vec![atom("info_size"), atom("none")]),
                11 => tuple(vec![atom("match"), tuple(vec![atom("$1"), atom("_")])]),
                12 => tuple(vec![
                    atom("select"),
                    list(vec![tuple(vec![
                        tuple(vec![atom("$1"), atom("$2")]),
                        list(vec![]),
                        list(vec![atom("$1")]),
                    ])]),
                ]),
                13 => tuple(vec![
                    atom("select"),
                    list(vec![tuple(vec![
                        tuple(vec![atom("$1"), atom("$2")]),
                        list(vec![]),
                        list(vec![tuple(vec![atom("unsupported"), atom("$1")])]),
                    ])]),
                ]),
                14 => tuple(vec![atom("counter"), k]),
                15 => tuple(vec![atom("counter_threshold"), k]),
                16 => tuple(vec![atom("counter_list"), k]),
                17 => tuple(vec![
                    atom("select_chunks"),
                    list(vec![tuple(vec![
                        tuple(vec![atom("$1"), atom("$2")]),
                        list(vec![]),
                        list(vec![atom("$_")]),
                    ])]),
                ]),
                18 => tuple(vec![atom("info_size"), atom("none")]),
                19 => tuple(vec![atom("update_element"), k]),
                21 => tuple(vec![atom("fix"), atom("none")]),
                22 => tuple(vec![atom("unfix"), atom("none")]),
                23 => tuple(vec![atom("info_fixed"), atom("none")]),
                _ => tuple(vec![
                    atom("insert_new_list"),
                    list(vec![
                        value,
                        tuple(vec![key(seed >> 3), int((seed % 100) as i64)]),
                    ]),
                ]),
            }
        })
        .collect()
}

#[test]
fn five_thousand_short_sequences_per_type_against_otp_29() {
    let erl = fixture(OPS, 8);
    for name in TYPES {
        for batch in 0..50 {
            let sequences: Vec<_> = (0..100)
                .map(|index| {
                    let id = batch * 100 + index;
                    operations_from_seed(
                        50,
                        0x9169_13db_74f0_00a1_u64
                            .wrapping_add((id as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15)),
                    )
                })
                .collect();
            let args = [
                atom(name),
                list(sequences.iter().cloned().map(list).collect()),
            ];
            let context = format!("{name} batch {batch}");
            let expected = erl.call(OPS, "run_sequences", &args);
            let actual = actual(OPS, "run_sequences", &args, 8);
            let expected = reply_list(&expected, &context);
            let actual = reply_list(&actual, &context);
            assert_eq!(expected.len(), actual.len());
            for (index, (expected, actual)) in expected.iter().zip(actual).enumerate() {
                assert_eq!(
                    expected, actual,
                    "{name} batch {batch} sequence {index}: {:?}",
                    sequences[index]
                );
            }
        }
    }
}

#[test]
fn random_sequences_against_otp_29() {
    let erl = fixture(OPS, 8);
    let operations = operations(20_000);
    for name in TYPES {
        let args = [atom(name), list(operations.clone())];
        let expected = erl.call(OPS, "run", &args);
        let actual = actual(OPS, "run", &args, 8);
        let expected = reply_list(&expected, name);
        let actual = reply_list(&actual, name);
        assert_eq!(expected.len(), actual.len());
        for (index, (reference, local)) in expected.iter().zip(actual.iter()).enumerate() {
            assert_eq!(
                reference,
                local,
                "{name} operation {index}: {:?}; recent {:?}",
                operations[index],
                &operations[index.saturating_sub(12)..=index]
            );
        }
    }
}

#[test]
fn fixed_bag_reinsert_histories_against_otp_29() {
    let erl = fixture(OPS, 8);
    for name in ["bag", "duplicate_bag"] {
        let mut seed = 0x8d61_7e2a_08f7_26c9_u64;
        let mut operations = Vec::new();
        for index in 0..2500 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let object = tuple(vec![
                int((seed % 20) as i64),
                int(((seed >> 11) % 5) as i64),
            ]);
            let operation = match index % 80 {
                0 => op("fix", atom("none")),
                79 => op("unfix", atom("none")),
                _ => match seed % 6 {
                    0 | 1 => op("insert", object),
                    2 => op("delete_object", object),
                    3 => op("delete", int((seed % 20) as i64)),
                    4 => op("lookup", int((seed % 20) as i64)),
                    _ => op("first", atom("none")),
                },
            };
            operations.push(operation);
        }
        compare(&erl, OPS, "run", &[atom(name), list(operations)], 8);
    }
}

#[test]
fn fixed_bag_insert_new_forms_against_otp_29() {
    let erl = fixture(OPS, 8);
    let object = tuple(vec![int(13), int(0)]);
    for insertion in [
        op("insert_new", object.clone()),
        op("insert_new_list", list(vec![object.clone()])),
    ] {
        let operations = vec![
            op("insert", object.clone()),
            op("fix", atom("none")),
            op("take", int(13)),
            insertion,
            op("take", int(13)),
        ];
        compare(&erl, OPS, "run", &[atom("bag"), list(operations)], 8);
    }
}

#[test]
fn set_transitions_against_otp_29() {
    let erl = fixture(OPS, 8);
    let operations = vec![
        op("insert", tuple(vec![int(1), int(10)])),
        op("lookup", int(1)),
        op("insert", tuple(vec![int(1), int(11)])),
        op("lookup", int(1)),
        op("insert", tuple(vec![int(1), list(vec![int(5)])])),
        op("lookup", int(1)),
        op("insert", tuple(vec![int(1), int(12)])),
        op("member", int(1)),
        op("delete", int(1)),
        op("lookup", int(1)),
        op("insert", tuple(vec![int(1), int(13)])),
        op("lookup", int(1)),
    ];
    compare(&erl, OPS, "run", &[atom("set"), list(operations)], 8);
}

#[test]
fn hash_slots_traversal_and_bag_history_against_otp_29() {
    let erl = fixture(OPS, 8);
    let mut seed = 0x7a65_7791_b382_d175_u64;
    let objects = list(
        (0..200)
            .map(|index| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                tuple(vec![int((seed % 20 + 1) as i64), int(index % 5)])
            })
            .collect(),
    );
    for name in ["set", "bag", "duplicate_bag"] {
        for count in [0, 1, 37, 255, 256, 257, 1000] {
            compare(
                &erl,
                OPS,
                "run_hash_traversal",
                &[atom(name), int(count)],
                8,
            );
        }
        compare(
            &erl,
            OPS,
            "run_hash_history",
            &[atom(name), objects.clone()],
            8,
        );
    }
    for function in ["run_fixed", "run_shrink", "run_continuation_slot"] {
        compare(&erl, OPS, function, &[], 8);
    }
}

#[test]
fn continuations_across_mutation_against_otp_29() {
    let erl = fixture(OPS, 8);
    for name in TYPES {
        for fixed in ["false", "true"] {
            compare(
                &erl,
                OPS,
                "run_mutating_chunks",
                &[atom(name), atom(fixed)],
                8,
            );
        }
        compare(&erl, OPS, "run_count_simple", &[atom(name)], 8);
    }
}

#[test]
fn counters_select_replace_count_delete_and_match_against_otp_29() {
    let erl = fixture(OPS, 8);
    for function in [
        "run_count_delete",
        "run_replace",
        "run_keeps_key",
        "run_match",
        "run_big_counters",
        "run_big_counter_operands",
        "run_element_default",
    ] {
        compare(&erl, OPS, function, &[], 8);
    }
    for name in ["bag", "duplicate_bag"] {
        compare(&erl, OPS, "run_lookup_element", &[atom(name)], 8);
    }
}

#[test]
fn hash_bag_iteration_and_compressed_lookup_against_otp_29() {
    let erl = fixture(HASH, 8);
    for function in [
        "bag",
        "duplicate_bag",
        "iteration_set",
        "iteration_bag",
        "iteration_duplicate_bag",
    ] {
        compare(&erl, HASH, function, &[], 8);
    }
    for name in TYPES {
        compare(&erl, HASH, "compressed_lookup", &[atom(name)], 8);
    }
}

#[test]
fn ets_storage_lifecycle_against_otp_29() {
    let erl = fixture(STORAGE, 8);
    for function in [
        "tid_lifetime",
        "named_collisions",
        "ownership_order",
        "hash_growth_and_fixation",
        "lookup_order",
        "key_position",
        "fixed_timestamps",
    ] {
        compare(&erl, STORAGE, function, &[], 8);
    }
}

#[test]
fn ets_storage_concurrent_tables_against_otp_29() {
    let erl = fixture(STORAGE, 8);
    for name in ["set", "ordered_set"] {
        compare(&erl, STORAGE, "concurrent_insert_lookup", &[atom(name)], 8);
    }
    for function in [
        "concurrent_readers",
        "concurrent_tree_updates",
        "catree_contents",
        "catree_boxed_keys",
    ] {
        compare(&erl, STORAGE, function, &[], 8);
    }
}

#[test]
fn ets_storage_metadata_against_otp_29() {
    let erl = fixture(STORAGE, 8);
    for function in [
        "memory_options",
        "fixed_memory",
        "fixed_lock_count",
        "fixed_info",
        "concurrent_memory",
        "lock_options",
        "lock_options_single_online",
    ] {
        compare(&erl, STORAGE, function, &[], 8);
    }
}

#[test]
fn ets_fixed_deletion_info_matches_otp_29() {
    let erl = fixture(STORAGE, 8);
    compare(&erl, STORAGE, "fixed_deletion_info", &[], 8);
}

#[test]
fn ets_host_eval_returns_owned_results_from_the_scheduler() {
    let erl = fixture(STORAGE, 1);
    assert_eq!(
        erl.call(STORAGE, "start_host_table", &[]),
        actual(STORAGE, "start_host_table", &[], 1)
    );
    let mut vm = crate::common::node();
    let input = |name| Term::atom(global_atoms().get(name).unwrap());
    let lookup = vm
        .eval_exported("ets", "lookup", &[input("ets_storage_host"), input("key")])
        .unwrap();
    let owned = to_owned(lookup.term).unwrap();
    drop(lookup);
    let expected = erl.call("ets", "lookup", &[atom("ets_storage_host"), atom("key")]);
    assert_eq!(CallResult::Ok(owned), expected);
    let stop = vm.eval_exported(STORAGE, "stop_host_table", &[]).unwrap();
    assert_eq!(to_owned(stop.term).unwrap(), atom("ok"));
    let after = vm
        .eval_exported("ets", "whereis", &[input("ets_storage_host")])
        .unwrap();
    assert_eq!(to_owned(after.term).unwrap(), atom("undefined"));
    assert_eq!(
        erl.call(STORAGE, "stop_host_table", &[]),
        CallResult::Ok(atom("ok"))
    );
}

#[test]
fn ets_scheduled_single_scheduler_tables_match_otp_29() {
    let erl = fixture(STORAGE, 1);
    for function in [
        "lock_options",
        "memory_options",
        "fixed_memory",
        "fixed_info",
        "tid_lifetime",
        "named_collisions",
        "ownership_order",
        "hash_growth_and_fixation",
    ] {
        compare(&erl, STORAGE, function, &[], 1);
    }
}

#[test]
fn ordered_slots_and_guard_ranges_against_otp_29() {
    let erl = fixture(OPS, 8);
    let mut seed = 0x9f4e_71ca_9005_1362_u64;
    let indexes = (0..1000)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            int((seed % 1001) as i64)
        })
        .collect();
    compare(&erl, OPS, "run_slots", &[list(indexes)], 8);
    let queries = (0..200)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let op = [">", ">=", "<", "=<"][(seed % 4) as usize];
            tuple(vec![
                atom(op),
                int(((seed >> 10) % 1100) as i64),
                int(1 + ((seed >> 24) % 12) as i64),
            ])
        })
        .collect();
    compare(&erl, OPS, "run_select", &[list(queries)], 8);
}

#[test]
fn ordered_navigation_and_info_against_otp_29() {
    let erl = fixture(STORAGE, 8);
    for function in ["ordered_walks", "deterministic_info_keys", "match_context"] {
        compare(&erl, STORAGE, function, &[], 8);
    }
    let spec = list(vec![tuple(vec![
        tuple(vec![atom("$1"), atom("$2")]),
        list(vec![tuple(vec![atom(">"), atom("$1"), int(2)])]),
        list(vec![atom("$_")]),
    ])]);
    for name in ["set", "ordered_set", "bag"] {
        compare(
            &erl,
            STORAGE,
            "select_order",
            &[atom(name), spec.clone()],
            8,
        );
    }
}

#[test]
fn counter_variants_against_otp_29() {
    let erl = fixture(OPS, 8);
    let mut seed = 0x8f15_75aa_0083_d78d_u64;
    let queries = (0..2000)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let key = int((seed % 50) as i64);
            let increment = int(((seed >> 9) % 7) as i64 - 3);
            let update = match seed % 3 {
                0 => increment,
                1 => tuple(vec![int(2), increment, int(10), int(0)]),
                _ => list(vec![
                    tuple(vec![int(2), increment]),
                    tuple(vec![int(2), int(1), int(10), int(0)]),
                ]),
            };
            tuple(vec![key, update])
        })
        .collect();
    compare(&erl, OPS, "run_counters", &[list(queries)], 8);
}

#[test]
fn counter_record_updates_and_errors_match_otp_29() {
    let erl = fixture(STORAGE, 8);
    let op = |position, increment| tuple(vec![int(position), int(increment)]);
    let bounded = |position, increment, threshold, reset| {
        tuple(vec![
            int(position),
            int(increment),
            int(threshold),
            int(reset),
        ])
    };
    let near_max = arinsal_term::MAX_SMALL - 1;
    let cases = [
        vec![op(2, 1)],
        vec![op(3, -7)],
        vec![op(2, 1), op(2, 1), op(3, -1)],
        vec![bounded(2, 10, 5, 0)],
        vec![bounded(3, -50, -5, 7)],
        vec![],
        vec![op(1, 1)],
        vec![op(2, 1), op(9, 1)],
        vec![op(4, 1)],
        vec![op(5, 2)],
        vec![op(5, near_max)],
        vec![op(5, near_max), op(5, -near_max)],
        vec![op(5, i64::MAX)],
        vec![op(6, 1), op(9, 1)],
        vec![op(10, near_max)],
    ];
    let fields = vec![
        atom("k"),
        int(1),
        int(40),
        OwnedTerm::Binary(b"bin".to_vec()),
        int(near_max - 1),
        int(i64::MAX),
    ];
    let mut extended = fields.clone();
    extended.extend([
        list(vec![int(7), int(8)]),
        tuple(vec![atom("nested"), int(9)]),
        atom("end"),
        int(near_max),
    ]);
    let rows = [
        vec![],
        vec![tuple(vec![atom("k"), int(1)])],
        vec![tuple(fields)],
        vec![tuple(extended)],
    ];
    for (name, compressed, concurrent) in [
        ("set", false, false),
        ("ordered_set", false, false),
        ("ordered_set", true, false),
        ("ordered_set", true, true),
        ("bag", false, false),
    ] {
        let mut options = vec![atom(name)];
        if compressed {
            options.push(atom("compressed"));
        }
        if concurrent {
            options.push(tuple(vec![atom("write_concurrency"), atom("true")]));
        }
        for rows in &rows {
            for operations in &cases {
                compare(
                    &erl,
                    STORAGE,
                    "counter_records",
                    &[
                        list(options.clone()),
                        list(rows.clone()),
                        list(operations.clone()),
                    ],
                    8,
                );
            }
        }
    }
}
