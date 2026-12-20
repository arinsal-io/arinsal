//! The instructions a module loads into on this node equal the ones erts loads it into: the
//! listings both write with `+JDdump true` (`BeamModuleAssembler::emit` logging
//! `comment(opc[specific_op].name)` for each instruction `load_code` hands to
//! `beam_load_emit_op`) name the same specific operations, with the same operand types, in the
//! same order. Port of the checks erts makes of beam_load.c `load_code` and the transformations
//! of jit/{x86,arm}/ops.tab, OTP-29.1.1.

use crate::listing::{
    ListedOp, arinsal, dump_listings, erl, erlc, listing_functions, listing_ops, module_listing,
    scratch_dir, spelling,
};
use arinsal_test_child::CommandExt;
use similar_asserts::assert_eq;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// FNV-1a over the spellings, one per line.
fn digest(spellings: impl IntoIterator<Item = impl AsRef<str>>) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for spelling in spellings {
        for byte in spelling.as_ref().bytes().chain(*b"\n") {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    format!("{hash:016x}")
}

/// The digest of a listing's instructions, each instruction beyond erts
/// (`common::beyond_erts`) counted as the stock instruction erts loads in its place, or left
/// out where erts loads none.
fn listing_digest(ops: &[ListedOp]) -> String {
    digest(ops.iter().filter_map(|op| {
        let (name, suffix) = crate::common::beyond_erts::stock(&op.name, &op.suffix)?;
        Some(spelling(name, suffix))
    }))
}

fn erl_output(expression: &str) -> Option<String> {
    let output = std::process::Command::new("erl")
        .args(["-noshell", "-eval", expression])
        .stdin(std::process::Stdio::null())
        .output_polled()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).ok())
        .flatten()
}

/// The `.beam` files of `dirs` by module name; the first file of a name wins, as on the code path.
fn module_files<'a>(dirs: impl IntoIterator<Item = &'a Path>) -> BTreeMap<String, PathBuf> {
    let mut files = BTreeMap::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for path in entries.flatten().map(|entry| entry.path()) {
            if path
                .extension()
                .is_some_and(|extension| extension == "beam")
                && let Some(name) = path.file_stem().and_then(|stem| stem.to_str())
            {
                files.entry(name.to_owned()).or_insert(path);
            }
        }
    }
    files
}

/// The fixture of the target's JIT: the specific ops differ between `jit/arm` and `jit/x86`.
fn fixture(name: &str) -> PathBuf {
    let arch = if cfg!(target_arch = "x86_64") {
        "x86"
    } else {
        "arm"
    };
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/transform")
        .join(arch)
        .join(name)
}

/// The digest of the listing `program` writes for every module of `files`.
fn digests(program: &Path, files: &BTreeMap<String, PathBuf>) -> BTreeMap<String, String> {
    let dir = scratch_dir("golden");
    let modules = files
        .iter()
        .map(|(name, file)| (name.clone(), file.as_path()))
        .collect::<Vec<_>>();
    dump_listings(program, &[], &modules, &dir)
        .unwrap_or_else(|error| panic!("{} +JDdump: {error}", program.display()));
    let mut digests = BTreeMap::new();
    for name in files.keys() {
        let listing = std::fs::read(dir.join(format!("{name}.asm")))
            .unwrap_or_else(|error| panic!("no listing of {name}: {error}"));
        let ops = listing_ops(&String::from_utf8_lossy(&listing));
        digests.insert(name.clone(), listing_digest(&ops));
    }
    drop(std::fs::remove_dir_all(&dir));
    digests
}

