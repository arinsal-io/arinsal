//! Detection of body recursion that builds a list (`arinsal_tier2::cons_loop`) over real
//! functions: which match, which do not and why.

mod common;
use arinsal_opt_ir::{BlockId, FunctionIr, IrOp, ValueId};
use arinsal_term::{Term, global_atoms};
use arinsal_test_child::CommandExt as _;
use arinsal_tier2::build::ModuleIndex;
use arinsal_tier2::cons_loop::{ConsLoop, NotConsLoop};
use arinsal_tier2::image::ModuleImage;
use similar_asserts::assert_eq;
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
        .join("../../tmp/tier2_cons_loop_test_erl")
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

/// Shapes the compiler emits, besides the stdlib and `lev`.
const SHAPES: &str = r#"
-module(cons_shapes).
-export([lc/1, two/2, cat/2, filt/1, zip/2, umap/2, tree/1, ext/1, acc/2, tup/1, cells/5]).
lc(L) -> [X * 2 || X <- L].
two([], _) -> [];
two(_, []) -> [];
two([A | As], [B | Bs]) -> [A + B | two(As, Bs)].
cat([], L) -> L;
cat([H | T], L) -> [H | cat(T, L)].
filt([]) -> [];
filt([H | T]) when H > 0 -> [H | filt(T)];
filt([_ | T]) -> filt(T).
zip([A | As], [B | Bs]) -> [{A, B} | zip(As, Bs)];
zip([], []) -> [].
umap(_F, []) -> [];
umap(F, [H | T]) -> [F(H) | umap(F, T)].
tree({L, R}) -> [tree(L) | tree(R)];
tree(X) -> X.
ext([H | T]) -> [H | ?MODULE:ext(T)];
ext([]) -> [].
acc([H | T], A) -> acc(T, [H | A]);
acc([], A) -> A.
tup([H | T]) -> [{H} | tup(T)];
tup([]) -> [].
cells(_, [], _, _, _) -> [];
cells(C, [X | Xs], Diag, [U | Up], Left) ->
    S = if C =:= X -> Diag; true -> Diag + 1 end,
    V = min(S, min(U, Left) + 1),
    [V | cells(C, Xs, U, Up, V)].
"#;

fn detect(ir: &FunctionIr) -> Result<ConsLoop, NotConsLoop> {
    let found = ConsLoop::detect(ir);
    eprintln!(
        "{}/{}: {found:?}",
        atom_name(ir.function).unwrap_or_default(),
        ir.arity
    );
    if let Ok(found) = &found {
        into_loop(ir, found);
    }
    found
}

/// Inside a loop an argument is the phi of the loop head: what still reads the argument itself
/// reads the value of the first element in every element.
fn assert_only_head_reads_arguments(looped: &FunctionIr, head: BlockId) {
    let check = |v: ValueId, place: &str| {
        assert!(
            looped.params.iter().all(|&(_, p)| p != v),
            "{place} reads argument v{}\n{}",
            v.0,
            looped.dump(atom_name)
        );
    };
    for blk in &looped.blocks {
        if blk.id != head {
            for phi in &blk.phis {
                phi.inputs.iter().for_each(|&(_, v)| check(v, "a phi"));
            }
        }
        for inst in &blk.insts {
            inst.op.for_each_use(|v| check(v, "an instruction"));
        }
        blk.term.for_each_use(|v| check(v, "a terminator"));
        blk.facts.iter().for_each(|&(v, _)| check(v, "a fact"));
    }
    for point in looped.reexecs.iter().filter(|r| r.block != looped.entry) {
        point.regs.iter().for_each(|&(_, v)| check(v, "an exit"));
    }
}

/// The loop form verifies: one back edge more into the self loop head, no call, and the
/// frames named.
fn into_loop(ir: &FunctionIr, found: &ConsLoop) -> FunctionIr {
    let mut looped = ir.clone();
    found.into_loop(&mut looped);
    looped.verify().unwrap_or_else(|e| {
        panic!(
            "verify after into_loop: {e:?}\n{}\nbefore:\n{}",
            looped.dump(atom_name),
            ir.dump(atom_name)
        )
    });
    let head = looped.self_loop_head.expect("loop head");
    if ir.self_loop_head.is_none() {
        assert_only_head_reads_arguments(&looped, head);
    }
    assert!(looped.block(head).phis.len() >= usize::from(looped.arity));
    let count = |f: &FunctionIr, pred: fn(&IrOp) -> bool| {
        f.blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter(|i| pred(&i.op))
            .count()
    };
    let is_call = |op: &IrOp| matches!(op, IrOp::CallLocal { is_self: true, .. });
    let is_allocate = |op: &IrOp| matches!(op, IrOp::Allocate { .. });
    assert_eq!(count(&looped, is_call), 0);
    assert_eq!(count(&looped, is_allocate) + 1, count(ir, is_allocate));
    assert_eq!(
        looped.cons_loop.map(|c| c.return_pc),
        Some(ir.reexec(found.cont).baseline_pc)
    );
    looped
}

