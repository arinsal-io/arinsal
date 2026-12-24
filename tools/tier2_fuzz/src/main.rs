//! Random-program differential fuzzer for Arinsal tier-2 JIT vs reference `erl` 29.1.1.

mod ast;
mod fmt;
mod generator;
mod loops;
mod minimize;
mod rng;
mod runner;

use crate::ast::Module;
use crate::fmt::format_module;
use crate::generator::generate_module;
use crate::minimize::minimize;
use crate::runner::{
    DiffPair, EvalResponse, Mismatch, MismatchKind, WorkerNode, arinsal_env, compile_batch_erlc,
    discover_otp_root, format_response, stage_of,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::sync_channel;
use std::time::Instant;

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct RunConfig {
    seeds: Vec<u64>,
    arinsal_bin: PathBuf,
    ebin_dir: PathBuf,
    out_dir: PathBuf,
    scratch_root: PathBuf,
    batch_size: usize,
    compile_threads: usize,
    timeout_ms: u32,
    max_minimize: usize,
    min_steps: usize,
    fail_fast: bool,
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        print_usage();
        std::process::exit(2);
    }
    match args[1].as_str() {
        "generate" => {
            if args.len() < 3 {
                eprintln!("usage: tier2_fuzz generate <seed>");
                std::process::exit(2);
            }
            let seed: u64 = args[2].parse().expect("valid u64 seed");
            let m = generate_module(seed);
            print!("{}", format_module(&m));
        }
        "run" => {
            let cfg = parse_run_args(&args[2..]);
            let exit_code = run_fuzz(cfg);
            std::process::exit(exit_code);
        }
        _ => {
            print_usage();
            std::process::exit(2);
        }
    }
}

fn print_usage() {
    eprintln!(
        "usage:\n  tier2_fuzz generate <seed>\n  tier2_fuzz run --seeds <spec> --arinsal <bin> --ebin <dir> [--out <dir>] [--batch N] [--compile-threads N] [--timeout-ms N] [--max-minimize N] [--min-steps N] [--fail-fast]"
    );
}

fn parse_seeds(spec: &str) -> Vec<u64> {
    let spec = spec.trim();
    if let Some((start, count)) = spec.split_once(':') {
        let s: u64 = start.parse().expect("valid start seed");
        let n: u64 = count.parse().expect("valid seed count");
        return (s..s + n).collect();
    }
    if let Some((a, b)) = spec.split_once("..=") {
        let lo: u64 = a.parse().expect("valid range start");
        let hi: u64 = b.parse().expect("valid range end");
        return (lo..=hi).collect();
    }
    if let Some((a, b)) = spec.split_once("..") {
        let lo: u64 = a.parse().expect("valid range start");
        let hi: u64 = b.parse().expect("valid range end");
        return (lo..=hi).collect();
    }
    if let Some((a, b)) = spec.split_once('-') {
        let lo: u64 = a.parse().expect("valid range start");
        let hi: u64 = b.parse().expect("valid range end");
        return (lo..=hi).collect();
    }
    if spec.contains(',') {
        return spec
            .split(',')
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.trim().parse().expect("valid seed in list"))
            .collect();
    }
    let single: u64 = spec.parse().expect("valid seed or count");
    vec![single]
}

