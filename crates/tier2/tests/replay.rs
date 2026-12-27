//! The replay of a module for the functions a compile request names against the replay of
//! every function, over real OTP modules: the named functions' instructions, offsets and
//! register caches, every function's summary, and the patch layout the named functions use
//! must be those of the full replay. The full replay's function offsets and code end stand for
//! the installed ones (the VM's `tier2_image` check compares them with loaded code).

mod common;
use arinsal_beamasm::common::args::Type;
use arinsal_beamops::BeamReplaySource;
use arinsal_beamops::CoverageMode;
use arinsal_beamops::beam_opcodes::{
    op_aligned_label_Lt, op_i_call_f, op_i_call_last_ft, op_i_call_only_f, op_i_func_info_IaaI,
    op_int_code_end,
};
use arinsal_test_child::CommandExt as _;
use arinsal_tier2::image::{Emitted, ImageOp, ReplayedModule};
use similar_asserts::assert_eq;
use std::path::PathBuf;

fn otp_lib_dir(app: &str) -> PathBuf {
    let mut cmd = arinsal_test_child::timeout();
    cmd.args([
        "30",
        "erl",
        "-noshell",
        "-eval",
        &format!("io:format(\"~s\", [code:lib_dir({app})]), halt()."),
    ]);
    let out = cmd.output_polled().expect("erl on PATH");
    assert!(out.status.success(), "erl: {out:?}");
    let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    assert!(!s.is_empty(), "code:lib_dir({app}) printed nothing");
    PathBuf::from(s).join("ebin")
}

fn test_jit() -> &'static arinsal_beamjit::BeamJit {
    arinsal_vm::nif_test_support::erl_init_test_runtime();
    arinsal_vm::erts_bga()
}

fn replay(
    source: &BeamReplaySource,
    checksum: [u8; 16],
    emitted: Option<Emitted<'_>>,
) -> ReplayedModule {
    ReplayedModule::new(
        test_jit(),
        source,
        checksum,
        false,
        CoverageMode::None,
        emitted,
    )
}

/// `installed[i]` is `functions[i] - code_hdr` of the installed header for every function, then
/// the end of the code: the image places every function and the end of the code there.
fn assert_installed(image: &arinsal_tier2::image::ModuleImage, installed: &[u32], what: &str) {
    let replayed: Vec<u32> = image
        .functions
        .iter()
        .map(|function| function.code_info)
        .chain([image.code_end])
        .collect();
    assert_eq!(replayed, installed, "{what}");
}

/// The entry label, arity and local calls of a function, read from its specific instructions.
#[allow(non_upper_case_globals)]
fn specific_summary(ops: &[ImageOp]) -> (u32, u16, Vec<u32>) {
    let info = ops
        .iter()
        .position(|op| op.specific == op_i_func_info_IaaI)
        .expect("i_func_info");
    let entry = &ops[info + 1];
    assert_eq!(entry.specific, op_aligned_label_Lt);
    let mut calls = Vec::new();
    for op in ops {
        let label = match op.specific {
            op_i_call_f | op_i_call_only_f | op_i_call_last_ft => op.args.first(),
            #[cfg(target_arch = "aarch64")]
            arinsal_beamops::beam_opcodes::op_move_call_last_ydft => op.args.get(2),
            _ => None,
        };
        if let Some(arg) = label.filter(|arg| arg.ty == Type::Label)
            && !calls.contains(&(arg.val as u32))
        {
            calls.push(arg.val as u32);
        }
    }
    (
        entry.args[0].val as u32,
        ops[info].args[3].val as u16,
        calls,
    )
}

/// The same instructions, except that an `i_func_label` after a function the partial replay
/// did not emit starts at the `ErtsCodeInfo` (its alignment padding is in the code before).
fn assert_same_ops(name: &str, function: usize, full: &[ImageOp], part: &[ImageOp]) {
    assert_eq!(
        full.len(),
        part.len(),
        "{name} function {function}: op count"
    );
    for (i, (f, p)) in full.iter().zip(part).enumerate() {
        let start = |op: &ImageOp| match i {
            0 => op.code.end,
            _ => op.code.start,
        };
        assert_eq!(
            (
                f.specific,
                &f.args[..],
                start(f),
                f.code.end,
                &f.cached_after[..]
            ),
            (
                p.specific,
                &p.args[..],
                start(p),
                p.code.end,
                &p.cached_after[..]
            ),
            "{name} function {function} op {i}"
        );
    }
}

/// What the requested functions exercised: lambda trampolines (free variables) and string
/// table loads.
#[derive(Default)]
struct Coverage {
    trampolines: usize,
    strings: usize,
}

