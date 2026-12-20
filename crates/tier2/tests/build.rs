//! Unit and corpus tests of `arinsal_tier2::build`: building value-level SSA IR with
//! re-execution points directly from function images (`arinsal_tier2::image`).

mod common;
use arinsal_opt_ir::{ArithOp, BlockId, FunctionIr, IrOp, ReexecKind, Terminator, TestOp, Y0};
use arinsal_term::{Term, global_atoms};
use arinsal_test_child::CommandExt as _;
use arinsal_tier2::build::{BuildError, ModuleIndex};
use arinsal_tier2::image::ModuleImage;
use similar_asserts::assert_eq;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Initializes the minimal runtime (atoms, BIF table, allocators, BeamAsm global fragments)
/// and returns the [`arinsal_beamjit::BeamJit`] needed for `image::replay`.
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
        .join("../../tmp/tier2_build_test_erl")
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

/// `erlc +from_asm` of the BEAM assembly `src`.
fn assemble(module: &str, src: &str) -> Vec<u8> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tmp/tier2_build_test_erl")
        .join(format!("{module}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create the assembly dir");
    let asm_path = dir.join(format!("{module}.S"));
    std::fs::write(&asm_path, src).expect("write the assembly");
    let mut cmd = arinsal_test_child::timeout();
    cmd.args(["30", "erlc", "+from_asm", "-o"])
        .arg(&dir)
        .arg(&asm_path);
    let out = cmd.output_polled().expect("erlc runs");
    assert!(out.status.success(), "erlc +from_asm {module}: {out:?}");
    let bytes = std::fs::read(dir.join(format!("{module}.beam"))).expect("read beam");
    drop(std::fs::remove_dir_all(&dir));
    bytes
}

/// A fail label that is the function's entry label (`is_lt` fails back to label 2) is no label
/// of the body: only a jump or a self call re-enters the function there, through the
/// reduction its yield test charges. The builder rejects the function with a typed error.
#[test]
fn fail_label_to_the_entry_rejects_the_function() {
    let bytes = assemble(
        "tier2_entry_fail",
        r#"{module, tier2_entry_fail}.
{exports, [{f,1},{module_info,0},{module_info,1}]}.
{attributes, []}.
{labels, 8}.

{function, f, 1, 2}.
  {label,1}.
    {line,[]}.
    {func_info,{atom,tier2_entry_fail},{atom,f},1}.
  {label,2}.
    {test,is_integer,{f,3},[{x,0}]}.
    return.
  {label,3}.
    {move,{integer,1},{x,0}}.
    {test,is_lt,{f,2},[{x,0},{integer,0}]}.
    return.

{function, module_info, 0, 5}.
  {label,4}.
    {line,[]}.
    {func_info,{atom,tier2_entry_fail},{atom,module_info},0}.
  {label,5}.
    {move,{atom,tier2_entry_fail},{x,0}}.
    {call_ext_only,1,{extfunc,erlang,get_module_info,1}}.

{function, module_info, 1, 7}.
  {label,6}.
    {line,[]}.
    {func_info,{atom,tier2_entry_fail},{atom,module_info},1}.
  {label,7}.
    {move,{x,0},{x,1}}.
    {move,{atom,tier2_entry_fail},{x,0}}.
    {call_ext_only,2,{extfunc,erlang,get_module_info,2}}.
"#,
    );
    let (image, index) = replay_beam(&bytes);
    let fi = find_function(&image, "f", 1).expect("f/1 in the image");
    assert!(
        matches!(
            index.build_function(&image, fi),
            Err(BuildError::ForeignLabel(2))
        ),
        "the fail edge to the entry label rejects f/1"
    );
}

