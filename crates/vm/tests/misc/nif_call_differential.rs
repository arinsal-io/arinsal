//! Everything a NIF can do in a call, in random order, against erl 29.1.1
//! (docs/runtime/nif-call.md). A callback without an after-effect returns through generated
//! code, the others through `beam_jit_post_nif`: the programs mix both in one process.

use arinsal_difftest::child::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

fn fixture(module: &str, extension: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(module)
        .join(module)
        .with_extension(extension)
}

/// The library and the module of the fixture `module`.
fn build(module: &str) -> arinsal_difftest::ScratchDir {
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
        .arg(fixture(module, "c"))
        .arg("-o")
        .arg(dir.join(module).with_extension("so"))
        .status_polled()
        .expect("cc");
    assert!(status.success());
    let status = Command::new("erlc")
        .arg("-o")
        .arg(&*dir)
        .arg(fixture(module, "erl"))
        .status_polled()
        .expect("erlc");
    assert!(status.success());
    dir
}

/// The output of `Expr`, one line per element of the list it returns.
fn eval(program: &Path, dir: &Path, (module, flags): (&str, &str), expr: &str) -> Vec<String> {
    let eval = format!("ok = {module}:load(), [io:format(\"~0p~n\", [X]) || X <- {expr}], halt().");
    let output = arinsal_difftest::child::timeout()
        .arg("400")
        .arg(program)
        .args(flags.split(' '))
        .args(["-noshell", "-pa"])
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

fn arinsal() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/arinsal")
}

fn same_in(module: &str, flags: &str, expr: &str) -> Vec<String> {
    let dir = build(module);
    let expected = eval(Path::new("erl"), &dir, (module, flags), expr);
    let actual = eval(&arinsal(), &dir, (module, flags), expr);
    for (actual, expected) in actual.iter().zip(&expected) {
        assert_eq!(actual, expected);
    }
    assert_eq!(actual.len(), expected.len());
    actual
}

fn same(expr: &str) -> Vec<String> {
    same_in("nif_call", "+S2:2", expr)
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

/// The last free word of the heap is used as in erts: `env->hp_end` is `HEAP_LIMIT`, not the
/// `S_RESERVED` words Erlang code keeps free.
#[test]
fn a_nif_leaves_the_heap_at_the_same_word_as_in_erts() {
    let lines = same_in("nif_attack", "+S2:2", "nif_attack:edges(180, 220)");
    assert_eq!(lines.len(), 29);
}

/// With the frame-pointer layout a return address takes two words, and the red zone six.
#[test]
fn a_nif_leaves_the_heap_at_the_same_word_with_frame_pointers() {
    let lines = same_in(
        "nif_attack",
        "+S2:2 +JPperf true",
        "nif_attack:edges(180, 220)",
    );
    assert_eq!(lines.len(), 29);
}

/// `HEAP_LIMIT` is never below the heap top: `MAX(htop, stop - S_REDZONE)`. The debug build
/// compares it with what generated code put in `env->hp_end`.
#[test]
fn a_nif_whose_return_address_is_in_the_red_zone_matches_erts() {
    for flags in ["+S2:2", "+S2:2 +JPperf true"] {
        let lines = same_in("nif_attack", flags, "nif_attack:red_zone(150, 250)");
        assert_eq!(lines.len(), 101);
    }
}

#[test]
fn integers_at_the_ends_of_their_ranges_match_erts() {
    assert_eq!(
        same_in("nif_attack", "+S2:2", "nif_attack:getters()").len(),
        51
    );
}

#[test]
fn destructors_that_raise_leave_the_caller_alone() {
    for flags in ["+S1:1", "+S4:4"] {
        assert_eq!(
            same_in("nif_attack", flags, "nif_attack:resources()").len(),
            7
        );
    }
}

#[test]
fn scheduled_nifs_with_garbage_and_messages_match_erts() {
    for flags in ["+S1:1", "+S4:4", "+S2:2 +JPperf true"] {
        assert_eq!(
            same_in("nif_attack", flags, "nif_attack:chains()").len(),
            60
        );
    }
}

#[test]
fn tracer_nifs_run_inside_a_nif_as_in_erts() {
    assert_eq!(
        same_in("nif_attack", "+S2:2", "[nif_attack:tracer()]").len(),
        1
    );
}

#[test]
fn heap_limits_and_new_code_match_erts() {
    let lines = same_in(
        "nif_attack",
        "+S2:2",
        "[nif_attack:upgrades() | nif_attack:limits()]",
    );
    assert_eq!(lines.len(), 7);
}

/// Callers of NIFs are suspended, collected, traced and killed by another process.
#[test]
fn nifs_survive_what_other_processes_do_to_their_caller() {
    let dir = build("nif_attack");
    for flags in ["+S1:1", "+S8:8", "+S4:4 +hms 34", "+S2:2 +JPperf true"] {
        let lines = eval(
            &arinsal(),
            &dir,
            ("nif_attack", flags),
            "[nif_attack:storm(24, 200)]",
        );
        assert_eq!(lines, ["done"], "{flags}");
    }
}
