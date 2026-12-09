use arinsal_maps::cmp_flatmap_keys;
use arinsal_term::TermBuilder;
use arinsal_term::{Term, atoms, cmp_exact};
use arinsal_test_child::CommandExt;
use std::process::Command;

#[test]
fn small_sorts_before_atom_like_erts_term_order() {
    let negative = Term::small(-7).unwrap();
    let zero = Term::small(0).unwrap();
    let small = Term::small(7).unwrap();
    let atom = Term::atom(arinsal_term::atoms::OK);
    assert!(cmp_flatmap_keys(negative, zero) < 0);
    assert!(cmp_flatmap_keys(negative, small) < 0);
    assert!(cmp_flatmap_keys(small, atom) < 0);
    assert!(cmp_flatmap_keys(atom, small) > 0);
    assert!(cmp_flatmap_keys(small, Term::small(9).unwrap()) < 0);
    assert!(cmp_flatmap_keys(atom, Term::NIL) < 0);
}

#[test]
fn nested_map_keys_use_exact_iterative_order() {
    let mut heap = arinsal_term::VecHeap::new();
    let mut builder = TermBuilder::new(&mut heap);
    let key = Term::atom(atoms::OK);
    let integer_map = builder
        .flatmap_from_pairs(&[(key, Term::small(1).unwrap())])
        .unwrap();
    let float = builder.float(1.0);
    let float_map = builder.flatmap_from_pairs(&[(key, float)]).unwrap();

    let output = match Command::new("erl")
        .args([
            "-noshell",
            "-eval",
            "A=#{ok=>1}, B=#{ok=>1.0}, io:format(\"~B~n\", [erts_internal:cmp_term(A,B)]), halt().",
        ])
        .output_polled()
    {
        Ok(output) => output,
        Err(_) => {
            eprintln!("skipping: erl unavailable");
            return;
        }
    };
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected = String::from_utf8(output.stdout).unwrap();
    similar_asserts::assert_eq!(expected.trim(), "-1");
    assert!(cmp_exact(integer_map, float_map) < 0);
    assert!(cmp_flatmap_keys(integer_map, float_map) < 0);

    let integer_tuple = builder.tuple(&[integer_map]).unwrap();
    let float_tuple = builder.tuple(&[float_map]).unwrap();
    let integer_list = builder.list_from_iter([integer_tuple]);
    let float_list = builder.list_from_iter([float_tuple]);
    assert!(cmp_flatmap_keys(integer_tuple, float_tuple) < 0);
    assert!(cmp_flatmap_keys(integer_list, float_list) < 0);
}