/// Loads every recorded module found in `files` on this node and compares the digest of its
/// listing with erts'. A recorded module missing here belongs to an application this OTP was
/// built without.
///
/// `TRANSFORM_GOLDEN_WRITE=1` records the fixture from the `erl` on `PATH`, for every module on
/// its code path. The listings name the JIT's instructions, so each architecture's fixture is
/// recorded with an `erl` of that architecture.
fn check(fixture_name: &str, files: &BTreeMap<String, PathBuf>) {
    let path = fixture(fixture_name);
    if std::env::var_os("TRANSFORM_GOLDEN_WRITE").is_some() {
        assert!(files.len() > 200, "modules found: {}", files.len());
        let lines = digests(&erl(), files)
            .into_iter()
            .map(|(name, digest)| format!("{name} {digest}\n"))
            .collect::<String>();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, lines).unwrap();
        return;
    }
    let expected =
        std::fs::read_to_string(&path).expect("fixture (TRANSFORM_GOLDEN_WRITE=1 makes it)");
    let recorded = expected
        .lines()
        .map(|line| line.split_once(' ').unwrap())
        .collect::<Vec<_>>();
    let absent = recorded
        .iter()
        .filter(|(name, _)| !files.contains_key(*name))
        .map(|(name, _)| *name)
        .collect::<Vec<_>>();
    let present = recorded
        .iter()
        .filter_map(|(name, _)| Some(((*name).to_owned(), files.get(*name)?.clone())))
        .collect::<BTreeMap<_, _>>();
    let ours = digests(&arinsal(), &present);
    let differing = recorded
        .iter()
        .filter(|(name, digest)| ours.get(*name).is_some_and(|ours| ours != digest))
        .map(|(name, _)| *name)
        .collect::<Vec<_>>();
    if !absent.is_empty() {
        eprintln!(
            "{fixture_name}: {} recorded modules are not on this code path: {:?}",
            absent.len(),
            &absent[..absent.len().min(20)]
        );
    }
    assert!(
        ours.len() > 200,
        "{fixture_name}: modules checked: {}",
        ours.len()
    );
    assert!(
        differing.is_empty(),
        "{fixture_name}: {} modules load differently from erts: {:?}",
        differing.len(),
        &differing[..differing.len().min(20)]
    );
}

#[test]
fn otp_modules_load_as_erts() {
    let Some(dirs) = erl_output(
        "io:format(\"~s\", [string:join([P || P <- code:get_path(), P =/= \".\"], \"\\n\")]), halt().",
    ) else {
        eprintln!("erl unavailable; skipping");
        return;
    };
    check(
        "transform_golden_otp.txt",
        &module_files(dirs.lines().map(Path::new)),
    );
}

#[test]
fn elixir_modules_load_as_erts() {
    let Some(dir) = erl_output("halt().").and_then(|_| {
        std::process::Command::new("elixir")
            .args(["-e", "IO.write(:code.lib_dir(:elixir))"])
            .stdin(std::process::Stdio::null())
            .output_polled()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| String::from_utf8(output.stdout).ok())
    }) else {
        eprintln!("Elixir unavailable; skipping");
        return;
    };
    let ebin = Path::new(&dir).join("ebin");
    check(
        "transform_golden_elixir.txt",
        &module_files([ebin.as_path()]),
    );
}

/// The `.beam` file of each of `modules` on `erl`'s code path.
fn otp_beams(modules: &[&str]) -> Vec<(String, PathBuf)> {
    let list = modules.join(",");
    let eval = format!(
        "Ms=[{list}], lists:foreach(fun(M) -> {{module,M}}=code:ensure_loaded(M), io:format(\"BEAM|~s|~s~n\", [M, code:which(M)]) end, Ms), halt()."
    );
    let output = erl_output(&eval).expect("erl");
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(3, '|');
            if fields.next()? != "BEAM" {
                return None;
            }
            Some((fields.next()?.to_owned(), PathBuf::from(fields.next()?)))
        })
        .collect()
}

/// The map patterns of stdlib load as `i_get_map_element*` (`has_map_fields` is rewritten
/// away by the transformations): no `has_map_fields` instruction is loaded.
#[test]
fn loaded_stdlib_map_patterns_have_no_has_map_fields_specific_op() {
    let modules = ["maps", "gen_server", "ets", "dict", "sets"];
    let beams = otp_beams(&modules);
    assert_eq!(beams.len(), modules.len(), "erl did not find every module");
    let dir = scratch_dir("map-fields");
    let files = beams
        .iter()
        .map(|(module, path)| (module.clone(), path.as_path()))
        .collect::<Vec<_>>();
    dump_listings(&arinsal(), &[], &files, &dir).expect("arinsal +JDdump");
    for (module, _) in &beams {
        let listing = std::fs::read(dir.join(format!("{module}.asm"))).expect("listing");
        assert!(
            listing_ops(&String::from_utf8_lossy(&listing))
                .iter()
                .all(|op| op.name != "has_map_fields"),
            "{module} retains a has_map_fields op"
        );
    }
    drop(std::fs::remove_dir_all(&dir));
}

/// Per function with an `i_func_info`: whether it is padded with `i_nif_padding`.
fn padding_flags(listing: &str) -> Vec<bool> {
    listing_functions(listing)
        .iter()
        .filter(|ops| ops.iter().any(|op| op.name == "i_func_info"))
        .map(|ops| ops.iter().any(|op| op.name == "i_nif_padding"))
        .collect()
}