#[test]
fn stdlib_lists_sum_2_ir() {
    let ebin = otp_lib_dir("stdlib").expect("OTP lib dir from erl");
    let bytes = std::fs::read(ebin.join("lists.beam")).expect("read lists.beam");
    let ir = build_named(&bytes, "sum", 2);
    eprintln!("=== IR: lists:sum/2 ===\n{}", ir.dump(atom_name));

    assert_eq!(ir.arity, 2);
    assert_eq!(ir.self_loop_head, Some(BlockId(1)));
    assert_eq!(ir.reexecs.len(), 2);
    assert_eq!(ir.reexecs[0].kind, ReexecKind::RegionEntry);
    assert_eq!(ir.reexecs[0].fcalls_delta, 0);
    assert_eq!(ir.reexecs[1].kind, ReexecKind::LoopHead);
    assert_eq!(ir.reexecs[1].fcalls_delta, 1);
    assert_eq!(ir.reexecs[1].frame_size, 0);
    assert_eq!(ir.reexecs[1].regs.len(), 2);

    // Loop header carries Phis for both X0 and X1.
    let head = ir.block(BlockId(1));
    assert!(head.is_loop_header);
    assert_eq!(head.phis.len(), 2);

    // Every guard (`check_yield`, `add`, `is_nil`) refers to R1 (the loop head).
    let mut saw_add = false;
    let mut saw_is_nil = false;
    for blk in &ir.blocks {
        for inst in &blk.insts {
            if let Some(r) = inst.op.reexec_ref() {
                assert_eq!(r, ir.reexecs[1].id, "guard must refer to loop head R1");
            }
            if matches!(
                inst.op,
                IrOp::Arith {
                    op: ArithOp::Add,
                    ..
                }
            ) {
                saw_add = true;
            }
            if matches!(
                inst.op,
                IrOp::Guard {
                    test: TestOp::IsNil,
                    ..
                }
            ) {
                saw_is_nil = true;
            }
        }
    }
    assert!(saw_add && saw_is_nil);
}

#[test]
fn stdlib_lists_foldl_1_3_ir() {
    let ebin = otp_lib_dir("stdlib").expect("OTP lib dir from erl");
    let bytes = std::fs::read(ebin.join("lists.beam")).expect("read lists.beam");
    let ir = build_named(&bytes, "foldl_1", 3);
    eprintln!("=== IR: lists:foldl_1/3 ===\n{}", ir.dump(atom_name));

    assert_eq!(ir.arity, 3);
    assert_eq!(ir.self_loop_head, Some(BlockId(1)));
    assert_eq!(ir.reexecs.len(), 5);
    assert_eq!(ir.reexecs[0].kind, ReexecKind::RegionEntry);
    assert_eq!(ir.reexecs[0].fcalls_delta, 0);
    assert_eq!(ir.reexecs[1].kind, ReexecKind::LoopHead);
    assert_eq!(ir.reexecs[1].fcalls_delta, 1);
    // Right after `allocate 2` (no exit crosses the frame change): X0..X2 live.
    assert_eq!(ir.reexecs[3].kind, ReexecKind::AfterImpure);
    assert_eq!(ir.reexecs[3].fcalls_delta, 0);
    assert_eq!(ir.reexecs[3].frame_size, 2);
    let alloc_regs: Vec<u16> = ir.reexecs[3].regs.iter().map(|&(r, _)| r).collect();
    assert_eq!(alloc_regs, vec![0, 1, 2]);
    assert_eq!(ir.reexecs[4].kind, ReexecKind::AfterImpure);
    assert_eq!(ir.reexecs[4].fcalls_delta, 0);
    assert_eq!(ir.reexecs[4].frame_size, 2);
    // After `call_fun2`, live baseline state is X0 (return value), Y0 (tail), Y1 (fun).
    let after_regs: Vec<u16> = ir.reexecs[4].regs.iter().map(|&(r, _)| r).collect();
    assert_eq!(after_regs, vec![0, Y0, Y0 + 1]);
    let clear = ir
        .blocks
        .iter()
        .flat_map(|block| block.insts.windows(2))
        .find(|pair| matches!(pair[0].op, IrOp::ClearUniqMap))
        .expect("the mapped fold clears its uniqueness token");
    assert_eq!(clear[1].op, IrOp::Reexec(ir.reexecs[2].id));
    assert_eq!(ir.reexecs[2].kind, ReexecKind::AfterImpure);
    assert_eq!(ir.reexecs[2].frame_size, 0);
    assert!(ir.reexecs[2].baseline_pc > clear[0].baseline_pc);
}

#[test]
fn stdlib_lists_reverse_2_ir() {
    let ebin = otp_lib_dir("stdlib").expect("OTP lib dir from erl");
    let bytes = std::fs::read(ebin.join("lists.beam")).expect("read lists.beam");
    let ir = build_named(&bytes, "reverse", 2);
    eprintln!("=== IR: lists:reverse/2 ===\n{}", ir.dump(atom_name));

    assert_eq!(ir.arity, 2);
    assert_eq!(ir.self_loop_head, None);
    assert_eq!(ir.reexecs.len(), 1);
    assert_eq!(ir.reexecs[0].kind, ReexecKind::RegionEntry);
    assert_eq!(ir.reexecs[0].fcalls_delta, 0);
    assert!(matches!(
        ir.blocks[0].term,
        Terminator::TailCallBifMfa { arity: 2, .. }
    ));
}