fn parse_run_args(args: &[String]) -> RunConfig {
    let mut seeds_spec: Option<String> = None;
    let mut arinsal_bin: Option<PathBuf> = None;
    let mut ebin_dir: Option<PathBuf> = None;
    let mut out_dir = PathBuf::from("tmp/fuzz");
    let mut scratch_root = PathBuf::from("tmp");
    let mut batch_size: usize = 64;
    let mut compile_threads: usize = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 8))
        .unwrap_or(4);
    let mut timeout_ms: u32 = 5000;
    let mut max_minimize: usize = 30;
    let mut min_steps: usize = 200;
    let mut fail_fast = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--seeds" => {
                i += 1;
                seeds_spec = Some(args[i].clone());
            }
            "--arinsal" => {
                i += 1;
                arinsal_bin = Some(PathBuf::from(&args[i]));
            }
            "--ebin" => {
                i += 1;
                ebin_dir = Some(PathBuf::from(&args[i]));
            }
            "--out" => {
                i += 1;
                out_dir = PathBuf::from(&args[i]);
            }
            "--scratch" => {
                i += 1;
                scratch_root = PathBuf::from(&args[i]);
            }
            "--batch" => {
                i += 1;
                batch_size = args[i].parse().expect("valid --batch");
            }
            "--compile-threads" => {
                i += 1;
                compile_threads = args[i].parse().expect("valid --compile-threads");
            }
            "--timeout-ms" => {
                i += 1;
                timeout_ms = args[i].parse().expect("valid --timeout-ms");
            }
            "--max-minimize" => {
                i += 1;
                max_minimize = args[i].parse().expect("valid --max-minimize");
            }
            "--min-steps" => {
                i += 1;
                min_steps = args[i].parse().expect("valid --min-steps");
            }
            "--fail-fast" => {
                fail_fast = true;
            }
            other => {
                eprintln!("unknown argument: {other}");
                print_usage();
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let seeds = parse_seeds(&seeds_spec.expect("--seeds is required"));
    RunConfig {
        seeds,
        arinsal_bin: arinsal_bin.expect("--arinsal is required"),
        ebin_dir: ebin_dir.expect("--ebin is required"),
        out_dir,
        scratch_root,
        batch_size: batch_size.max(1),
        compile_threads: compile_threads.max(1),
        timeout_ms,
        max_minimize,
        min_steps,
        fail_fast,
    }
}

struct CompiledItem {
    seed: u64,
    module: Module,
    beam: Result<Vec<u8>, String>,
}

fn save_failure(
    out_dir: &Path,
    seed: u64,
    orig: &Module,
    minimized: Option<&Module>,
    mm: &Mismatch,
    min_info: Option<(usize, usize)>,
) {
    let dir = out_dir.join(seed.to_string());
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("failed to create {}: {e}", dir.display());
        return;
    }
    let orig_src = format_module(orig);
    let _ = std::fs::write(dir.join(format!("orig_{}.erl", orig.name)), &orig_src);
    let final_mod = minimized.unwrap_or(orig);
    let final_src = format_module(final_mod);
    let _ = std::fs::write(dir.join(format!("{}.erl", final_mod.name)), &final_src);
    let _ = std::fs::write(dir.join("erl_out.txt"), format_response(&mm.erl_resp));
    let _ = std::fs::write(
        dir.join("arinsal_out.txt"),
        format_response(&mm.arinsal_resp),
    );
    let min_note = match min_info {
        Some((tried, acc)) => format!(
            "minimized: yes (tried={tried}, accepted={acc}, bytes {} -> {})\n",
            orig_src.len(),
            final_src.len()
        ),
        None => "minimized: no (cap reached)\n".to_string(),
    };
    let diff = format!(
        "seed: {seed}\nmodule: {}\nkind: {}\noutcome: {}\nsummary: {}\n{min_note}",
        orig.name,
        mm.kind.label(),
        mm.case_index
            .map_or_else(|| "none".into(), |i| stage_of(i, final_mod.cases.len())),
        mm.summary
    );
    let _ = std::fs::write(dir.join("diff.txt"), diff);
}

