//! Unit and corpus tests of `arinsal_tier2::codegen`: lowering `FunctionIr` to native
//! code via `arinsal_beamasm::tier2_core` and `tier2_exit`, fact-driven test/sub-check omission,
//! and stdlib all-native function lowering.

use arinsal_beamasm::tier2_exit::Tier2EntryTargets;
mod common;
mod native;
use arinsal_opt_ir::{
    Block, BlockId, Const, ExitReason, FALSE_WORD, FunctionIr, IrInst, IrOp, NIL_WORD, Phi,
    PureBifOp, ReexecId, ReexecKind, ReexecPoint, SwitchDefault, SwitchKind, TRUE_WORD, Terminator,
    TestOp, TypeFact, ValueId, ValueInfo, ValueKind,
};
use arinsal_term::{Term, global_atoms};
use arinsal_test_child::CommandExt as _;
use arinsal_tier2::build::ModuleIndex;
use arinsal_tier2::codegen::{CodegenStats, emit_ir_into_assembler, is_all_native_ir};
use arinsal_tier2::facts::{FactStats, optimize_ir};
use arinsal_tier2_rt::Speculation;
use native::{Insn, Placeholders, code_offset, count_instructions, disassemble, placed_code};
use similar_asserts::assert_eq;
use smallvec::smallvec;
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

fn small(v: i64) -> Const {
    Const::Immed(Term::make_small(v).tagged_word())
}

fn lower_hand_ir(ir: &FunctionIr, ext_labels: &HashMap<u32, usize>) -> (CodegenStats, Vec<u8>) {
    arinsal_beamjit::with_stub_assembler(test_jit(), 16, |ba| {
        let stats = emit_ir_into_assembler(
            ba,
            ir,
            dummy_targets(),
            0x1000_0000,
            ext_labels,
            FactStats::default(),
            &HashMap::new(),
            &[],
            Speculation::Ranges,
        )
        .map(|(stats, ..)| stats)
        .expect("emit_ir_into_assembler");
        ba.emit_dispatch_table();
        (stats, placed_code(ba, &Placeholders::default()))
    })
}

fn base_ir(arity: u16) -> FunctionIr {
    let mut params = Vec::new();
    let mut values = Vec::new();
    for r in 0..arity {
        let v = ValueId(values.len() as u32);
        values.push(ValueInfo {
            kind: ValueKind::Tagged,
            ty: TypeFact::ANY,
        });
        params.push((r, v));
    }
    let regs = params.iter().copied().collect();
    FunctionIr {
        module: TRUE_WORD,
        function: TRUE_WORD,
        arity,
        func_label: 1,
        entry_label: 2,
        entry: BlockId(0),
        self_loop_head: None,
        cons_loop: None,
        params,
        consts: Vec::new(),
        values,
        reexecs: vec![ReexecPoint {
            id: ReexecId(0),
            kind: ReexecKind::RegionEntry,
            block: BlockId(0),
            baseline_pc: 0x30,
            fcalls_delta: 1,
            frame_size: 0,
            regs,
            cached: smallvec![],
        }],
        blocks: Vec::new(),
    }
}

fn push_const(ir: &mut FunctionIr, c: Const) -> ValueId {
    let v = ValueId(ir.values.len() as u32);
    ir.values.push(ValueInfo {
        kind: ValueKind::Tagged,
        ty: TypeFact::from_const(c),
    });
    ir.consts.push((v, c));
    v
}

#[test]
fn hand_ir_all_test_ops_and_fact_omission() {
    let all_unary = [
        TestOp::IsSmall,
        TestOp::IsInteger,
        TestOp::IsFloat,
        TestOp::IsNumber,
        TestOp::IsAtom,
        TestOp::IsPid,
        TestOp::IsReference,
        TestOp::IsPort,
        TestOp::IsNil,
        TestOp::IsBinary,
        TestOp::IsBitstr,
        TestOp::IsList,
        TestOp::IsNonemptyList,
        TestOp::IsTuple,
        TestOp::IsBoolean,
        TestOp::IsFunction,
        TestOp::IsMap,
        TestOp::IsTupleOfArity(2),
        TestOp::TestArity(2),
        TestOp::IsTaggedTuple {
            arity: 2,
            tag: TRUE_WORD,
        },
        TestOp::IsIntInRange {
            min: Term::make_small(0).tagged_word(),
            max: Term::make_small(10).tagged_word(),
        },
        TestOp::IsIntGe {
            min: Term::make_small(0).tagged_word(),
        },
    ];
    for test in all_unary {
        let mut ir = base_ir(1);
        let v0 = ir.params[0].1;
        ir.blocks.push(Block {
            id: BlockId(0),
            beam_label: Some(2),
            is_loop_header: false,
            facts: smallvec![],
            phis: Vec::new(),
            insts: vec![
                IrInst {
                    dst: None,
                    op: IrOp::Reexec(ReexecId(0)),
                    baseline_pc: 0x30,
                },
                IrInst {
                    dst: None,
                    op: IrOp::CheckYield {
                        cost: 1,
                        reexec: ReexecId(0),
                    },
                    baseline_pc: 0x30,
                },
                IrInst {
                    dst: None,
                    op: IrOp::Guard {
                        test,
                        args: smallvec![v0],
                        reexec: ReexecId(0),
                        reason: ExitReason::FunctionClause,
                    },
                    baseline_pc: 0x48,
                },
            ],
            term: Terminator::Return(v0),
            removed_checks: 0,
        });
        assert!(is_all_native_ir(&ir));
        let (stats, code) = lower_hand_ir(&ir, &HashMap::new());
        assert!(stats.all_native);
        // The reduction check's planned exit, and the guard's, which counts as a trap.
        assert_eq!(stats.exits_emitted, 2);
        assert!(!code.is_empty());
    }

    // Binary tests (`IsEqExact`, `IsNeExact`, `IsEq`, `IsNe`, `IsLt`, `IsGe`, `IsFunction2`).
    for test in [
        TestOp::IsEqExact,
        TestOp::IsNeExact,
        TestOp::IsEq,
        TestOp::IsNe,
        TestOp::IsLt,
        TestOp::IsGe,
        TestOp::IsFunction2,
    ] {
        let mut ir = base_ir(2);
        let (v0, v1) = (ir.params[0].1, ir.params[1].1);
        ir.blocks.push(Block {
            id: BlockId(0),
            beam_label: Some(2),
            is_loop_header: false,
            facts: smallvec![],
            phis: Vec::new(),
            insts: vec![
                IrInst {
                    dst: None,
                    op: IrOp::Reexec(ReexecId(0)),
                    baseline_pc: 0x30,
                },
                IrInst {
                    dst: None,
                    op: IrOp::Guard {
                        test,
                        args: smallvec![v0, v1],
                        reexec: ReexecId(0),
                        reason: ExitReason::FunctionClause,
                    },
                    baseline_pc: 0x48,
                },
            ],
            term: Terminator::Return(v0),
            removed_checks: 0,
        });
        let (stats_any, code_any) = lower_hand_ir(&ir, &HashMap::new());
        assert!(stats_any.all_native);

        // When both inputs are proven small ints, comparison sub-checks drop and code shrinks.
        if !matches!(test, TestOp::IsFunction2) {
            let small_ty = TypeFact::small(0, 100);
            ir.values[v0.index()].ty = small_ty;
            ir.values[v1.index()].ty = small_ty;
            let (stats_small, code_small) = lower_hand_ir(&ir, &HashMap::new());
            assert!(stats_small.subchecks_omitted > stats_any.subchecks_omitted);
            assert!(code_small.len() < code_any.len());
        }
    }
}

