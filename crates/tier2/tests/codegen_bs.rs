//! Binary matching lowers natively in a region. A byte-scan self loop (`<<C, Rest/binary>>`)
//! becomes one register loop with its context's position in a cursor; the region needs fewer
//! instructions than the baseline body. The loop starts its match on the entry edge, so no
//! iteration loads or commits the cursor: only exits write it back. A guard start is peeled too,
//! its fail edge kept on the entry edge.

use arinsal_beamasm::tier2_exit::Tier2EntryTargets;
mod common;
mod native;
use arinsal_opt_ir::{FunctionIr, IrOp, PureBifOp};
use arinsal_term::{Term, global_atoms};
use arinsal_test_child::CommandExt as _;
use arinsal_tier2::build::ModuleIndex;
use arinsal_tier2::codegen::{CodegenStats, emit_ir_into_assembler};
use arinsal_tier2_rt::Speculation;
use native::{Insn, Placeholders, code_offset, count_instructions, disassemble, placed_code};
use similar_asserts::assert_eq;
use std::collections::HashMap;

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

/// The instructions of `ir` that `pred` selects.
fn count_ops(ir: &FunctionIr, pred: impl Fn(&IrOp) -> bool) -> usize {
    ir.blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|i| pred(&i.op))
        .count()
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

const SRC: &str = r#"-module(tier2_cg_bs).
-export([scan/2, sum8/2, words/2, take/1, tail3/1, eqm/1, i16/2, posloop/3, cnt/2]).
scan(<<C, Rest/binary>>, N) when C =:= $a -> scan(Rest, N + 1);
scan(<<_, Rest/binary>>, N) -> scan(Rest, N);
scan(<<>>, N) -> N.
sum8(<<C, Rest/binary>>, S) -> sum8(Rest, S + C);
sum8(<<>>, S) -> S.
words(<<A:16/big, B:16/little-signed, R/binary>>, Acc) -> words(R, [{A, B} | Acc]);
words(Bin, Acc) -> {lists:reverse(Acc), Bin}.
take(<<X:3/binary, Y:2/binary, Z/binary>>) -> {X, Y, Z};
take(<<X:5/bits, _/bits>>) -> {short, X};
take(_) -> none.
tail3(<<_:3, T/bits>>) -> T;
tail3(_) -> err.
eqm(<<"GET ", Rest/binary>>) -> {get, Rest};
eqm(<<"PUT ", Rest/binary>>) -> {put, Rest};
eqm(<<1:1, X:7, _/binary>>) -> {hi, X};
eqm(_) -> other.
i16(<<X:16/native, Rest/binary>>, Acc) -> i16(Rest, Acc + X);
i16(<<_:8>>, Acc) -> {odd, Acc};
i16(<<>>, Acc) -> Acc.
posloop(<<C, Rest/bits>>, Skip, Acc) when C < Skip -> posloop(Rest, Skip, Acc + 1);
posloop(<<_:7, Rest/bits>>, Skip, Acc) -> posloop(Rest, Skip, Acc + 2);
posloop(<<_/bits>>, _, Acc) -> Acc.
cnt(<<$\n, R/binary>>, N) -> cnt(R, N + 1);
cnt(<<_, R/binary>>, N) -> cnt(R, N);
cnt(<<>>, N) -> N.
"#;