fn run_fuzz(cfg: RunConfig) -> i32 {
    let total = cfg.seeds.len();
    let start = Instant::now();
    let scratch_dir = cfg
        .scratch_root
        .join(format!("fuzz_scratch_{}", std::process::id()));
    std::fs::create_dir_all(&scratch_dir).expect("create scratch dir");
    let _scratch_guard = TempDirGuard(scratch_dir.clone());

    let otp_root = discover_otp_root().expect("discover OTP root via erl");
    let a_env = arinsal_env(&cfg.arinsal_bin, &otp_root);

    let erl_node = WorkerNode::spawn(
        "erl",
        PathBuf::from("erl"),
        cfg.ebin_dir.clone(),
        Vec::new(),
    )
    .expect("spawn reference erl worker");
    let arinsal_node = WorkerNode::spawn(
        "arinsal",
        cfg.arinsal_bin.clone(),
        cfg.ebin_dir.clone(),
        a_env,
    )
    .expect("spawn arinsal worker");

    let mut pair = DiffPair {
        erl: erl_node,
        arinsal: arinsal_node,
        timeout_ms: cfg.timeout_ms,
    };

    eprintln!(
        "tier2_fuzz: starting {total} seeds (batch={}, compile_threads={}, arinsal={})",
        cfg.batch_size,
        cfg.compile_threads,
        cfg.arinsal_bin.display()
    );

    let seeds = Arc::new(cfg.seeds);
    let cursor = Arc::new(AtomicUsize::new(0));
    let batch_counter = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = sync_channel::<Vec<CompiledItem>>(cfg.compile_threads * 2);

    let mut workers = Vec::with_capacity(cfg.compile_threads);
    for _ in 0..cfg.compile_threads {
        let seeds = Arc::clone(&seeds);
        let cursor = Arc::clone(&cursor);
        let batch_counter = Arc::clone(&batch_counter);
        let scratch = scratch_dir.clone();
        let tx = tx.clone();
        let bsz = cfg.batch_size;
        workers.push(std::thread::spawn(move || {
            loop {
                let start_idx = cursor.fetch_add(bsz, Ordering::Relaxed);
                if start_idx >= seeds.len() {
                    break;
                }
                let end_idx = (start_idx + bsz).min(seeds.len());
                let bid = batch_counter.fetch_add(1, Ordering::Relaxed);
                let bdir = scratch.join(format!("b_{bid}"));
                let mut mods = Vec::with_capacity(end_idx - start_idx);
                let mut srcs = Vec::with_capacity(end_idx - start_idx);
                for &seed in &seeds[start_idx..end_idx] {
                    let m = generate_module(seed);
                    let src = format_module(&m);
                    srcs.push((m.name.clone(), src));
                    mods.push((seed, m));
                }
                let beams = compile_batch_erlc(&bdir, &srcs);
                let batch: Vec<CompiledItem> = mods
                    .into_iter()
                    .zip(beams)
                    .map(|((seed, module), beam)| CompiledItem { seed, module, beam })
                    .collect();
                if tx.send(batch).is_err() {
                    break;
                }
            }
        }));
    }
    drop(tx);

    let min_scratch = scratch_dir.join("minimize");
    let mut evaluated: usize = 0;
    let mut passed: usize = 0;
    let mut compile_errors: usize = 0;
    let mut mismatches: usize = 0;
    // Functions that ran in a tier-2 region on Arinsal, over the modules that passed.
    let mut installed: u64 = 0;
    let mut minimized_per_sig: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_bucket: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_kind: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut stopped_early = false;

    'outer: for batch in rx {
        for item in batch {
            evaluated += 1;
            let beam = match item.beam {
                Ok(b) => b,
                Err(err) => {
                    compile_errors += 1;
                    if compile_errors <= 5 {
                        eprintln!("COMPILE ERROR seed={}: {err}", item.seed);
                    }
                    continue;
                }
            };
            match pair.check_module(&item.module.name, &beam) {
                Ok(regions) => {
                    passed += 1;
                    installed += u64::from(regions);
                }
                Err(mm) => {
                    mismatches += 1;
                    *by_kind.entry(mm.kind.label()).or_insert(0) += 1;
                    let sig_key = mismatch_bucket(&mm);
                    *by_bucket.entry(sig_key.clone()).or_insert(0) += 1;
                    let seen_for_sig = minimized_per_sig.entry(sig_key.clone()).or_insert(0);
                    // Always minimize non-reduction mismatches (up to max_minimize per bucket);
                    // cap repeated identical reduction deltas to 3 minimized examples per delta.
                    let sig_cap = if mm.kind == MismatchKind::ReductionsDiff {
                        cfg.max_minimize.min(3)
                    } else {
                        cfg.max_minimize
                    };
                    if *seen_for_sig < sig_cap {
                        *seen_for_sig += 1;
                        eprintln!(
                            "MISMATCH #{mismatches} seed={} kind={} [{}] {}: {}",
                            item.seed,
                            mm.kind.label(),
                            sig_key,
                            mm.case_index
                                .map_or_else(String::new, |i| stage_of(i, item.module.cases.len())),
                            mm.summary
                        );
                        let res =
                            minimize(&item.module, mm, &mut pair, &min_scratch, cfg.min_steps);
                        save_failure(
                            &cfg.out_dir,
                            item.seed,
                            &item.module,
                            Some(&res.module),
                            &res.mismatch,
                            Some((res.steps_tried, res.steps_accepted)),
                        );
                        eprintln!(
                            "  -> minimized seed={} into {}/{} (steps tried={}, accepted={})",
                            item.seed,
                            cfg.out_dir.display(),
                            item.seed,
                            res.steps_tried,
                            res.steps_accepted
                        );
                    } else if mismatches <= 20 {
                        eprintln!(
                            "MISMATCH #{mismatches} seed={} kind={} [{} cap] {}",
                            item.seed,
                            mm.kind.label(),
                            sig_key,
                            mm.summary
                        );
                    }
                    if cfg.fail_fast {
                        stopped_early = true;
                        break 'outer;
                    }
                }
            }
            if evaluated.is_multiple_of(1000) || evaluated == total {
                let elapsed = start.elapsed().as_secs_f64();
                let rate = if elapsed > 0.0 {
                    evaluated as f64 / elapsed
                } else {
                    0.0
                };
                eprintln!(
                    "progress: {evaluated}/{total} ({rate:.1} mod/s) passed={passed} mismatches={mismatches} compile_err={compile_errors}"
                );
            }
        }
    }

    if stopped_early {
        cursor.store(seeds.len(), Ordering::Relaxed);
    }
    for w in workers {
        let _ = w.join();
    }

    let DiffPair { erl, arinsal, .. } = pair;
    erl.stop();
    arinsal.stop();

    let elapsed = start.elapsed().as_secs_f64();
    let rate = if elapsed > 0.0 {
        evaluated as f64 / elapsed
    } else {
        0.0
    };
    println!(
        "SUMMARY: evaluated={evaluated} passed={passed} mismatches={mismatches} compile_errors={compile_errors} installed={installed} elapsed={elapsed:.2}s throughput={rate:.1} mod/s"
    );
    if !by_kind.is_empty() {
        let parts: Vec<String> = by_kind.iter().map(|(k, v)| format!("{k}={v}")).collect();
        println!("MISMATCH_KINDS: {}", parts.join(", "));
    }
    if !by_bucket.is_empty() {
        let parts: Vec<String> = by_bucket.iter().map(|(k, v)| format!("{k}={v}")).collect();
        println!("MISMATCH_BUCKETS: {}", parts.join(", "));
    }

    if mismatches == 0 && compile_errors == 0 {
        0
    } else {
        1
    }
}

