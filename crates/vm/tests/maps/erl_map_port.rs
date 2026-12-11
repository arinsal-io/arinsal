use super::common;
use arinsal_etf::OwnedTerm as O;
use arinsal_maps::{
    erts_internal_map_next_3, flatmap_next, from_list, from_pairs, get, iter, merge, put, remove,
    take, update,
};
use arinsal_term::{Term, VecHeap, atoms, internal_hash};
use arinsal_test_child::CommandExt;
use similar_asserts::assert_eq;
use std::process::Command;

fn small(value: i64) -> Term {
    Term::small(value).unwrap()
}

fn erl(eval: &str) -> O {
    let output = Command::new("erl")
        .args(["-noshell", "-eval", eval])
        .output_polled()
        .expect("OTP 29.1.1 erl must be on PATH");
    assert!(
        output.status.success(),
        "erl failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let hex = String::from_utf8(output.stdout).unwrap();
    let bytes = hex
        .trim()
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect::<Vec<_>>();
    arinsal_etf::decode(&bytes).unwrap()
}

fn local_pairs(map: Term) -> O {
    O::list(
        iter(map)
            .unwrap()
            .map(|(key, value)| {
                O::tuple(vec![
                    arinsal_term::to_owned(key).unwrap(),
                    arinsal_term::to_owned(value).unwrap(),
                ])
            })
            .collect(),
    )
}

fn local_map(map: Term) -> O {
    O::Map(
        iter(map)
            .unwrap()
            .map(|(key, value)| {
                (
                    arinsal_term::to_owned(key).unwrap(),
                    arinsal_term::to_owned(value).unwrap(),
                )
            })
            .collect(),
    )
}

#[test]
fn to_list_order_small_vs_erl() {
    common::init_test_runtime();
    let expected = erl(
        "M=maps:from_list([{K,K*3}||K<-lists:seq(1,32)]),io:put_chars(binary:encode_hex(term_to_binary(maps:to_list(M)))),halt().",
    );
    let mut heap = VecHeap::new();
    let pairs = (1..=32)
        .map(|key| (small(key), small(key * 3)))
        .collect::<Vec<_>>();
    let map = from_pairs(&pairs, &mut heap);
    assert_eq!(local_pairs(map), expected);
}

#[test]
fn to_list_order_large_vs_erl() {
    common::init_test_runtime();
    // Port of erts/emulator/beam/erl_map.c:764-911, OTP-29.1.1.
    let mut buckets: [Vec<i64>; 16] = std::array::from_fn(|_| Vec::new());
    for key in 0..100_000_i64 {
        let slot = (internal_hash(small(key)) & 15) as usize;
        if buckets[slot].len() < 64 {
            buckets[slot].push(key);
        }
        if buckets.iter().all(|keys| keys.len() == 64) {
            break;
        }
    }
    let keys = buckets.into_iter().flatten().take(1000).collect::<Vec<_>>();
    assert_eq!(keys.len(), 1000);
    let erl_keys = keys
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let eval = format!(
        "Ks=[{erl_keys}],M=maps:from_list([{{K,K*2}}||K<-Ks]),io:put_chars(binary:encode_hex(term_to_binary(maps:to_list(M)))),halt()."
    );
    let expected = erl(&eval);
    let mut heap = VecHeap::new();
    let pairs = keys
        .iter()
        .map(|key| (small(*key), small(key * 2)))
        .collect::<Vec<_>>();
    let map = from_pairs(&pairs, &mut heap);
    assert_eq!(local_pairs(map), expected);
}

#[test]
fn put_update_remove_sequences_vs_erl() {
    common::init_test_runtime();
    // Port of erts/emulator/beam/erl_map.c:2036-2234, OTP-29.1.1.
    let mut state = 0x2a83_9f17_45d1_u64;
    let mut operations = Vec::new();
    for _ in 0..10_000 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let key = (state % 120) as i64;
        let value = ((state >> 16) % 100_000) as i64;
        let kind = (state >> 32) % 3;
        operations.push((kind, key, value));
    }
    let erl_ops = operations
        .iter()
        .map(|(kind, key, value)| format!("{{{kind},{key},{value}}}"))
        .collect::<Vec<_>>()
        .join(",");
    let eval = format!(
        "Ops=[{erl_ops}],M=lists:foldl(fun({{0,K,V}},A)->maps:put(K,V,A);({{1,K,V}},A)->case maps:is_key(K,A) of true->maps:update(K,V,A);false->A end;({{2,K,_}},A)->maps:remove(K,A) end,#{{}},Ops),io:put_chars(binary:encode_hex(term_to_binary(maps:to_list(M)))),halt()."
    );
    let expected = erl(&eval);
    let mut heap = VecHeap::new();
    let mut map = from_pairs(&[], &mut heap);
    for (kind, key, value) in operations {
        map = match kind {
            0 => put(map, small(key), small(value), &mut heap).unwrap(),
            1 => match get(map, small(key)).unwrap() {
                Some(_) => update(map, small(key), small(value), &mut heap).unwrap(),
                None => map,
            },
            _ => remove(map, small(key), &mut heap).unwrap(),
        };
        if kind == 2 {
            let _ = iter(map).unwrap().count();
        }
    }
    assert_eq!(local_pairs(map), expected);
}

