//! A scan keeps the pseudo process and the run heap of its program for all rows: programs of more
//! than 128 words that build terms in their guards, over many rows, compared with erl 29.1.1.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::Term;

const MODULE: &str = "ets_program_scans";

fn compare(function: &str, args: &[i64]) {
    let reference = RefErl::start().expect("OTP 29 reference runtime");
    let beam = reference
        .compile_named(MODULE, include_str!("ets_program_scans.erl"), &[])
        .unwrap();
    reference.load(MODULE, &beam).unwrap();
    let ints: Vec<OwnedTerm> = args.iter().copied().map(OwnedTerm::Int).collect();
    let expected = reference.call(MODULE, function, &ints);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let args: Vec<Term> = args.iter().copied().map(Term::make_small).collect();
    let actual = vm.eval_scheduled(MODULE, function, &args, 2).unwrap().term;
    let actual = CallResult::Ok(actual);
    assert!(
        matches!(expected, CallResult::Ok(_)) && expected == actual,
        "erl: {expected:?}\nArinsal: {actual:?}"
    );
}

#[test]
fn large_programs_scan_many_rows_like_otp_29() {
    compare("run", &[]);
}

#[test]
fn a_scan_frees_what_a_row_and_a_clause_built() {
    compare("memory", &[]);
}

#[test]
fn trace_patterns_run_between_scans_like_otp_29() {
    compare("traced", &[40, 200]);
}
