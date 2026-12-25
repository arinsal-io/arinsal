//! Fixed seeds of `tools/sig_fuzz/sig_fuzz.erl`: random processes that send each other every kind
//! of signal, checked against the rules that hold for each legal order of events. `run.sh` beside
//! the generator runs it for long.

use arinsal_difftest::child::CommandExt as _;
use std::path::Path;
use std::process::Command;

/// Seeds of a node: rounds with suspends, with timers, with schedulers offline and with dirty calls.
const SEEDS: u32 = 6;

/// What the seeds reach on one of the nodes at least, whatever the scheduling is.
const REACHED: [&str; 14] = [
    "alias_all",
    "alias_reply",
    "call_down",
    "dirty",
    "down",
    "exit_link",
    "exit_signal",
    "hibernate",
    "load",
    "reply_demonitor",
    "suspend",
    "timeout",
    "trace",
    "woken_wait",
];

/// Runs the seeds from `first_seed` on; what they printed.
fn node(schedulers: u32, first_seed: u32, ebin: &Path) -> String {
    let arinsal = crate::common::arinsal_binary()
        .expect("arinsal CLI not built; run `cargo build -p arinsal_erl_main`");
    let output = Command::new(arinsal)
        .args(["+S", &schedulers.to_string(), "-noshell", "-pa"])
        .arg(ebin)
        .args(["-run", "sig_fuzz", "main"])
        .args([first_seed.to_string(), SEEDS.to_string()])
        .output_polled()
        .expect("run arinsal");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains(&format!("rounds={SEEDS} violations=0")),
        "+S {schedulers}, seeds from {first_seed}: {}\n{stdout}\n{stderr}",
        output.status
    );
    stdout.into_owned()
}

#[test]
fn signals_of_random_processes_come_once_and_in_order() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/sig_fuzz/sig_fuzz.erl");
    let ebin = std::env::temp_dir().join(format!("arinsal-sig-fuzz-{}", std::process::id()));
    std::fs::create_dir_all(&ebin).expect("create the code directory");
    let compiled = Command::new("erlc")
        .arg("-o")
        .arg(&ebin)
        .arg(&source)
        .output_polled()
        .expect("run erlc");
    assert!(compiled.status.success(), "{compiled:?}");
    let ebin = ebin.as_path();
    let printed: String = std::thread::scope(|scope| {
        [(1, 100), (2, 200), (4, 300), (16, 400)]
            .map(|(schedulers, first_seed)| scope.spawn(move || node(schedulers, first_seed, ebin)))
            .into_iter()
            .map(|node| node.join().expect("a node without a violation"))
            .collect()
    });
    for what in REACHED {
        assert!(
            printed.contains(&format!("{{{what},")),
            "no {what}:\n{printed}"
        );
    }
    drop(std::fs::remove_dir_all(ebin));
}