#[test]
fn merge_vs_erl() {
    common::init_test_runtime();
    // Port of erts/emulator/beam/erl_map.c:1558-1848, OTP-29.1.1.
    let expected = erl(
        "A=maps:from_list([{K,K}||K<-lists:seq(1,80)]),B=maps:from_list([{K,-K}||K<-lists:seq(41,120)]),io:put_chars(binary:encode_hex(term_to_binary(maps:to_list(maps:merge(A,B))))),halt().",
    );
    let mut heap = VecHeap::new();
    let left = (1..=80)
        .map(|key| (small(key), small(key)))
        .collect::<Vec<_>>();
    let right = (41..=120)
        .map(|key| (small(key), small(-key)))
        .collect::<Vec<_>>();
    let left = from_pairs(&left, &mut heap);
    let right = from_pairs(&right, &mut heap);
    assert_eq!(
        local_pairs(merge(left, right, &mut heap).unwrap()),
        expected
    );
}

#[test]
fn from_list_dups_vs_erl() {
    common::init_test_runtime();
    // Port of erts/emulator/beam/erl_map.c:3187-3240, OTP-29.1.1.
    let expected = erl(
        "P=[{1,a},{2,b},{1,c},{3,d},{2,e}],io:put_chars(binary:encode_hex(term_to_binary({maps:from_list(P),maps:to_list(maps:from_list(P))}))),halt().",
    );
    let pairs = [
        (
            small(1),
            Term::atom(arinsal_term::global_atoms().intern("a").unwrap()),
        ),
        (
            small(2),
            Term::atom(arinsal_term::global_atoms().intern("b").unwrap()),
        ),
        (
            small(1),
            Term::atom(arinsal_term::global_atoms().intern("c").unwrap()),
        ),
        (
            small(3),
            Term::atom(arinsal_term::global_atoms().intern("d").unwrap()),
        ),
        (
            small(2),
            Term::atom(arinsal_term::global_atoms().intern("e").unwrap()),
        ),
    ];
    let mut heap = VecHeap::new();
    let map = from_list(&pairs, &mut heap);
    let actual = O::tuple(vec![arinsal_term::to_owned(map).unwrap(), local_pairs(map)]);
    assert_eq!(actual, expected);
}

