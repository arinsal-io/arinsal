//! Corpus test of `arinsal_tier2::codegen` arithmetic: every function of OTP 29.1.1 `stdlib`,
//! `kernel` and `compiler` whose IR builds lowers to native code with small-integer
//! arithmetic, typed speculation and overflow exits, and is placed in region memory, without a
//! codegen error.

use arinsal_beamasm::tier2_exit::Tier2EntryTargets;
mod common;
use arinsal_term::Term;
use arinsal_test_child::CommandExt as _;
use arinsal_tier2::build::ModuleIndex;
use arinsal_tier2::codegen::emit_ir_into_assembler;
use arinsal_tier2_rt::Speculation;
use similar_asserts::assert_eq;
use std::collections::HashMap;
use std::path::PathBuf;

fn test_jit() -> &'static arinsal_beamjit::BeamJit {
    arinsal_vm::nif_test_support::erl_init_test_runtime();
    arinsal_vm::erts_bga()
}

fn dummy_targets() -> Tier2EntryTargets {
    Tier2EntryTargets {
        code_info: 0x1000_0000,
        baseline_entry: 0x1000_0028,
        baseline_test_yield: Some(0x1000_0030),
        baseline_body: 0x1000_0048,
    }
}

/// Installed values for every literal, import and lambda of a module: region placement
/// patches each site the lowering emitted, and no region of this test runs.
struct Placeholders {
    literals: HashMap<i64, u64>,
    imports: Vec<usize>,
    lambdas: Vec<usize>,
}

impl Placeholders {
    fn of(beam: &arinsal_beam::BeamFile) -> Self {
        let statics = beam.static_literals.entries().len() as i64;
        let dynamics = beam.dynamic_literals.entries().len() as i64;
        Self {
            literals: (0..statics)
                .chain((0..dynamics).map(|i| !i))
                .map(|i| (i, Term::NIL.word()))
                .collect(),
            imports: vec![0x3000_0000; beam.imports.entries().len()],
            lambdas: vec![0x3000_0000; beam.lambdas.entries().len()],
        }
    }
}

fn otp_ebins() -> Option<Vec<PathBuf>> {
    let mut cmd = arinsal_test_child::timeout();
    cmd.args([
        "30",
        "erl",
        "-noshell",
        "-eval",
        "io:format(\"~s~n~s~n~s\", [code:lib_dir(stdlib), code:lib_dir(kernel), \
         code:lib_dir(compiler)]), halt().",
    ]);
    let out = cmd.output_polled().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).into_owned();
    Some(
        s.lines()
            .map(|l| PathBuf::from(l.trim()).join("ebin"))
            .collect(),
    )
}

