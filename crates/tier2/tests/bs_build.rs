//! Unit, target-loop, and corpus tests of binary matching and opaque construction ops in the
//! tier-2 IR builder and their type facts.

mod common;
use arinsal_opt_ir::{
    BSF_SIGNED, Block, BlockId, BsSize, FunctionIr, IrInst, IrOp, ReexecId, ReexecKind,
    ReexecPoint, Terminator, TypeFact, ValueId, ValueInfo, ValueKind,
};
use arinsal_term::{Term, global_atoms};
use arinsal_test_child::CommandExt as _;
use arinsal_tier2::build::{BuildError, ModuleIndex};
use arinsal_tier2::facts::optimize_ir;
use arinsal_tier2::image::ModuleImage;
use similar_asserts::assert_eq;
use smallvec::{SmallVec, smallvec};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn test_jit() -> &'static arinsal_beamjit::BeamJit {
    arinsal_vm::nif_test_support::erl_init_test_runtime();
    arinsal_vm::erts_bga()
}

fn atom_name(word: u64) -> Option<String> {
    let atom = Term::from_immed_word(word)?.as_atom()?;
    Some(global_atoms().text(atom).to_owned())
}

fn otp_lib_dir(app: &str) -> Option<PathBuf> {
    let mut cmd = arinsal_test_child::timeout();
    cmd.args([
        "30",
        "erl",
        "-noshell",
        "-eval",
        &format!("io:format(\"~s\", [code:lib_dir({app})]), halt()."),
    ]);
    let out = cmd.output_polled().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!s.is_empty()).then(|| PathBuf::from(s).join("ebin"))
}

fn replay_beam(bytes: &[u8]) -> (ModuleImage, ModuleIndex) {
    let jit = test_jit();
    let (recorded, _area, _source) = common::recorded(jit, bytes);
    let image = recorded.image;
    let index = ModuleIndex::new(&image);
    (image, index)
}

fn find_function(image: &ModuleImage, func: &str, arity: u16) -> Option<usize> {
    let target_atom = global_atoms().intern(func).ok()?;
    let target_word = Term::atom(target_atom).tagged_word();
    for i in 0..image.functions.len() {
        for op in image.function_ops(i) {
            if op.specific == arinsal_beamops::beam_opcodes::op_i_func_info_IaaI
                && op.args[2].val == target_word
                && op.args[3].val == u64::from(arity)
            {
                return Some(i);
            }
        }
    }
    None
}

fn build_named(bytes: &[u8], func: &str, arity: u16) -> FunctionIr {
    let (image, index) = replay_beam(bytes);
    let fi = find_function(&image, func, arity)
        .unwrap_or_else(|| panic!("function {func}/{arity} not found in image"));
    let ir = index
        .build_function(&image, fi)
        .unwrap_or_else(|e| panic!("build {func}/{arity} failed: {e}"));
    ir.verify().unwrap_or_else(|e| {
        panic!(
            "verify {func}/{arity} failed: {e:?}\n{}",
            ir.dump(atom_name)
        )
    });
    ir
}

