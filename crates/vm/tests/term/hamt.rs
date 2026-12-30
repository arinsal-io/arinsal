use arinsal_etf::OwnedTerm;
use arinsal_term::{
    Header, Term, TermBuilder, TermKind, VecHeap, boxed_object_words, build_hamt_from_unique,
    copy_term, exact_eq, from_owned, internal_hash, size_object, to_owned,
};
#[cfg(not(miri))]
use arinsal_term::{cmp, loose_eq, make_hash2, phash};
#[cfg(not(miri))]
use arinsal_test_child::CommandExt;
#[cfg(not(miri))]
use std::process::Command;

#[cfg(not(miri))]
fn key(index: usize, builder: &mut TermBuilder<'_, VecHeap>) -> Term {
    let n = index as i64;
    match index % 6 {
        0 => Term::small(n + 100_000).unwrap(),
        1 => builder.float(n as f64 + 0.5),
        2 => builder.tuple(&[Term::small(n).unwrap()]),
        3 => builder.list_from_iter([Term::small(n).unwrap()]),
        4 => builder.binary(&(index as u32).to_be_bytes()),
        _ => Term::small(-n - 1).unwrap(),
    }
}

#[cfg(not(miri))]
fn count(case: usize) -> usize {
    match case % 991 {
        0 => 0,
        1 => 1,
        2 => 32,
        3 => 33,
        4 => 2_000,
        _ if case.is_multiple_of(20) => 33 + (case * 7_919 % 1_968),
        _ => 33 + (case * 37 % 112),
    }
}

fn node_shapes(map: Term) -> Vec<(u64, Vec<u8>)> {
    if !map.is_hashmap() {
        return Vec::new();
    }
    let mut result = Vec::new();
    let mut stack = vec![map];
    while let Some(node) = stack.pop() {
        let header = node.header().unwrap();
        // SAFETY: the map or collision tuple is live for this call.
        let ptr = unsafe { node.raw_ptr() };
        // SAFETY: the header and all node payload words are initialized.
        let words = unsafe { boxed_object_words(Header::from_bits(header), ptr) };
        let start = if node.classify() == TermKind::Tuple || (header >> 6) & 3 == 1 {
            1
        } else {
            2
        };
        let mut children = Vec::new();
        for i in start..words {
            // SAFETY: i indexes an initialized tagged term; Term is transparent over u64.
            let child = unsafe { std::mem::transmute::<u64, Term>(*ptr.add(i)) };
            match child.classify() {
                TermKind::List => children.push(0),
                TermKind::Map => {
                    children.push(1);
                    stack.push(child);
                }
                TermKind::Tuple => {
                    children.push(2);
                    stack.push(child);
                }
                other => panic!("unexpected HAMT child {other:?}"),
            }
        }
        result.push((header, children));
    }
    result
}