#[test]
fn hand_ir_duplicate_guards_omitted_and_phi_reexec_non_clobbering() {
    // Two identical `IsAtom(v0)` guards + a merge diamond whose phi wants `x0` while `R0` still
    // needs original `v0` (in `x0`): codegen must omit the second guard and keep `v0` intact.
    let mut ir = base_ir(2);
    let (v0, v1) = (ir.params[0].1, ir.params[1].1);
    let v_phi = ValueId(ir.values.len() as u32);
    ir.values.push(ValueInfo {
        kind: ValueKind::Tagged,
        ty: TypeFact::ANY,
    });
    let c_true = push_const(&mut ir, Const::Immed(TRUE_WORD));

    ir.blocks = vec![
        Block {
            id: BlockId(0),
            beam_label: Some(2),
            is_loop_header: false,
            facts: smallvec![],
            phis: Vec::new(),
            insts: vec![
                IrInst {
                    dst: None,
                    op: IrOp::Reexec(ReexecId(0)),
                    baseline_pc: 0x30,
                },
                IrInst {
                    dst: None,
                    op: IrOp::CheckYield {
                        cost: 1,
                        reexec: ReexecId(0),
                    },
                    baseline_pc: 0x30,
                },
                IrInst {
                    dst: None,
                    op: IrOp::Guard {
                        test: TestOp::IsAtom,
                        args: smallvec![v0],
                        reexec: ReexecId(0),
                        reason: ExitReason::FunctionClause,
                    },
                    baseline_pc: 0x48,
                },
                // Redundant guard: omitted by facts!
                IrInst {
                    dst: None,
                    op: IrOp::Guard {
                        test: TestOp::IsAtom,
                        args: smallvec![v0],
                        reexec: ReexecId(0),
                        reason: ExitReason::FunctionClause,
                    },
                    baseline_pc: 0x50,
                },
            ],
            term: Terminator::Branch {
                test: TestOp::IsEqExact,
                args: smallvec![v0, c_true],
                then_bb: BlockId(1),
                else_bb: BlockId(2),
            },
            removed_checks: 0,
        },
        Block {
            id: BlockId(1),
            beam_label: None,
            is_loop_header: false,
            facts: smallvec![],
            phis: Vec::new(),
            insts: Vec::new(),
            term: Terminator::Jump(BlockId(3)),
            removed_checks: 0,
        },
        Block {
            id: BlockId(2),
            beam_label: None,
            is_loop_header: false,
            facts: smallvec![],
            phis: Vec::new(),
            insts: Vec::new(),
            term: Terminator::Jump(BlockId(3)),
            removed_checks: 0,
        },
        Block {
            id: BlockId(3),
            beam_label: None,
            is_loop_header: false,
            facts: smallvec![],
            phis: vec![Phi {
                dst: v_phi,
                reg: Some(0), // prefers x0, but v0 is still live in R0!
                inputs: smallvec![(BlockId(1), v0), (BlockId(2), v1)],
            }],
            insts: vec![IrInst {
                dst: None,
                op: IrOp::Guard {
                    test: TestOp::IsSmall,
                    args: smallvec![v_phi],
                    reexec: ReexecId(0),
                    reason: ExitReason::FunctionClause,
                },
                baseline_pc: 0x60,
            }],
            term: Terminator::Return(v_phi),
            removed_checks: 0,
        },
    ];

    let (stats_raw, _) = lower_hand_ir(&ir, &HashMap::new());
    assert_eq!(
        stats_raw.guards_omitted, 1,
        "second IsAtom must be omitted online during codegen"
    );

    let opt_stats = optimize_ir(&mut ir);
    assert_eq!(opt_stats.guards_eliminated, 1);
    let (stats_opt, _) = lower_hand_ir(&ir, &HashMap::new());
    assert!(stats_opt.all_native);
}

#[test]
fn hand_ir_switches_tail_calls_and_uncovered_exit() {
    // 1. Switch::Val with a dead arm pruned by facts + Switch::TupleArity + Switch::JumpOnVal.
    let mut ir = base_ir(2);
    let (v0, v1) = (ir.params[0].1, ir.params[1].1);
    ir.values[v0.index()].ty = TypeFact::ATOM; // rules out small-int case in Switch::Val!
    let c_ok = push_const(&mut ir, Const::Immed(TRUE_WORD));
    let c_no = push_const(&mut ir, Const::Immed(FALSE_WORD));
    ir.blocks = vec![
        Block {
            id: BlockId(0),
            beam_label: Some(2),
            is_loop_header: false,
            facts: smallvec![],
            phis: Vec::new(),
            insts: vec![IrInst {
                dst: None,
                op: IrOp::Reexec(ReexecId(0)),
                baseline_pc: 0x30,
            }],
            term: Terminator::Switch {
                src: v0,
                kind: SwitchKind::Val,
                cases: smallvec![
                    (Const::Immed(TRUE_WORD), BlockId(1)),
                    (small(7), BlockId(2)), // impossible because v0:atom!
                    (Const::Immed(FALSE_WORD), BlockId(2)),
                ],
                default: SwitchDefault::Exit(ReexecId(0)),
            },
            removed_checks: 0,
        },
        Block {
            id: BlockId(1),
            beam_label: None,
            is_loop_header: false,
            facts: smallvec![],
            phis: Vec::new(),
            insts: Vec::new(),
            term: Terminator::TailCallLocal {
                target_label: 9,
                recursive: false,
                args: smallvec![v1, c_ok],
            },
            removed_checks: 0,
        },
        Block {
            id: BlockId(2),
            beam_label: None,
            is_loop_header: false,
            facts: smallvec![],
            phis: Vec::new(),
            insts: Vec::new(),
            term: Terminator::Return(c_no),
            removed_checks: 0,
        },
    ];
    let mut ext = HashMap::new();
    ext.insert(9, 0x1000_0200);
    let (stats, _) = lower_hand_ir(&ir, &ext);
    assert!(stats.all_native);
    assert_eq!(stats.dead_switch_arms_omitted, 1);

    // 2. Uncovered op (`tuple_size`, a pure BIF) ends its block cleanly at the dominating
    //    ReexecPoint.
    let mut ir2 = base_ir(1);
    let v0 = ir2.params[0].1;
    let v_hd = ValueId(ir2.values.len() as u32);
    ir2.values.push(ValueInfo {
        kind: ValueKind::Tagged,
        ty: TypeFact::ANY,
    });
    ir2.blocks = vec![
        Block {
            id: BlockId(0),
            beam_label: Some(2),
            is_loop_header: false,
            facts: smallvec![],
            phis: Vec::new(),
            insts: vec![IrInst {
                dst: None,
                op: IrOp::Reexec(ReexecId(0)),
                baseline_pc: 0x30,
            }],
            term: Terminator::Branch {
                test: TestOp::IsNonemptyList,
                args: smallvec![v0],
                then_bb: BlockId(1),
                else_bb: BlockId(2),
            },
            removed_checks: 0,
        },
        Block {
            id: BlockId(1),
            beam_label: None,
            is_loop_header: false,
            facts: smallvec![],
            phis: Vec::new(),
            insts: vec![IrInst {
                dst: Some(v_hd),
                op: IrOp::PureBif {
                    op: PureBifOp::TupleSize,
                    args: smallvec![v0],
                    reexec: None,
                },
                baseline_pc: 0x60,
            }],
            term: Terminator::Return(v_hd),
            removed_checks: 0,
        },
        Block {
            id: BlockId(2),
            beam_label: None,
            is_loop_header: false,
            facts: smallvec![],
            phis: Vec::new(),
            insts: Vec::new(),
            term: Terminator::ExitToBaseline {
                reexec: ReexecId(0),
                reason: ExitReason::FunctionClause,
            },
            removed_checks: 0,
        },
    ];
    assert!(!is_all_native_ir(&ir2));
    let (stats2, _) = lower_hand_ir(&ir2, &HashMap::new());
    assert!(!stats2.all_native);
    assert_eq!(stats2.uncovered_exits, 1);
    assert_eq!(stats2.exits_emitted, 1);
}

