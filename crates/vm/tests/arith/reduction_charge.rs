use arinsal_term::{ProcessHeap, Term};
use similar_asserts::assert_eq;

#[test]
fn arith_red_max_bignum_division_uses_the_context_cap() {
    super::common::init_test_runtime();
    let value = vec![u64::MAX; 65_535];
    let mut heap = ProcessHeap::new();
    let left = arinsal_arith::big::from_digits(&value, false, &mut heap).unwrap();
    let right = Term::small(7).unwrap();
    assert_eq!(left.bignum_digit_count(), Some(65_535));
    heap.abi.fcalls = 4_000;
    arinsal_arith::integer_div_rem(left, right, &mut heap).unwrap();
    assert_eq!(heap.abi.fcalls, 0);
}