/// Replays `requested` alone and compares it with `full`.
fn check_partial(
    covered: &mut Coverage,
    name: &str,
    source: &BeamReplaySource,
    checksum: [u8; 16],
    full: &ReplayedModule,
    installed: &[u32],
    requested: &[u32],
) {
    let part = replay(
        source,
        checksum,
        Some(Emitted {
            installed,
            functions: requested,
        }),
    );
    let (fi, pi) = (&full.image, &part.image);
    assert_installed(pi, installed, &format!("{name} {requested:?}"));
    assert_eq!(fi.functions.len(), pi.functions.len());
    for (index, (f, p)) in fi.functions.iter().zip(&pi.functions).enumerate() {
        assert_eq!(
            (
                f.code_info,
                f.func_label,
                f.entry_label,
                f.arity,
                &f.local_calls
            ),
            (
                p.code_info,
                p.func_label,
                p.entry_label,
                p.arity,
                &p.local_calls
            ),
            "{name} {requested:?}: summary of function {index}"
        );
    }
    assert_eq!(full.layout.catch_count, part.layout.catch_count);
    // The partial layout binds a subset of the labels, each where the full one does.
    for (label, offset) in &part.layout.labels {
        assert_eq!(
            full.layout.labels.get(label),
            Some(offset),
            "{name} {requested:?}: label {label}"
        );
    }
    for &function in requested {
        let function = function as usize;
        let ops = pi.function_ops(function);
        // Only a replay of every function emits `int_code_end` (the dispatch table follows).
        let full_ops = match fi.function_ops(function) {
            [rest @ .., last] if last.specific == op_int_code_end => rest,
            all => all,
        };
        assert_same_ops(name, function, full_ops, ops);
        for arg in ops.iter().flat_map(|op| &op.args) {
            match arg.ty {
                Type::Label if arg.val != 0 => assert!(
                    part.layout.labels.contains_key(&(arg.val as u32)),
                    "{name} function {function}: label {} unbound",
                    arg.val
                ),
                Type::FunEntry => {
                    let tramp = part.layout.lambda_trampolines[arg.val as usize];
                    assert!(
                        tramp.is_some(),
                        "{name} function {function}: lambda {}",
                        arg.val
                    );
                    assert_eq!(full.layout.lambda_trampolines[arg.val as usize], tramp);
                    if full.stp.beam.lambdas.entries()[arg.val as usize].num_free > 0 {
                        covered.trampolines += 1;
                    }
                }
                _ => {}
            }
        }
    }
    // The string table is read at a string load of an emitted function (where the full replay
    // has the same instruction).
    if let Some((site, _)) = part.layout.string_site {
        covered.strings += 1;
        let op = pi
            .ops
            .iter()
            .find(|op| op.code.contains(&(site as u32)))
            .unwrap_or_else(|| panic!("{name} {requested:?}: string site {site} not emitted"));
        let full_op = fi
            .ops
            .iter()
            .find(|op| op.code.contains(&(site as u32)))
            .expect("the full replay's instruction at the string site");
        assert_eq!(
            (op.specific, &op.args[..]),
            (full_op.specific, &full_op.args[..])
        );
    }
}

fn check_module(covered: &mut Coverage, path: PathBuf) {
    let name = path.file_stem().unwrap().to_string_lossy().into_owned();
    let bytes = std::fs::read(&path).expect("read beam");
    let (full, _area, source) = common::recorded(test_jit(), &bytes);
    let checksum = full.stp.beam.checksum;
    let image = &full.image;
    let mut installed: Vec<u32> = image.functions.iter().map(|f| f.code_info).collect();
    installed.push(image.code_end);
    let count = image.functions.len();
    // The summaries read from generic code agree with the specific instructions.
    for (index, function) in image.functions.iter().enumerate() {
        assert_eq!(
            (
                function.entry_label,
                function.arity,
                function.local_calls.clone()
            ),
            specific_summary(image.function_ops(index)),
            "{name}: summary of function {index}"
        );
    }
    for function in 0..count as u32 {
        check_partial(
            covered,
            &name,
            &source,
            checksum,
            &full,
            &installed,
            &[function],
        );
    }
    // Two functions with skipped ones in between.
    for first in (0..count as u32).step_by(7) {
        let second = (first + 5).min(count as u32 - 1);
        check_partial(
            covered,
            &name,
            &source,
            checksum,
            &full,
            &installed,
            &[second, first],
        );
    }
}

fn check_app(app: &str, modules: &[&str]) -> Coverage {
    let ebin = otp_lib_dir(app);
    let mut covered = Coverage::default();
    for module in modules {
        check_module(&mut covered, ebin.join(format!("{module}.beam")));
    }
    covered
}

#[test]
fn partial_replay_matches_full_stdlib() {
    let modules = [
        "lists",
        "maps",
        "string",
        "erl_scan",
        "gen_server",
        "json",
        "uri_string",
        "zip",
    ];
    let covered = check_app("stdlib", &modules);
    assert!(covered.trampolines > 0 && covered.strings > 0);
}

#[test]
fn partial_replay_matches_full_compiler() {
    let modules = ["compile", "beam_ssa_opt", "beam_ssa_codegen"];
    let covered = check_app("compiler", &modules);
    assert!(covered.trampolines > 0);
}

/// Modules with a `-nifs()` attribute: whether the load pads a function follows from the
/// `nif_start` of the functions before it, which a partial replay may skip.
#[test]
fn partial_replay_matches_full_modules_with_nifs() {
    check_app("crypto", &["crypto"]);
    check_app("kernel", &["prim_tty"]);
    check_app("stdlib", &["zstd"]);
}

/// The other modules of OTP with native functions: those that mark them from the first function
/// on, in the middle, or only once, and the preloaded ones.
#[test]
fn partial_replay_matches_full_other_modules_with_nifs() {
    check_app(
        "erts",
        &[
            "erl_tracer",
            "prim_buffer",
            "prim_file",
            "prim_net",
            "prim_socket",
            "zlib",
        ],
    );
    check_app("asn1", &["asn1rt_nif"]);
    check_app("public_key", &["pubkey_os_cacerts"]);
    check_app("runtime_tools", &["dyntrace"]);
}