#[test]
fn lev_row_body_5_ir() {
    // The Levenshtein kernel of the application benchmarks, shared with the VM tests.
    let src = include_str!("../../vm/tests/fixtures/lev.erl");
    let bytes = compile_erl("lev", src).expect("erlc compiles the test module");
    let ir = build_named(&bytes, "row_body", 5);
    eprintln!("=== IR: lev:row_body/5 ===\n{}", ir.dump(atom_name));

    assert_eq!(ir.arity, 5);
    // Body recursion (not tail recursion): no self_loop_head.
    assert_eq!(ir.self_loop_head, None);
    // Exactly 3 re-execution points: RegionEntry (fcalls=+1, frame=0), AfterImpure right after
    // `allocate` (frame=1; a region allocates the frame itself, so no exit crosses the frame
    // change), and AfterImpure after the recursive `call_local [self]` (frame=1). The pure `if`
    // diamond creates NO extra re-execution point.
    assert_eq!(ir.reexecs.len(), 3);
    assert_eq!(ir.reexecs[0].kind, ReexecKind::RegionEntry);
    assert_eq!(ir.reexecs[0].fcalls_delta, 1);
    assert_eq!(ir.reexecs[0].frame_size, 0);
    assert_eq!(ir.reexecs[0].regs.len(), 5);

    assert_eq!(ir.reexecs[1].kind, ReexecKind::AfterImpure);
    assert_eq!(ir.reexecs[1].fcalls_delta, 0);
    assert_eq!(ir.reexecs[1].frame_size, 1);
    let alloc_regs: Vec<u16> = ir.reexecs[1].regs.iter().map(|&(r, _)| r).collect();
    assert_eq!(alloc_regs, vec![0, 1, 2, 3, 4, 6]);

    assert_eq!(ir.reexecs[2].kind, ReexecKind::AfterImpure);
    assert_eq!(ir.reexecs[2].fcalls_delta, 0);
    assert_eq!(ir.reexecs[2].frame_size, 1);
    let after_regs: Vec<u16> = ir.reexecs[2].regs.iter().map(|&(r, _)| r).collect();
    assert_eq!(after_regs, vec![0, Y0]);

    // Check diamond phi (Cost) and body-recursive self call.
    assert!(ir.blocks.iter().any(|b| !b.phis.is_empty()));
    assert!(ir.blocks.iter().any(|b| {
        b.insts
            .iter()
            .any(|i| matches!(i.op, IrOp::CallLocal { is_self: true, .. }))
    }));
    // Every guard in the pure prefix refers to R0.
    for blk in &ir.blocks {
        for inst in &blk.insts {
            if let Some(r) = inst.op.reexec_ref() {
                assert_eq!(r, ir.reexecs[0].id);
            }
        }
    }
}

#[test]
fn merge_after_side_effect_creates_reexec_point() {
    let src = r#"
-module(merge_fx).
-export([f/2]).
f(true, Y) ->
    X = erlang:phash2(Y),
    X + Y;
f(false, Y) ->
    Y + 1.
"#;
    let bytes = compile_erl("merge_fx", src).expect("erlc compiles the test module");
    let ir = build_named(&bytes, "f", 2);
    // Also test an actual post-effect merge (call on one branch, pure on the other, add after).
    let src2 = r#"
-module(merge_fx2).
-export([g/2]).
g(Flag, Y) ->
    X = case Flag of
        true -> lists:reverse([Y]);
        false -> 1
    end,
    X + Y.
"#;
    let bytes2 = compile_erl("merge_fx2", src2).expect("compile merge_fx2");
    let ir2 = build_named(&bytes2, "g", 2);
    assert!(
        ir2.reexecs
            .iter()
            .any(|r| r.kind == ReexecKind::MergeAfterEffect),
        "expected MergeAfterEffect reexec point:\n{}",
        ir2.dump(atom_name)
    );
    let _ = ir;
}