#[test]
#[cfg(not(miri))]
fn differential_5000_mixed_maps() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let expression = r#"erts_debug:set_internal_state(available_internal_state,true),
        F=fun(I)->case I rem 6 of
          0->I+100000; 1->I+0.5; 2->{I}; 3->[I];
          4->binary:copy(<<I:32>>); 5->-I-1 end end,
        N=fun(C)->case C rem 991 of
          0->0; 1->1; 2->32; 3->33; 4->2000;
          _->case C rem 20 of
            0->33+(C*7919 rem 1968);
            _->33+(C*37 rem 112) end end end,
        Cmp=fun(A,B)->if A<B->0; A>B->2; true->1 end end,
        lists:foreach(fun(C)->
          Num=case N(C)>32 of true->N(C)-2; false->N(C) end,
          P=[{F((I*37+C*977) rem 5000),I*3-C}||I<-lists:seq(0,Num-1)],
          Prefix=case N(C)>32 of true->[{1,17},{1.0,19}]; false->[] end,
          M=maps:from_list(Prefix++P),
          M2=maps:put(1.0,C,M),
          M3=maps:remove(1.0,maps:put(2.0,C,M)),
          Flat=#{1=>17,1.0=>19},
          io:format("~B ~B ~B ~B ~B ~B ~B ~B ~B ~B~n",[
            erlang:phash2(M,4294967296),
            erlang:phash(M,4294967296),
            erts_debug:get_internal_state({internal_hash,M}),
            erts_debug:flat_size(M),
            erlang:phash2(maps:to_list(M),4294967296),
            Cmp(M,M2),Cmp(M,M3),Cmp(M,Flat),
            if M==M2->1; true->0 end,
            if M=:=M2->1; true->0 end])
        end,lists:seq(0,4999)),halt()."#;
    let output = match Command::new("erl")
        .args(["-noshell", "-eval", expression])
        .output_polled()
    {
        Ok(output) => output,
        Err(_) => {
            eprintln!("skipping differential_5000_mixed_maps: erl unavailable");
            return;
        }
    };
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let reference = String::from_utf8(output.stdout).unwrap();
    let rows = reference
        .lines()
        .filter_map(|line| {
            let numbers = line
                .split_whitespace()
                .map(str::parse::<u64>)
                .collect::<Result<Vec<_>, _>>()
                .ok()?;
            (numbers.len() == 10).then_some(numbers)
        })
        .collect::<Vec<_>>();
    similar_asserts::assert_eq!(
        rows.len(),
        5_000,
        "erl output: {}",
        &reference[..reference.len().min(500)]
    );
    for (case, expected) in rows.iter().enumerate() {
        let mut heap = VecHeap::new();
        let mut builder = TermBuilder::new(&mut heap);
        let mut pairs = Vec::new();
        let float_one = builder.float(1.0);
        if count(case) > 32 {
            pairs.push((Term::small(1).unwrap(), Term::small(17).unwrap()));
            pairs.push((float_one, Term::small(19).unwrap()));
        }
        let generated = if count(case) > 32 {
            count(case) - 2
        } else {
            count(case)
        };
        for index in 0..generated {
            let key_index = (index * 37 + case * 977) % 5_000;
            pairs.push((
                key(key_index, &mut builder),
                Term::small(index as i64 * 3 - case as i64).unwrap(),
            ));
        }
        let map = builder.flatmap_from_pairs(&pairs).unwrap();
        let owned_map = to_owned(map).unwrap();
        let OwnedTerm::Map(entries) = &owned_map else {
            unreachable!()
        };
        let ordered_owned = OwnedTerm::List {
            elems: entries
                .iter()
                .map(|(key, value)| OwnedTerm::Tuple(vec![key.clone(), value.clone()]))
                .collect(),
            tail: Box::new(OwnedTerm::Nil),
        };
        let mut ordered_heap = VecHeap::new();
        let ordered = from_owned(&ordered_owned, &mut ordered_heap).unwrap();
        similar_asserts::assert_eq!(
            [
                make_hash2(map) as u64,
                phash(map, 1_u64 << 32).unwrap(),
                internal_hash(map),
                size_object(map) as u64,
                make_hash2(ordered) as u64
            ],
            &expected[..5],
            "case {case}, count {}",
            count(case)
        );
        let mut changed = pairs.clone();
        changed.push((float_one, Term::small(case as i64).unwrap()));
        let changed_map = builder.flatmap_from_pairs(&changed).unwrap();
        changed.retain(|(key, _)| !exact_eq(*key, float_one));
        changed.push((builder.float(2.0), Term::small(case as i64).unwrap()));
        let changed_key_map = builder.flatmap_from_pairs(&changed).unwrap();
        let flat = builder
            .flatmap_from_pairs(&[
                (Term::small(1).unwrap(), Term::small(17).unwrap()),
                (float_one, Term::small(19).unwrap()),
            ])
            .unwrap();
        let sign = |order: isize| (order.signum() + 1) as u64;
        similar_asserts::assert_eq!(
            [
                sign(cmp(map, changed_map)),
                sign(cmp(map, changed_key_map)),
                sign(cmp(map, flat)),
                u64::from(loose_eq(map, changed_map)),
                u64::from(exact_eq(map, changed_map)),
            ],
            expected[5..],
            "map comparison case {case}"
        );
        let mut copied_heap = VecHeap::new();
        let copied = copy_term(map, &mut copied_heap);
        assert!(exact_eq(map, copied), "copy case {case}");
        similar_asserts::assert_eq!(
            node_shapes(map),
            node_shapes(copied),
            "copy shape case {case}"
        );
        similar_asserts::assert_eq!(
            size_object(map),
            copied_heap.used_words(),
            "copy size case {case}"
        );
        similar_asserts::assert_eq!(
            to_owned(copied).unwrap(),
            owned_map.clone(),
            "copy order case {case}"
        );
        let mut rebuilt_heap = VecHeap::new();
        let rebuilt = from_owned(&owned_map, &mut rebuilt_heap).unwrap();
        assert!(exact_eq(map, rebuilt), "owned case {case}");
        similar_asserts::assert_eq!(
            internal_hash(map),
            internal_hash(rebuilt),
            "owned structure case {case}"
        );
        similar_asserts::assert_eq!(cmp(map, rebuilt), 0, "compare case {case}");
    }
}

