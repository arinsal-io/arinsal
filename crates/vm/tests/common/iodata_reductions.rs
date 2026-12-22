//! The reduction contract of the iodata BIFs (`docs/runtime/byte-list-building.md`) and of the
//! search for a needle of 2 to 32 bytes (`docs/runtime/binary-search.md`): a call costs at most
//! the reductions it costs in OTP and yields at most as often.

use arinsal_difftest::CallResult;
use arinsal_etf::OwnedTerm;

/// Whether a reduction case of this name makes such a call.
pub(crate) fn at_most_otp(case: &str) -> bool {
    const PREFIXES: [&str; 8] = [
        "iolist_size",
        "list_to_bitstring",
        "l2b",
        "l2bits",
        "i2b",
        "bin_l2b",
        "i2iov",
        "binary_match_multi",
    ];
    PREFIXES.iter().any(|prefix| case.starts_with(prefix))
}

/// Compare two results of a probe where every `{reds, N}` tuple is a reduction count: Arinsal's
/// may be lower, everything else is equal.
#[track_caller]
pub(crate) fn assert_at_most_otp(expected: CallResult, mut actual: OwnedTerm) {
    let CallResult::Ok(expected) = expected else {
        panic!("OTP failed: {expected:?}");
    };
    let mut higher = Vec::new();
    lower_counts_to(&expected, &mut actual, &mut higher);
    assert!(higher.is_empty(), "(OTP, Arinsal) reductions: {higher:?}");
    similar_asserts::assert_eq!(expected, actual);
}

fn lower_counts_to(expected: &OwnedTerm, actual: &mut OwnedTerm, higher: &mut Vec<(i64, i64)>) {
    match (expected, actual) {
        (OwnedTerm::Tuple(expected), OwnedTerm::Tuple(actual)) => {
            if let ([OwnedTerm::Atom(tag), OwnedTerm::Int(otp)], [_, OwnedTerm::Int(count)]) =
                (expected.as_slice(), actual.as_mut_slice())
                && tag == "reds"
            {
                if *count > *otp {
                    higher.push((*otp, *count));
                }
                *count = *otp;
                return;
            }
            for (expected, actual) in expected.iter().zip(actual) {
                lower_counts_to(expected, actual, higher);
            }
        }
        (
            OwnedTerm::List {
                elems: expected, ..
            },
            OwnedTerm::List { elems: actual, .. },
        ) => {
            for (expected, actual) in expected.iter().zip(actual) {
                lower_counts_to(expected, actual, higher);
            }
        }
        _ => {}
    }
}