/// Float arithmetic is not modelled: a function that uses it gets no IR.
#[test]
fn float_arith_is_not_built() {
    let src = r#"
-module(flt_ops).
-export([step/3]).
step(X, Y, Z) when is_float(X), is_float(Y), is_float(Z) ->
    (X * Y) + Z.
"#;
    let bytes = compile_erl("flt_ops", src).expect("compile flt_ops");
    let (image, index) = replay_beam(&bytes);
    let fi = find_function(&image, "step", 3).expect("step/3");
    assert!(matches!(
        index.build_function(&image, fi),
        Err(BuildError::UnsupportedOp { .. })
    ));
}

#[test]
fn every_stdlib_and_kernel_function() {
    let stdlib = otp_lib_dir("stdlib").expect("OTP lib dir from erl");
    let kernel = otp_lib_dir("kernel").expect("kernel ebin");

    let mut files = Vec::new();
    for dir in [&stdlib, &kernel] {
        for entry in std::fs::read_dir(dir).expect("read ebin").flatten() {
            let p = entry.path();
            if p.extension().is_some_and(|e| e == "beam") {
                files.push(p);
            }
        }
    }
    files.sort();
    assert!(files.len() > 150, "found {} beam files", files.len());

    let mut total_modules = 0usize;
    let mut total_functions = 0usize;
    let mut built = 0usize;
    let mut self_loops = 0usize;
    let mut total_reexecs = 0usize;
    let mut total_guards_before = 0usize;
    let mut total_guards_after = 0usize;
    let mut total_guards_eliminated = 0usize;
    let mut total_branches_folded = 0usize;
    let mut total_switches_folded = 0usize;
    let mut total_constants_folded = 0usize;
    let mut total_type_chunk_facts = 0usize;
    let mut total_type_chunk_entries = 0usize;
    let mut total_loop_fixpoint_iters = 0usize;
    let mut unsupported_ops: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut too_many_regs = 0usize;
    let mut foreign_labels = 0usize;
    let mut malformed = 0usize;

    for path in &files {
        let bytes = std::fs::read(path).expect("read beam");
        let (image, index) = replay_beam(&bytes);
        total_modules += 1;
        total_type_chunk_entries += image.types.len();
        for fi in 0..image.functions.len() {
            let fops = image.function_ops(fi);
            assert_eq!(
                fops.first().map(|op| op.specific),
                Some(arinsal_beamops::beam_opcodes::op_i_func_label_L),
                "{} func #{fi}: function_ops must start at i_func_label_L",
                path.display(),
            );
            assert!(
                !matches!(
                    fops.last().map(|op| op.specific),
                    Some(
                        arinsal_beamops::beam_opcodes::op_i_func_label_L
                            | arinsal_beamops::beam_opcodes::op_func_line_I
                            | arinsal_beamops::beam_opcodes::op_empty_func_line
                    )
                ),
                "{} func #{fi}: function_ops must not end with next function's header op",
                path.display(),
            );
            total_functions += 1;
            match index.build_function_with_stats(&image, fi) {
                Ok((ir, stats)) => {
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
                    total_guards_before += stats.guards_before;
                    total_guards_after += stats.guards_after;
                    total_guards_eliminated += stats.guards_eliminated;
                    total_branches_folded += stats.branches_folded;
                    total_switches_folded += stats.switches_folded;
                    total_constants_folded += stats.constants_folded;
                    total_type_chunk_facts += stats.type_chunk_facts;
                    total_loop_fixpoint_iters += stats.loop_fixpoint_iters;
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
        "=== stdlib + kernel corpus ===\n\
         modules: {total_modules}\n\
         functions: {total_functions}\n\
         built & verified: {built} ({:.1}%)\n\
         self tail-call loops: {self_loops}\n\
         total re-execution points: {total_reexecs} (avg {:.2}/fn)\n\
         guards before: {total_guards_before}, after: {total_guards_after}, eliminated: {total_guards_eliminated}\n\
         branches folded: {total_branches_folded}, switches folded: {total_switches_folded}, constants folded: {total_constants_folded}\n\
         type chunk entries: {total_type_chunk_entries}, type chunk facts applied: {total_type_chunk_facts}\n\
         loop fixpoint iters: {total_loop_fixpoint_iters}\n\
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

    // No malformed headers/operands or unexpected foreign labels on valid OTP modules.
    assert_eq!(malformed, 0, "malformed functions");
    assert_eq!(foreign_labels, 0, "foreign labels");
    assert!(
        built > 10_000,
        "expected >10k stdlib+kernel functions built, got {built}"
    );
}
