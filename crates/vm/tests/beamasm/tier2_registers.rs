//! Beyond erts: every choice of equal and different registers for the instructions that write more
//! than one register or one they also read, in the baseline and in a region. erts writes the
//! registers in the order of the operations: of `X rem Y, X div Y` into one register the quotient
//! stays. `erlc` gives two results of one instruction the same register when only the last is used.

use arinsal_difftest::{CallOptions, CallResult, RefErl, timeout_scale};
use arinsal_etf::OwnedTerm;

const GENERATOR: &str = include_str!("../fixtures/tier2/tier2_registers.erl");

fn names(functions: &OwnedTerm) -> Vec<String> {
    match functions {
        OwnedTerm::Nil => Vec::new(),
        OwnedTerm::List { elems, .. } => elems
            .iter()
            .map(|name| match name {
                OwnedTerm::Atom(name) => name.to_string(),
                other => panic!("function name {other}"),
            })
            .collect(),
        other => panic!("function names {other}"),
    }
}

/// Runs the functions of `same_<group>` before and after their regions are installed.
fn matches_erl(group: &str, functions: usize) {
    let erl = RefErl::start().expect("OTP 29 reference");
    let beam = erl
        .compile_named("tier2_registers", GENERATOR, &[])
        .unwrap();
    erl.load("tier2_registers", &beam).unwrap();
    // The validator runs on every function: a loaded machine needs longer than the usual limit.
    let limit = CallOptions {
        timeout_ms: Some(120_000 * timeout_scale()),
        ..CallOptions::default()
    };
    let made = erl
        .call_opts(
            "tier2_registers",
            "module",
            &[OwnedTerm::atom(group)],
            &limit,
        )
        .result;
    let CallResult::Ok(OwnedTerm::Tuple(ref made)) = made else {
        panic!("module({group}): {made:?}");
    };
    let [OwnedTerm::Binary(assembly), all, regions] = &made[..] else {
        panic!("tier2_registers:module({group})");
    };
    let (all, regions) = (names(all), names(regions));
    assert_eq!(all.len(), functions, "functions of same_{group}");
    let module = format!("same_{group}");
    let call = format!("{module}, [{}]", all.join(","));
    let installed: Vec<String> = regions
        .iter()
        .map(|function| format!("{module}:{function}/2"))
        .collect();
    crate::tier2_erl::Tier2Diff {
        sources: &[
            (&module, std::str::from_utf8(assembly).expect("assembly")),
            ("tier2_registers", GENERATOR),
        ],
        flags: &[],
        hot: &format!("tier2_registers:cold({call})"),
        expr: &format!("{{persistent_term:get({module}), tier2_registers:run({call})}}"),
    }
    .assert_matches_erl(&installed.iter().map(String::as_str).collect::<Vec<_>>());
}

#[test]
fn list_cells() {
    matches_erl("lists", 144);
}

#[test]
fn tuple_elements() {
    matches_erl("tuples", 416);
}

#[test]
fn moves_and_swaps() {
    matches_erl("moves", 912);
}

#[test]
fn building_cells() {
    matches_erl("cons", 512);
}

#[test]
fn quotient_and_remainder() {
    matches_erl("divrem", 1408);
}

#[test]
fn arithmetic() {
    matches_erl("arith", 800);
}

#[test]
fn map_elements() {
    matches_erl("maps", 672);
}

#[test]
fn record_updates() {
    matches_erl("update_record", 512);
}

#[test]
fn binary_segments() {
    matches_erl("binaries", 936);
}
