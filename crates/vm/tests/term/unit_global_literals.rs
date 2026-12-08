//! Unit tests of `arinsal_term` (`crates/term/src/global_literals.rs`), on the runtime of the one VM image.

use arinsal_term::global_atoms;
use arinsal_term::*;

#[test]
fn slots_live_in_the_literal_range_and_atom_names_point_into_it() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let empty = global_empty_tuple();
    assert!(arinsal_term::is_literal_address(
        (empty.word() & !7) as usize
    ));
    let (start, end) = global_literal_iterate_area(None).unwrap();
    assert!(start < end);
    let name = global_atoms().intern("global_literals_probe_atom").unwrap();
    let bin = global_atoms().utf8_literal(name).unwrap();
    let bytes = arinsal_term::raw::BinRef::try_from(bin)
        .unwrap()
        .bytes()
        .unwrap();
    assert!(arinsal_term::is_literal_address(bytes.as_ptr() as usize));
    assert_eq!(bytes, b"global_literals_probe_atom");
}