#[test]
fn otp_corpus_lowers_with_small_int_arith() {
    let ebins = otp_ebins().expect("OTP lib dir from erl");
    let jit = test_jit();
    let mut beam_files: Vec<PathBuf> = ebins
        .iter()
        .flat_map(|ebin| std::fs::read_dir(ebin).expect("read ebin"))
        .filter_map(|e| {
            let p = e.ok()?.path();
            (p.extension().and_then(|s| s.to_str()) == Some("beam")).then_some(p)
        })
        .collect();
    beam_files.sort();

    let (mut built, mut lowered) = (0usize, 0usize);
    let (mut with_arith, mut arith_ops, mut static_exits) = (0usize, 0usize, 0usize);
    let (mut tag_tests, mut speculated, mut subchecks, mut direct_raises) =
        (0usize, 0usize, 0usize, 0usize);
    for path in &beam_files {
        let bytes = std::fs::read(path).expect("read beam");
        let (replayed, _area, _source) = common::recorded(jit, &bytes);
        let index = ModuleIndex::new(&replayed.image);
        let placeholders = Placeholders::of(&replayed.stp.beam);
        let mut fake_labels: HashMap<u32, usize> = HashMap::new();
        for op in &replayed.image.ops {
            if matches!(
                op.specific,
                arinsal_beamops::beam_opcodes::op_label_L
                    | arinsal_beamops::beam_opcodes::op_aligned_label_Lt
                    | arinsal_beamops::beam_opcodes::op_i_func_info_IaaI
            ) && let Some(arg) = op.args.first()
            {
                fake_labels.insert(arg.val as u32, 0x2000_0000 + op.code.start as usize);
            }
        }
        for fi in 0..replayed.image.functions.len() {
            let Ok((ir, build_stats)) = index.build_function_with_stats(&replayed.image, fi) else {
                continue;
            };
            built += 1;
            let (stats, pc_entries) =
                arinsal_beamjit::with_function_assembler(jit, &replayed.stp, |ba| {
                    let (stats, pc_entries) = emit_ir_into_assembler(
                        ba,
                        &ir,
                        dummy_targets(),
                        0x2000_0000,
                        &fake_labels,
                        build_stats,
                        &HashMap::new(),
                        replayed.image.function_ops(fi),
                        Speculation::Ranges,
                    )
                    .map(|(stats, pc_entries, ..)| (stats, pc_entries))?;
                    ba.emit_dispatch_table();
                    ba.tier2_codegen(
                        None,
                        &arinsal_beamasm::common::tier2::Tier2Installed {
                            literals: &placeholders.literals,
                            imports: &placeholders.imports,
                            lambdas: &placeholders.lambdas,
                            string_table: 0,
                        },
                    )?;
                    Ok::<_, arinsal_tier2::codegen::CodegenError>((stats, pc_entries))
                })
                .unwrap_or_else(|e| {
                    panic!("failed to lower {:?} func #{fi}: {e}", path.file_name())
                });
            assert!(
                pc_entries
                    .windows(2)
                    .all(|w| w[0].region_offset < w[1].region_offset),
                "pc_entries not strictly ascending for {:?} func #{fi}",
                path.file_name()
            );
            lowered += 1;
            if stats.arith_ops_emitted > 0 {
                with_arith += 1;
            }
            arith_ops += stats.arith_ops_emitted;
            static_exits += stats.arith_static_exits;
            tag_tests += stats.tag_tests_emitted;
            speculated += stats.tag_tests_removed_by_speculation;
            subchecks += stats.subchecks_omitted;
            direct_raises += stats.direct_raises_emitted;
        }
    }
    eprintln!(
        "=== OTP corpus, arithmetic ===\n\
         modules: {}, IR built: {built}, lowered: {lowered}, with arith: {with_arith}\n\
         arith ops: {arith_ops}, static exits: {static_exits}, direct badarith raises: {direct_raises}, \
         operand tag tests emitted: {tag_tests}, removed by speculation: {speculated}, \
         subchecks omitted: {subchecks}",
        beam_files.len()
    );
    assert_eq!(built, lowered);
    assert!(
        with_arith > 100,
        "expected >100 functions with lowered arithmetic"
    );
    assert!(speculated > 0, "typed speculation removes some tag tests");
    assert!(
        direct_raises > 100,
        "expected body-context arithmetic ops to emit direct badarith raises"
    );
}

const BOOL_SRC: &str = r#"-module(t2_bool).
-export([flip/2, both/3, tails/2, pick/3, conj/3]).
flip([B | Bs], Acc) -> flip(Bs, [not B | Acc]);
flip([], Acc) -> Acc.
both([A | As], X, Acc) -> both(As, X, [A and X, A or X | Acc]);
both([], _, Acc) -> Acc.
tails([L | Ls], Acc) -> tails(Ls, [tl(L) | Acc]);
tails([], Acc) -> Acc.
pick([{K, V} | T], F, N) when (not V) =:= K -> pick(T, F, N + 1);
pick([_ | T], F, N) -> pick(T, F, N);
pick([], _, N) -> N.
conj([{K, V} | T], F, N) when (K and V) =:= F -> conj(T, F, N + 1);
conj([_ | T], F, N) -> conj(T, F, N);
conj([], _, N) -> N.
"#;