#[test]
#[cfg(not(miri))]
fn differential_mixed_hamt_comparison_sizes() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let sizes = [
        33, 34, 35, 36, 37, 40, 48, 64, 96, 128, 192, 256, 384, 512, 768, 1024, 1500, 2000,
    ];
    let erlang_sizes = sizes
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let expression = format!(
        r#"
      F=fun(I)->case I rem 6 of 0->I+100000; 1->I+0.5; 2->{{I}}; 3->[I]; 4->binary:copy(<<I:32>>); 5->-I-1 end end,
      Cmp=fun(A,B)->if A<B->0; A>B->2; true->1 end end,
      lists:foreach(fun(N)->Num=N-2,P=[{{F((I*37+4*977) rem 5000),I*3-4}}||I<-lists:seq(0,Num-1)],
        M=maps:from_list([{{1,17}},{{1.0,19}}]++P), M2=maps:put(1.0,4,M),
        M3=maps:remove(1.0,maps:put(2.0,4,M)), io:format("~B ~B ~B~n",[N,Cmp(M,M2),Cmp(M,M3)])
      end,[{erlang_sizes}]),halt()."#
    );
    let output = Command::new("erl")
        .args(["-noshell", "-eval", &expression])
        .output_polled()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| {
            line.split_whitespace()
                .map(|v| v.parse::<u64>().unwrap())
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    similar_asserts::assert_eq!(expected.len(), sizes.len());
    for (size, expected) in sizes.into_iter().zip(expected) {
        let mut heap = VecHeap::new();
        let mut builder = TermBuilder::new(&mut heap);
        let float_one = builder.float(1.0);
        let mut pairs = vec![
            (Term::small(1).unwrap(), Term::small(17).unwrap()),
            (float_one, Term::small(19).unwrap()),
        ];
        for index in 0..size - 2 {
            let key_index = (index * 37 + 4 * 977) % 5000;
            let n = key_index as i64;
            let key = match key_index % 6 {
                0 => Term::small(n + 100_000).unwrap(),
                1 => builder.float(n as f64 + 0.5),
                2 => builder.tuple(&[Term::small(n).unwrap()]),
                3 => builder.list_from_iter([Term::small(n).unwrap()]),
                4 => builder.binary(&(key_index as u32).to_be_bytes()),
                _ => Term::small(-n - 1).unwrap(),
            };
            pairs.push((key, Term::small(index as i64 * 3 - 4).unwrap()));
        }
        let map = builder.flatmap_from_pairs(&pairs).unwrap();
        let changed = builder
            .flatmap_from_pairs(
                &[
                    pairs
                        .iter()
                        .filter(|(key, _)| !exact_eq(*key, float_one))
                        .copied()
                        .collect::<Vec<_>>(),
                    vec![(float_one, Term::small(4).unwrap())],
                ]
                .concat(),
            )
            .unwrap();
        let mut key_pairs = pairs
            .into_iter()
            .filter(|(key, _)| !exact_eq(*key, float_one))
            .collect::<Vec<_>>();
        let float_two = builder.float(2.0);
        key_pairs.push((float_two, Term::small(4).unwrap()));
        let changed_key = builder.flatmap_from_pairs(&key_pairs).unwrap();
        assert!(map.is_hashmap() && changed.is_hashmap() && changed_key.is_hashmap());
        let sign = |order: isize| (order.signum() + 1) as u64;
        let actual = vec![
            size as u64,
            sign(cmp(map, changed)),
            sign(cmp(map, changed_key)),
        ];
        similar_asserts::assert_eq!(actual, expected, "map size {size}");
    }
}

