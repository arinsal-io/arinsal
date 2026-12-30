//! What compiling a long function takes: memory and time grow with its length, not with its
//! square. Every pass keeps what it knows of the values at each block and on each edge, and a
//! production node must not run out of memory because one of its functions is long.
#![cfg(target_os = "linux")]

mod common;

use arinsal_test_child::CommandExt as _;
use arinsal_tier2::build::ModuleIndex;
use arinsal_tier2::codegen::{emit_candidate, region_candidate};
use arinsal_tier2::emit::InstalledModule;
use arinsal_tier2_rt::Speculation;
use std::collections::HashMap;
use std::fmt::Write;

/// Statements in a row, each of which may fail to the next clause.
fn line(n: usize) -> String {
    let mut s = String::from("f(L0, S0, 0) -> {S0, L0};\nf(L0, S0, N) ->\n");
    for i in 1..=n {
        let p = i - 1;
        writeln!(
            s,
            "[H{i} | L{i}] = L{p}, S{i} = (S{p} + H{i}) band 1048575,"
        )
        .unwrap();
    }
    s + &format!("f(L{n}, S{n}, N - 1).\n")
}

/// As [`line`], with sixty values alive all along and a join after each statement.
fn alive(n: usize) -> String {
    let mut s = String::from("f([], A) -> A;\nf([H | T], A0) ->\n");
    for i in 0..60 {
        writeln!(s, "V{i} = (H + {i}) band 255,").unwrap();
    }
    for i in 1..=n {
        let (p, v, w) = (i - 1, i % 60, i * 7 % 60);
        writeln!(
            s,
            "A{i} = if A{p} > V{v} -> A{p} - 1; true -> A{p} + V{w} end,"
        )
        .unwrap();
    }
    let sum: String = (0..60).map(|i| format!(" + V{i}")).collect();
    s + &format!("f(T, (A{n}{sum}) band 65535).\n")
}

/// `n` nested `case`s whose arms all join.
fn deep(n: usize) -> String {
    let mut s = String::from("f([], A, B) -> {A, B};\nf([H | T], A0, B) -> X = H band 255, A = ");
    for i in 0..n {
        writeln!(
            s,
            "case (X + {i}) band {} of 0 -> A0 + {i}; _ ->",
            i % 60 + 1
        )
        .unwrap();
    }
    s + "B" + &" end".repeat(n) + ", f(T, A band 65535, X + B band 15).\n"
}

/// `n` clauses of a binary match.
fn clauses(n: usize) -> String {
    let mut s = String::new();
    for i in 0..n {
        let (a, b, bits, min) = (i * 7919 % 256, i * 31 % 256, 8 + 8 * (i % 3), i % 200);
        writeln!(
            s,
            "f(<<{a}, {b}, X:{bits}, R/binary>>, A) when X > {min} -> f(R, (A + X) band 65535);"
        )
        .unwrap();
    }
    s + "f(<<_, R/binary>>, A) -> f(R, A + 1);\nf(<<>>, A) -> A.\n"
}

fn compiled(module: &str, functions: &str) -> Vec<u8> {
    let dir = std::env::temp_dir().join(format!("{module}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch directory");
    let source = dir.join(format!("{module}.erl"));
    let text = format!("-module({module}).\n-compile(export_all).\n{functions}");
    std::fs::write(&source, text).expect("write the source");
    let mut erlc = arinsal_test_child::timeout();
    erlc.args(["120", "erlc", "-o"]).arg(&dir).arg(&source);
    let out = erlc.output_polled().expect("erlc runs");
    assert!(out.status.success(), "erlc {module}: {out:?}");
    let beam = std::fs::read(dir.join(format!("{module}.beam"))).expect("the compiled module");
    std::fs::remove_dir_all(&dir).expect("remove the scratch directory");
    beam
}

/// The peak of this process's memory, in MB (`proc(5)`).
fn peak_mb() -> usize {
    let status = std::fs::read_to_string("/proc/self/status").expect("/proc/self/status");
    let line = status.lines().find_map(|l| l.strip_prefix("VmHWM:"));
    let kb = line.and_then(|l| l.trim().strip_suffix(" kB"));
    kb.expect("VmHWM")
        .trim()
        .parse::<usize>()
        .expect("a number")
        / 1024
}

/// The memory building and emitting the region of `f` takes, in MB.
fn cost(module: &str, functions: &str) -> usize {
    arinsal_vm::nif_test_support::erl_init_test_runtime();
    let jit = arinsal_vm::erts_bga();
    let beam = compiled(module, functions);
    let (replayed, _area, _source) = common::recorded(jit, &beam);
    let index = ModuleIndex::new(&replayed.image);
    let labels = &replayed.layout.labels;
    let installed = InstalledModule {
        code_hdr: 0x2000_0000,
        code_length: 0x1000_0000,
        labels: labels
            .iter()
            .map(|(&label, &at)| (label, 0x2000_0000 + at as usize))
            .collect(),
        lambda_trampolines: Vec::new(),
        literals: HashMap::new(),
        imports: Vec::new(),
        lambdas: Vec::new(),
        string_table: 0,
        catches: Vec::new(),
    };
    // Writing 5 resets the peak to what the process holds now.
    std::fs::write("/proc/self/clear_refs", "5").expect("reset the peak");
    let before = peak_mb();
    let candidate = region_candidate(&replayed, 0, &index, Speculation::Ranges).expect("a region");
    let region = emit_candidate(jit, &replayed, &installed, None, candidate).expect("its code");
    assert!(region.code_size > 100_000, "{module}: {}", region.code_size);
    peak_mb() - before
}

/// A function of 3000 statements takes less than 100 MB, whatever joins and lives in it (one of
/// them took 20 GB when every block kept a map of its own).
#[test]
fn a_long_function_takes_little_memory() {
    let shapes: [(&str, String); 4] = [
        ("tier2_cost_line", line(3000)),
        ("tier2_cost_alive", alive(3000)),
        ("tier2_cost_deep", deep(3000)),
        ("tier2_cost_clauses", clauses(1000)),
    ];
    for (module, functions) in shapes {
        let mb = cost(module, &functions);
        assert!(mb < 100, "{module}: {mb} MB");
    }
}
