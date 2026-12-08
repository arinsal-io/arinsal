//! Unit test of `arinsal_term` (`crates/term/src/ops.rs`): size_object against erts_debug:flat_size, on the runtime of the one VM image.

use arinsal_term::*;

#[test]
fn size_object_estack_growth_matches_erts() {
    use arinsal_term::{TermBuilder, VecHeap};
    use std::io::ErrorKind;

    let output = match arinsal_test_child::timeout()
        .args([
            "30",
            "erl",
            "+S",
            "1:1",
            "-noshell",
            "-eval",
            r#"Leaf = [{7}|{8}], lists:foreach(fun(N) ->
                io:format("~B~n", [erts_debug:flat_size(erlang:make_tuple(N, Leaf))])
            end, [0, 1, 17, 18, 257, 258]), halt()."#,
        ])
        .output()
    {
        Ok(output) => output,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            eprintln!("skipping: timeout unavailable");
            return;
        }
        Err(error) => panic!("could not run reference erl: {error}"),
    };
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut source = VecHeap::new();
    let mut builder = TermBuilder::new(&mut source);
    let head = builder.tuple(&[Term::small(7).unwrap()]).unwrap();
    let tail = builder.tuple(&[Term::small(8).unwrap()]).unwrap();
    let leaf = builder.cons(head, tail);

    let mut sizes = std::str::from_utf8(&output.stdout).unwrap().lines();
    for width in [0, 1, 17, 18, 257, 258] {
        let term = builder.tuple(&vec![leaf; width]).unwrap();
        let expected = sizes.next().unwrap().parse::<usize>().unwrap();
        similar_asserts::assert_eq!(size_object(term), expected, "tuple width {width}");

        let mut destination = VecHeap::new();
        let copy = arinsal_term::copy_term(term, &mut destination);
        assert!(exact_eq(term, copy), "tuple width {width}");
        similar_asserts::assert_eq!(destination.used_words(), expected, "tuple width {width}");
    }
    assert!(sizes.next().is_none());
}