#[test]
fn term_to_binary_roundtrip_vs_erl() {
    common::init_test_runtime();
    // Port of erts/emulator/beam/erl_map.c:2424-2474, OTP-29.1.1.
    let expected = erl(
        "M=maps:from_list([{K,K*5}||K<-lists:seq(1,200)]),B=term_to_binary(M),R=binary_to_term(B),io:put_chars(binary:encode_hex(term_to_binary({B,term_to_binary(R),maps:to_list(R)}))),halt().",
    );
    let mut heap = VecHeap::new();
    let pairs = (1..=200)
        .map(|key| (small(key), small(key * 5)))
        .collect::<Vec<_>>();
    let map = from_pairs(&pairs, &mut heap);
    let encoded_order = arinsal_maps::term_to_binary_pairs(map).unwrap();
    let owned = O::Map(
        encoded_order
            .into_iter()
            .map(|(key, value)| {
                (
                    arinsal_term::to_owned(key).unwrap(),
                    arinsal_term::to_owned(value).unwrap(),
                )
            })
            .collect(),
    );
    let binary = arinsal_etf::encode(&owned, arinsal_etf::EncodeOptions::default());
    let decoded = arinsal_etf::decode(&binary).unwrap();
    assert_eq!(decoded, owned);
    let expected_parts = match &expected {
        O::Tuple(parts) => parts,
        other => panic!("unexpected erl response: {other:?}"),
    };
    assert_eq!(O::Binary(binary), expected_parts[0]);
    assert_eq!(expected_parts[0], expected_parts[1]);
}

#[test]
fn remove_take_without_and_empty_map_sizes_vs_erl() {
    common::init_test_runtime();
    // Port of erts/emulator/beam/erl_map.c:1910-2030 (erts_maps_take) and
    // 2881-3184 (hashmap_delete), OTP-29.1.1; maps:without/2 folds maps:remove/2.
    let expected = erl(
        "F=maps:from_list([{K,K*10}||K<-lists:seq(1,8)]),H=maps:from_list([{K,K*10}||K<-lists:seq(1,80)]),S=maps:from_list([{K,K*10}||K<-lists:seq(1,33)]),io:put_chars(binary:encode_hex(term_to_binary({maps:to_list(maps:remove(4,F)),{element(1,maps:take(4,F)),maps:to_list(element(2,maps:take(4,F)))},maps:to_list(maps:without([1,3,99],F)),maps:to_list(maps:remove(4,H)),maps:to_list(maps:without([1,3,99],H)),maps:to_list(maps:remove(1,S)),erts_debug:flat_size(#{}),erts_debug:size(#{}),term_to_binary(#{})}))),halt().",
    );

    let mut heap = VecHeap::new();
    let flat = from_pairs(
        &(1..=8)
            .map(|key| (small(key), small(key * 10)))
            .collect::<Vec<_>>(),
        &mut heap,
    );
    let large = from_pairs(
        &(1..=80)
            .map(|key| (small(key), small(key * 10)))
            .collect::<Vec<_>>(),
        &mut heap,
    );
    let shrinking = from_pairs(
        &(1..=33)
            .map(|key| (small(key), small(key * 10)))
            .collect::<Vec<_>>(),
        &mut heap,
    );

    let flat_remove = remove(flat, small(4), &mut heap).unwrap();
    let flat_take_map = remove(flat, small(4), &mut heap).unwrap();
    let mut flat_without = flat;
    for key in [1, 3, 99] {
        flat_without = remove(flat_without, small(key), &mut heap).unwrap();
    }
    let large_remove = remove(large, small(4), &mut heap).unwrap();
    let mut large_without = large;
    for key in [1, 3, 99] {
        large_without = remove(large_without, small(key), &mut heap).unwrap();
    }
    let shrinking_remove = remove(shrinking, small(1), &mut heap).unwrap();
    assert!(!shrinking_remove.is_hashmap());
    assert_eq!(arinsal_maps::size(shrinking_remove), Ok(32));

    let empty = arinsal_maps::new(&mut heap);
    let encoded_empty =
        arinsal_etf::encode(&local_map(empty), arinsal_etf::EncodeOptions::default());
    let actual = O::Tuple(vec![
        local_pairs(flat_remove),
        O::Tuple(vec![
            arinsal_term::to_owned(small(40)).unwrap(),
            local_pairs(flat_take_map),
        ]),
        local_pairs(flat_without),
        local_pairs(large_remove),
        local_pairs(large_without),
        local_pairs(shrinking_remove),
        O::Int(arinsal_term::flat_size(empty) as i64),
        O::Int(arinsal_term::size_object(empty) as i64),
        O::Binary(encoded_empty),
    ]);
    assert_eq!(actual, expected);
}

