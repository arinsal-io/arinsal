//! Unit test of `arinsal_term::cmp_compound` (utils.c `erts_cmp_compound`) on hashmaps against
//! `erl`, on the runtime of the one VM image.

use arinsal_term::{Term, TermBuilder, VecHeap, cmp_compound, exact_eq};
use arinsal_test_child::CommandExt;
use std::cmp::Ordering;
use std::process::Command;

#[test]
fn minimum_size_mixed_hamt_matches_erl() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let expression = r#"F=fun(I)->case I rem 6 of 0->I+100000; 1->I+0.5; 2->{I}; 3->[I]; 4->binary:copy(<<I:32>>); 5->-I-1 end end, P=[{F((I*37+4*977) rem 5000),I*3-4}||I<-lists:seq(0,30)], M=maps:from_list([{1,17},{1.0,19}]++P), M2=maps:put(1.0,4,M), M3=maps:remove(1.0,maps:put(2.0,4,M)), C=fun(A,B)->if A<B->0; A>B->2; true->1 end end, io:format("~B ~B~n",[C(M,M2),C(M,M3)]),halt()."#;
    let output = Command::new("erl")
        .args(["-noshell", "-eval", expression])
        .output_polled()
        .expect("erl is installed for the differential trace");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    similar_asserts::assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "2 0");

    let mut heap = VecHeap::new();
    let mut builder = TermBuilder::new(&mut heap);
    let float_one = builder.float(1.0);
    let mut pairs = vec![
        (Term::small(1).unwrap(), Term::small(17).unwrap()),
        (float_one, Term::small(19).unwrap()),
    ];
    for index in 0..31 {
        let key_index = (index * 37 + 4 * 977) % 5000;
        let n = key_index as i64;
        let key = match key_index % 6 {
            0 => Term::small(n + 100_000).unwrap(),
            1 => builder.float(n as f64 + 0.5),
            2 => builder.tuple(&[Term::small(n).unwrap()]).unwrap(),
            3 => builder.list_from_iter([Term::small(n).unwrap()]),
            4 => builder.binary(&(key_index as u32).to_be_bytes()),
            _ => Term::small(-n - 1).unwrap(),
        };
        pairs.push((key, Term::small(index as i64 * 3 - 4).unwrap()));
    }
    let map = builder.flatmap_from_pairs(&pairs).unwrap();
    let mut value_pairs = pairs.clone();
    value_pairs.push((float_one, Term::small(4).unwrap()));
    let changed_value = builder.flatmap_from_pairs(&value_pairs).unwrap();
    let mut key_pairs = pairs
        .into_iter()
        .filter(|(key, _)| !exact_eq(*key, float_one))
        .collect::<Vec<_>>();
    key_pairs.push((builder.float(2.0), Term::small(4).unwrap()));
    let changed_key = builder.flatmap_from_pairs(&key_pairs).unwrap();
    assert!(map.is_hashmap() && changed_value.is_hashmap() && changed_key.is_hashmap());

    for (right, expected) in [
        (changed_value, Ordering::Greater),
        (changed_key, Ordering::Less),
    ] {
        similar_asserts::assert_eq!(cmp_compound(map, right, false, false).cmp(&0), expected);
    }
}
