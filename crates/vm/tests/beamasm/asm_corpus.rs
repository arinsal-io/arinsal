use arinsal_beamasm::beam_asm_global::{BeamGlobalAssembler, ProcessOffsets};
use arinsal_beamjit::compile_module;
use arinsal_difftest::child::CommandExt as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static GLOBAL_ASSEMBLER: OnceLock<BeamGlobalAssembler> = OnceLock::new();

#[cfg(feature = "bench-alloc-count")]
use stats_alloc::{INSTRUMENTED_SYSTEM, Region, StatsAlloc};
#[cfg(feature = "bench-alloc-count")]
use std::alloc::System;

#[cfg(feature = "bench-alloc-count")]
#[global_allocator]
static GLOBAL_ALLOCATOR: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

fn collect_beams(root: &Path, output: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_beams(&path, output);
        } else if path
            .extension()
            .is_some_and(|extension| extension == "beam")
        {
            output.push(path);
        }
    }
}

/// Runs `program` and returns its standard output as a path.
fn command_path(program: &str, args: &[&str]) -> Option<PathBuf> {
    let output = std::process::Command::new(program)
        .args(args)
        .output_polled()
        .ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    let text = text.trim();
    (output.status.success() && !text.is_empty()).then(|| PathBuf::from(text))
}

