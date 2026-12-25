//! Everything a NIF can do in a call, in random order, against erl 29.1.1
//! (docs/runtime/nif-call.md). A callback without an after-effect returns through generated
//! code, the others through `beam_jit_post_nif`: the programs mix both in one process.

use arinsal_difftest::child::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/nif_call")
        .join(name)
}

fn build() -> arinsal_difftest::ScratchDir {
    let dir = arinsal_difftest::ScratchDir::new("arinsal-nif-call");
    let root = arinsal_difftest::reference::otp_root().expect("OTP root (erl on PATH)");
    let status = Command::new("cc")
        .args(["-O2", "-shared", "-fPIC"])
        .args(
            cfg!(target_os = "macos")
                .then_some(["-undefined", "dynamic_lookup"])
                .into_iter()
                .flatten(),
        )
        .arg("-I")
        .arg(root.join("usr/include"))
        .arg(fixture("nif_call.c"))
        .arg("-o")
        .arg(dir.join("nif_call.so"))
        .status_polled()
        .expect("cc");
    assert!(status.success());
    let status = Command::new("erlc")
        .arg("-o")
        .arg(&*dir)
        .arg(fixture("nif_call.erl"))
        .status_polled()
        .expect("erlc");
    assert!(status.success());
    dir
}

/// The output of `Expr`, one line per element of the list it returns.
fn eval(program: &Path, dir: &Path, expr: &str) -> Vec<String> {
    let eval = format!("ok = nif_call:load(), [io:format(\"~0p~n\", [X]) || X <- {expr}], halt().");
    let output = arinsal_difftest::child::timeout()
        .arg("400")
        .arg(program)
        .args(["+S2:2", "-noshell", "-pa"])
        .arg(dir)
        .args(["-eval", &eval])
        .output_polled()
        .expect("run");
    assert!(
        output.status.success(),
        "{}: {}{}",
        program.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn same(expr: &str) -> Vec<String> {
    let dir = build();
    let arinsal = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/arinsal");
    let expected = eval(Path::new("erl"), &dir, expr);
    let actual = eval(&arinsal, &dir, expr);
    for (actual, expected) in actual.iter().zip(&expected) {
        assert_eq!(actual, expected);
    }
    assert_eq!(actual.len(), expected.len());
    actual
}

#[test]
fn random_nif_programs_match_erts() {
    assert_eq!(same("nif_call:programs(1, 1500)").len(), 1500);
}

#[test]
fn a_nif_with_fragments_and_binaries_is_collected() {
    assert_eq!(same("[nif_call:pressure()]"), ["{ok,{true,true}}"]);
}

#[test]
fn a_nif_called_with_heap_fragments_matches_erts() {
    assert_eq!(same("[nif_call:fragments()]").len(), 1);
}

#[test]
fn temporary_objects_are_freed_at_the_end_of_the_call() {
    let lines = same("[nif_call:unaligned()]");
    assert!(lines[0].ends_with("true}}"), "{lines:?}");
}

#[test]
fn small_nifs_match_erts() {
    assert_eq!(same("[nif_call:echoes(), nif_call:yields()]").len(), 2);
}

#[test]
fn a_dirty_nif_that_raises_and_schedules_matches_erts() {
    assert_eq!(same("nif_call:reraised()").len(), 12);
}

#[test]
fn a_nif_collects_garbage_in_the_same_calls_as_in_erts() {
    assert_eq!(same("nif_call:collections()").len(), 2);
}

#[test]
fn memory_is_noted_for_a_nif_only_while_it_runs() {
    let lines = same("[nif_call:origins()]");
    assert!(lines[0].starts_with("{ok,{3,20,"), "{lines:?}");
}
