use arinsal_arith::reduction_charge;
use arinsal_term::{Term, VecHeap};

#[test]
fn arith_red_max_bignum_division_uses_the_context_cap() {
    let value = vec![u64::MAX; 65_535];
    let mut heap = VecHeap::new();
    let left = arinsal_arith::big::from_digits(&value, false, &mut heap).unwrap();
    let right = Term::small(7).unwrap();
    assert_eq!(left.bignum_digit_count(), Some(65_535));
    assert_eq!(reduction_charge("div", &[left, right]), 4_000);
}