#[test]
#[cfg(not(miri))]
fn nested_map_comparison_resumes_the_outer_scan_like_otp() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let expression = r#"
        Base=maps:from_list([{I,I}||I<-lists:seq(1,34)]),
        H=fun(V)->Base#{0=>V} end,
        A=H(H(#{a=>1,z=>{1}})), B=H(H(#{a=>1.0,z=>{1.0}})),
        C=H(H(#{a=>2,z=>{1.0}})), D=H(H(#{b=>1,z=>{1.0}})),
        Cmp=fun(X,Y)->if X<Y->0; X>Y->2; true->1 end end,
        io:format("~B ~B ~B ~B ~B~n",[Cmp(A,B),Cmp({A,3},{B,2}),Cmp(A,C),Cmp(A,D),Cmp(D,A)]),
        halt().
    "#;
    let output = arinsal_test_child::timeout()
        .args(["45", "erl", "+S", "1", "-noshell", "-eval", expression])
        .output_polled()
        .expect("run reference OTP");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let mut heap = VecHeap::new();
    let mut builder = TermBuilder::new(&mut heap);
    let atom = |name| Term::atom(arinsal_term::global_atoms().intern(name).unwrap());
    let small = |value| Term::small(value).unwrap();
    let one_float = builder.float(1.0);
    let int_tuple = builder.tuple(&[small(1)]);
    let float_tuple = builder.tuple(&[one_float]);
    let [a, b, c, d] = [
        (atom("a"), small(1), int_tuple),
        (atom("a"), one_float, float_tuple),
        (atom("a"), small(2), float_tuple),
        (atom("b"), small(1), float_tuple),
    ]
    .map(|(key, value, tuple)| {
        let mut inner = builder
            .flatmap_from_pairs(&[(key, value), (atom("z"), tuple)])
            .unwrap();
        for _ in 0..2 {
            let pairs: Vec<_> = (1..=34)
                .map(|i| (small(i), small(i)))
                .chain([(small(0), inner)])
                .collect();
            inner = builder.flatmap_from_pairs(&pairs).unwrap();
        }
        inner
    });
    let tuple_a = builder.tuple2(a, small(3));
    let tuple_b = builder.tuple2(b, small(2));
    let actual = [(a, b), (tuple_a, tuple_b), (a, c), (a, d), (d, a)]
        .map(|(left, right)| (cmp(left, right) as i32 + 1).to_string())
        .join(" ");
    similar_asserts::assert_eq!(actual, String::from_utf8(output.stdout).unwrap().trim());
}

#[test]
fn nested_hamt_key_and_value() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = VecHeap::new();
    let mut builder = TermBuilder::new(&mut heap);
    let inner_pairs = (1..=40)
        .map(|n| (Term::small(n).unwrap(), Term::small(n).unwrap()))
        .collect::<Vec<_>>();
    let inner = builder.flatmap_from_pairs(&inner_pairs).unwrap();
    let mut outer_pairs = inner_pairs.clone();
    outer_pairs.push((inner, inner));
    let outer = builder.flatmap_from_pairs(&outer_pairs).unwrap();
    assert!(inner.is_hashmap() && outer.is_hashmap());
    let mut copy_heap = VecHeap::new();
    let copy = copy_term(outer, &mut copy_heap);
    similar_asserts::assert_eq!(size_object(outer), copy_heap.used_words());
    similar_asserts::assert_eq!(node_shapes(outer), node_shapes(copy));
    assert!(exact_eq(outer, copy));
    let owned = to_owned(outer).unwrap();
    let mut owned_heap = VecHeap::new();
    let rebuilt = from_owned(&owned, &mut owned_heap).unwrap();
    assert!(exact_eq(outer, rebuilt));
    similar_asserts::assert_eq!(internal_hash(outer), internal_hash(rebuilt));

    #[cfg(not(miri))]
    {
        let expression = "erts_debug:set_internal_state(available_internal_state,true),I=maps:from_list([{N,N}||N<-lists:seq(1,40)]),O=maps:from_list([{N,N}||N<-lists:seq(1,40)]++[{I,I}]),io:format(\"~B ~B ~B ~B~n\",[erlang:phash2(O,4294967296),erlang:phash(O,4294967296),erts_debug:get_internal_state({internal_hash,O}),erts_debug:flat_size(O)]),halt().";
        let output = match Command::new("erl")
            .args(["-noshell", "-eval", expression])
            .output_polled()
        {
            Ok(output) => output,
            Err(_) => {
                eprintln!("skipping nested HAMT differential: erl unavailable");
                return;
            }
        };
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let expected = String::from_utf8(output.stdout).unwrap();
        let expected = expected
            .lines()
            .find_map(|line| {
                let values = line
                    .split_whitespace()
                    .map(str::parse::<u64>)
                    .collect::<Result<Vec<_>, _>>()
                    .ok()?;
                (values.len() == 4).then_some(values)
            })
            .unwrap();
        similar_asserts::assert_eq!(
            [
                make_hash2(outer) as u64,
                phash(outer, 1_u64 << 32).unwrap(),
                internal_hash(outer),
                size_object(outer) as u64,
            ],
            expected.as_slice()
        );
    }
}

#[test]
fn gc_boxed_word_counts_cover_all_subtags() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut object = [0_u64; 32];
    let ordinary = [
        (0x00, 4), // tuple or collision tuple
        (0x08, 4), // positive bignum
        (0x0c, 4), // negative bignum
        (0x10, 4), // local ref
        (0x18, 4), // float
        (0x1c, 4), // record
        (0x20, 4), // heap bits
        (0x24, 4), // sub bits, including match/writable base flags
        (0x28, 4), // bin ref
        (0x30, 4), // external pid
        (0x34, 4), // external port
        (0x38, 4), // external ref
    ];
    for (tag, words) in ordinary {
        let header = ((words - 1) << 6) | tag;
        object[0] = header;
        object[1] = 3; // SubBits flags live in the base pointer, not the header.
        // SAFETY: all four synthetic words are initialized and in bounds.
        let actual = unsafe { boxed_object_words(Header::from_bits(header), object.as_ptr()) };
        similar_asserts::assert_eq!(actual, words as usize);
    }
    let header = Header::from_bits(0x14 | (7 << 16));
    object[0] = header.bits();
    // SAFETY: the synthetic fun header has seven in-bounds capture slots.
    similar_asserts::assert_eq!(unsafe { boxed_object_words(header, object.as_ptr()) }, 9);
    let header = Header::from_bits(0x12c);
    object[0] = header.bits();
    object[1] = 11;
    similar_asserts::assert_eq!(object[1], 11);
    // SAFETY: the synthetic flatmap declares eleven in-bounds values.
    // MAP_HEADER_FLATMAP is 0x12c (arity field 1); type 0 still reads the size word.
    similar_asserts::assert_eq!(unsafe { boxed_object_words(header, object.as_ptr()) }, 14);
    // erl_map.h MAKE_MAP_HEADER stores size arity 1 on heads and a full bitmap on array heads.
    for (bits, words) in [(0xa005_006c, 5), (0xffff_01ac, 18), (0xa005_01ec, 6)] {
        let header = Header::from_bits(bits);
        object[0] = header.bits();
        // SAFETY: the synthetic HAMT node declares at most eighteen words.
        let actual = unsafe { boxed_object_words(header, object.as_ptr()) };
        similar_asserts::assert_eq!(actual, words);
    }
}

#[test]
fn exact_equality_requires_matching_map_headers() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = VecHeap::new();
    let pairs = [
        (Term::small(1).unwrap(), Term::small(17).unwrap()),
        (Term::small(2).unwrap(), Term::small(19).unwrap()),
    ];
    let flat = TermBuilder::new(&mut heap)
        .flatmap_from_pairs(&pairs)
        .unwrap();
    let hamt = build_hamt_from_unique(&pairs, &mut heap);
    assert!(!flat.is_hashmap() && hamt.is_hashmap());
    // utils.c (eq, MAP_SUBTAG) compares the headers before examining entries.
    assert!(!exact_eq(flat, hamt));
    assert!(!exact_eq(hamt, flat));
    #[cfg(not(miri))]
    similar_asserts::assert_eq!(make_hash2(flat), make_hash2(hamt));
    let mut copied_heap = VecHeap::new();
    let copied = copy_term(hamt, &mut copied_heap);
    similar_asserts::assert_eq!(node_shapes(hamt), node_shapes(copied));
    similar_asserts::assert_eq!(to_owned(hamt).unwrap(), to_owned(copied).unwrap());
    similar_asserts::assert_eq!(size_object(hamt), copied_heap.used_words());
}