fn mismatch_bucket(mm: &Mismatch) -> String {
    if mm.kind == MismatchKind::ReductionsDiff
        && let (Some(idx), EvalResponse::Ok(ec, _), EvalResponse::Ok(ac, _)) =
            (mm.case_index, &mm.erl_resp, &mm.arinsal_resp)
        && let (Some(e), Some(a)) = (ec.get(idx), ac.get(idx))
    {
        let delta = a.reds as i128 - e.reds as i128;
        return format!("reds_delta:{delta:+}");
    }
    mm.kind.label().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seed_spec_parsing() {
        assert_eq!(parse_seeds("42"), vec![42]);
        assert_eq!(parse_seeds("1..5"), vec![1, 2, 3, 4, 5]);
        assert_eq!(parse_seeds("1..=4"), vec![1, 2, 3, 4]);
        assert_eq!(parse_seeds("10-12"), vec![10, 11, 12]);
        assert_eq!(parse_seeds("100:3"), vec![100, 101, 102]);
        assert_eq!(parse_seeds("7, 2, 9"), vec![7, 2, 9]);
    }

    #[test]
    fn deterministic_generation() {
        let a = format_module(&generate_module(12345));
        let b = format_module(&generate_module(12345));
        let c = format_module(&generate_module(12346));
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(a.contains("-module(fuzz_12345)."));
        assert!(a.contains("fuzz_cases() ->"));
    }
}
