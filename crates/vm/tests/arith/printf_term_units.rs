use super::common;
use arinsal_arith::printf_term::{erts_cbprintf_t, erts_printf_t};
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

/// A word that is no term prints as a pointer: `0x` and sixteen digits (`erts_printf_pointer`).
/// No Erlang program makes `erl` print one, so the text is taken from erl_printf_format.c.
#[test]
fn a_word_that_is_no_term_prints_as_a_pointer() {
    let catch = Term::catch(5);
    assert_eq!(catch.word(), 0x15b);
    assert_eq!(text(catch, -1), "<unknown:0x000000000000015b>");
}

/// Each piece goes to the writer as it is made, and its first error ends the print.
#[test]
fn a_print_stops_at_the_error_of_its_writer() {
    struct Room(Vec<u8>, usize);
    impl std::io::Write for Room {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.0.len() + bytes.len() > self.1 {
                return Err(std::io::Error::from_raw_os_error(28));
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    common::init_test_runtime();
    let mut heap = VecHeap::new();
    let mut builder = TermBuilder::new(&mut heap);
    // More entries than the frame of the printer holds.
    let mut nested = Term::small(7).unwrap();
    for n in 0..40 {
        nested = builder.tuple(&[Term::small(n).unwrap(), nested]);
    }
    let whole = text(nested, -1);
    for room in 0..=whole.len() {
        let mut out = Room(Vec::new(), room);
        let result = erts_cbprintf_t(&mut out, nested, -1);
        assert_eq!(result.is_ok(), room == whole.len());
        assert!(whole.as_bytes().starts_with(&out.0));
        assert!(out.0.len() + 2 >= room, "{room}: stopped early");
    }
}