#[test]
#[cfg(not(miri))]
fn map_constructors_keep_the_otp_flatmap_limit() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let output = Command::new("timeout")
        .args([
            "30",
            "erl",
            "-noshell",
            "-eval",
            r#"Keys = lists:seq(1,32),
               Pairs = [{K,K} || K <- Keys],
               Flat = maps:from_list(Pairs),
               Large = maps:put(33,33,Flat),
               Shape = fun(M) ->
                   case catch erts_internal:map_to_tuple_keys(M) of
                       T when is_tuple(T), tuple_size(T) =:= map_size(M) -> flatmap;
                       _ -> hashmap
                   end
               end,
               lists:foreach(fun(M) -> io:format("~s~n",[Shape(M)]) end,
                   [Flat, Large, maps:from_list(Pairs ++ [{33,33}]),
                    maps:from_list(Pairs ++ [{1,33}]),
                    maps:from_keys(Keys ++ [1],33), maps:remove(33,Large)]),
               halt()."#,
        ])
        .output_polled()
        .expect("OTP 29.1.1 erl must be on PATH");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let small = |n| Term::small(n).unwrap();
    let mut keys: Vec<_> = (1..=32).map(small).collect();
    let mut pairs: Vec<_> = keys.iter().map(|&key| (key, key)).collect();
    let mut heap = VecHeap::new();
    let flat = arinsal_maps::from_list(&pairs, &mut heap);
    let large = arinsal_maps::put(flat, small(33), small(33), &mut heap).unwrap();
    pairs.push((small(33), small(33)));
    let from_list_large = arinsal_maps::from_list(&pairs, &mut heap);
    pairs[32] = (small(1), small(33));
    let from_list_duplicates = arinsal_maps::from_list(&pairs, &mut heap);
    keys.push(small(1));
    let from_keys_duplicates = arinsal_maps::from_keys(&keys, small(33), &mut heap);
    let removed = arinsal_maps::remove(large, small(33), &mut heap).unwrap();
    let maps = [
        flat,
        large,
        from_list_large,
        from_list_duplicates,
        from_keys_duplicates,
        removed,
    ];
    let actual = maps.map(|map| {
        if map.is_hashmap() {
            "hashmap"
        } else {
            "flatmap"
        }
    });
    let expected = String::from_utf8(output.stdout).unwrap();
    similar_asserts::assert_eq!(
        actual.as_slice(),
        expected.lines().collect::<Vec<_>>().as_slice()
    );
    assert!(exact_eq(large, from_list_large));
    assert!(exact_eq(flat, removed));
}