#[test]
fn hashmap_take_unrolls_a_grown_estack_vs_erl() {
    common::init_test_runtime();
    // OTP 29.1.1's internal hashes for these keys share the low five nibbles.
    let removed = 1983;
    let kept = 2949;
    assert_eq!(
        internal_hash(small(removed)) & 0xf_ffff,
        internal_hash(small(kept)) & 0xf_ffff
    );
    let expected = erl(&format!(
        "M=maps:from_list([{{K,K}} || K <- [{removed},{kept}|lists:seq(1,40)]]), \
         {{V,R}}=maps:take({removed},M), \
         io:put_chars(binary:encode_hex(term_to_binary({{V,maps:to_list(R),erts_debug:flat_size(R)}}))),halt()."
    ));
    let mut heap = VecHeap::new();
    let pairs: Vec<_> = (1..=40)
        .chain([removed, kept])
        .map(|key| (small(key), small(key)))
        .collect();
    let map = from_list(&pairs, &mut heap);
    let (value, result) = take(map, small(removed), &mut heap).unwrap().unwrap();
    assert_eq!(
        O::Tuple(vec![
            arinsal_term::to_owned(value).unwrap(),
            local_pairs(result),
            O::Int(arinsal_term::flat_size(result) as i64),
        ]),
        expected
    );
}

#[test]
fn empty_map_literal_sharing_and_fill_vs_erl() {
    common::init_test_runtime();
    let expected = erl(
        "E=#{},F=maps:put(key,value,E),D=#{key=>value},io:put_chars(binary:encode_hex(term_to_binary({erts_debug:size(E),erts_debug:flat_size(E),term_to_binary(E),erts_debug:size(F),erts_debug:flat_size(F),F=:=D,term_to_binary(F),term_to_binary(D)}))),halt().",
    );

    let mut heap = VecHeap::new();
    let key = Term::atom(arinsal_term::global_atoms().intern("key").unwrap());
    let value = Term::atom(arinsal_term::global_atoms().intern("value").unwrap());
    let empty = arinsal_maps::new(&mut heap);
    let filled = arinsal_maps::put(empty, key, value, &mut heap).unwrap();
    let direct = from_pairs(&[(key, value)], &mut heap);
    let encode = |map| arinsal_etf::encode(&local_map(map), arinsal_etf::EncodeOptions::default());
    let actual = O::Tuple(vec![
        O::Int(arinsal_term::size_object(empty) as i64),
        O::Int(arinsal_term::flat_size(empty) as i64),
        O::Binary(encode(empty)),
        O::Int(arinsal_term::size_object(filled) as i64),
        O::Int(arinsal_term::flat_size(filled) as i64),
        O::Atom(if arinsal_term::exact_eq(filled, direct) {
            "true".into()
        } else {
            "false".into()
        }),
        O::Binary(encode(filled)),
        O::Binary(encode(direct)),
    ]);
    similar_asserts::assert_eq!(actual, expected);
}