fn compile(module: &str, src: &str) -> Option<Vec<u8>> {
    let dir = std::env::temp_dir().join(format!("arinsal-{module}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    std::fs::write(dir.join(format!("{module}.erl")), src).ok()?;
    let comp = std::process::Command::new("erlc")
        .arg("-o")
        .arg(&dir)
        .arg(dir.join(format!("{module}.erl")))
        .output_polled()
        .ok()?;
    assert!(
        comp.status.success(),
        "{}",
        String::from_utf8_lossy(&comp.stderr)
    );
    let beam = std::fs::read(dir.join(format!("{module}.beam"))).ok();
    drop(std::fs::remove_dir_all(&dir));
    beam
}

/// Every binary op of these matches lowers natively: no region ends at a binary op.
#[test]
fn bs_matches_lower_natively() {
    let beam = compile("tier2_cg_bs", SRC).expect("erlc compiles the test module");
    for (name, arity) in [
        ("scan", 2),
        ("sum8", 2),
        ("words", 2),
        ("take", 1),
        ("tail3", 1),
        ("eqm", 1),
        ("i16", 2),
        ("posloop", 3),
        ("cnt", 2),
    ] {
        let (_ir, stats, base, region) = lower_named_both_ways(&beam, name, arity);
        eprintln!(
            "  {name}/{arity}: baseline={} insns, region={} insns, bs ops={}, inline commits={}, \
             uncovered exits={}, regs: defs in regs={} spills={} reloads={}",
            count_instructions(&base),
            count_instructions(&region),
            stats.bs_ops_emitted,
            stats.bs_cursor_commits,
            stats.uncovered_exits,
            stats.regalloc.defs_in_registers,
            stats.regalloc.spill_stores,
            stats.regalloc.reloads,
        );
        assert!(stats.bs_ops_emitted > 0, "{name}/{arity}");
        // The scan loops start their match on the entry edge: the cursor stays in a register and
        // only exits write it back. `words` starts with a guard start (its fail edge is the next
        // clause): the loop's entry edge alone can take that edge.
        if matches!(name, "scan" | "sum8" | "i16" | "words") {
            assert_eq!(stats.bs_cursor_commits, 0, "{name}/{arity}");
        }
        // `cnt`'s `function_clause` block is entered from fail edges whose cursors moved by 0 and
        // by 8 bits since the loop head, and exits at its start, before its `bs_set_position`:
        // the loop head commits the cursor, as for any exit that cannot know how far it moved.
        if name == "cnt" {
            assert_eq!(stats.bs_cursor_commits, 1, "{name}/{arity}");
        }
        // The clause's position read is read only by its fail path's restore, which runs at the
        // same cursor: neither is emitted. `cnt` restores it also after the cursor moved, so its
        // read stays and only the restore at the unmoved cursor goes.
        let dropped = match name {
            "scan" | "sum8" => 2,
            "cnt" => 1,
            _ => stats.bs_positions_dropped,
        };
        assert_eq!(stats.bs_positions_dropped, dropped, "{name}/{arity}");
    }
}

#[test]
fn consecutive_integer_segments_share_the_baseline_read() {
    let beam = compile(
        "bs_read_window",
        r#"-module(bs_read_window).
-export([unpack/1]).
unpack(<<A:6, B:6, C:16/little-signed, D:20>>) -> {A,B,C,D};
unpack(_) -> no_match.
"#,
    )
    .expect("erlc compiles the test module");
    let (_, _, baseline, region) = lower_named_both_ways(&beam, "unpack", 1);
    let (baseline, region) = (disassemble(&baseline), disassemble(&region));
    // Both paths byte-swap the unaligned form of the same 48-bit window. The little-endian
    // segment also swaps after extraction, independently of the read. No tail is matched: a
    // `get_tail` is not covered and its exit would redo the reads in the baseline.
    // x86: `bswap`; aarch64: `rev`.
    #[cfg(target_arch = "x86_64")]
    let swap = "bswap";
    #[cfg(target_arch = "aarch64")]
    let swap = "rev";
    let swaps = |insns: &[Insn]| {
        insns
            .iter()
            .filter(|i| i.mnemonic.starts_with(swap))
            .inspect(|i| eprintln!("{:5x}: {} {}", i.addr, i.mnemonic, i.operands))
            .count()
    };
    similar_asserts::assert_eq!(swaps(&baseline), swaps(&region));
    assert!(swaps(&baseline) >= 2);
}

/// The guard BIFs (`binary_part/3` through `i_bif3`) and `element/2` of `json:decode/1`'s scanners
/// lower in their regions: no region of OTP's `json.beam` ends at one, and the hot scanners call or
/// inline at least one.
#[test]
fn json_decode_bifs_stay_in_regions() {
    let path = std::process::Command::new("erl")
        .args([
            "-noshell",
            "-eval",
            "io:format(\"~s\", [code:which(json)]), halt().",
        ])
        .output_polled()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .expect("code:which(json) from erl");
    let beam = std::fs::read(path.trim()).expect("json.beam");
    let scanners = [
        ("string", 7),
        ("string", 9),
        ("string_utf8", 8),
        ("string_utf8", 10),
        ("number", 7),
        ("number_frac_cont", 7),
        ("number_exp_cont", 7),
        ("number_exp_cont", 9),
        ("unescapeu", 9),
        ("unescape_surrogate", 10),
    ];
    let mut bifs = 0;
    for (name, arity) in scanners {
        let (ir, stats, _, _) = lower_named_both_ways(&beam, name, arity);
        // Guard BIFs are always lowered; of the pure BIFs, `min/2`, `max/2` and `element/2`.
        assert_eq!(
            count_ops(&ir, |op| matches!(
                op,
                IrOp::PureBif {
                    op: PureBifOp::Min | PureBifOp::Max | PureBifOp::Element,
                    ..
                }
            )),
            count_ops(&ir, |op| matches!(op, IrOp::PureBif { .. })),
            "json:{name}/{arity}"
        );
        bifs += stats.bifs_emitted;
    }
    assert!(bifs > 0);
}

/// Every BIF `json:decode/1`'s scanners call by function pointer (`binary_part/3`, `float/1`, ...)
/// is named through `ubif2mfa` and its result carries the compiler's return type
/// (`beam_call_types:types/3`), not `any`.
#[test]
fn json_decode_bif_results_are_typed() {
    let path = std::process::Command::new("erl")
        .args([
            "-noshell",
            "-eval",
            "io:format(\"~s\", [code:which(json)]), halt().",
        ])
        .output_polled()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .expect("code:which(json) from erl");
    let beam = std::fs::read(path.trim()).expect("json.beam");
    let mut typed = 0;
    for (name, arity) in [
        ("string", 7),
        ("string", 9),
        ("number", 7),
        ("unescapeu", 9),
    ] {
        let (ir, _, _, _) = lower_named_both_ways(&beam, name, arity);
        for inst in ir.blocks.iter().flat_map(|b| &b.insts) {
            if let arinsal_opt_ir::IrOp::GuardBif { .. } = inst.op {
                let ty = ir.values[inst.dst.expect("BIF result").index()].ty;
                assert!(!ty.is_any(), "json:{name}/{arity}: untyped BIF result");
                typed += 1;
            }
        }
    }
    assert!(typed > 0);
}

const CREATE_SRC: &str = r#"-module(tier2_cg_create).
-export([segs/3, str/2, app/2, utf/2, flt/2, dyn/3, words/2, keep/3]).
str(0, Acc) -> Acc;
str(N, Acc) -> str(N - 1, [<<N:8, "hello world">> | Acc]).
segs(0, _, Acc) -> Acc;
segs(N, X, Acc) -> segs(N - 1, X, [<<N:16, X:8, 1:1, N:7, "ab">> | Acc]).
app(0, Acc) -> Acc;
app(N, Acc) -> app(N - 1, <<Acc/binary, N:24>>).
utf([C | Cs], Acc) -> utf(Cs, <<Acc/binary, C/utf8, C/utf16, C/little-utf32>>);
utf([], Acc) -> Acc.
flt([F | Fs], Acc) -> flt(Fs, <<Acc/binary, F/float, F:32/float>>);
flt([], Acc) -> Acc.
dyn(0, _, Acc) -> Acc;
dyn(N, B, Acc) -> dyn(N - 1, B, [<<B:N/binary, N:(N rem 9)>> | Acc]).
words([W | Ws], Acc) -> words(Ws, <<Acc/binary, W/binary, $,>>);
words([], Acc) -> Acc.
keep(0, _, Acc) -> Acc;
keep(N, B, Acc) -> keep(N - 1, B, [<<B/binary, N:32>> | Acc]).
"#;

/// Binary construction runs inside the region (its baseline emitter from the exact baseline state):
/// no region of these loops ends at `bs_create_bin` or `bs_init_writable`.
#[test]
fn bs_create_runs_in_regions() {
    let beam = compile("tier2_cg_create", CREATE_SRC).expect("erlc compiles the test module");
    for (name, arity) in [
        ("segs", 3),
        ("str", 2),
        ("app", 2),
        ("utf", 2),
        ("flt", 2),
        ("dyn", 3),
        ("words", 2),
        ("keep", 3),
    ] {
        let (ir, stats, _, _) = lower_named_both_ways(&beam, name, arity);
        // Every construction runs in the region.
        assert!(stats.opaque_ops_emitted > 0, "{name}/{arity}");
        assert_eq!(
            stats.opaque_ops_emitted,
            count_ops(&ir, |op| matches!(
                op,
                IrOp::BsCreateBin { .. } | IrOp::BsInitWritable { .. } | IrOp::CallLightBif { .. }
            )),
            "{name}/{arity}"
        );
    }
}

const LIGHT_SRC: &str = r#"-module(tier2_cg_light).
-export([mem/3, a2l/2, l2b/3, keep/2]).
mem([X | Xs], L, N) -> mem(Xs, L, case lists:member(X, L) of true -> N + 1; false -> N end);
mem([], _, N) -> N.
a2l([A | As], Acc) -> a2l(As, [atom_to_list(A) | Acc]);
a2l([], Acc) -> Acc.
l2b(0, _, Acc) -> Acc;
l2b(N, L, Acc) -> l2b(N - 1, L, Acc + byte_size(list_to_binary(L))).
keep([X | Xs], Acc) -> keep(Xs, [{X, erlang:phash2(X)} | Acc]);
keep([], Acc) -> Acc.
"#;

/// Light BIF calls run inside the region: no region of these loops ends at one.
#[test]
fn light_bifs_run_in_regions() {
    let beam = compile("tier2_cg_light", LIGHT_SRC).expect("erlc compiles the test module");
    for (name, arity) in [("mem", 3), ("a2l", 2), ("l2b", 3), ("keep", 2)] {
        let (ir, stats, _, _) = lower_named_both_ways(&beam, name, arity);
        // Every light BIF call runs in the region.
        assert!(stats.opaque_ops_emitted > 0, "{name}/{arity}");
        assert_eq!(
            stats.opaque_ops_emitted,
            count_ops(&ir, |op| matches!(
                op,
                IrOp::BsCreateBin { .. } | IrOp::BsInitWritable { .. } | IrOp::CallLightBif { .. }
            )),
            "{name}/{arity}"
        );
    }
}

const CURSOR_SRC: &str = r#"-module(tier2_cg_cursor).
-export([unesc/3, hex/2, split/3, tag/3, pre/2]).
unesc(<<$\\, C, Rest/binary>>, Acc, N) -> unesc(Rest, <<Acc/binary, (C + 1)>>, N + 1);
unesc(<<C, Rest/binary>>, Acc, N) -> unesc(Rest, <<Acc/binary, C>>, N);
unesc(<<>>, Acc, N) -> {Acc, N}.
hex(<<C:4, D:4, Rest/binary>>, Acc) -> hex(Rest, [<<C, D, (C + D)>> | Acc]);
hex(<<>>, Acc) -> Acc.
split(<<C, Rest/binary>>, Sep, Acc) when C =:= Sep -> split(Rest, Sep, [<<>> | Acc]);
split(<<C, Rest/binary>>, Sep, [H | T]) -> split(Rest, Sep, [<<H/binary, C>> | T]);
split(<<>>, _, Acc) -> Acc.
tag(<<N:8, Rest/binary>>, K, Acc) -> tag(Rest, K, [<<K:8, N:8, K:16>> | Acc]);
tag(<<>>, _, Acc) -> Acc.
pre(<<C, Rest/binary>>, Acc) -> pre(Rest, [integer_to_binary(C) | Acc]);
pre(<<>>, Acc) -> Acc.
"#;

/// A construction or light BIF call inside a match loop keeps the region's match position live
/// across it; the position comes back from the context after the op, so no region of these loops
/// ends at the op.
#[test]
fn match_cursors_survive_opaque_ops() {
    let beam = compile("tier2_cg_cursor", CURSOR_SRC).expect("erlc compiles the test module");
    for (name, arity) in [
        ("unesc", 3),
        ("hex", 2),
        ("split", 3),
        ("tag", 3),
        ("pre", 2),
    ] {
        let (ir, stats, _, _) = lower_named_both_ways(&beam, name, arity);
        // Every opaque op runs in the region.
        assert!(stats.opaque_cursor_reloads > 0, "{name}/{arity}");
        assert_eq!(
            stats.opaque_ops_emitted,
            count_ops(&ir, |op| matches!(
                op,
                IrOp::BsCreateBin { .. } | IrOp::BsInitWritable { .. } | IrOp::CallLightBif { .. }
            )),
            "{name}/{arity}"
        );
    }
}