#[test]
fn compiler_shapes() {
    let bytes = compile_erl("cons_shapes", SHAPES).expect("erlc compiles the test module");
    let lc = build_lc(&bytes);
    // `[X * 2 || X <- L]`: the comprehension's function, whose `bad_generator` path raises
    // (an uncovered path, so an exit).
    assert!(detect(&lc).is_ok());
    // Two base clauses; the cell head is an `Add` computed before the frame.
    let two = detect(&build_named(&bytes, "two", 2)).expect("two/2");
    // The base clause returns an argument: it closes the list.
    assert!(detect(&build_named(&bytes, "cat", 2)).is_ok());
    // A skipped element is a self tail call: a back edge that fills the same hole.
    let filt = build_named(&bytes, "filt", 1);
    eprintln!(
        "{}",
        into_loop(&filt, &detect(&filt).expect("filt/1")).dump(atom_name)
    );
    let ir = build_named(&bytes, "two", 2);
    assert_eq!(ir.reexec(two.cont).regs.len(), 2);
    // One branch hands an argument to the join as it is.
    let cells = build_named(&bytes, "cells", 5);
    into_loop(&cells, &detect(&cells).expect("cells/5"));

    // The continuation builds a tuple after the call too.
    assert_eq!(
        detect(&build_named(&bytes, "zip", 2)),
        Err(NotConsLoop::Continuation)
    );
    // The fun call on the descent runs with the elided frames on erts' stack.
    assert_eq!(
        detect(&build_named(&bytes, "umap", 2)),
        Err(NotConsLoop::Descent)
    );
    // Two body self calls: a tree of frames.
    assert_eq!(
        detect(&build_named(&bytes, "tree", 1)),
        Err(NotConsLoop::ManySelfCalls)
    );
    // A call through the export can change instance between elements.
    assert_eq!(
        detect(&build_named(&bytes, "ext", 1)),
        Err(NotConsLoop::NoBodySelfCall)
    );
    // Tail recursion is the self loop head, not this shape.
    assert_eq!(
        detect(&build_named(&bytes, "acc", 2)),
        Err(NotConsLoop::NoBodySelfCall)
    );
    // The head tuple is built after the call, from the frame.
    assert_eq!(
        detect(&build_named(&bytes, "tup", 1)),
        Err(NotConsLoop::Continuation)
    );
}

/// The comprehension's generated function (`'-lc/1-lc$^0/1-0-'/1`).
fn build_lc(bytes: &[u8]) -> FunctionIr {
    build_named(bytes, "-lc/1-lc$^0/1-0-", 1)
}

#[test]
fn lev_row_body() {
    let bytes = compile_erl("lev", include_str!("../../vm/tests/fixtures/lev.erl"))
        .expect("erlc compiles the test module");
    let ir = build_named(&bytes, "row_body", 5);
    let found = detect(&ir).expect("row_body/5");
    eprintln!("{}", into_loop(&ir, &found).dump(atom_name));
    // The cell head is `min(min(Up + 1, Left + 1), Diag + Cost)`, saved in `y0`.
    let cont = ir.reexec(found.cont);
    assert_eq!(cont.frame_size, 1);
    assert_eq!(cont.regs[1], (arinsal_opt_ir::Y0, found.head));
    // The tail-recursive row is the self loop; the bit-syntax row's match may collect on the
    // descent (`i_bs_start_match3` tests the heap with its `Live`).
    assert_eq!(
        detect(&build_named(&bytes, "row", 6)),
        Err(NotConsLoop::NoBodySelfCall)
    );
    assert_eq!(
        detect(&build_named(&bytes, "row_bin", 5)),
        Err(NotConsLoop::Descent)
    );
}

#[test]
fn stdlib_lists() {
    let ebin = otp_lib_dir("stdlib").expect("OTP lib dir from erl");
    let bytes = std::fs::read(ebin.join("lists.beam")).expect("read lists.beam");
    let ok = |f: &str, a: u16| detect(&build_named(&bytes, f, a)).is_ok();
    let err = |f: &str, a: u16| detect(&build_named(&bytes, f, a)).unwrap_err();
    // These build their result through body recursion with a call-free descent.
    assert!(ok("sublist_2", 2));
    assert!(ok("droplast", 1));
    // The base clause of `keyreplace3/4` builds `[New | L]`.
    assert_eq!(err("keyreplace3", 4), NotConsLoop::BaseAllocates);
    assert!(ok("delete", 2));
    // `map_1/2` calls the fun on the descent.
    assert_eq!(err("map_1", 2), NotConsLoop::Descent);
    assert_eq!(err("seq_loop", 3), NotConsLoop::NoBodySelfCall);
    assert_eq!(err("foldl_1", 3), NotConsLoop::NoBodySelfCall);
}

/// Every stdlib and kernel function: how many have the shape and why the others with a body
/// self call do not.
#[test]
fn stdlib_kernel_census() {
    let stdlib = otp_lib_dir("stdlib").expect("OTP lib dir from erl");
    let kernel = otp_lib_dir("kernel").expect("kernel ebin");
    let mut counts = std::collections::BTreeMap::<String, usize>::new();
    let mut matched = Vec::new();
    for dir in [&stdlib, &kernel] {
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
            .expect("read ebin")
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "beam"))
            .collect();
        files.sort();
        for path in files {
            let bytes = std::fs::read(&path).expect("read beam");
            let (image, index) = replay_beam(&bytes);
            for fi in 0..image.functions.len() {
                let Ok(ir) = index.build_function(&image, fi) else {
                    continue;
                };
                let key = match ConsLoop::detect(&ir) {
                    Ok(found) => {
                        into_loop(&ir, &found);
                        matched.push(format!(
                            "{}:{}/{}",
                            atom_name(ir.module).unwrap_or_default(),
                            atom_name(ir.function).unwrap_or_default(),
                            ir.arity
                        ));
                        "match".to_owned()
                    }
                    Err(e) => format!("{e:?}"),
                };
                *counts.entry(key).or_default() += 1;
            }
        }
    }
    eprintln!("cons loop census: {counts:?}");
    eprintln!("matched: {matched:?}");
    assert!(counts.get("match").copied().unwrap_or(0) > 20);
}
