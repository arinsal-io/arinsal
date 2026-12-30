//! Nothing of the `Type` chunk is a fact of the IR. All it does is to put a test before an
//! operation whose result the baseline takes from a claim: where the claim is wrong, the region
//! leaves for the baseline.

use super::{Coverage, Path, compare_module, compile, files, replay, with_stack};
use crate::build::ModuleIndex;
use arinsal_beamasm::common::types::{ArgType, type_id};
use arinsal_opt_ir::{ExitReason, FunctionIr, IrOp, Terminator};
use std::fmt::Write as _;

/// A function built from the module's image: its values with their types, the facts of its blocks,
/// its operations and terminators; and the number of its tests of a claim, by reason.
struct Built {
    text: String,
    signs: usize,
    claims: usize,
}

fn describe(ir: &FunctionIr) -> Built {
    let mut text = format!("{:?}\n", ir.values);
    let (mut signs, mut claims) = (0, 0);
    let mut count = |reason: &ExitReason| match reason {
        ExitReason::ClaimedSign => signs += 1,
        ExitReason::WrongClaim => claims += 1,
        _ => {}
    };
    for b in &ir.blocks {
        writeln!(text, "{b:?}").expect("string");
        for inst in &b.insts {
            if let IrOp::Guard { reason, .. } = &inst.op {
                count(reason);
            }
        }
        if let Terminator::ExitToBaseline { reason, .. } = &b.term {
            count(reason);
        }
    }
    Built {
        text,
        signs,
        claims,
    }
}

fn built(replayed: &crate::image::ReplayedModule) -> Vec<Built> {
    let index = ModuleIndex::new(&replayed.image);
    (0..replayed.image.functions.len())
        .filter_map(|f| index.build_function(&replayed.image, f).ok())
        .map(|ir| describe(&ir))
        .collect()
}

fn typed(union_bits: u16, min: Option<i64>, max: Option<i64>) -> ArgType {
    ArgType {
        union_bits,
        min,
        max,
        unit: 1,
    }
}

/// An integer with ranges that miss the values, every other type, unions, a unit.
fn false_types() -> Vec<ArgType> {
    let bits = |unit| ArgType {
        unit,
        ..typed(type_id::BITSTRING, None, None)
    };
    vec![
        typed(type_id::INTEGER, None, Some(-1_000_000)),
        typed(type_id::INTEGER, Some(-1_000_001), Some(-1_000_000)),
        typed(type_id::INTEGER, Some(-5), Some(-5)),
        typed(type_id::INTEGER, Some(0), None),
        typed(type_id::INTEGER, Some(5), Some(5)),
        typed(type_id::ATOM, None, None),
        typed(type_id::TUPLE, None, None),
        typed(type_id::CONS, None, None),
        typed(type_id::MAP, None, None),
        typed(type_id::FLOAT, None, None),
        typed(type_id::FUN, None, None),
        typed(type_id::PID, None, None),
        typed(type_id::ATOM | type_id::TUPLE, None, None),
        typed(type_id::CONS | type_id::INTEGER, None, None),
        bits(8),
        bits(256),
    ]
}

/// Every module of `tests/fixtures/ir_exec` has the same IR whatever type its registers have, in
/// each function without a test of a claim. No type gives none.
#[test]
fn the_type_chunk_gives_no_fact() {
    with_stack(|| {
        let mut falsified = 0;
        let (mut same, mut signs, mut claims) = (0, 0, 0);
        for (name, beam) in beams("false_ranges_beams") {
            let (mut replayed, _area, _strings) = replay(&beam);
            let types = replayed.image.types.len();
            // Entry 0 is the one of an operand without a type.
            let mut with = |ty: ArgType| {
                replayed.image.types[1..].fill(ty);
                falsified += types - 1;
                built(&replayed)
            };
            let untyped = with(ArgType::ANY);
            assert!(
                untyped.iter().all(|f| f.signs + f.claims == 0),
                "{name}: a test of what nobody claims"
            );
            for ty in false_types() {
                let functions = with(ty);
                assert_eq!(functions.len(), untyped.len(), "{name} with {ty:?}");
                for (typed, untyped) in functions.iter().zip(&untyped) {
                    signs += typed.signs;
                    claims += typed.claims;
                    if typed.signs + typed.claims == 0 {
                        same += 1;
                        similar_asserts::assert_eq!(
                            untyped: untyped.text,
                            falsified: typed.text,
                            "{name} with {ty:?}"
                        );
                    }
                }
            }
        }
        println!("{falsified} types, {same} functions the same, {signs} signs, {claims} claims");
        assert!(falsified > 1000, "only {falsified} types falsified");
        assert!(same > 1000, "only {same} functions without a test");
        assert!(signs > 0, "no `rem` or `div` by a power of two");
        assert!(claims > 100, "only {claims} tests of a claim");
    });
}

/// The same modules compute what they compute without types, at every stage and with every exit.
#[test]
fn a_false_claim_changes_no_result() {
    with_stack(|| {
        let mut seen = Coverage::default();
        for (name, beam) in beams("false_claims_beams") {
            for ty in false_types() {
                if let Err(e) = compare_module(&beam, Some(ty), 10, 1, &mut seen) {
                    panic!("{name} with {ty:?}: {e}");
                }
            }
        }
        println!("runs {:?}, exits {}", seen.runs, seen.exits);
        for pass in ["facts", "region"] {
            assert!(
                seen.runs.get(pass).is_some_and(|&runs| runs >= 1000),
                "{pass} is not covered"
            );
        }
    });
}

fn beams(out: &str) -> Vec<(String, Vec<u8>)> {
    let sources = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ir_exec");
    let test = std::env::current_exe().expect("test binary");
    let out = test.with_file_name(out);
    std::fs::create_dir_all(&out).expect("output directory");
    assert!(!files(&sources, "erl").is_empty());
    compile(&sources, &out)
}
