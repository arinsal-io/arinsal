use super::common;
use arinsal_arith::printf_term::erts_printf_t;
use arinsal_term::{Term, TermBuilder, VecHeap, global_atoms};

fn text(term: Term, precision: i32) -> String {
    let mut out = Vec::new();
    erts_printf_t(&mut out, term, precision);
    String::from_utf8_lossy(&out).into_owned()
}

#[test]
fn budget_ends_output_with_ellipsis() {
    let mut heap = VecHeap::new();
    let mut builder = TermBuilder::new(&mut heap);
    let list = builder.list_from_iter((1..=10).map(|n| Term::small(n).unwrap()));
    assert_eq!(text(list, i32::MAX), "[1,2,3,4,5,6,7,8,9,10]");
    assert_eq!(text(list, 4), "[1,2,3,... ");
}

#[test]
fn atoms_are_quoted_like_erts() {
    common::init_test_runtime();
    let table = global_atoms();
    let plain = Term::atom(table.intern("hello_World1").unwrap());
    let quoted = Term::atom(table.intern("Hello world").unwrap());
    assert_eq!(text(plain, -1), "hello_World1");
    assert_eq!(text(quoted, -1), "'Hello world'");
}
