//! Verifies `i_nif_padding` emission from `LoaderState::may_load_nif` and `LoaderState::are_nifs`
//! populated on `op_nif_start` (erts/emulator/beam/jit/asm_load.c:651-661 and
//! jit/{x86,arm}/generators.tab `gen.func_end`).
mod common;
use arinsal_beam::parse;
use arinsal_beamops::transform_module;
use arinsal_term_test_symbols as _;
use similar_asserts::assert_eq;
use std::{fs, process::Command};

fn compile_erl(dir: &std::path::Path, module: &str, source: &str) -> Option<Vec<u8>> {
    let erl_path = dir.join(format!("{module}.erl"));
    fs::write(&erl_path, source).unwrap();
    let output = match Command::new("erlc")
        .args(["-o"])
        .arg(dir)
        .arg(&erl_path)
        .output()
    {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("skipping OTP differential fixture: erlc is not installed");
            return None;
        }
        Err(error) => panic!("failed to invoke erlc: {error}"),
    };
    assert!(
        output.status.success(),
        "erlc failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Some(fs::read(dir.join(format!("{module}.beam"))).unwrap())
}

fn padding_flags_from_transform(beam_bytes: &[u8]) -> Vec<bool> {
    let beam = parse(beam_bytes).unwrap();
    let functions = transform_module(&beam).unwrap();
    functions
        .iter()
        .filter(|ops| ops.iter().any(|op| op.name() == "i_func_info"))
        .map(|ops| ops.iter().any(|op| op.name() == "i_nif_padding"))
        .collect()
}

fn padding_flags_from_erts(dir: &std::path::Path, module: &str) -> Option<Vec<bool>> {
    let eval = format!("{{module, {module}}} = code:load_file({module}), halt().");
    let output = Command::new("erl")
        .args(["+JDdump", "true", "-noshell", "-pa"])
        .arg(dir)
        .args(["-eval", &eval])
        .current_dir(dir)
        .output()
        .ok()?;
    assert!(
        output.status.success(),
        "erl failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let dump =
        String::from_utf8_lossy(&fs::read(dir.join(format!("{module}.asm"))).unwrap()).into_owned();
    let mut flags = Vec::new();
    for line in dump.lines() {
        let trimmed = line.trim();
        if trimmed == "# i_func_info_IaaI" {
            flags.push(false);
        } else if trimmed == "# i_nif_padding" {
            *flags.last_mut().expect("i_nif_padding inside function") = true;
        }
    }
    Some(flags)
}

#[test]
fn i_nif_padding_matches_erts_with_and_without_nifs_attribute() {
    common::init_test_runtime();
    let dir = std::env::temp_dir().join(format!("arinsal-beamops-nifpad-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();

    // 1. Module importing load_nif/2 with `-nifs(...)`:
    //    - `before/0` precedes the first `nif_start`, so `are_nifs == NULL` -> padded.
    //    - `nif_a/1` and `nif_b/1` have `nif_start` -> padded.
    //    - `between/0`, `after_nif/0`, `module_info/0`, `module_info/1` follow the first
    //      `nif_start` without one of their own -> NOT padded.
    let with_nifs = "\
-module(beamops_nifpad_declared).
-export([before/0, nif_a/1, between/0, nif_b/1, after_nif/0]).
-nifs([nif_a/1, nif_b/1]).
before() -> erlang:load_nif(\"none\", 0).
nif_a(X) -> X.
between() -> ok.
nif_b(X) -> X.
after_nif() -> ok.
";
    let Some(beam_declared) = compile_erl(&dir, "beamops_nifpad_declared", with_nifs) else {
        let _ = fs::remove_dir_all(&dir);
        return;
    };
    let ours_declared = padding_flags_from_transform(&beam_declared);
    // Functions in code order: before/0, nif_a/1, between/0, nif_b/1, after_nif/0, module_info/0, module_info/1.
    assert_eq!(
        ours_declared,
        vec![true, true, false, true, false, false, false]
    );
    if let Some(erts_declared) = padding_flags_from_erts(&dir, "beamops_nifpad_declared") {
        assert_eq!(ours_declared, erts_declared);
    }

    // 2. Module importing load_nif/2 without `-nifs(...)`: `are_nifs` stays NULL -> every function padded.
    let without_nifs = "\
-module(beamops_nifpad_undeclared).
-export([load/0, f/1]).
load() -> erlang:load_nif(\"none\", 0).
f(X) -> X.
";
    let beam_undeclared = compile_erl(&dir, "beamops_nifpad_undeclared", without_nifs).unwrap();
    let ours_undeclared = padding_flags_from_transform(&beam_undeclared);
    assert!(ours_undeclared.iter().all(|&padded| padded));
    if let Some(erts_undeclared) = padding_flags_from_erts(&dir, "beamops_nifpad_undeclared") {
        assert_eq!(ours_undeclared, erts_undeclared);
    }

    // 3. Module without load_nif/2: `may_load_nif == false` -> no function padded.
    let plain = "\
-module(beamops_nifpad_plain).
-export([f/1]).
f(X) -> X.
";
    let beam_plain = compile_erl(&dir, "beamops_nifpad_plain", plain).unwrap();
    let ours_plain = padding_flags_from_transform(&beam_plain);
    assert!(ours_plain.iter().all(|&padded| !padded));
    if let Some(erts_plain) = padding_flags_from_erts(&dir, "beamops_nifpad_plain") {
        assert_eq!(ours_plain, erts_plain);
    }

    let _ = fs::remove_dir_all(&dir);
}
