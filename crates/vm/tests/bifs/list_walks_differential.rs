//! `lists:keyfind/3`, `keymember/3`, `keysearch/3`, `member/2` and `--/2` against OTP 29.1.1 with
//! random lists: every kind of key, keys that are equal but not identical, elements that are no
//! tuples or too short, improper tails, positions without a tuple that long, and cells at even,
//! changing and random distances (docs/runtime/list-walks.md).

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::Term;
use similar_asserts::assert_eq;

const SOURCE: &str = include_str!("../fixtures/list_walks.erl");

#[test]
fn random_lists_match_otp() {
    let reference = RefErl::start().expect("OTP 29 reference");
    let beam = reference.compile_named("list_walks", SOURCE, &[]).unwrap();
    reference.load("list_walks", &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let mut check = |function: &str, args: &[i64]| {
        let owned: Vec<_> = args.iter().map(|&arg| OwnedTerm::Int(arg)).collect();
        let expected = reference.call("list_walks", function, &owned);
        assert!(matches!(expected, CallResult::Ok(_)), "{expected:?}");
        let terms: Vec<_> = args.iter().map(|&arg| Term::small(arg).unwrap()).collect();
        let actual = vm
            .eval_scheduled("list_walks", function, &terms, 1)
            .unwrap();
        assert_eq!(expected, CallResult::Ok(actual.term));
    };
    for seed in 1..=8 {
        check("run", &[seed]);
    }
    check("traps", &[]);
    check("reductions", &[]);
}
