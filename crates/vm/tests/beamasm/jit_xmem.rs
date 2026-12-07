//! Differential test for X registers above the BeamAsm register cache (X6+).
//!
//! erts BeamAsm addresses every X register through `getXRef`, so no instruction falls back to
//! the interpreter because of its register index. The fixtures keep live values in X6..X19
//! across most op families (arithmetic, guards, comparisons, construction, matching, maps,
//! bit syntax, floats, BIFs, funs, records, errors, try/catch, receive) and compare the result
//! with the reference `erl`.

use arinsal_difftest::child::CommandExt as _;
use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::{EncodeOptions, OwnedTerm, decode, encode};
use similar_asserts::assert_eq;
use std::path::PathBuf;
use std::process::Command;

const ERLANG_SOURCE: &str = include_str!("../../../beamjit/tests/fixtures/jit_xmem.erl");

fn run_both(reference: &RefErl, module: &str, beam: &[u8]) {
    reference.load(module, beam).unwrap();
    let expected = reference.call(module, "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, beam).unwrap();
    let actual = vm.eval_scheduled(module, "run", &[], 2).unwrap();
    let canonical = decode(&encode(&actual.term, EncodeOptions::default())).unwrap();
    // Report the first differing case rather than the whole result list.
    if let (
        CallResult::Ok(OwnedTerm::List { elems: want, .. }),
        OwnedTerm::List { elems: got, .. },
    ) = (&expected, &canonical)
    {
        for (want, got) in want.iter().zip(got) {
            assert_eq!(want, got, "{module}:run/0 case differs from erl");
        }
    }
    assert_eq!(
        expected,
        CallResult::Ok(canonical),
        "{module}:run/0 differs from erl"
    );
}

#[test]
fn extended_x_registers_match_erl() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping jit_xmem differential test");
        return;
    };
    let beam = reference
        .compile_named("jit_xmem", ERLANG_SOURCE, &[])
        .unwrap();
    run_both(&reference, "jit_xmem", &beam);
}

/// Hand-written BEAM assembly for instructions the compiler never emits with X6+ operands
/// (receive markers, `raise`, `swap`, paired moves, `move_deallocate_return`, `call_fun2`).
#[test]
fn extended_x_registers_in_assembly_match_erl() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping jit_xmem_asm differential test");
        return;
    };
    run_both(&reference, "jit_xmem_asm", &compile_xmem("jit_xmem_asm.S"));
}

fn compile_xmem(file: &str) -> Vec<u8> {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("jit_xmem_asm-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../beamjit/tests/fixtures")
        .join(file);
    let output = Command::new("erlc")
        .arg("-o")
        .arg(&root)
        .arg(&source)
        .output_polled()
        .expect("erlc must be on PATH");
    assert!(
        output.status.success(),
        "erlc failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stem = file.rsplit_once('.').unwrap().0;
    let beam = std::fs::read(root.join(format!("{stem}.beam"))).unwrap();
    std::fs::remove_dir_all(root).unwrap();
    beam
}

/// Each family exercised by the differential tests must still address X6 or above: the
/// function whose loaded instructions (the listing the real load writes with `+JDdump true`)
/// include the family's instruction addresses X6 or above in its generic code.
#[test]
#[cfg(target_arch = "aarch64")]
fn extended_x_fixtures_cover_op_families() {
    use arinsal_beam::disasm::Operand;

    fn high_x(operand: &Operand) -> bool {
        match operand {
            Operand::X(index) => *index >= 6,
            Operand::List(items) => items.iter().any(high_x),
            Operand::TypedReg { reg, .. } => high_x(reg),
            _ => false,
        }
    }

    for (module, bytes, required) in [
        (
            "jit_xmem",
            compile_xmem("jit_xmem.erl"),
            &[
                "i_plus",
                "i_bxor",
                "put_tuple2",
                "put_list",
                "get_list",
                "i_get_tuple_element",
                "i_select_val_lins",
                "i_bs_create_bin",
                "update_record",
                "case_end",
                "load_two_xregs",
            ][..],
        ),
        (
            "jit_xmem_asm",
            compile_xmem("jit_xmem_asm.S"),
            &[
                "swap",
                "store_two_values",
                "i_call_fun2",
                "recv_marker_reserve",
                "recv_marker_bind",
                "recv_marker_use",
                "raise",
            ][..],
        ),
    ] {
        let listing =
            crate::listing::module_listing(&crate::listing::arinsal(), &[], module, &bytes)
                .unwrap();
        let loaded = crate::listing::listing_functions(&listing)
            .into_iter()
            .filter(|ops| ops.iter().any(|op| op.name == "i_func_info"))
            .collect::<Vec<_>>();
        let file = crate::common::read_beam(&crate::common::node(), &bytes);
        let mut generic: Vec<Vec<&arinsal_beam::Instr>> = Vec::new();
        for instr in &file.code {
            if instr.op.name() == "func_info" {
                generic.push(Vec::new());
            }
            if let Some(function) = generic.last_mut() {
                function.push(instr);
            }
        }
        assert_eq!(loaded.len(), generic.len(), "{module}: functions");
        for name in required {
            assert!(
                loaded.iter().zip(&generic).any(|(ops, instrs)| {
                    ops.iter().any(|op| op.name == *name)
                        && instrs.iter().any(|instr| instr.args.iter().any(high_x))
                }),
                "{module}: {name} does not use X6+"
            );
        }
    }
}
