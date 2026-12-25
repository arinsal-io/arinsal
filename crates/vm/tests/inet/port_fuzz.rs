//! Random operations on sockets and ports for fixed seeds, against OTP 29.1.1 and against the rules
//! of the generator (tools/port_fuzz/port_fuzz.erl; `tools/port_fuzz/run.sh` is the long run).

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::Term;
use similar_asserts::assert_eq;

/// `[{Seed, Result}]` of both nodes is the same, and no rule was broken.
fn compare(from: i64, to: i64) {
    let reference = RefErl::start().expect("start OTP reference");
    let source = include_str!("../../../../tools/port_fuzz/port_fuzz.erl");
    let beam = reference
        .compile_named("port_fuzz", source, &[])
        .expect("compile the generator");
    reference.load("port_fuzz", &beam).expect("load");
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &beam);
    // Both run at the same time; a reference call has a time limit, so the result is fetched.
    let args = [OwnedTerm::Int(from), OwnedTerm::Int(to)];
    let started = reference.call("port_fuzz", "start_seeds", &args);
    assert_eq!(started, CallResult::Ok(OwnedTerm::atom("ok")));
    let args = [from, to].map(|n| Term::small(n).expect("a small seed"));
    let actual = vm
        .eval_scheduled("port_fuzz", "seeds", &args, 4)
        .expect("run the generator")
        .term;
    let expected = loop {
        match reference.call("port_fuzz", "fetch", &[]) {
            CallResult::Ok(OwnedTerm::Tuple(ref result)) => break result[1].clone(),
            CallResult::Ok(_running) => {}
            other => panic!("OTP: {other:?}"),
        }
    };
    let (
        OwnedTerm::List {
            elems: expected, ..
        },
        OwnedTerm::List { elems: actual, .. },
    ) = (&expected, &actual)
    else {
        panic!("not lists: {expected:?}, {actual:?}")
    };
    assert_eq!(expected.len(), actual.len());
    for (expected, actual) in expected.iter().zip(actual) {
        // As text: one line shows where the results part.
        assert_eq!(format!("{expected}"), format!("{actual}"));
        let text = format!("{actual:?}");
        assert!(!text.contains("broken"), "a rule does not hold: {text}");
    }
}

macro_rules! seeds {
    ($($test:ident => $from:literal..=$to:literal,)*) => {$(
        #[test]
        fn $test() {
            compare($from, $to);
        }
    )*};
}

seeds! {
    seeds_1_to_40_give_what_erts_gives => 1..=40,
    seeds_41_to_80_give_what_erts_gives => 41..=80,
    seeds_81_to_120_give_what_erts_gives => 81..=120,
}