/// The yielding constructor, run with a tiny budget so it yields inside every loop and sort,
/// builds the same trie as the straight-line one (hash ties are resolved by key, so the sort
/// order cannot leak into the result).
#[test]
#[cfg(not(miri))]
fn yielding_builder_matches_straight_line_builder() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    use arinsal_term::{
        HashmapBuild, ProcessHeap, ProcessHeapHandle, hashmap_key_hash, hashmap_leaves_hashed,
    };
    for (case, n) in [33, 34, 100, 129, 700, 3_000].into_iter().enumerate() {
        for duplicates in [false, true] {
            let mut heap = VecHeap::new();
            let mut builder = TermBuilder::new(&mut heap);
            let entries: Vec<(Term, Term)> = (0..n)
                .map(|i| {
                    let k = if duplicates { i % (n / 2 + 1) } else { i };
                    (key(k + case, &mut builder), Term::small(i as i64).unwrap())
                })
                .collect();
            let mut expected_heap = VecHeap::new();
            let expected = {
                let keys: Vec<Term> = entries.iter().map(|e| e.0).collect();
                let values: Vec<Term> = entries.iter().map(|e| e.1).collect();
                arinsal_term::hashmap_from_ks_and_vs(&keys, &values, &mut expected_heap)
            };
            let hashed: Vec<(u64, Term, Term)> = entries
                .iter()
                .map(|&(k, v)| (hashmap_key_hash(k), k, v))
                .collect();
            let mut heap = ProcessHeap::new();
            let leaves = hashmap_leaves_hashed(&hashed, &mut ProcessHeapHandle(&mut heap));
            let mut build = HashmapBuild::new(leaves, &mut heap);
            let mut yields = 0;
            let actual = loop {
                let mut reds = 7;
                let mut random = || 1;
                if let Some(map) = build.step(&mut reds, &mut heap, &mut random) {
                    break map;
                }
                yields += 1;
            };
            assert!(yields > n / 20, "n={n} yielded {yields} times");
            similar_asserts::assert_eq!(node_shapes(expected), node_shapes(actual), "n={n}");
            assert!(exact_eq(expected, actual), "n={n} duplicates={duplicates}");
        }
    }
}

