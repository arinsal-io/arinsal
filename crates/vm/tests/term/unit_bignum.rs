//! Unit test of `arinsal_term` (`crates/term/src/bignum.rs`), on the runtime of the one VM image.

use arinsal_term::raw::with_bignum_digits;
use arinsal_term::{TermBuilder, VecHeap};
use num_bigint::{BigInt, Sign};

/// `big_times(x, x)` squares through `I_sqr` (big.c: `x == y` in `I_mul_karatsuba`).
#[test]
fn square_matches_bigint_for_dense_and_sparse_digits() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let cases = [
        vec![u64::MAX],
        vec![u64::MAX; 2],
        vec![u64::MAX; 3],
        vec![u64::MAX; 4],
        vec![0, 0, 0, 0xff],
    ];
    for digits in cases {
        let bytes = digits
            .iter()
            .flat_map(|digit| digit.to_le_bytes())
            .collect::<Vec<_>>();
        let input = BigInt::from_bytes_le(Sign::Plus, &bytes);
        let expected = (input.clone() * input).to_u64_digits().1;
        let mut heap = VecHeap::new();
        let mut builder = TermBuilder::new(&mut heap);
        let x = builder.pos_bignum_from_digits(&digits).unwrap();
        let square = builder.bignum_times(x, x).unwrap();
        let output = with_bignum_digits(square, |digits, negative| {
            assert!(!negative);
            digits.to_vec()
        })
        .unwrap();
        similar_asserts::assert_eq!(output, expected);
    }
}
