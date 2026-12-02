use arinsal_arith::mul;
use arinsal_difftest::RefErl;
use arinsal_etf::OwnedTerm;
use arinsal_term::{Term, VecHeap, from_owned, to_owned};
use arinsal_term_test_symbols as _;
mod common;
use common::{
    add_shifted, from_signed_i128, int_string, owned_integer, radix_string, words_add, words_pow2,
    words_sub,
};

#[test]
fn bignum_multiplication_matches_otp_across_dispatch_paths() {
    arinsal_difftest::start_test_allocators();
    let Ok(reference) = RefErl::shared() else {
        eprintln!("Skipping bignum multiplication differential: erl is unavailable");
        return;
    };

    for bits in [200_usize, 959, 1_023, 1_087, 4_095] {
        let value = words_sub(&words_pow2(bits), &[1]);
        for value in [owned_integer(false, &value), owned_integer(true, &value)] {
            let expression = format!("{} * {}", int_string(&value), int_string(&value));
            let expected = reference.eval(&expression).unwrap();
            let mut heap = VecHeap::new();
            let operand = from_owned(&value, &mut heap).unwrap();
            let actual = mul(operand, operand, &mut heap).unwrap();
            assert_same_integer(actual, expected, &expression);
        }
    }

    for (left, right) in [
        ((1_i64 << 58) - 1, 2),
        (1_i64 << 58, 2),
        (-(1_i64 << 58), 2),
        (-(1_i64 << 58), -2),
    ] {
        let expression = format!("{left} * {right}");
        let expected = reference.eval(&expression).unwrap();
        let mut heap = VecHeap::new();
        let left = Term::small(left).unwrap();
        let right = Term::small(right).unwrap();
        let actual = mul(left, right, &mut heap).unwrap();
        assert_same_integer(actual, expected, &expression);
    }

    let one_digit_left = owned_integer(false, &add_shifted(&[17], 1, 60));
    let one_digit_right = owned_integer(false, &words_sub(&words_pow2(63), &[5]));
    let expression = format!(
        "{} * {}",
        radix_string(&one_digit_left, 10),
        int_string(&one_digit_right)
    );
    let expected = reference.eval(&expression).unwrap();
    let mut heap = VecHeap::new();
    let left = from_owned(&one_digit_left, &mut heap).unwrap();
    let right = from_owned(&one_digit_right, &mut heap).unwrap();
    let actual = mul(left, right, &mut heap).unwrap();
    assert_same_integer(actual, expected, &expression);

    let schoolbook_left = owned_integer(false, &words_sub(&words_pow2(200), &[1]));
    let schoolbook_right = owned_integer(false, &words_add(&words_pow2(128), &[0xdead_beef]));
    let expression = format!(
        "{} * {}",
        int_string(&schoolbook_left),
        int_string(&schoolbook_right)
    );
    let expected = reference.eval(&expression).unwrap();
    let mut heap = VecHeap::new();
    let left = from_owned(&schoolbook_left, &mut heap).unwrap();
    let right = from_owned(&schoolbook_right, &mut heap).unwrap();
    let actual = mul(left, right, &mut heap).unwrap();
    assert_same_integer(actual, expected, &expression);

    let value = owned_integer(false, &words_sub(&words_pow2(1_023), &[1]));
    let other_words = words_add(&words_pow2(1_022), &[0xdead_beef]);
    let other = owned_integer(false, &other_words);
    let expression = format!("{} * (-{})", int_string(&value), int_string(&other));
    let expected = reference.eval(&expression).unwrap();
    let mut heap = VecHeap::new();
    let left = from_owned(&value, &mut heap).unwrap();
    let right = from_owned(&owned_integer(true, &other_words), &mut heap).unwrap();
    let actual = mul(left, right, &mut heap).unwrap();
    assert_same_integer(actual, expected, &expression);

    let large = owned_integer(false, &words_add(&words_pow2(200), &[17]));
    let large_text = int_string(&large);
    for small in [-3, -1, 0, 1, 2] {
        let expression = format!("{large_text} * {small}");
        let expected = reference.eval(&expression).unwrap();
        let mut heap = VecHeap::new();
        let big = from_owned(&large, &mut heap).unwrap();
        let small = Term::small(small).unwrap();
        let actual = mul(big, small, &mut heap).unwrap();
        assert_same_integer(actual, expected, &expression);
    }

    for (left, right) in [(1, 1), (0, i64::MIN), (i64::MIN, -1), (i64::MAX, i64::MAX)] {
        let expression = format!("{left} * {right}");
        let expected = reference.eval(&expression).unwrap();
        let mut heap = VecHeap::new();
        let left = from_owned(&from_signed_i128(i128::from(left)), &mut heap).unwrap();
        let right = from_owned(&from_signed_i128(i128::from(right)), &mut heap).unwrap();
        let actual = mul(left, right, &mut heap).unwrap();
        assert_same_integer(actual, expected, &expression);
    }
}

fn assert_same_integer(actual: Term, expected: OwnedTerm, expression: &str) {
    similar_asserts::assert_eq!(
        int_string(&to_owned(actual).unwrap()),
        int_string(&expected),
        "{expression}"
    );
}