#[test]
fn take_and_flatmap_next_vs_erl() {
    common::init_test_runtime();
    // Port of erts/emulator/beam/erl_map.c:1943-2041 (erts_maps_take) and :3710-3735
    // (erts_internal_map_next_3, flatmap branch), OTP-29.1.1.
    let expected = erl(
        "T=fun(K,M)->case maps:take(K,M) of {V,M2}->{V,maps:to_list(M2)};error->error end end,F=maps:from_list([{{K},K*10}||K<-lists:seq(1,8)]),H=maps:from_list([{K,K*10}||K<-lists:seq(1,80)]),S=maps:from_list([{K,K*10}||K<-lists:seq(1,33)]),O=#{{1}=>one},io:put_chars(binary:encode_hex(term_to_binary({T({4},F),T({9},F),T(4,H),T(99,H),T(1,S),T({1},O),T(x,#{}),erts_internal:map_next(0,F,iterator),erts_internal:map_next(0,F,[tail])}))),halt().",
    );

    let mut heap = VecHeap::new();
    let tuple_key =
        |key: i64, heap: &mut VecHeap| arinsal_term::TermBuilder::new(heap).tuple(&[small(key)]);
    let flat_pairs = (1..=8)
        .map(|key| (tuple_key(key, &mut heap), small(key * 10)))
        .collect::<Vec<_>>();
    let flat = from_pairs(&flat_pairs, &mut heap);
    let large = from_pairs(
        &(1..=80)
            .map(|key| (small(key), small(key * 10)))
            .collect::<Vec<_>>(),
        &mut heap,
    );
    let shrinking = from_pairs(
        &(1..=33)
            .map(|key| (small(key), small(key * 10)))
            .collect::<Vec<_>>(),
        &mut heap,
    );
    let one_key = tuple_key(1, &mut heap);
    let one_atom = Term::atom(arinsal_term::global_atoms().intern("one").unwrap());
    let one = from_pairs(&[(one_key, one_atom)], &mut heap);
    let empty = arinsal_maps::new(&mut heap);

    let taken = |map: Term, key: Term, heap: &mut VecHeap| match take(map, key, heap).unwrap() {
        Some((value, rest)) => {
            assert!(remove(map, key, heap).is_ok_and(|removed| size_eq(removed, rest)));
            O::Tuple(vec![
                arinsal_term::to_owned(value).unwrap(),
                local_pairs(rest),
            ])
        }
        None => {
            assert_eq!(remove(map, key, heap), Ok(map));
            O::Atom("error".into())
        }
    };
    let k4 = tuple_key(4, &mut heap);
    let k9 = tuple_key(9, &mut heap);
    let k1 = tuple_key(1, &mut heap);
    let x = Term::atom(arinsal_term::global_atoms().intern("x").unwrap());
    let tail = Term::atom(arinsal_term::global_atoms().intern("tail").unwrap());
    let tail_list = arinsal_term::TermBuilder::new(&mut heap).cons(tail, Term::NIL);
    let actual = O::Tuple(vec![
        taken(flat, k4, &mut heap),
        taken(flat, k9, &mut heap),
        taken(large, small(4), &mut heap),
        taken(large, small(99), &mut heap),
        taken(shrinking, small(1), &mut heap),
        taken(one, k1, &mut heap),
        taken(empty, x, &mut heap),
        arinsal_term::to_owned(flatmap_next(flat, false, Term::NIL, &mut heap).unwrap()).unwrap(),
        arinsal_term::to_owned(flatmap_next(flat, true, tail_list, &mut heap).unwrap()).unwrap(),
    ]);
    assert_eq!(actual, expected);
}

fn size_eq(a: Term, b: Term) -> bool {
    arinsal_maps::size(a) == arinsal_maps::size(b)
}

