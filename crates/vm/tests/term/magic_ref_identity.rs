//! A magic reference is equal to the ordinary one with its numbers, although it keeps them in
//! its binary and has an address where the other has a mark. Erlang code cannot have both, since
//! the external form of a live magic reference is decoded to the magic one.

use arinsal_term::raw::local_ref_with_ids;
use arinsal_term::{
    MagicBin, Term, TermBuilder, VecHeap, cmp, exact_eq, internal_hash, key_position,
};

struct Payload;
arinsal_term::magic_payload!(Payload => destroy_payload);

#[test]
fn a_magic_reference_is_identical_to_the_ordinary_one_with_its_numbers() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    // The second number of every magic reference has this bit.
    let second = 22 | 1 << 17;
    let numbers = [
        [11, second, 33],
        [12, second, 33],
        [11, second + 1, 33],
        [11, second, 34],
    ];
    let mut heap = VecHeap::new();
    let mut references: Vec<(Term, [u32; 3])> = Vec::new();
    for ids in numbers {
        let bin = MagicBin::with_trailing_and_refn(Payload, 0, 1, 0, ids);
        for _ in 0..2 {
            references.push((local_ref_with_ids(&mut heap, || ids).unwrap(), ids));
            let magic = TermBuilder::new(&mut heap).magic_ref(bin.clone());
            references.push((magic, ids));
        }
    }
    for &(a, a_numbers) in &references {
        for &(b, b_numbers) in &references {
            let equal = a_numbers == b_numbers;
            let what = format!("{a_numbers:?} {b_numbers:?}");
            assert_eq!(exact_eq(a, b), equal, "{what}");
            let position = key_position(&[Term::NIL, b], a);
            assert_eq!(position, equal.then_some(1), "key {what}");
            assert_eq!(cmp(a, b) == 0, equal, "order {what}");
            assert!(
                !equal || internal_hash(a) == internal_hash(b),
                "hash {what}"
            );
        }
    }
}