/// `not/1`, `and/2`, `or/2` and `tl/1`, in bodies and guards, lower as the call of their erts
/// BIF on every target: arm/ops.tab specializes them (`bif_not`, `bif_and`, `bif_or`,
/// `bif_tl`) where x86/ops.tab keeps `i_bif1`/`i_bif2`, and both give the same IR. No region
/// ends at one.
#[test]
fn bool_and_tl_bifs_lower_on_every_target() {
    use arinsal_beamops::beam_opcodes as ops;
    let dir = std::env::temp_dir().join(format!("arinsal-t2_bool-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("fixture dir");
    std::fs::write(dir.join("t2_bool.erl"), BOOL_SRC).expect("fixture source");
    let comp = std::process::Command::new("erlc")
        .arg("-o")
        .arg(&dir)
        .arg(dir.join("t2_bool.erl"))
        .output_polled()
        .expect("erlc on PATH");
    assert!(
        comp.status.success(),
        "{}",
        String::from_utf8_lossy(&comp.stderr)
    );
    let beam = std::fs::read(dir.join("t2_bool.beam")).expect("fixture beam");
    drop(std::fs::remove_dir_all(&dir));

    let jit = test_jit();
    let (replayed, _area, _source) = common::recorded(jit, &beam);
    let index = ModuleIndex::new(&replayed.image);
    let placeholders = Placeholders::of(&replayed.stp.beam);
    let fake_labels: HashMap<u32, usize> = replayed
        .image
        .ops
        .iter()
        .filter(|op| {
            matches!(
                op.specific,
                ops::op_label_L | ops::op_aligned_label_Lt | ops::op_i_func_info_IaaI
            )
        })
        .filter_map(|op| {
            Some((
                op.args.first()?.val as u32,
                0x2000_0000 + op.code.start as usize,
            ))
        })
        .collect();
    for (name, arity, bifs) in [
        ("flip", 2, 1),
        ("both", 3, 2),
        ("tails", 2, 1),
        ("pick", 3, 1),
        ("conj", 3, 1),
    ] {
        let name_word =
            Term::atom(arinsal_term::global_atoms().intern(name).unwrap()).tagged_word();
        let fi = (0..replayed.image.functions.len())
            .find(|&i| {
                replayed.image.function_ops(i).iter().any(|op| {
                    op.specific == ops::op_i_func_info_IaaI
                        && op.args[2].val == name_word
                        && op.args[3].val == arity
                })
            })
            .unwrap_or_else(|| panic!("missing {name}/{arity}"));
        let (ir, build_stats) = index
            .build_function_with_stats(&replayed.image, fi)
            .expect("build ir");
        let insts = || ir.blocks.iter().flat_map(|b| &b.insts);
        assert_eq!(
            insts()
                .filter(|i| matches!(i.op, arinsal_opt_ir::IrOp::GuardBif { .. }))
                .count(),
            bifs,
            "{name}/{arity}"
        );
        assert!(
            !insts().any(|i| matches!(i.op, arinsal_opt_ir::IrOp::PureBif { .. })),
            "{name}/{arity}"
        );
        let emitted = arinsal_beamjit::with_function_assembler(jit, &replayed.stp, |ba| {
            let (stats, _) = emit_ir_into_assembler(
                ba,
                &ir,
                dummy_targets(),
                0x2000_0000,
                &fake_labels,
                build_stats,
                &HashMap::new(),
                replayed.image.function_ops(fi),
                Speculation::Ranges,
            )
            .map(|(stats, pc_entries, ..)| (stats, pc_entries))?;
            ba.emit_dispatch_table();
            ba.tier2_codegen(
                None,
                &arinsal_beamasm::common::tier2::Tier2Installed {
                    literals: &placeholders.literals,
                    imports: &placeholders.imports,
                    lambdas: &placeholders.lambdas,
                    string_table: 0,
                },
            )?;
            Ok::<_, arinsal_tier2::codegen::CodegenError>(stats.bifs_emitted)
        })
        .unwrap_or_else(|e| panic!("lower {name}/{arity}: {e}"));
        assert_eq!(emitted, bifs, "{name}/{arity}");
    }
}