#[test]
fn otp_and_elixir_corpus_compiles_with_beamasm() {
    // `erl` and `elixir` run before the node boots: after it, SIGCHLD is ignored and their
    // output would come back with ECHILD instead of an exit status.
    let roots = [
        std::env::var_os("ARINSAL_OTP_ROOT")
            .map(PathBuf::from)
            .or_else(|| {
                command_path(
                    "erl",
                    &[
                        "-noshell",
                        "-eval",
                        "io:format(\"~s\",[code:root_dir()]),halt().",
                    ],
                )
            })
            .expect("OTP 29.1.1 root: set ARINSAL_OTP_ROOT or put erl on PATH"),
        std::env::var_os("ARINSAL_ELIXIR_ROOT")
            .map(PathBuf::from)
            .or_else(|| {
                // `lib/elixir` -> `lib` -> the Elixir root.
                command_path("elixir", &["-e", "IO.write(:code.lib_dir(:elixir))"])
                    .and_then(|lib| lib.parent()?.parent().map(PathBuf::from))
            })
            .expect("Elixir root: set ARINSAL_ELIXIR_ROOT or put elixir on PATH"),
    ];
    let _node = crate::common::node();
    let mut paths = Vec::new();
    for root in &roots {
        collect_beams(root, &mut paths);
    }
    if let Some(module) = std::env::var_os("ARINSAL_BEAMASM_CORPUS_MODULE") {
        let module = module.to_string_lossy();
        paths.retain(|path| path.file_stem().is_some_and(|stem| stem == module.as_ref()));
    }
    assert!(!paths.is_empty(), "OTP and Elixir BEAM corpus is absent");

    let mut issues = Vec::new();
    let mut reason_counts = std::collections::BTreeMap::<String, usize>::new();
    let mut native_count = 0usize;
    for path in &paths {
        let bytes =
            std::fs::read(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        let beam = arinsal_beamops::disasm::read(&bytes)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        match compile_module(&bytes, global_assembler()) {
            Ok((mut stp, _code)) => {
                native_count += stp.beam.code.function_count as usize;
                arinsal_beamjit::beamasm_delete_assembler(&mut stp);
            }
            Err(error) => {
                *reason_counts
                    .entry(format!("compile error: {error}"))
                    .or_default() += 1;
                issues.push(format!("{}: emitter/compile error: {error}", beam.module()));
            }
        }
    }
    issues.sort();
    eprintln!(
        "BeamAsm corpus: {} modules, {native_count} native functions, {} issues",
        paths.len(),
        issues.len()
    );
    let mut reason_counts = reason_counts.into_iter().collect::<Vec<_>>();
    reason_counts.sort_by(|(left_reason, left_count), (right_reason, right_count)| {
        right_count
            .cmp(left_count)
            .then_with(|| left_reason.cmp(right_reason))
    });
    for (reason, count) in reason_counts.iter().take(60) {
        eprintln!("  blocker {count}: {reason}");
    }
    for issue in &issues {
        eprintln!("  {issue}");
    }
    assert!(
        issues.is_empty(),
        "BeamAsm corpus has {} unsupported functions or compile failures",
        issues.len()
    );
}

/// erts BeamAsm reaches every X register through getXRef (beam_asm.hpp:252-259, OTP-29.1.1),
/// so operands above the register cache never send a function to the interpreter. The
/// fixtures keep X6+ operands in most op families; `jit_xmem.rs` runs them against `erl`.
#[test]
fn extended_x_fixtures_compile_with_beamasm() {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("asm_corpus_xmem");
    std::fs::create_dir_all(&root).unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../beamjit/tests/fixtures");
    let modules = [
        ("jit_xmem.erl", "jit_xmem"),
        ("jit_xmem_asm.S", "jit_xmem_asm"),
        ("jit_big_range.erl", "jit_big_range"),
    ];
    // erlc runs before the node boots, as in otp_and_elixir_corpus_compiles_with_beamasm.
    for (file, _) in modules {
        let output = std::process::Command::new("erlc")
            .arg("-o")
            .arg(&root)
            .arg(fixtures.join(file))
            .output_polled()
            .expect("erlc must be on PATH");
        assert!(
            output.status.success(),
            "erlc {file}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let _node = crate::common::node();
    for (file, module) in modules {
        let bytes = std::fs::read(root.join(format!("{module}.beam"))).unwrap();
        let (mut stp, _code) = compile_module(&bytes, global_assembler()).unwrap();
        assert!(
            stp.beam.code.function_count > 0,
            "{file}: no native functions"
        );
        arinsal_beamjit::beamasm_delete_assembler(&mut stp);
    }
}

/// Per-module BeamAsm compile time over 200 Elixir modules (`--run-ignored all`, release).
#[test]
#[ignore = "benchmark"]
fn beamasm_compile_time_per_module() {
    let dir = std::env::var_os("ARINSAL_BENCH_BEAMS")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            command_path("elixir", &["-e", "IO.write(:code.lib_dir(:elixir))"])
                .expect("elixir on PATH")
                .join("ebin")
        });
    let _node = crate::common::node();
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "beam"))
        .collect();
    files.sort();
    if std::env::var_os("ARINSAL_BENCH_ALL").is_none() {
        files.truncate(200);
    }
    let mut samples = Vec::new();
    #[cfg(feature = "bench-alloc-count")]
    let mut allocation_samples = Vec::new();
    let mut total_bytes = 0usize;
    #[cfg(feature = "bench-alloc-count")]
    let mut total_raw_ops = 0usize;
    let mut layout_hash = std::collections::hash_map::DefaultHasher::new();
    let repeat: usize = std::env::var("ARINSAL_BENCH_REPEAT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(1);
    for path in files.iter().cycle().take(files.len() * repeat) {
        let bytes = std::fs::read(path).unwrap();
        total_bytes += bytes.len();
        #[cfg(feature = "bench-alloc-count")]
        {
            let beam = arinsal_beamops::disasm::read(&bytes).unwrap();
            total_raw_ops += beam.code.len();
        }
        #[cfg(feature = "bench-alloc-count")]
        let allocation_region = Region::new(GLOBAL_ALLOCATOR);
        let start = std::time::Instant::now();
        let compiled = compile_module(&bytes, global_assembler());
        samples.push(start.elapsed().as_secs_f64() * 1000.0);
        #[cfg(feature = "bench-alloc-count")]
        {
            let allocation_stats = allocation_region.change();
            allocation_samples.push(allocation_stats.allocations + allocation_stats.reallocations);
        }
        // The layout must not change with a faster compiler: hash the entry offsets.
        if let Ok((mut stp, code)) = compiled {
            use std::hash::{Hash, Hasher};
            let ba = arinsal_beamjit::beamasm_ba(&stp).expect("stp->ba");
            let base = code.as_ptr() as usize;
            let mut offsets: Vec<_> = ba
                .functions()
                .iter()
                .map(|&label| {
                    let ci = arinsal_beamjit::beamasm_get_code(ba, label).expect("function label");
                    (label, ci - base)
                })
                .collect();
            offsets.sort();
            offsets.hash(&mut layout_hash);
            let name = arinsal_term::global_atoms()
                .text(stp.beam.module_atom())
                .unwrap_or_default();
            if let Some(dump) = std::env::var_os("ARINSAL_BENCH_DUMP") {
                use std::io::Write;
                let mut file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(dump)
                    .unwrap();
                writeln!(file, "MOD {name} total={}", code.capacity()).unwrap();
                for (label, offset) in &offsets {
                    writeln!(file, "{label} {offset}").unwrap();
                }
            }
            if std::env::var_os("ARINSAL_BENCH_PRINT").is_some() {
                let mut one = std::collections::hash_map::DefaultHasher::new();
                offsets.hash(&mut one);
                println!("MOD {name} {:x} fns={}", one.finish(), offsets.len());
            }
            arinsal_beamjit::beamasm_delete_assembler(&mut stp);
        }
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = samples.len();
    println!("LAYOUT {:x}", std::hash::Hasher::finish(&layout_hash));
    println!(
        "BEAMASM modules={n} bytes={total_bytes} median={:.3} ms p95={:.3} ms mean={:.3} ms total={:.1} ms",
        samples[n / 2],
        samples[n * 95 / 100],
        samples.iter().sum::<f64>() / n as f64,
        samples.iter().sum::<f64>()
    );
    #[cfg(feature = "bench-alloc-count")]
    {
        allocation_samples.sort_unstable();
        println!(
            "ALLOCATIONS modules={n} median={} p95={} mean={:.1} events/module raw_ops={total_raw_ops} mean={:.3} events/raw_op (alloc + realloc)",
            allocation_samples[n / 2],
            allocation_samples[n * 95 / 100],
            allocation_samples.iter().sum::<usize>() as f64 / n as f64,
            allocation_samples.iter().sum::<usize>() as f64 / total_raw_ops as f64,
        );
    }
}

/// The process-wide fragments (`ga`), built once as the VM builds them.
pub(super) fn global_assembler() -> &'static BeamGlobalAssembler {
    GLOBAL_ASSEMBLER.get_or_init(|| {
        BeamGlobalAssembler::new(ProcessOffsets {
            state: arinsal_vm::PROCESS_STATE_OFFSET as u32,
            sig_qs_save: arinsal_vm::PROCESS_SIGQ_SAVE_OFFSET as u32,
            message_term: arinsal_vm::ERTS_MESSAGE_TERM_OFFSET as u32,
            def_arg_reg5: arinsal_vm::PROCESS_DEF_ARG_REG5_OFFSET as u32,
        })
        .unwrap()
    })
}
