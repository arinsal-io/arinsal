//! Random changes of a module that processes run on every scheduler, against a model
//! (`code_model.erl`): new versions, `code:purge/1` and `code:soft_purge/1`, `load_nif` with
//! libraries that agree and that refuse, call counters, call time and memory, local trace,
//! regions of the optimising compiler, and schedulers that stop meanwhile. The model is OTP's:
//! erl follows it too. A second program ends the node with a crash dump in the middle of it all
//! (docs/runtime/code-changes.md).
//!
//! The binary under test asserts besides that every store into code is made while the schedulers
//! stand still, and that each of them issues its barrier before it goes on.

use super::nif_dynamic::{compile_so, work_dir};
use arinsal_difftest::child::CommandExt as _;
use std::path::Path;
use std::process::Command;

/// The compiled programs and the native library of the module, and its path in Erlang syntax.
fn code_dir(name: &str) -> (arinsal_difftest::ScratchDir, String) {
    let dir = work_dir(name);
    for (module, source) in [
        ("code_model", include_str!("code_model.erl")),
        (
            "tier2_sync",
            include_str!("../fixtures/tier2/tier2_sync.erl"),
        ),
    ] {
        let file = dir.join(format!("{module}.erl"));
        std::fs::write(&file, source).expect("write source");
        let status = Command::new("erlc")
            .arg("-o")
            .arg(&*dir)
            .arg(&file)
            .status_polled()
            .expect("erlc");
        assert!(status.success(), "erlc {module}");
    }
    let library = compile_so(&dir, "code_model_nif", include_str!("code_model.c"));
    let path = format!("{:?}", library.to_str().expect("UTF-8 path"));
    (dir, path)
}

/// The model decides, so no answer of erl is needed: a difference ends the node with the step.
fn assert_follows_the_model(schedulers: &str, seeds: &[u32], steps: u32) {
    let (dir, path) = code_dir(&format!("code-model-{}", schedulers.replace(':', "-")));
    for seed in seeds {
        crate::common::peer_eval_dir(
            &["+S", schedulers],
            &dir,
            &format!("code_model:run({seed}, {steps}, {path}, load)"),
        );
    }
}

/// The changer by itself: OTP 29.1.1 may end when it loads a library over a function in which a
/// process waits.
#[test]
fn the_model_of_changed_code_is_that_of_erl() {
    let (dir, path) = code_dir("code-model-alone");
    for seed in 1..=6 {
        let run = format!("code_model:run({seed}, 300, {path}, alone)");
        let flags = ["+S", "4:4"];
        let expected =
            crate::common::eval_once(Path::new("erl"), &flags, &dir, &run).expect("reference erl");
        let actual = crate::common::peer_eval_dir(&flags, &dir, &run);
        similar_asserts::assert_eq!(expected, actual, "seed {seed}");
    }
}

#[test]
fn random_changes_under_load_follow_the_model() {
    assert_follows_the_model("4:4", &[1, 2, 3, 4], 150);
}

#[test]
fn random_changes_with_more_schedulers_than_processors_follow_the_model() {
    assert_follows_the_model("8:8", &[5, 6], 60);
}

/// With one scheduler every process that is not the changer waits inside the changed code.
#[test]
fn random_changes_on_one_scheduler_follow_the_model() {
    assert_follows_the_model("1:1", &[7, 8, 9, 10], 150);
}

/// `halt/1` with a text while the module changes: the dump suspends the schedulers wherever they
/// are, and has to end.
#[test]
fn a_crash_dump_ends_while_code_changes_at_random() {
    let (dir, path) = code_dir("code-model-dump");
    let cli = crate::common::arinsal_binary()
        .expect("arinsal CLI not built; run `cargo build -p arinsal_erl_main`");
    let file = dir.join("erl_crash.dump");
    let limit = (120 * arinsal_difftest::timeout_scale()).to_string();
    for (seed, schedulers) in ["4:4", "4:1", "1:1", "4:4", "2:2", "4:1", "8:8", "1:1"]
        .into_iter()
        .enumerate()
    {
        drop(std::fs::remove_file(&file));
        let output = arinsal_difftest::child::timeout()
            .args(["-s", "KILL", &limit])
            .arg(&cli)
            .args(["+S", schedulers, "-noshell", "-noinput", "-pa"])
            .arg(&*dir)
            .arg("-eval")
            .arg(format!("code_model:dump({seed}, {path}, load)."))
            .env("ERL_CRASH_DUMP", &file)
            .env("ERL_CRASH_DUMP_SECONDS", "-1")
            .output_polled()
            .expect("run arinsal");
        let dump = std::fs::read(&file).unwrap_or_default();
        assert!(
            output.status.code() == Some(1) && dump.ends_with(b"\n=end\n"),
            "seed {seed} {schedulers}: {:?}, {} bytes of dump: {}{}",
            output.status,
            dump.len(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