/// Hashes in every order that the builder tells apart.
#[cfg(not(miri))]
fn hash_shapes(n: usize) -> Vec<(String, Vec<u64>)> {
    let mut seed = n as u64;
    let mut next = || {
        // splitmix64
        seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    let random: Vec<u64> = (0..n).map(|_| next()).collect();
    let mut up = random.clone();
    up.sort_unstable();
    let down: Vec<u64> = up.iter().rev().copied().collect();
    let mut shapes = vec![
        ("random".to_owned(), random.clone()),
        ("all equal".into(), vec![random[0]; n]),
        ("two hashes".into(), (0..n).map(|i| random[i % 2]).collect()),
        // Buckets of 16, 17, 64 and 65 records with one hash.
        (
            "large buckets".into(),
            (0..n)
                .map(|i| match i % 200 {
                    0..16 => random[0],
                    16..33 => random[1],
                    33..97 => random[2],
                    97..162 => random[3],
                    _ => random[i],
                })
                .collect(),
        ),
        // One record leaves the others at each bit: as many steps of dividing as there can be.
        (
            "a chain".into(),
            (0..n)
                .map(|i| (u64::MAX << (i % 64)) ^ (random[i] >> 63))
                .collect(),
        ),
        // A few hashes in the whole list, or in one large bucket of it.
        (
            "five hashes and rare ones".into(),
            (0..n)
                .map(|i| random[if i % 50 == 49 { i } else { i % 5 }])
                .collect(),
        ),
        (
            "five hashes in a bucket".into(),
            (0..n)
                .map(|i| {
                    if i % 2 == 1 {
                        random[i]
                    } else {
                        i as u64 % 10 / 2
                    }
                })
                .collect(),
        ),
        // Many hashes that look like a few, since their last bits are the same.
        (
            "the last bits are the same".into(),
            random.iter().map(|hx| hx >> 7 << 7).collect(),
        ),
        ("in map order".into(), up.clone()),
        ("in reverse map order".into(), down.clone()),
    ];
    for bits in [4, 5, 11, 16, 40, 60, 63] {
        let keep = u64::MAX >> bits;
        shapes.push((
            format!("the first {bits} bits are the same"),
            random.iter().map(|hx| hx & keep).collect(),
        ));
        shapes.push((
            format!("all but one agree in the first {bits} bits"),
            random
                .iter()
                .enumerate()
                .map(|(i, hx)| if i == n / 3 { *hx } else { hx & keep })
                .collect(),
        ));
    }
    let places: Vec<usize> = if n <= 70 {
        (0..n).collect()
    } else if n < 5_000 {
        vec![0, 1, 7, 8, 9, n / 2, n - 9, n - 8, n - 2, n - 1]
    } else {
        vec![n / 2, n - 1]
    };
    for at in places {
        for (order, sorted) in [("up", &up), ("down", &down)] {
            let mut moved = sorted.clone();
            let one = moved.remove(at);
            moved.insert((at + n / 2) % n, one);
            shapes.push((format!("{order}, {at} moved"), moved));
            let mut twice = sorted.clone();
            twice[at] = twice[(at + 1) % n];
            shapes.push((format!("{order}, {at} twice"), twice));
        }
    }
    shapes
}

/// The builder puts records of every order into the tree that erts builds: the pairs have
/// ascending hashes, the last of equal keys wins, and it does not matter where the call yields.
#[test]
#[cfg(not(miri))]
fn records_of_every_order_build_the_tree_of_their_hashes() {
    use arinsal_term::{HashmapBuild, ProcessHeap, ProcessHeapHandle, hashmap_leaves_hashed};
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let sizes = [
        2, 3, 8, 15, 16, 17, 33, 34, 40, 63, 64, 65, 129, 700, 4_097, 65_536, 65_537,
    ];
    let small = |i: usize| Term::small(i as i64).unwrap();
    for n in sizes {
        for (shape, hashes) in hash_shapes(n) {
            for duplicates in [false, true] {
                // Equal keys have equal hashes; the value tells the position.
                let entries: Vec<(u64, Term, Term)> = (0..n)
                    .map(|i| {
                        let of = if duplicates { i / 3 * 3 } else { i };
                        (hashes[of], small(of), small(i))
                    })
                    .collect();
                let mut last: std::collections::BTreeMap<(u64, i64), i64> = Default::default();
                for (hx, key, value) in &entries {
                    let at = (*hx, key.as_small().unwrap());
                    last.insert(at, value.as_small().unwrap());
                }
                let oracle: Vec<(i64, i64)> = last.iter().map(|((_, k), v)| (*k, *v)).collect();
                let name = format!("{n} records, {shape}, duplicates {duplicates}");

                let mut heap = VecHeap::new();
                let mut leaves = hashmap_leaves_hashed(&entries, &mut heap);
                let map = arinsal_term::hashmap_from_unsorted_array(&mut leaves, false, &mut heap)
                    .unwrap();
                assert_oracle(map, &oracle, &name);
                let shapes = node_shapes(map);

                let mut leaves = hashmap_leaves_hashed(&entries, &mut heap);
                let rejected =
                    arinsal_term::hashmap_from_unsorted_array(&mut leaves, true, &mut heap);
                assert_eq!(rejected.is_none(), oracle.len() < n, "{name}");

                let budgets: &[i64] = if n < 1_000 {
                    &[1, 2, 9, 1_000]
                } else {
                    &[4_001]
                };
                for &budget in budgets {
                    let mut heap = ProcessHeap::new();
                    let leaves = hashmap_leaves_hashed(&entries, &mut ProcessHeapHandle(&mut heap));
                    let mut build = HashmapBuild::new(leaves, &mut heap);
                    let map = loop {
                        let mut reds = budget;
                        if let Some(map) = build.step(&mut reds, &mut heap, &mut || 1) {
                            break map;
                        }
                        assert!(reds <= 0, "{name}: yields with {reds} reductions left");
                    };
                    assert_oracle(map, &oracle, &name);
                    assert!(shapes == node_shapes(map), "{name}, budget {budget}");
                }
            }
        }
    }
}

/// The pairs in the order of the hash, and of the key where the hashes are equal: erl_map.c sorts
/// each run of equal hashes with `hxnodecmpkey` before it writes the collision node.
#[cfg(not(miri))]
fn assert_oracle(map: Term, oracle: &[(i64, i64)], name: &str) {
    let pairs: Vec<(i64, i64)> = arinsal_term::hashmap_pairs(map)
        .unwrap()
        .map(|(key, value)| (key.as_small().unwrap(), value.as_small().unwrap()))
        .collect();
    assert!(pairs == oracle, "{name}: {} pairs", pairs.len());
}