fn otp_stdlib_ebin() -> Option<PathBuf> {
    let mut cmd = arinsal_test_child::timeout();
    cmd.args([
        "30",
        "erl",
        "-noshell",
        "-eval",
        "io:format(\"~s\", [code:lib_dir(stdlib)]), halt().",
    ]);
    let out = cmd.output_polled().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!s.is_empty()).then(|| PathBuf::from(s).join("ebin"))
}

#[test]
fn stdlib_all_native_corpus_lowers_cleanly() {
    let ebin = otp_stdlib_ebin().expect("OTP lib dir from erl");
    let jit = test_jit();
    let mut beam_files: Vec<PathBuf> = std::fs::read_dir(&ebin)
        .expect("read stdlib ebin")
        .filter_map(|e| {
            let p = e.ok()?.path();
            (p.extension().and_then(|s| s.to_str()) == Some("beam")).then_some(p)
        })
        .collect();
    beam_files.sort();

    let mut total_funcs = 0usize;
    let mut built_funcs = 0usize;
    let mut all_native_funcs = 0usize;
    let mut all_native_no_tailcall = 0usize;
    let mut omitted_tests_total = 0usize;
    let mut subchecks_omitted_total = 0usize;
    let mut sample_names = Vec::new();

    for path in &beam_files {
        let bytes = std::fs::read(path).expect("read beam");
        let (replayed, _area, _source) = common::recorded(jit, &bytes);
        let index = ModuleIndex::new(&replayed.image);
        let placeholders = Placeholders::of(&replayed.stp.beam);

        // Synthetic installed labels for every label in the module.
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
            total_funcs += 1;
            let Ok((ir, build_stats)) = index.build_function_with_stats(&replayed.image, fi) else {
                continue;
            };
            built_funcs += 1;
            if !is_all_native_ir(&ir) {
                continue;
            }
            all_native_funcs += 1;
            let has_tail = ir.blocks.iter().any(|b| {
                matches!(
                    b.term,
                    Terminator::TailCallLocal { .. } | Terminator::TailCallExt { .. }
                )
            });
            if !has_tail {
                all_native_no_tailcall += 1;
            }
            let stats = arinsal_beamjit::with_function_assembler(jit, &replayed.stp, |ba| {
                let stats = emit_ir_into_assembler(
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
                .map(|(stats, ..)| stats)?;
                ba.emit_dispatch_table();
                assert!(!placed_code(ba, &placeholders).is_empty());
                Ok::<_, arinsal_tier2::codegen::CodegenError>(stats)
            })
            .unwrap_or_else(|e| panic!("failed to lower {:?} func #{fi}: {e}", path.file_name()));
            assert!(stats.all_native);

            omitted_tests_total += stats.total_omitted_tests();
            subchecks_omitted_total += stats.subchecks_omitted;

            if sample_names.len() < 15
                && let (Some(m), Some(f)) = (
                    Term::from_immed_word(ir.module).and_then(Term::as_atom),
                    Term::from_immed_word(ir.function).and_then(Term::as_atom),
                )
            {
                sample_names.push(format!(
                    "{}:{}/{} (omitted={}, subchecks={})",
                    global_atoms().text(m),
                    global_atoms().text(f),
                    ir.arity,
                    stats.total_omitted_tests(),
                    stats.subchecks_omitted
                ));
            }
        }
    }

    eprintln!(
        "=== stdlib all-native corpus ===\n\
         modules: {}, total funcs: {}, IR built: {}, all-native: {} (without tail calls: {})\n\
         omitted tests: {}, subchecks omitted: {}\n\
         samples: {:?}",
        beam_files.len(),
        total_funcs,
        built_funcs,
        all_native_funcs,
        all_native_no_tailcall,
        omitted_tests_total,
        subchecks_omitted_total,
        sample_names
    );
    assert!(
        all_native_funcs > 100,
        "expected >100 all-native stdlib functions"
    );
    assert_eq!(NIL_WORD, 0x3b);
}

