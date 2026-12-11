//! Map word-width regressions checked against OTP 29.1.1.
// Port of erts/emulator/beam/erl_map.c and erl_utils.h, OTP-29.1.1.

use arinsal_maps::{cmp_flatmap_keys, new, put, remove, size};
use arinsal_term::{Term, VecHeap, atoms};
use similar_asserts::assert_eq;

#[test]
fn flatmap_atom_difference_uses_signed_index_order() {
    let earlier = Term::atom(atoms::TRUE);
    let later = Term::atom(atoms::OK);
    // OTP 29.1.1 maps:to_list(#{true => 1, ok => 2}) returns [{true,1},{ok,2}].
    assert!(cmp_flatmap_keys(earlier, later) < 0);
    assert!(cmp_flatmap_keys(later, earlier) > 0);
    assert_eq!(cmp_flatmap_keys(earlier, earlier), 0);
}

#[test]
fn map_size_after_hamt_path_rebuild_and_flattening() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = VecHeap::new();
    let mut map = new(&mut heap);
    for i in 1..=34 {
        let key = Term::make_small(i);
        map = put(map, key, key, &mut heap).unwrap();
    }
    assert!(map.is_hashmap());
    assert_eq!(size(map), Ok(34));

    map = remove(map, Term::make_small(34), &mut heap).unwrap();
    assert!(map.is_hashmap());
    assert_eq!(size(map), Ok(33));

    map = remove(map, Term::make_small(33), &mut heap).unwrap();
    assert!(!map.is_hashmap());
    assert_eq!(size(map), Ok(32));
}