fn compile_erl(module: &str, src: &str) -> Option<Vec<u8>> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tmp/tier2_bs_build_test_erl")
        .join(format!("{module}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    let erl_path = dir.join(format!("{module}.erl"));
    let beam_path = dir.join(format!("{module}.beam"));
    std::fs::write(&erl_path, src).ok()?;
    let mut cmd = arinsal_test_child::timeout();
    cmd.args(["30", "erlc", "-o"]).arg(&dir).arg(&erl_path);
    let out = cmd.output_polled().ok()?;
    let bytes = out
        .status
        .success()
        .then(|| std::fs::read(&beam_path).ok())
        .flatten();
    drop(std::fs::remove_dir_all(&dir));
    bytes
}

#[test]
fn bs_ops_unit_decode_ssa_facts() {
    let src = r#"
-module(tier2_bs_ops).
-export([
    fixed_int_and_eq/1,
    big_int_64/1,
    fixed_bin_and_tail/1,
    dyn_int/1,
    dyn_bin_and_tail/1,
    bin_all_unit/1,
    get_float/1,
    dyn_skip/1,
    backtrack_pos/1,
    match_long_str/1,
    utf8_ops/1,
    utf16_ops/1,
    utf32_ops/1,
    create_bin/2,
    writable_comp/1
]).

fixed_int_and_eq(<<A:16/little-signed, 42:8, _:8, Rest/binary>>) -> {A, Rest};
fixed_int_and_eq(_) -> nomatch.

big_int_64(<<X:64/unsigned>>) -> X;
big_int_64(_) -> nomatch.

fixed_bin_and_tail(<<B:4/binary, Rest/binary>>) -> {B, Rest};
fixed_bin_and_tail(_) -> nomatch.

dyn_int(<<N:8, V:N/integer-signed, Rest/binary>>) -> {V, Rest};
dyn_int(_) -> nomatch.

dyn_bin_and_tail(<<N:8, B:N/binary, Rest/binary>>) -> {B, Rest};
dyn_bin_and_tail(_) -> nomatch.

bin_all_unit(<<B/binary>>) -> B;
bin_all_unit(_) -> nomatch.

get_float(<<F:64/float, Rest/binary>>) -> {F, Rest};
get_float(_) -> nomatch.

dyn_skip(<<N:8, _:N/binary, Rest/binary>>) -> Rest;
dyn_skip(_) -> nomatch.

backtrack_pos(<<X:16, Rest/binary>>) when X > 100 -> {big, X, Rest};
backtrack_pos(<<A:8, B:8, Rest/binary>>) -> {pair, A, B, Rest};
backtrack_pos(_) -> nomatch.

match_long_str(<<"hello_world_long_prefix", Rest/binary>>) -> Rest;
match_long_str(_) -> nomatch.

utf8_ops(<<C/utf8, _/utf8, Rest/binary>>) -> {C, Rest};
utf8_ops(_) -> nomatch.

utf16_ops(<<C/utf16-big, _/utf16-little, Rest/binary>>) -> {C, Rest};
utf16_ops(_) -> nomatch.

utf32_ops(<<C/utf32-big, Rest/binary>>) -> {C, Rest};
utf32_ops(_) -> nomatch.

create_bin(A, B) -> <<A:8, B/binary, "abc">>.

writable_comp(Bin) -> << <<(X + 1):8>> || <<X:8>> <= Bin >>.
"#;
    let bytes = compile_erl("tier2_bs_ops", src).expect("erlc compiles the test module");

    // 1. fixed_int_and_eq: BsStartMatch(MatchCtx, heap=ERL_SUB_BITS_SIZE 5), BsEnsureAtLeast, BsGetInteger(16b small),
    //    BsMatchEq, BsSkip, BsGetTail(heap=BUILD_SUB_BITSTRING_HEAP_NEED 10).
    let ir = build_named(&bytes, "fixed_int_and_eq", 1);
    let insts: Vec<&IrInst> = ir.blocks.iter().flat_map(|b| &b.insts).collect();
    assert!(insts.iter().any(|i| {
        matches!(i.op, IrOp::BsStartMatch { heap_need: 5, .. })
            && i.dst
                .is_some_and(|d| ir.values[d.index()].kind == ValueKind::MatchCtx)
    }));
    assert!(
        insts
            .iter()
            .any(|i| matches!(i.op, IrOp::BsEnsureAtLeast { .. }))
    );
    assert!(insts.iter().any(|i| {
        matches!(
            i.op,
            IrOp::BsGetInteger {
                size: BsSize::ConstBits(16),
                checked: false,
                heap_need: 0,
                ..
            }
        ) && i
            .dst
            .is_some_and(|d| ir.values[d.index()].ty.always_small())
    }));
    assert!(insts.iter().any(|i| matches!(
        i.op,
        IrOp::BsMatchEq {
            bits: 8,
            value: 42,
            ..
        }
    )));
    assert!(insts.iter().any(|i| matches!(
        i.op,
        IrOp::BsSkip {
            size: BsSize::ConstBits(8),
            checked: false,
            ..
        }
    )));
    assert!(
        insts
            .iter()
            .any(|i| matches!(i.op, IrOp::BsGetTail { heap_need: 10, .. }))
    );

    // 2. big_int_64: 64-bit unsigned integer has heap_need == 2 (bignum) and is NOT always_small.
    let ir = build_named(&bytes, "big_int_64", 1);
    let insts: Vec<&IrInst> = ir.blocks.iter().flat_map(|b| &b.insts).collect();
    assert!(
        insts
            .iter()
            .any(|i| matches!(i.op, IrOp::BsEnsureExactly { bits: 64, .. }))
    );
    assert!(insts.iter().any(|i| {
        matches!(
            i.op,
            IrOp::BsGetInteger {
                size: BsSize::ConstBits(64),
                heap_need: 2,
                ..
            }
        ) && i
            .dst
            .is_some_and(|d| !ir.values[d.index()].ty.always_small())
    }));

    // 3. fixed_bin_and_tail: BsGetBinary(32b, heap_need > 0) + BsGetTail.
    let ir = build_named(&bytes, "fixed_bin_and_tail", 1);
    let insts: Vec<&IrInst> = ir.blocks.iter().flat_map(|b| &b.insts).collect();
    assert!(insts.iter().any(|i| matches!(
        i.op,
        IrOp::BsGetBinary { size: BsSize::ConstBits(32), checked: false, heap_need, .. } if heap_need >= 3
    )));

    // 4. dyn_int: BsGetInteger with Dynamic size, checked == true.
    let ir = build_named(&bytes, "dyn_int", 1);
    let insts: Vec<&IrInst> = ir.blocks.iter().flat_map(|b| &b.insts).collect();
    assert!(insts.iter().any(|i| matches!(
        i.op,
        IrOp::BsGetInteger {
            size: BsSize::Dynamic { .. },
            checked: true,
            ..
        }
    )));

    // 5. dyn_bin_and_tail: BsGetBinary(Dynamic) + BsGetTail.
    let ir = build_named(&bytes, "dyn_bin_and_tail", 1);
    let insts: Vec<&IrInst> = ir.blocks.iter().flat_map(|b| &b.insts).collect();
    assert!(insts.iter().any(|i| matches!(
        i.op,
        IrOp::BsGetBinary {
            size: BsSize::Dynamic { unit: 8, .. },
            checked: true,
            ..
        }
    )));
    assert!(insts.iter().any(|i| matches!(i.op, IrOp::BsGetTail { .. })));

    // 6. bin_all_unit: builds & verifies.
    let _ir = build_named(&bytes, "bin_all_unit", 1);

    // 7. get_float: BsGetFloat(heap_need == 2, TypeFact::FLOAT).
    let ir = build_named(&bytes, "get_float", 1);
    let insts: Vec<&IrInst> = ir.blocks.iter().flat_map(|b| &b.insts).collect();
    assert!(insts.iter().any(|i| {
        matches!(i.op, IrOp::BsGetFloat { heap_need: 2, .. })
            && i.dst
                .is_some_and(|d| ir.values[d.index()].ty == TypeFact::FLOAT)
    }));

    // 8. dyn_skip: BsSkip(Dynamic, checked == true).
    let ir = build_named(&bytes, "dyn_skip", 1);
    let insts: Vec<&IrInst> = ir.blocks.iter().flat_map(|b| &b.insts).collect();
    assert!(insts.iter().any(|i| matches!(
        i.op,
        IrOp::BsSkip {
            size: BsSize::Dynamic { unit: 8, .. },
            checked: true,
            ..
        }
    )));

    // 9. backtrack_pos: BsGetPosition + BsSetPosition.
    let ir = build_named(&bytes, "backtrack_pos", 1);
    let insts: Vec<&IrInst> = ir.blocks.iter().flat_map(|b| &b.insts).collect();
    assert!(insts.iter().any(|i| {
        matches!(i.op, IrOp::BsGetPosition { .. })
            && i.dst
                .is_some_and(|d| ir.values[d.index()].ty.always_small())
    }));
    assert!(
        insts
            .iter()
            .any(|i| matches!(i.op, IrOp::BsSetPosition { .. }))
    );

    // 10. match_long_str: BsMatchString.
    let ir = build_named(&bytes, "match_long_str", 1);
    let insts: Vec<&IrInst> = ir.blocks.iter().flat_map(|b| &b.insts).collect();
    assert!(
        insts
            .iter()
            .any(|i| matches!(i.op, IrOp::BsMatchString { .. }))
    );

    // 11. utf8_ops: BsGetUtf8 (small 0..=0x10FFFF) + BsSkipUtf8.
    let ir = build_named(&bytes, "utf8_ops", 1);
    let insts: Vec<&IrInst> = ir.blocks.iter().flat_map(|b| &b.insts).collect();
    assert!(insts.iter().any(|i| {
        matches!(i.op, IrOp::BsGetUtf8 { .. })
            && i.dst
                .is_some_and(|d| ir.values[d.index()].ty == TypeFact::small(0, 0x10_FFFF))
    }));
    assert!(
        insts
            .iter()
            .any(|i| matches!(i.op, IrOp::BsSkipUtf8 { .. }))
    );

    // 12. utf16_ops: BsGetUtf16 + BsSkipUtf16.
    let ir = build_named(&bytes, "utf16_ops", 1);
    let insts: Vec<&IrInst> = ir.blocks.iter().flat_map(|b| &b.insts).collect();
    assert!(insts.iter().any(|i| {
        matches!(i.op, IrOp::BsGetUtf16 { .. })
            && i.dst
                .is_some_and(|d| ir.values[d.index()].ty == TypeFact::small(0, 0x10_FFFF))
    }));
    assert!(
        insts
            .iter()
            .any(|i| matches!(i.op, IrOp::BsSkipUtf16 { .. }))
    );

    // 13. utf32_ops: BsValidateUnicodeRetract.
    let ir = build_named(&bytes, "utf32_ops", 1);
    let insts: Vec<&IrInst> = ir.blocks.iter().flat_map(|b| &b.insts).collect();
    assert!(
        insts
            .iter()
            .any(|i| matches!(i.op, IrOp::BsValidateUnicodeRetract { .. }))
    );

    // 14. create_bin: opaque impure BsCreateBin followed by AfterImpure ReexecPoint.
    let ir = build_named(&bytes, "create_bin", 2);
    let insts: Vec<&IrInst> = ir.blocks.iter().flat_map(|b| &b.insts).collect();
    assert!(
        insts
            .iter()
            .any(|i| matches!(i.op, IrOp::BsCreateBin { .. }) && i.op.is_impure())
    );
    assert!(ir.reexecs.iter().any(|r| r.kind == ReexecKind::AfterImpure));

    // 15. writable_comp: BsInitWritable + comprehension helper all build & verify.
    let (image, index) = replay_beam(&bytes);
    let mut saw_writable = false;
    for fi in 0..image.functions.len() {
        let ir = index.build_function(&image, fi).expect("build helper");
        ir.verify().expect("verify helper");
        if ir
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .any(|i| matches!(i.op, IrOp::BsInitWritable { .. }))
        {
            saw_writable = true;
        }
    }
    assert!(
        saw_writable,
        "expected BsInitWritable in binary comprehension"
    );
}

#[test]
fn bs_ensure_at_least_dominates_reads_facts() {
    // Hand-built IR:
    //   B0: reexec R0; bs_ensure_at_least(v0, 64, 1) -> R0;
    //       bs_ensure_at_least(v0, 32, 1) -> R0;            // redundant -> eliminated!
    //       v1 = bs_get_integer[checked](v0, 32b unsigned); // dominated -> checked=false, small!
    //       v2 = bs_get_integer[checked](v0, 32b signed);   // dominated -> checked=false, small!
    //       v3 = bs_get_integer[checked](v0, 8b unsigned);  // 0 bits left -> stays checked=true!
    //       v4 = bs_get_integer[unchecked](v0, 59b unsigned); // <= 59 bits -> always_small!
    //       v5 = bs_get_integer[unchecked](v0, 60b unsigned); // 60 bits unsigned -> NOT small!
    //       v6 = bs_get_integer[unchecked](v0, 60b signed);   // 60 bits signed -> always_small!
    //       return v1
    let mut ir = FunctionIr {
        module: 0,
        function: 0,
        arity: 1,
        func_label: 1,
        entry_label: 2,
        entry: BlockId(0),
        self_loop_head: None,
        cons_loop: None,
        params: vec![(0, ValueId(0))],
        consts: Vec::new(),
        values: vec![
            ValueInfo {
                kind: ValueKind::MatchCtx,
                type_index: 0,
                ty: TypeFact::BITSTRING,
            },
            ValueInfo {
                kind: ValueKind::Tagged,
                type_index: 0,
                ty: TypeFact::ANY,
            },
            ValueInfo {
                kind: ValueKind::Tagged,
                type_index: 0,
                ty: TypeFact::ANY,
            },
            ValueInfo {
                kind: ValueKind::Tagged,
                type_index: 0,
                ty: TypeFact::ANY,
            },
            ValueInfo {
                kind: ValueKind::Tagged,
                type_index: 0,
                ty: TypeFact::ANY,
            },
            ValueInfo {
                kind: ValueKind::Tagged,
                type_index: 0,
                ty: TypeFact::ANY,
            },
            ValueInfo {
                kind: ValueKind::Tagged,
                type_index: 0,
                ty: TypeFact::ANY,
            },
        ],
        reexecs: vec![ReexecPoint {
            id: ReexecId(0),
            kind: ReexecKind::RegionEntry,
            block: BlockId(0),
            baseline_pc: 0,
            fcalls_delta: 0,
            frame_size: 0,
            regs: smallvec![(0, ValueId(0))],
            cached: SmallVec::new(),
        }],
        blocks: vec![Block {
            id: BlockId(0),
            beam_label: Some(2),
            is_loop_header: false,
            facts: SmallVec::new(),
            removed_checks: 0,
            phis: Vec::new(),
            insts: vec![
                IrInst {
                    dst: None,
                    op: IrOp::Reexec(ReexecId(0)),
                    baseline_pc: 0,
                },
                IrInst {
                    dst: None,
                    op: IrOp::BsEnsureAtLeast {
                        cursor: None,
                        ctx: ValueId(0),
                        bits: 64,
                        unit: 1,
                        reexec: Some(ReexecId(0)),
                    },
                    baseline_pc: 4,
                },
                IrInst {
                    dst: None,
                    op: IrOp::BsEnsureAtLeast {
                        cursor: None,
                        ctx: ValueId(0),
                        bits: 32,
                        unit: 1,
                        reexec: Some(ReexecId(0)),
                    },
                    baseline_pc: 8,
                },
                IrInst {
                    dst: Some(ValueId(1)),
                    op: IrOp::BsGetInteger {
                        cursor: None,
                        ctx: ValueId(0),
                        size: BsSize::ConstBits(32),
                        flags: 0,
                        live: 1,
                        heap_need: 0,
                        checked: true,
                        reexec: Some(ReexecId(0)),
                    },
                    baseline_pc: 12,
                },
                IrInst {
                    dst: Some(ValueId(2)),
                    op: IrOp::BsGetInteger {
                        cursor: None,
                        ctx: ValueId(0),
                        size: BsSize::ConstBits(32),
                        flags: BSF_SIGNED,
                        live: 2,
                        heap_need: 0,
                        checked: true,
                        reexec: Some(ReexecId(0)),
                    },
                    baseline_pc: 16,
                },
                IrInst {
                    dst: Some(ValueId(3)),
                    op: IrOp::BsGetInteger {
                        cursor: None,
                        ctx: ValueId(0),
                        size: BsSize::ConstBits(8),
                        flags: 0,
                        live: 3,
                        heap_need: 0,
                        checked: true,
                        reexec: Some(ReexecId(0)),
                    },
                    baseline_pc: 20,
                },
                IrInst {
                    dst: Some(ValueId(4)),
                    op: IrOp::BsGetInteger {
                        cursor: None,
                        ctx: ValueId(0),
                        size: BsSize::ConstBits(59),
                        flags: 0,
                        live: 4,
                        heap_need: 0,
                        checked: false,
                        reexec: None,
                    },
                    baseline_pc: 24,
                },
                IrInst {
                    dst: Some(ValueId(5)),
                    op: IrOp::BsGetInteger {
                        cursor: None,
                        ctx: ValueId(0),
                        size: BsSize::ConstBits(60),
                        flags: 0,
                        live: 5,
                        heap_need: 2,
                        checked: false,
                        reexec: None,
                    },
                    baseline_pc: 28,
                },
                IrInst {
                    dst: Some(ValueId(6)),
                    op: IrOp::BsGetInteger {
                        cursor: None,
                        ctx: ValueId(0),
                        size: BsSize::ConstBits(60),
                        flags: BSF_SIGNED,
                        live: 6,
                        heap_need: 2,
                        checked: false,
                        reexec: None,
                    },
                    baseline_pc: 32,
                },
            ],
            term: Terminator::Return(ValueId(1)),
        }],
    };
    ir.verify().expect("initial verify");
    let stats = optimize_ir(&mut ir);
    ir.verify().expect("post-optimize verify");

    assert_eq!(
        stats.guards_eliminated, 1,
        "redundant ensure_at_least 32 eliminated"
    );
    let insts = &ir.blocks[0].insts;
    let ensure_count = insts
        .iter()
        .filter(|i| matches!(i.op, IrOp::BsEnsureAtLeast { .. }))
        .count();
    assert_eq!(ensure_count, 1);

    // v1 (32b) and v2 (32b) dominated by ensure_at_least(64) -> checked=false!
    assert!(matches!(
        insts.iter().find(|i| i.dst == Some(ValueId(1))).unwrap().op,
        IrOp::BsGetInteger {
            checked: false,
            reexec: None,
            ..
        }
    ));
    assert!(matches!(
        insts.iter().find(|i| i.dst == Some(ValueId(2))).unwrap().op,
        IrOp::BsGetInteger {
            checked: false,
            reexec: None,
            ..
        }
    ));
    // v3 (8b after 64b consumed) -> stays checked=true!
    assert!(matches!(
        insts.iter().find(|i| i.dst == Some(ValueId(3))).unwrap().op,
        IrOp::BsGetInteger {
            checked: true,
            reexec: Some(_),
            ..
        }
    ));

    // Small-integer width facts:
    assert!(ir.values[1].ty.always_small());
    assert!(ir.values[2].ty.always_small());
    assert!(ir.values[4].ty.always_small(), "59b unsigned fits in small");
    assert!(
        !ir.values[5].ty.always_small(),
        "60b unsigned can exceed MAX_SMALL"
    );
    assert!(
        ir.values[6].ty.always_small(),
        "60b signed fits in [MIN_SMALL, MAX_SMALL]"
    );
}

#[test]
fn json_hot_functions_ir() {
    let ebin = otp_lib_dir("stdlib").expect("OTP lib dir from erl");
    let bytes = std::fs::read(ebin.join("json.beam")).expect("read json.beam");

    let ir_ascii = build_named(&bytes, "string_ascii", 7);
    eprintln!(
        "=== ir_info: json:string_ascii/7 ===\n{}",
        ir_ascii.dump(atom_name)
    );
    assert!(ir_ascii.self_loop_head.is_some());
    assert!(
        ir_ascii
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .any(|i| matches!(
                i.op,
                IrOp::BsEnsureAtLeast {
                    bits: 56,
                    unit: 1,
                    ..
                }
            ))
    );
    assert!(
        ir_ascii
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .any(|i| matches!(
                i.op,
                IrOp::BsGetInteger {
                    size: BsSize::ConstBits(56),
                    checked: false,
                    heap_need: 0,
                    ..
                }
            ) && i.dst.is_some_and(
                |d| ir_ascii.values[d.index()].ty == TypeFact::small(0, (1i64 << 56) - 1)
            ))
    );
    assert!(
        ir_ascii
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .any(|i| matches!(i.op, IrOp::BsGetPosition { .. }))
    );
    assert!(
        ir_ascii
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .any(|i| matches!(i.op, IrOp::BsSetPosition { .. }))
    );

    let ir_str = build_named(&bytes, "string", 7);
    eprintln!("=== ir_info: json:string/7 ===\n{}", ir_str.dump(atom_name));
    assert!(
        ir_str
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .any(|i| matches!(
                i.op,
                IrOp::BsEnsureAtLeast {
                    bits: 8,
                    unit: 1,
                    ..
                }
            ))
    );
    assert!(ir_str.blocks.iter().flat_map(|b| &b.insts).any(|i| {
        matches!(
            i.op,
            IrOp::BsGetInteger {
                size: BsSize::ConstBits(8),
                checked: false,
                heap_need: 0,
                ..
            }
        ) && i
            .dst
            .is_some_and(|d| ir_str.values[d.index()].ty == TypeFact::small(0, 255))
    }));

    let ir_key = build_named(&bytes, "object_key", 6);
    eprintln!(
        "=== ir_info: json:object_key/6 ===\n{}",
        ir_key.dump(atom_name)
    );
    assert!(
        ir_key
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .any(|i| matches!(
                i.op,
                IrOp::BsEnsureAtLeast {
                    bits: 8,
                    unit: 1,
                    ..
                }
            ))
    );
    assert!(ir_key.blocks.iter().flat_map(|b| &b.insts).any(|i| {
        matches!(
            i.op,
            IrOp::BsGetInteger {
                size: BsSize::ConstBits(8),
                checked: false,
                ..
            }
        ) && i
            .dst
            .is_some_and(|d| ir_key.values[d.index()].ty.always_small())
    }));
}

#[test]
fn binary_split_style_loop_ir() {
    let src = r#"
-module(tier2_bin_split).
-export([split_byte/2]).

split_byte(Bin, Sep) ->
    scan(Bin, Sep, 0, Bin, []).

scan(<<C, Rest/binary>>, Sep, Pos, Orig, Acc) when C =:= Sep ->
    Part = binary:part(Orig, 0, Pos),
    scan(Rest, Sep, 0, Rest, [Part | Acc]);
scan(<<_, Rest/binary>>, Sep, Pos, Orig, Acc) ->
    scan(Rest, Sep, Pos + 1, Orig, Acc);
scan(<<>>, _Sep, _Pos, Orig, Acc) ->
    lists:reverse([Orig | Acc]).
"#;
    let bytes = compile_erl("tier2_bin_split", src).expect("erlc compiles the test module");
    let ir = build_named(&bytes, "scan", 5);
    eprintln!(
        "=== ir_info: tier2_bin_split:scan/5 ===\n{}",
        ir.dump(atom_name)
    );
    assert!(ir.self_loop_head.is_some());
    assert!(ir.blocks.iter().flat_map(|b| &b.insts).any(|i| {
        matches!(
            i.op,
            IrOp::BsGetInteger {
                size: BsSize::ConstBits(8),
                checked: false,
                ..
            }
        ) && i
            .dst
            .is_some_and(|d| ir.values[d.index()].ty == TypeFact::small(0, 255))
    }));
}

#[test]
fn corpus_stdlib_kernel_compiler() {
    let apps = ["stdlib", "kernel", "compiler"];
    let mut dirs = Vec::new();
    for app in apps {
        let d = otp_lib_dir(app).expect("OTP lib dir from erl");
        dirs.push(d);
    }

    let mut files = Vec::new();
    for dir in &dirs {
        for entry in std::fs::read_dir(dir).expect("read ebin") {
            let path = entry.expect("entry").path();
            if path.extension().and_then(|e| e.to_str()) == Some("beam") {
                files.push(path);
            }
        }
    }
    files.sort();

    let mut total_modules = 0usize;
    let mut total_functions = 0usize;
    let mut built = 0usize;
    let mut self_loops = 0usize;
    let mut total_reexecs = 0usize;
    let mut unsupported_ops: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut too_many_regs = 0usize;
    let mut foreign_labels = 0usize;
    let mut malformed = 0usize;

    for path in &files {
        let bytes = std::fs::read(path).expect("read beam");
        let (image, index) = replay_beam(&bytes);
        total_modules += 1;
        for fi in 0..image.functions.len() {
            total_functions += 1;
            match index.build_function_with_stats(&image, fi) {
                Ok((ir, _stats)) => {
                    ir.verify().unwrap_or_else(|e| {
                        panic!(
                            "verify failed on {} func #{fi}: {e:?}\n{}",
                            path.display(),
                            ir.dump(atom_name)
                        )
                    });
                    built += 1;
                    self_loops += usize::from(ir.self_loop_head.is_some());
                    total_reexecs += ir.reexecs.len();
                }
                Err(BuildError::UnsupportedOp { name, .. }) => {
                    *unsupported_ops.entry(name).or_default() += 1;
                }
                Err(BuildError::TooManyRegs) => too_many_regs += 1,
                Err(BuildError::ForeignLabel(_)) => foreign_labels += 1,
                Err(BuildError::MalformedHeader | BuildError::MalformedOperand { .. }) => {
                    malformed += 1;
                }
                // Compiler output defines every register it reads.
                Err(e @ BuildError::UndefinedRegister(_)) => {
                    panic!("{} func #{fi}: {e}", path.display());
                }
            }
        }
    }

    eprintln!(
        "=== stdlib + kernel + compiler corpus ===\n\
         modules: {total_modules}\n\
         functions: {total_functions}\n\
         built & verified: {built} ({:.1}%)\n\
         self tail-call loops: {self_loops}\n\
         total re-execution points: {total_reexecs} (avg {:.2}/fn)\n\
         too_many_regs: {too_many_regs}, foreign_labels: {foreign_labels}, malformed: {malformed}\n\
         unsupported ops ({} functions across {} distinct ops):",
        100.0 * built as f64 / total_functions as f64,
        total_reexecs as f64 / built.max(1) as f64,
        unsupported_ops.values().sum::<usize>(),
        unsupported_ops.len(),
    );
    let mut by_count: Vec<(&&'static str, &usize)> = unsupported_ops.iter().collect();
    by_count.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    for (name, count) in &by_count {
        eprintln!("  {name:<36} {count}");
    }

    assert_eq!(malformed, 0, "malformed functions");
    assert_eq!(foreign_labels, 0, "foreign labels");
    for (name, count) in &unsupported_ops {
        assert!(
            !name.contains("bs_"),
            "unexpected remaining bs_* blocker: {name} ({count})"
        );
    }
}