#[test]
fn guard_heavy_region_vs_baseline_instruction_counts() {
    let src = r#"
-module(tier2_guard_measure).
-export([nested_classify/2, nested_redundant/2, guard_chain_exit/3]).

nested_classify(X, Y) when is_integer(X), X >= 0, X =< 100, is_integer(Y), Y >= 0, Y =< 100 ->
    if
        X < Y -> lt;
        X =:= Y -> eq;
        true -> gt
    end;
nested_classify(X, Y) when is_atom(X), is_atom(Y) ->
    if
        X =:= Y -> same_atom;
        true -> diff_atom
    end;
nested_classify({ok, _}, Y) when is_boolean(Y) -> ok_bool;
nested_classify(X, Y) when is_map(X), is_binary(Y) -> map_bin;
nested_classify(X, Y) when is_list(X), is_float(Y) -> list_float;
nested_classify(_, _) -> fallback.

nested_redundant(X, Y) when is_integer(X), is_number(X), is_integer(Y), X >= 0, X =< 50 ->
    case X < Y of
        true when is_integer(X), is_number(Y) -> less;
        false when is_integer(X) -> not_less
    end;
nested_redundant(X, _) when is_boolean(X), is_atom(X) ->
    case X of
        true -> t;
        false -> f
    end.

guard_chain_exit(X, Y, Z) when is_tuple(X), is_integer(Y), Y >= 1, Y =< 9, is_atom(Z) ->
    case X of
        {_, _} when Z =:= go -> hit_2;
        {_, _, _} when Z =:= run -> hit_3;
        {_, _, _, _} when Y =:= 5 -> hit_4
    end.
"#;
    let dir = std::env::temp_dir().join(format!("arinsal-tier2-measure-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let erl_path = dir.join("tier2_guard_measure.erl");
    std::fs::write(&erl_path, src).unwrap();
    let comp = std::process::Command::new("erlc")
        .arg("-o")
        .arg(&dir)
        .arg(&erl_path)
        .output_polled();
    let comp = comp.expect("erlc on PATH");
    assert!(
        comp.status.success(),
        "{}",
        String::from_utf8_lossy(&comp.stderr)
    );
    let beam = std::fs::read(dir.join("tier2_guard_measure.beam")).unwrap();
    drop(std::fs::remove_dir_all(&dir));

    let jit = test_jit();
    let (replayed, _area, _source) = common::recorded(jit, &beam);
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

    eprintln!("=== Region vs Baseline instruction counts (3 guard-heavy functions) ===");
    let mut checked = 0usize;
    for target_name in ["nested_classify", "nested_redundant", "guard_chain_exit"] {
        let target_atom = global_atoms().intern(target_name).unwrap();
        let target_word = Term::atom(target_atom).tagged_word();
        let fi = (0..replayed.image.functions.len())
            .find(|&i| {
                replayed.image.function_ops(i).iter().any(|op| {
                    op.specific == arinsal_beamops::beam_opcodes::op_i_func_info_IaaI
                        && op.args[2].val == target_word
                })
            })
            .unwrap_or_else(|| panic!("missing {target_name}"));

        // Baseline body bytes via baseline emitters.
        let base_bytes = arinsal_beamjit::with_function_assembler(jit, &replayed.stp, |ba| {
            let ops = replayed.image.function_ops(fi);
            let info_pos = ops
                .iter()
                .position(|o| o.specific == arinsal_beamops::beam_opcodes::op_i_func_info_IaaI)
                .unwrap();
            let bp_pos = ops[info_pos + 1..]
                .iter()
                .position(|o| {
                    o.specific == arinsal_beamops::beam_opcodes::op_i_breakpoint_trampoline
                })
                .map(|off| info_pos + 1 + off)
                .unwrap();
            for op in &ops[info_pos + 1..=bp_pos] {
                assert!(ba.emit(usize::from(op.specific), &op.args));
            }
            let body_start = code_offset(ba);
            for op in &ops[bp_pos + 1..] {
                if matches!(
                    op.specific,
                    arinsal_beamops::beam_opcodes::op_i_nif_padding
                        | arinsal_beamops::beam_opcodes::op_int_code_end
                ) {
                    break;
                }
                assert!(ba.emit(usize::from(op.specific), &op.args));
            }
            let body_end = code_offset(ba);
            for (&lbl, &addr) in &fake_labels {
                ba.emit_tier2_external_label_stub(
                    arinsal_beamasm::common::args::ArgLabel::new(lbl),
                    addr,
                );
            }
            ba.emit_dispatch_table();
            placed_code(ba, &placeholders)[body_start..body_end].to_vec()
        });

        let (ir, build_stats) = index
            .build_function_with_stats(&replayed.image, fi)
            .expect("build ir");
        assert!(is_all_native_ir(&ir), "{target_name} must be all-native");

        let (stats_facts, reg_bytes) =
            arinsal_beamjit::with_function_assembler(jit, &replayed.stp, |ba| {
                let stats = emit_ir_into_assembler(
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
                .map(|(stats, ..)| stats)
                .expect("emit region with facts");
                let end = code_offset(ba);
                ba.emit_dispatch_table();
                (stats, placed_code(ba, &placeholders)[..end].to_vec())
            });

        // Strip all facts to `ANY` to measure exact instructions removed by facts.
        let mut ir_nofacts = ir.clone();
        for v in &mut ir_nofacts.values {
            v.ty = TypeFact::ANY;
        }
        for b in &mut ir_nofacts.blocks {
            b.facts.clear();
        }
        let (_, reg_nofacts_bytes) =
            arinsal_beamjit::with_function_assembler(jit, &replayed.stp, |ba| {
                let stats = emit_ir_into_assembler(
                    ba,
                    &ir_nofacts,
                    dummy_targets(),
                    0x2000_0000,
                    &fake_labels,
                    FactStats::default(),
                    &HashMap::new(),
                    replayed.image.function_ops(fi),
                    Speculation::Ranges,
                )
                .map(|(stats, ..)| stats)
                .expect("emit region without facts");
                let end = code_offset(ba);
                ba.emit_dispatch_table();
                (stats, placed_code(ba, &placeholders)[..end].to_vec())
            });

        let base_insns = count_instructions(&base_bytes);
        let reg_insns = count_instructions(&reg_bytes);
        let nofacts_insns = count_instructions(&reg_nofacts_bytes);
        eprintln!(
            "  {target_name}/{}: baseline={} insns ({} B), region={} insns ({} B), region_no_facts={} insns ({} B), omitted_tests={}, subchecks_omitted={}",
            ir.arity,
            base_insns,
            base_bytes.len(),
            reg_insns,
            reg_bytes.len(),
            nofacts_insns,
            reg_nofacts_bytes.len(),
            stats_facts.total_omitted_tests(),
            stats_facts.subchecks_omitted,
        );
        assert!(reg_bytes.len() <= reg_nofacts_bytes.len());
        checked += 1;
    }
    assert_eq!(checked, 3);
}

/// An installed instance of `replayed` at synthetic addresses.
fn synthetic_instance(
    replayed: &arinsal_tier2::image::ReplayedModule,
) -> arinsal_tier2::emit::InstalledModule {
    use arinsal_beamops::beam_opcodes as ops;
    let placeholders = Placeholders::of(&replayed.stp.beam);
    let mut labels: HashMap<u32, usize> = HashMap::new();
    for op in &replayed.image.ops {
        if matches!(
            op.specific,
            ops::op_label_L | ops::op_aligned_label_Lt | ops::op_i_func_info_IaaI
        ) && let Some(arg) = op.args.first()
        {
            labels.insert(arg.val as u32, 0x2000_0000 + op.code.start as usize);
        }
    }
    arinsal_tier2::emit::InstalledModule {
        code_hdr: 0x2000_0000,
        code_length: 0,
        labels,
        lambda_trampolines: vec![Some(0x3000_0000); placeholders.lambdas.len()],
        literals: placeholders.literals,
        imports: placeholders.imports,
        lambdas: placeholders.lambdas,
        string_table: 0,
        catches: Vec::new(),
    }
}

/// The install rule's verdict on function `name/arity` of `beam` as the runtime takes it:
/// lowered by `emit_compiled_ir` (every entry counted by the trap counters, a cons loop made a
/// loop, the operand type hints) against an installed instance at synthetic addresses.
fn installed_verdict(
    beam: &[u8],
    name: &str,
    arity: u32,
) -> arinsal_tier2::install_rule::PathVerdict {
    use arinsal_beamops::beam_opcodes as ops;
    let jit = test_jit();
    let (replayed, _area, _source) = common::recorded(jit, beam);
    let index = ModuleIndex::new(&replayed.image);
    let name_word = Term::atom(global_atoms().intern(name).unwrap()).tagged_word();
    let fi = (0..replayed.image.functions.len())
        .find(|&i| {
            replayed.image.function_ops(i).iter().any(|op| {
                op.specific == ops::op_i_func_info_IaaI
                    && op.args[2].val == name_word
                    && op.args[3].val == u64::from(arity)
            })
        })
        .unwrap_or_else(|| panic!("missing {name}/{arity}"));
    let (ir, build_stats) = index
        .build_function_with_stats(&replayed.image, fi)
        .expect("build ir");
    let ir = arinsal_tier2::codegen::with_cons_loop(ir, Speculation::Ranges);
    arinsal_tier2::codegen::emit_compiled_ir(
        jit,
        &replayed,
        &synthetic_instance(&replayed),
        None,
        fi,
        &ir,
        build_stats,
        Speculation::Ranges,
        false,
    )
    .unwrap_or_else(|e| panic!("lower {name}/{arity}: {e}"))
    .stats
    .paths
}

/// Lowers every function of `beam` with and without speculation, whatever the install rule says:
/// the checks of the lowering (the IR after each pass, the back edges' types, the registers
/// every exit reads) hold for all of them. Returns how many were lowered.
fn lower_all(name: &str, beam: &[u8]) -> usize {
    use arinsal_tier2::codegen::{CodegenError, emit_compiled_ir, with_cons_loop};
    let jit = test_jit();
    let (replayed, _area, _source) = common::recorded(jit, beam);
    let index = ModuleIndex::new(&replayed.image);
    let installed = synthetic_instance(&replayed);
    let mut lowered = 0;
    for f in 0..replayed.image.functions.len() {
        for speculation in [Speculation::Ranges, Speculation::Types, Speculation::Off] {
            let Ok((ir, stats)) = index.build_function_with_stats(&replayed.image, f) else {
                continue;
            };
            let ir = with_cons_loop(ir, speculation);
            match emit_compiled_ir(
                jit,
                &replayed,
                &installed,
                None,
                f,
                &ir,
                stats,
                speculation,
                false,
            ) {
                Ok(_) => lowered += 1,
                Err(
                    e @ (CodegenError::BrokenIr(_)
                    | CodegenError::BackEdgeUnproven(_)
                    | CodegenError::UnassignedValue(_)
                    | CodegenError::Assembler(_)),
                ) => panic!("{name} function {f}: {e}"),
                Err(_) => {}
            }
        }
    }
    lowered
}

/// The modules compiled into `tmp/ir_exec` of the checkout: a long run by hand.
#[test]
#[ignore = "runs over modules put into tmp/ir_exec by hand"]
fn every_function_of_a_corpus_is_lowered() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tmp/ir_exec");
    let mut lowered = 0;
    for entry in std::fs::read_dir(dir).expect("corpus") {
        let path = entry.expect("entry").path();
        if path.extension().is_some_and(|e| e == "beam") {
            let beam = std::fs::read(&path).expect("module");
            lowered += lower_all(&path.display().to_string(), &beam);
        }
    }
    println!("{lowered} functions lowered");
}

/// Lowers function `name/arity` of `beam` both ways: the baseline body bytes (BeamAsm emitters) and
/// the region (lowering), with the IR and region stats.
fn lower_named_both_ways(
    beam: &[u8],
    name: &str,
    arity: u32,
) -> (FunctionIr, CodegenStats, Vec<u8>, Vec<u8>) {
    use arinsal_beamops::beam_opcodes as ops;
    let jit = test_jit();
    let (replayed, _area, _source) = common::recorded(jit, beam);
    let index = ModuleIndex::new(&replayed.image);
    let placeholders = Placeholders::of(&replayed.stp.beam);
    let mut fake_labels: HashMap<u32, usize> = HashMap::new();
    for op in &replayed.image.ops {
        if matches!(
            op.specific,
            ops::op_label_L | ops::op_aligned_label_Lt | ops::op_i_func_info_IaaI
        ) && let Some(arg) = op.args.first()
        {
            fake_labels.insert(arg.val as u32, 0x2000_0000 + op.code.start as usize);
        }
    }
    let name_word = Term::atom(global_atoms().intern(name).unwrap()).tagged_word();
    let fi = (0..replayed.image.functions.len())
        .find(|&i| {
            replayed.image.function_ops(i).iter().any(|op| {
                op.specific == ops::op_i_func_info_IaaI
                    && op.args[2].val == name_word
                    && op.args[3].val == u64::from(arity)
            })
        })
        .unwrap_or_else(|| panic!("missing {name}/{arity}"));
    let base = arinsal_beamjit::with_function_assembler(jit, &replayed.stp, |ba| {
        let fops = replayed.image.function_ops(fi);
        let info = fops
            .iter()
            .position(|o| o.specific == ops::op_i_func_info_IaaI)
            .unwrap();
        let bp = info
            + 1
            + fops[info + 1..]
                .iter()
                .position(|o| o.specific == ops::op_i_breakpoint_trampoline)
                .unwrap();
        for op in &fops[info + 1..=bp] {
            assert!(ba.emit(usize::from(op.specific), &op.args));
        }
        let start = code_offset(ba);
        for op in &fops[bp + 1..] {
            if matches!(op.specific, ops::op_i_nif_padding | ops::op_int_code_end) {
                break;
            }
            assert!(ba.emit(usize::from(op.specific), &op.args));
        }
        let end = code_offset(ba);
        for (&lbl, &addr) in &fake_labels {
            ba.emit_tier2_external_label_stub(
                arinsal_beamasm::common::args::ArgLabel::new(lbl),
                addr,
            );
        }
        ba.emit_dispatch_table();
        placed_code(ba, &placeholders)[start..end].to_vec()
    });
    let (ir, build_stats) = index
        .build_function_with_stats(&replayed.image, fi)
        .expect("build ir");
    let (stats, region) = arinsal_beamjit::with_function_assembler(jit, &replayed.stp, |ba| {
        let stats = emit_ir_into_assembler(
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
        .map(|(stats, ..)| stats)
        .unwrap_or_else(|e| panic!("lower {name}/{arity}: {e}"));
        let end = code_offset(ba);
        ba.emit_dispatch_table();
        (stats, placed_code(ba, &placeholders)[..end].to_vec())
    });
    (ir, stats, base, region)
}

/// List and tuple access, construction and heap tests lower natively. A tail-recursive list loop
/// (`lists:sum/2`, `lists:seq_loop/3`, an accumulating reverse) is one region without any uncovered
/// exit; a body-recursive loop (`lev:row_body/5`) stays in the region until its self call; tuple
/// matching and construction are covered. The list loops keep their values in registers.
#[test]
fn list_tuple_loops_lower_without_uncovered_exits() {
    let ebin = otp_stdlib_ebin().expect("OTP lib dir from erl");
    let lists = std::fs::read(ebin.join("lists.beam")).expect("lists.beam");
    let src = r#"-module(tier2_cg_lists).
-export([rev/2, row_body/5, swap/1, tag/1, pair/2]).
rev([H | T], Acc) -> rev(T, [H | Acc]);
rev([], Acc) -> Acc.
row_body(_Ca, [], [], _Diag, _Left) -> [];
row_body(Ca, [Cb | Bs], [Up | Prev], Diag, Left) ->
    Cost = if Ca =:= Cb -> 0; true -> 1 end,
    V = min(min(Up + 1, Left + 1), Diag + Cost),
    [V | row_body(Ca, Bs, Prev, Up, V)].
swap({A, B}) -> {B, A}.
tag({ok, V}) -> {V, ok};
tag({error, R}) when is_tuple(R), tuple_size(R) =:= 2 -> {element(1, R), element(2, R)};
tag(_) -> other.
pair([A, B | _], T) when is_tuple(T) -> {[A | B], T}.
"#;
    let dir = std::env::temp_dir().join(format!("arinsal-tier2-cg-lists-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("tier2_cg_lists.erl"), src).unwrap();
    let comp = std::process::Command::new("erlc")
        .arg("-o")
        .arg(&dir)
        .arg(dir.join("tier2_cg_lists.erl"))
        .output_polled()
        .expect("erlc");
    assert!(
        comp.status.success(),
        "{}",
        String::from_utf8_lossy(&comp.stderr)
    );
    let user = std::fs::read(dir.join("tier2_cg_lists.beam")).unwrap();
    drop(std::fs::remove_dir_all(&dir));

    for (beam, name, arity, self_calls) in [
        (&lists, "sum", 2, 0),
        (&lists, "seq_loop", 3, 0),
        (&user, "rev", 2, 0),
        (&user, "row_body", 5, 1),
        (&user, "swap", 1, 0),
        (&user, "tag", 1, 0),
        (&user, "pair", 2, 0),
    ] {
        let (ir, stats, base, region) = lower_named_both_ways(beam, name, arity);
        let body_calls = ir
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter(|i| matches!(i.op, IrOp::CallLocal { is_self: true, .. }))
            .count();
        eprintln!(
            "  {name}/{arity}: baseline={} insns, region={} insns, list/tuple ops={}, heap checks={}, \
             type tests emitted={}, removed by speculation={}, subchecks omitted={}, \
             uncovered exits={}",
            count_instructions(&base),
            count_instructions(&region),
            stats.list_tuple_ops_emitted,
            stats.heap_checks_emitted,
            stats.type_tests_emitted,
            stats.type_tests_removed_by_speculation,
            stats.subchecks_omitted,
            stats.uncovered_exits,
        );
        assert!(stats.list_tuple_ops_emitted > 0, "{name}/{arity}");
        // The two-value list loops keep every value in a register, never spilling.
        if matches!(name, "sum" | "rev") {
            let ra = stats.regalloc;
            assert_eq!(
                (ra.defs_in_registers, ra.defs_in_memory, ra.spill_stores),
                (3, 0, 0),
                "{name}/{arity}"
            );
        }
        // The only stop is the body-recursive self call (an uncovered `call`).
        assert_eq!(body_calls, self_calls, "{name}/{arity}");
        assert_eq!(stats.uncovered_exits, self_calls, "{name}/{arity}");
    }
}

/// Speculation: a passed `is_nonempty_list` becomes a fact, so a later `is_list` on the same value
/// is removed and counted as removed by speculation (the block's static facts alone keep it). The
/// cons built after `test_heap` is committed before the return.
#[test]
fn hand_ir_list_test_speculation_removes_later_type_test() {
    let mut ir = base_ir(1);
    let v0 = ir.params[0].1;
    let fresh = |ir: &mut FunctionIr| {
        let v = ValueId(ir.values.len() as u32);
        ir.values.push(ValueInfo {
            kind: ValueKind::Tagged,
            ty: TypeFact::ANY,
        });
        v
    };
    let (hd, tl, cell) = (fresh(&mut ir), fresh(&mut ir), fresh(&mut ir));
    let inst = |dst, op| IrInst {
        dst,
        op,
        baseline_pc: 0x30,
    };
    ir.blocks = vec![Block {
        id: BlockId(0),
        beam_label: Some(2),
        is_loop_header: false,
        facts: smallvec![],
        phis: Vec::new(),
        insts: vec![
            inst(None, IrOp::Reexec(ReexecId(0))),
            inst(
                None,
                IrOp::Guard {
                    test: TestOp::IsNonemptyList,
                    args: smallvec![v0],
                    reexec: ReexecId(0),
                    reason: ExitReason::FunctionClause,
                },
            ),
            inst(Some(hd), IrOp::GetHd(v0)),
            inst(Some(tl), IrOp::GetTl(v0)),
            inst(
                None,
                IrOp::Guard {
                    test: TestOp::IsList,
                    args: smallvec![v0],
                    reexec: ReexecId(0),
                    reason: ExitReason::FunctionClause,
                },
            ),
            inst(
                None,
                IrOp::TestHeap {
                    words: 2,
                    live: 1,
                    regs: smallvec![(0, v0)],
                    frame_size: 0,
                },
            ),
            inst(Some(cell), IrOp::MakeCons { head: tl, tail: hd }),
        ],
        term: Terminator::Return(cell),
        removed_checks: 0,
    }];
    ir.verify().expect("hand IR verifies");
    let (stats, code) = lower_hand_ir(&ir, &HashMap::new());
    assert!(stats.all_native);
    assert_eq!(
        (
            stats.type_tests_emitted,
            stats.type_tests_removed_by_speculation,
            stats.list_tuple_ops_emitted,
            stats.heap_checks_emitted,
        ),
        (1, 1, 3, 1)
    );
    // The cell is committed before the region returns: x86 `add r15, 16`; aarch64
    // `add x23, x23, #16` (HTOP).
    #[cfg(target_arch = "x86_64")]
    let commit = [0x49, 0x83, 0xc7, 0x10];
    #[cfg(target_arch = "aarch64")]
    let commit = 0x9100_42f7_u32.to_le_bytes();
    assert!(code.windows(4).any(|w| w == commit));
}

/// A branch: whether it is conditional, and its target.
fn branch(insn: &Insn) -> Option<(bool, u64)> {
    #[cfg(target_arch = "x86_64")]
    let conditional = insn
        .mnemonic
        .starts_with('j')
        .then_some(insn.mnemonic != "jmp")?;
    #[cfg(target_arch = "aarch64")]
    let conditional = match insn.mnemonic.as_str() {
        "b" => false,
        "cbz" | "cbnz" | "tbz" | "tbnz" => true,
        m if m.starts_with("b.") => true,
        _ => return None,
    };
    // x86: `jne 0x3c`; aarch64: `cbz x0, 3c <.data+0x3c>`.
    let target = insn
        .operands
        .split('<')
        .next()?
        .split([',', ' '])
        .rev()
        .find(|op| !op.is_empty())?;
    let target = u64::from_str_radix(target.trim_start_matches("0x"), 16).ok()?;
    Some((conditional, target))
}

/// Instructions one iteration of the hottest loop of `code` executes: the loop is the target
/// of its last backward conditional branch up to that branch (`objdump`); a conditional branch
/// forward inside the loop is taken (it skips a cold overflow undo), one leaving it is not.
/// `None` without a backward branch.
fn loop_body_instructions(code: &[u8]) -> Option<usize> {
    let insns = disassemble(code);
    let branches: Vec<Option<(bool, u64)>> = insns.iter().map(branch).collect();
    let (end, head) = branches.iter().enumerate().rev().find_map(|(k, b)| {
        b.filter(|&(cond, t)| cond && t < insns[k].addr)
            .map(|(_, t)| (k, t))
    })?;
    let end_addr = insns[end].addr;
    let mut k = insns.iter().position(|insn| insn.addr == head)?;
    let mut n = 1;
    while k != end {
        k = match branches[k] {
            // Forward inside the loop only, so the walk ends.
            Some((_, t)) if t > insns[k].addr && t <= end_addr => {
                insns.iter().position(|insn| insn.addr == t)?
            }
            Some((false, _)) => return None,
            _ => k + 1,
        };
        n += 1;
    }
    Some(n)
}

/// Self tail-recursive loops get typed phis (an entry test proves the type, the back edges carry
/// it), a rotated head (no `jmp` per iteration) and loop-carried values in the phi's register; the
/// static loop bodies stay at their measured instruction counts.
#[test]
fn self_loop_heads_are_typed_rotated_and_tight() {
    let ebin = otp_stdlib_ebin().expect("OTP lib dir from erl");
    let lists = std::fs::read(ebin.join("lists.beam")).expect("lists.beam");
    let src = r#"-module(tier2_cg_loops).
-export([ints/2, rev/2, len/2, tl2/2, shape/2, mem/2, vac/2, ext/2]).
ints(0, Acc) -> Acc;
ints(N, Acc) -> ints(N - 1, Acc + N).
rev([H | T], Acc) -> rev(T, [H | Acc]);
rev([], Acc) -> Acc.
len([_ | T], N) -> len(T, N + 1);
len([], N) -> N.
tl2(0, {A, B}) -> A + B;
tl2(N, {A, B}) -> tl2(N - 1, {B, A + 1}).
shape(0, X) -> X;
shape(N, X) when is_integer(X) -> shape(N - 1, X + 1);
shape(N, [_ | T]) -> shape(N - 1, T);
shape(N, X) -> shape(N - 1, {X}).
mem(X, [X | _]) -> true;
mem(X, [_ | T]) -> mem(X, T);
mem(_, []) -> false.
vac(0, X) -> X;
vac(N, X) when is_integer(X) -> vac(N - 1, [X]).
ext(0, Acc) -> Acc;
ext(N, Acc) -> ?MODULE:ext(N - 1, Acc + N).
"#;
    let dir = std::env::temp_dir().join(format!("arinsal-tier2-cg-loops-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("tier2_cg_loops.erl"), src).unwrap();
    let comp = std::process::Command::new("erlc")
        .arg("-o")
        .arg(&dir)
        .arg(dir.join("tier2_cg_loops.erl"))
        .output_polled()
        .expect("erlc");
    assert!(
        comp.status.success(),
        "{}",
        String::from_utf8_lossy(&comp.stderr)
    );
    let user = std::fs::read(dir.join("tier2_cg_loops.beam")).unwrap();
    drop(std::fs::remove_dir_all(&dir));

    // The instructions one iteration executes on x86-64 and on aarch64 (which fuses tests
    // into its branches, and loads an address before comparing it).
    let body = |x86: usize, aarch64: usize| {
        Some(if cfg!(target_arch = "x86_64") {
            x86
        } else {
            aarch64
        })
    };
    // (module, name, arity, typed phis, rotated, instructions one iteration executes).
    for (beam, name, arity, typed, rotated, body) in [
        (&lists, "sum", 2, 1, true, body(11, 10)),
        // `N` is tested to start at zero or above: `N - 1` needs no overflow test.
        (&user, "ints", 2, 2, true, body(9, 9)),
        (&user, "rev", 2, 0, true, body(13, 11)),
        (&user, "len", 2, 1, true, body(7, 6)),
        (&user, "tl2", 2, 2, true, None),
        // `X` comes back as an integer, a tail or a tuple: only `N` is typed.
        (&user, "shape", 2, 1, true, None),
        (&user, "mem", 2, 0, true, None),
        // Typed `X` (a cons on the back edge) would leave no back edge: nothing typed.
        (&user, "vac", 2, 0, true, None),
        // `ints/2` through its export: the back edge first tests the export's address (4).
        (&user, "ext", 2, 2, true, body(14, 15)),
    ] {
        let (ir, stats, base, region) = lower_named_both_ways(beam, name, arity);
        assert!(ir.self_loop_head.is_some(), "{name}/{arity}: a self loop");
        let n = loop_body_instructions(&region);
        eprintln!(
            "  {name}/{arity}: typed phis={}, rotated={}, loop body={n:?} insns, region={:?}, \
             baseline={:?}",
            stats.loop_typed_phis,
            stats.loop_rotated,
            count_instructions(&region),
            count_instructions(&base),
        );
        assert_eq!(stats.loop_typed_phis, typed, "{name}/{arity}: typed phis");
        assert_eq!(stats.loop_rotated, rotated, "{name}/{arity}: rotated");
        if let Some(want) = body {
            assert_eq!(n, Some(want), "{name}/{arity}: static loop body");
        }
    }
}

/// The install rule per path. A loop whose iteration stays in the region removes work on that path
/// and installs; `lists:foldl_1/3`, whose every iteration leaves for the baseline at the fun call,
/// the body-recursive `fib/1` and `lists:map/2`, whose recursion leaves at the self call,
/// `lists:foldl/3` and `call/1` (a path calls out), `mixed/2` (one iteration calls out every time)
/// and the merges of `lists:sort/1` (each round of their recursion through sibling functions enters
/// at the entry) do not.
#[test]
fn install_rule_admits_regions_that_remove_work_on_a_hot_path() {
    let ebin = otp_stdlib_ebin().expect("OTP lib dir from erl");
    let lists = std::fs::read(ebin.join("lists.beam")).expect("lists.beam");
    let src = r#"-module(tier2_cg_rule).
-export([ints/2, rev/2, len/2, fib/1, leaf/1, call/1, mixed/2]).
ints(0, Acc) -> Acc;
ints(N, Acc) -> ints(N - 1, Acc + N).
rev([H | T], Acc) -> rev(T, [H | Acc]);
rev([], Acc) -> Acc.
len([_ | T], N) -> len(T, N + 1);
len([], N) -> N.
fib(N) when N < 2 -> N;
fib(N) -> fib(N - 1) + fib(N - 2).
leaf(X) when is_integer(X), X > 0 -> X + 1;
leaf(X) when is_integer(X) -> X - 1.
call(X) when is_integer(X) -> X + 1;
call(X) -> erlang:display(X).
mixed([H | T], N) when is_integer(H) -> mixed(T, N + H);
mixed([H | T], N) -> erlang:display(H), mixed(T, N);
mixed([], N) -> N.
"#;
    let dir = std::env::temp_dir().join(format!("arinsal-tier2-cg-rule-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("tier2_cg_rule.erl"), src).unwrap();
    let comp = std::process::Command::new("erlc")
        .arg("-o")
        .arg(&dir)
        .arg(dir.join("tier2_cg_rule.erl"))
        .output_polled()
        .expect("erlc");
    assert!(
        comp.status.success(),
        "{}",
        String::from_utf8_lossy(&comp.stderr)
    );
    let user = std::fs::read(dir.join("tier2_cg_rule.beam")).unwrap();
    drop(std::fs::remove_dir_all(&dir));

    // (module, name, arity, installs).
    for (beam, name, arity, installs) in [
        (&lists, "sum", 2, true),
        (&user, "ints", 2, true),
        (&user, "rev", 2, true),
        (&user, "len", 2, true),
        (&lists, "foldl_1", 3, false),
        (&lists, "foldl", 3, false),
        (&lists, "map", 2, false),
        // `lists:sort/1`'s merges recurse through sibling functions (`merge3_1` tail-calls
        // `merge3_21`, which calls it back): every round enters at the entry and pays its check.
        (&lists, "merge3_1", 6, false),
        (&lists, "split_2_1", 6, false),
        (&user, "fib", 1, false),
        // Covered on every path, but `erlc` already removed every test it could prove.
        (&user, "leaf", 1, false),
        (&user, "call", 1, false),
        (&user, "mixed", 2, false),
    ] {
        let verdict = installed_verdict(beam, name, arity);
        eprintln!("  {name}/{arity}: {verdict:?}");
        assert_eq!(verdict.admits(), installs, "{name}/{arity}: {verdict:?}");
    }
}

/// A body recursion that builds a list lowers to a loop with no frame: the region pushes no return
/// address and allocates no stack per element (its only stack writes are the exits' frame
/// rebuilds), its self loop is rotated, and the install rule admits it.
#[test]
fn cons_loop_lowers_to_a_frameless_loop() {
    use arinsal_beamops::beam_opcodes as ops;
    use arinsal_tier2::cons_loop::ConsLoop;
    let src = include_str!("../../vm/tests/fixtures/lev.erl");
    let dir = std::env::temp_dir().join(format!("arinsal-tier2-lev-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("lev.erl"), src).unwrap();
    let comp = std::process::Command::new("erlc")
        .arg("-o")
        .arg(&dir)
        .arg(dir.join("lev.erl"))
        .output_polled()
        .expect("erlc on PATH");
    assert!(comp.status.success());
    let beam = std::fs::read(dir.join("lev.beam")).unwrap();
    drop(std::fs::remove_dir_all(&dir));

    let jit = test_jit();
    let (replayed, _area, _source) = common::recorded(jit, &beam);
    let index = ModuleIndex::new(&replayed.image);
    let placeholders = Placeholders::of(&replayed.stp.beam);
    let mut fake_labels: HashMap<u32, usize> = HashMap::new();
    for op in &replayed.image.ops {
        if matches!(
            op.specific,
            ops::op_label_L | ops::op_aligned_label_Lt | ops::op_i_func_info_IaaI
        ) && let Some(arg) = op.args.first()
        {
            fake_labels.insert(arg.val as u32, 0x2000_0000 + op.code.start as usize);
        }
    }
    let name_word = Term::atom(global_atoms().intern("row_body").unwrap()).tagged_word();
    let fi = (0..replayed.image.functions.len())
        .find(|&i| {
            replayed.image.function_ops(i).iter().any(|op| {
                op.specific == ops::op_i_func_info_IaaI
                    && op.args[2].val == name_word
                    && op.args[3].val == 5
            })
        })
        .expect("row_body/5");
    let (mut ir, build_stats) = index
        .build_function_with_stats(&replayed.image, fi)
        .expect("build ir");
    ConsLoop::detect(&ir)
        .expect("row_body/5 builds its row front to back")
        .into_loop(&mut ir);
    let (stats, region) = arinsal_beamjit::with_function_assembler(jit, &replayed.stp, |ba| {
        let stats = emit_ir_into_assembler(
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
        .map(|(stats, ..)| stats)
        .expect("lower row_body/5");
        let end = code_offset(ba);
        ba.emit_dispatch_table();
        (stats, placed_code(ba, &placeholders)[..end].to_vec())
    });
    eprintln!("{stats:?}");
    assert!(stats.loop_rotated, "rotated self loop");
    // `Diag` and `Left`: `Left` is the last element, a `min` of small sums, small in the region.
    assert!(
        stats.loop_typed_phis >= 2,
        "typed phis: {}",
        stats.loop_typed_phis
    );
    assert!(stats.paths.admits(), "install rule: {:?}", stats.paths);
    let insns = disassemble(&region);
    let text: String = insns
        .iter()
        .map(|i| format!("{:5x}: {} {}\n", i.addr, i.mnemonic, i.operands))
        .collect();
    eprintln!("{text}");
    // No frame: `allocate`'s stack pointer decrement by an immediate appears only in the exits'
    // rebuild, by a register (x86: `sub rsp`; aarch64: `sub E`, x20).
    #[cfg(target_arch = "x86_64")]
    let frame = |i: &Insn| {
        i.mnemonic.starts_with("sub")
            && i.operands.starts_with('$')
            && i.operands.ends_with(",%rsp")
    };
    #[cfg(target_arch = "aarch64")]
    let frame = |i: &Insn| i.mnemonic == "sub" && i.operands.starts_with("x20, x20, #");
    assert!(!insns.iter().any(frame), "{text}");
    // One return: every path (the loop end's complete list, its rebuild for a collection, the
    // base clause's, the partial return) joins the region's return loop, whose `ret` leaves at
    // the first frame it did not elide; scheduling out on the way back leaves through the
    // global `dispatch_return` with `c_p->i` at the region's resume point, not through a `ret`.
    assert_eq!(
        insns.iter().filter(|i| i.mnemonic == "ret").count(),
        1,
        "{text}"
    );
}

/// erts tests the heap at every `allocate` even when it asks for no words
/// (`instr_common.cpp` `emit_gc_test`: `S_RESERVED` above `HTOP`), as at
/// `allocate 0,1` before a tail-called BIF. Only a dominating test of the span covers it,
/// never the span's start. The BIF's point follows the frame, so the region stops there,
/// with the frame built, before the `deallocate` it does not cover.
#[test]
fn hand_ir_zero_word_allocate_keeps_its_heap_test() {
    let mut ir = base_ir(1);
    let v0 = ir.params[0].1;
    let mut before_bif = ir.reexecs[0].clone();
    before_bif.id = ReexecId(1);
    before_bif.kind = ReexecKind::BeforeOpaque;
    before_bif.baseline_pc = 0x40;
    ir.reexecs.push(before_bif);
    ir.blocks = vec![Block {
        id: BlockId(0),
        beam_label: Some(2),
        is_loop_header: false,
        facts: smallvec![],
        phis: Vec::new(),
        insts: vec![
            IrInst {
                dst: None,
                op: IrOp::Reexec(ReexecId(0)),
                baseline_pc: 0x30,
            },
            IrInst {
                dst: None,
                op: IrOp::Allocate {
                    slots: 0,
                    heap_words: 0,
                    live: 1,
                },
                baseline_pc: 0x38,
            },
            IrInst {
                dst: None,
                op: IrOp::Reexec(ReexecId(1)),
                baseline_pc: 0x40,
            },
            IrInst {
                dst: None,
                op: IrOp::Deallocate { slots: 0 },
                baseline_pc: 0x48,
            },
        ],
        term: Terminator::Return(v0),
        removed_checks: 0,
    }];
    let (stats, _) = lower_hand_ir(&ir, &HashMap::new());
    assert_eq!(
        (stats.heap_checks_emitted, stats.heap_checks_combined),
        (1, 0)
    );
}
