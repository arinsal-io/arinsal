//! Beyond erts: differential random-program fuzzer gate.
//!
//! Runs the first 400 seeds through `tools/tier2_fuzz/run.sh`, compiling each generated
//! module with `erlc` and comparing results, exceptions (class, reason, stack trace), and
//! reductions on `erl` 29.1.1 vs this build's `arinsal` binary. On Arinsal the worker first makes
//! every function of the module hot, and the compiler thread installs the regions the install
//! rule admits before the cases run.

use arinsal_difftest::child::CommandExt as _;
use std::path::Path;
use std::process::Command;

/// The first 400 seeds: two of three are random self-recursive functions whose arguments are
/// joins, swaps and leftovers of other iterations, the others cover all
/// generator archetypes (self tail recursion with 4000-red yields, binary loops, body recursion,
/// select_val/select_tuple_arity, guards/type tests, edge arithmetic, maps/tuples/lists/binaries,
/// funs/closures, try/catch, exceptions, receive). A region may charge fewer reductions than erl,
/// never more.
const GATE_SEEDS: &str = "0..399";

/// Functions of the gate's modules that ran in a tier-2 region: as many as the install rule, which
/// counts each backend's own instructions, admitted when the gate was set; fewer means the gate
/// tests less tier-2 code.
const MIN_INSTALLED: u64 = if cfg!(target_arch = "aarch64") {
    267
} else {
    301
};

#[test]
fn tier2_fuzz_400_fixed_seeds_match_reference_erl() {
    let arinsal_bin = crate::common::arinsal_binary()
        .expect("arinsal CLI not built; run `cargo build -p arinsal_erl_main`");

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("repo root from CARGO_MANIFEST_DIR");
    let run_sh = repo_root.join("tools/tier2_fuzz/run.sh");
    let out_dir = repo_root.join(format!("tmp/fuzz_gate_{}", std::process::id()));

    let output = Command::new(&run_sh)
        .arg(GATE_SEEDS)
        .args(["--batch", "64", "--max-minimize", "5"])
        .env("ARINSAL_BIN", &arinsal_bin)
        .env("FUZZ_OUT_DIR", &out_dir)
        .output_polled()
        .expect("run tools/tier2_fuzz/run.sh");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if output.status.success() {
        drop(std::fs::remove_dir_all(&out_dir));
    }
    assert!(
        output.status.success(),
        "tier2_fuzz gate failed (seeds={GATE_SEEDS}, out={}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out_dir.display()
    );
    assert!(
        stdout.contains("evaluated=400 passed=400 mismatches=0 compile_errors=0"),
        "unexpected tier2_fuzz summary:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let installed: u64 = stdout
        .split_once("installed=")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("no installed count in the summary:\n{stdout}"));
    assert!(
        installed >= MIN_INSTALLED,
        "{installed} functions ran in regions, at least {MIN_INSTALLED} expected:\n{stdout}"
    );
}