#[test]
fn erts_internal_map_next_3_collision_bignum_ordered_and_errors() {
    common::init_test_runtime();
    let mut heap = VecHeap::new();
    let iterator_atom = Term::atom(atoms::ITERATOR);
    let none_atom = Term::atom(atoms::NONE);

    // 1. Deep 16-level HAMT with a 20-element collision node plus sibling branches.
    // Stepping with fcalls = 4 (elems = 1) forces both bignum path encoding (depth >= 15)
    // and collision-node regrow (`elems < sz` on a >16-entry collision tuple).
    let mut entries = Vec::new();
    for k in 1_i64..=20 {
        entries.push((0xfedc_ba98_7654_3210_u64, small(k), small(k * 10)));
    }
    // Diverges at level 15 (top nibble 0xe vs 0xf) to exercise bignum path continuations.
    entries.push((0xeedc_ba98_7654_3210_u64, small(21), small(210)));
    entries.push((0x0000_0000_0000_0001_u64, small(100), small(1000)));
    entries.push((0x0000_0000_0000_000f_u64, small(200), small(2000)));

    let mut leaves = arinsal_term::hashmap_leaves_hashed(&entries, &mut heap);
    let deep_map =
        arinsal_term::hashmap_from_unsorted_array(&mut leaves, false, &mut heap).unwrap();
    assert!(deep_map.is_hashmap());

    // List mode with fcalls = 4 per call (elems = 1, regrows to 20 at collision node).
    let mut path = small(0);
    let mut acc = Term::NIL;
    let mut saw_bignum_path = false;
    let mut steps = 0usize;
    loop {
        let mut fcalls = 4;
        let res = erts_internal_map_next_3(&mut heap, &mut fcalls, [path, deep_map, acc])
            .expect("valid deep HAMT list step");
        steps += 1;
        // Check whether res is `[NextPath, Map | Acc]` (continuation) or final list of `{K, V}`.
        let owned = arinsal_term::to_owned(res).unwrap();
        let O::List { elems, tail } = &owned else {
            panic!("expected list from map_next list mode");
        };
        assert_eq!(**tail, O::Nil);
        if elems.len() >= 2 && matches!(elems[0], O::Int(_) | O::BigInt(_)) {
            if matches!(elems[0], O::BigInt(_))
                || matches!(elems[0], O::Int(v) if v > arinsal_term::MAX_SMALL)
            {
                saw_bignum_path = true;
            }
            path = arinsal_term::from_owned(&elems[0], &mut heap).unwrap();
            let rest_list = O::list(elems[2..].to_vec());
            acc = arinsal_term::from_owned(&rest_list, &mut heap).unwrap();
        } else {
            assert_eq!(elems.len(), entries.len());
            break;
        }
        assert!(steps < 64, "too many list-mode steps");
    }
    assert!(
        saw_bignum_path,
        "expected depth-16 continuation to produce a bignum path"
    );

    // Iterator mode with fcalls = 4 per call on the same deep collision HAMT.
    let mut iter_pairs = Vec::new();
    let mut path = small(0);
    let mut saw_iter_bignum = false;
    let mut steps = 0usize;
    loop {
        let mut fcalls = 4;
        let res = erts_internal_map_next_3(&mut heap, &mut fcalls, [path, deep_map, iterator_atom])
            .expect("valid deep HAMT iterator step");
        steps += 1;
        let owned = arinsal_term::to_owned(res).unwrap();
        let mut cur = &owned;
        let mut done = false;
        loop {
            match cur {
                O::Atom(s) if s == "none" => {
                    done = true;
                    break;
                }
                O::Tuple(fields) => {
                    assert_eq!(fields.len(), 3);
                    let O::Int(k) = fields[0] else {
                        panic!("expected int key");
                    };
                    let O::Int(v) = fields[1] else {
                        panic!("expected int value");
                    };
                    iter_pairs.push((k, v));
                    cur = &fields[2];
                }
                O::List { elems, .. } => {
                    assert_eq!(elems.len(), 1);
                    if matches!(elems[0], O::BigInt(_))
                        || matches!(elems[0], O::Int(v) if v > arinsal_term::MAX_SMALL)
                    {
                        saw_iter_bignum = true;
                    }
                    path = arinsal_term::from_owned(&elems[0], &mut heap).unwrap();
                    break;
                }
                other => panic!("unexpected iterator term: {other:?}"),
            }
        }
        if done {
            break;
        }
        assert!(steps < 64, "too many iterator-mode steps");
    }
    assert!(
        saw_iter_bignum,
        "expected depth-16 iterator continuation to produce a bignum path"
    );
    assert_eq!(iter_pairs.len(), entries.len());
    let mut sorted = iter_pairs.clone();
    sorted.sort_unstable();
    let mut expected_pairs: Vec<(i64, i64)> = entries
        .iter()
        .map(|(_, k, v)| (k.as_small().unwrap(), v.as_small().unwrap()))
        .collect();
    expected_pairs.sort_unstable();
    assert_eq!(sorted, expected_pairs);

    // 2. Ordered iterator mode: chunking, completion, missing key, and improper list tail.
    let flat = from_pairs(
        &[
            (small(1), small(10)),
            (small(2), small(20)),
            (small(3), small(30)),
        ],
        &mut heap,
    );
    let key_list = {
        let mut b = arinsal_term::TermBuilder::new(&mut heap);
        let t = b.cons(small(3), Term::NIL);
        let t = b.cons(small(2), t);
        b.cons(small(1), t)
    };
    let mut fcalls = 64; // 64 / 32 = 2 elements per call
    let step1 = erts_internal_map_next_3(&mut heap, &mut fcalls, [key_list, flat, iterator_atom])
        .expect("ordered step 1");
    assert_eq!(fcalls, 0);
    let owned1 = arinsal_term::to_owned(step1).unwrap();
    let O::Tuple(t1) = &owned1 else {
        panic!("expected 3-tuple");
    };
    assert_eq!((&t1[0], &t1[1]), (&O::Int(1), &O::Int(10)));
    let O::Tuple(t2) = &t1[2] else {
        panic!("expected nested 3-tuple");
    };
    assert_eq!((&t2[0], &t2[1]), (&O::Int(2), &O::Int(20)));
    let O::List { elems, .. } = &t2[2] else {
        panic!("expected continuation cons");
    };
    let rem_keys = arinsal_term::from_owned(&elems[0], &mut heap).unwrap();

    let mut fcalls = 100;
    let step2 = erts_internal_map_next_3(&mut heap, &mut fcalls, [rem_keys, flat, iterator_atom])
        .expect("ordered step 2");
    assert_eq!(fcalls, 100 - 32);
    assert_eq!(
        arinsal_term::to_owned(step2).unwrap(),
        O::tuple(vec![O::Int(3), O::Int(30), O::Atom("none".into())])
    );

    // Missing key and improper tail return None without touching fcalls.
    let missing = arinsal_term::TermBuilder::new(&mut heap).cons(small(99), Term::NIL);
    let mut fcalls = 100;
    assert_eq!(
        erts_internal_map_next_3(&mut heap, &mut fcalls, [missing, flat, iterator_atom]),
        None
    );
    assert_eq!(fcalls, 100);

    let improper = arinsal_term::TermBuilder::new(&mut heap).cons(small(1), small(2));
    let mut fcalls = 100;
    assert_eq!(
        erts_internal_map_next_3(&mut heap, &mut fcalls, [improper, flat, iterator_atom]),
        None
    );
    assert_eq!(fcalls, 100);

    // 3. Error cases: non-map, bad mode, negative bignum path, out-of-range flatmap path.
    let neg_big = arinsal_term::TermBuilder::new(&mut heap).int_from_i128(-(1_i128 << 70));
    let mut fcalls = 4000;
    assert_eq!(
        erts_internal_map_next_3(&mut heap, &mut fcalls, [small(0), small(1), Term::NIL]),
        None
    );
    assert_eq!(
        erts_internal_map_next_3(&mut heap, &mut fcalls, [small(0), flat, none_atom]),
        None
    );
    assert_eq!(
        erts_internal_map_next_3(&mut heap, &mut fcalls, [small(4), flat, Term::NIL]),
        None
    );
    assert_eq!(
        erts_internal_map_next_3(&mut heap, &mut fcalls, [small(-1), flat, Term::NIL]),
        None
    );
    assert_eq!(
        erts_internal_map_next_3(&mut heap, &mut fcalls, [neg_big, deep_map, Term::NIL]),
        None
    );
    assert_eq!(fcalls, 4000);
}