/// `i_nif_padding` follows `LoaderState::may_load_nif` and `are_nifs` populated on
/// `op_nif_start`, as in erts (jit/asm_load.c:651-661 and jit/{x86,arm}/generators.tab
/// `gen.func_end`).
#[test]
fn i_nif_padding_matches_erts_with_and_without_nifs_attribute() {
    // 1. Module importing load_nif/2 with `-nifs(...)`:
    //    - `before/0` precedes the first `nif_start`, so `are_nifs == NULL` -> padded.
    //    - `nif_a/1` and `nif_b/1` have `nif_start` -> padded.
    //    - `between/0`, `after_nif/0`, `module_info/0`, `module_info/1` follow the first
    //      `nif_start` without one of their own -> NOT padded.
    // 2. Module importing load_nif/2 without `-nifs(...)`: `are_nifs` stays NULL -> every
    //    function padded.
    // 3. Module without load_nif/2: `may_load_nif == false` -> no function padded.
    let cases: [(&str, &str, Option<Vec<bool>>); 3] = [
        (
            "beamops_nifpad_declared",
            "\
-module(beamops_nifpad_declared).
-export([before/0, nif_a/1, between/0, nif_b/1, after_nif/0]).
-nifs([nif_a/1, nif_b/1]).
before() -> erlang:load_nif(\"none\", 0).
nif_a(X) -> X.
between() -> ok.
nif_b(X) -> X.
after_nif() -> ok.
",
            // Functions in code order: before/0, nif_a/1, between/0, nif_b/1, after_nif/0,
            // module_info/0, module_info/1.
            Some(vec![true, true, false, true, false, false, false]),
        ),
        (
            "beamops_nifpad_undeclared",
            "\
-module(beamops_nifpad_undeclared).
-export([load/0, f/1]).
load() -> erlang:load_nif(\"none\", 0).
f(X) -> X.
",
            Some(vec![true; 4]),
        ),
        (
            "beamops_nifpad_plain",
            "\
-module(beamops_nifpad_plain).
-export([f/1]).
f(X) -> X.
",
            Some(vec![false; 3]),
        ),
    ];
    for (module, source, expected) in cases {
        let Some(beam) = erlc(module, source, &[]) else {
            eprintln!("erlc unavailable; skipping");
            return;
        };
        let ours = padding_flags(&module_listing(&arinsal(), &[], module, &beam).unwrap());
        if let Some(expected) = expected {
            assert_eq!(ours, expected, "{module}");
        }
        let erts = padding_flags(&module_listing(&erl(), &[], module, &beam).unwrap());
        assert_eq!(ours, erts, "{module}");
    }
}

/// `+no_line_info` functions get `empty_func_line` before their `i_func_info`.
#[test]
fn no_line_info_functions_receive_nil_function_lines() {
    let Some(beam) = erlc(
        "no_line_info_probe",
        "-module(no_line_info_probe).\n-export([first/1, second/1]).\nfirst(X) -> X + 1.\nsecond(X) -> first(X) * 2.\n",
        &["+no_line_info"],
    ) else {
        eprintln!("erlc unavailable; skipping");
        return;
    };
    let file = crate::common::read_beam(&crate::common::node(), &beam);
    let instructions = &file.code;
    let func_info_count = instructions
        .iter()
        .filter(|instruction| instruction.op.name() == "func_info")
        .count();
    assert!(func_info_count >= 2, "fixture has too few functions");
    let no_line_function_starts = instructions
        .windows(2)
        .filter(|pair| pair[0].op.name() == "label" && pair[1].op.name() == "func_info")
        .count();
    assert_eq!(
        no_line_function_starts, func_info_count,
        "erlc +no_line_info should place func_info directly after each function label"
    );
    let listing = module_listing(&arinsal(), &[], "no_line_info_probe", &beam).unwrap();
    let ops = listing_ops(&listing);
    let starts = ops.iter().filter(|op| op.name == "i_func_info").count();
    assert_eq!(
        starts, func_info_count,
        "every func_info must be recognized"
    );
    let no_line_entries = ops.iter().filter(|op| op.name == "empty_func_line").count();
    assert_eq!(
        no_line_entries, func_info_count,
        "every missing function line must use OTP's empty_func_line rewrite"
    );
    let erts = listing_ops(&module_listing(&erl(), &[], "no_line_info_probe", &beam).unwrap());
    assert_eq!(
        ops.iter()
            .map(|op| spelling(&op.name, &op.suffix))
            .collect::<Vec<_>>(),
        erts.iter()
            .map(|op| spelling(&op.name, &op.suffix))
            .collect::<Vec<_>>()
    );
}

/// `debug_line` loads as `i_debug_line` with a line-breakpoint trampoline only on a node whose
/// debugger instruments line breakpoints (`+D`, `erts_debugger_flags`).
#[test]
fn debugger_line_breakpoint_rewrite_obeys_load_flag() {
    let Some(beam) = erlc(
        "debugger_rewrite_probe",
        "-module(debugger_rewrite_probe).\n-export([run/1]).\nrun(true) -> ok;\nrun(false) -> error.\n",
        &["+beam_debug_info"],
    ) else {
        eprintln!("erlc unavailable; skipping");
        return;
    };
    let file = crate::common::read_beam(&crate::common::node(), &beam);
    assert!(
        file.code
            .iter()
            .any(|instruction| instruction.op.name() == "debug_line"),
        "OTP did not emit debug_line in the debug_info fixture: {:?}",
        file.code
            .iter()
            .map(|instruction| instruction.op.name())
            .collect::<Vec<_>>()
    );
    let names = |flags: &[&str]| {
        listing_ops(&module_listing(&arinsal(), flags, "debugger_rewrite_probe", &beam).unwrap())
            .into_iter()
            .map(|op| op.name)
            .collect::<Vec<_>>()
    };
    let disabled = names(&[]);
    let enabled = names(&["+D"]);
    assert!(!disabled.iter().any(|name| name == "i_debug_line"));
    assert!(
        !disabled
            .iter()
            .any(|name| name == "i_line_breakpoint_trampoline")
    );
    assert!(enabled.iter().any(|name| name == "i_debug_line"));
    assert!(
        enabled
            .iter()
            .any(|name| name == "i_line_breakpoint_trampoline")
    );
}

/// The specific operations and their operand types of a few large OTP and Elixir modules,
/// instruction by instruction against erts' listings (set `TRANSFORM_DIFF=1`;
/// `TRANSFORM_MODULES=lists,maps` narrows the set): the first difference is printed.
#[test]
fn otp29_jit_specific_op_names_and_argument_types() {
    if std::env::var_os("TRANSFORM_DIFF").is_none() {
        return;
    }
    let all_modules = [
        "lists",
        "maps",
        "gen_server",
        "ets",
        "string",
        "binary",
        "unicode",
        "Elixir.Enum",
        "Elixir.Map",
        "Elixir.String",
    ];
    let selected = std::env::var("TRANSFORM_MODULES").ok();
    let Some(elixir) = erl_output("halt().").and_then(|_| {
        std::process::Command::new("elixir")
            .args(["-e", "IO.write(:code.lib_dir(:elixir))"])
            .stdin(std::process::Stdio::null())
            .output_polled()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| String::from_utf8(output.stdout).ok())
    }) else {
        eprintln!("Elixir unavailable; skipping");
        return;
    };
    let mut dirs = erl_output(
        "io:format(\"~s\", [string:join([P || P <- code:get_path(), P =/= \".\"], \"\\n\")]), halt().",
    )
    .expect("erl")
    .lines()
    .map(PathBuf::from)
    .collect::<Vec<_>>();
    dirs.push(Path::new(&elixir).join("ebin"));
    let files = module_files(dirs.iter().map(PathBuf::as_path));
    let modules = all_modules
        .into_iter()
        .filter(|module| {
            selected
                .as_ref()
                .is_none_or(|list| list.split(',').any(|candidate| candidate == *module))
        })
        .map(|module| (module.to_owned(), files[module].as_path()))
        .collect::<Vec<_>>();
    let (ours, theirs) = (scratch_dir("diff-ours"), scratch_dir("diff-erts"));
    dump_listings(&arinsal(), &[], &modules, &ours).expect("arinsal +JDdump");
    dump_listings(&erl(), &[], &modules, &theirs).expect("erl +JDdump");
    let mut failures = Vec::new();
    for (module, _) in &modules {
        let read = |dir: &Path| {
            listing_ops(&String::from_utf8_lossy(
                &std::fs::read(dir.join(format!("{module}.asm"))).unwrap(),
            ))
            .iter()
            .map(|op| spelling(&op.name, &op.suffix))
            .collect::<Vec<_>>()
        };
        let (ours, erts) = (read(&ours), read(&theirs));
        if let Some(at) = (0..ours.len().max(erts.len())).find(|&i| ours.get(i) != erts.get(i)) {
            eprintln!(
                "{module}: first difference at instruction {at}: ours {:?}, erts {:?}",
                ours.get(at),
                erts.get(at)
            );
            failures.push(module.clone());
        } else {
            eprintln!("{module}: {} instructions as erts", ours.len());
        }
    }
    drop(std::fs::remove_dir_all(&ours));
    drop(std::fs::remove_dir_all(&theirs));
    assert!(failures.is_empty(), "differ from erts: {failures:?}");
}
