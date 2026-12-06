//! Every recorded module of OTP's applications (and of Elixir's standard library when it is
//! installed) loads into exactly the instructions erts loads it into: the same specific operations
//! with the same operand types, in the same order, as erts' BeamAsm listings (`erl +JDdump true`)
//! name them. The fixtures hold, per module, a digest of erts' sequence.
//!
//! `BEAMOPS_GOLDEN_WRITE=1 cargo test -p arinsal_beamops --test golden` records the fixtures from
//! the `erl` on `PATH`, for every module on its code path. The listings name the JIT's
//! instructions, so each architecture's fixture is recorded with an `erl` of that architecture.
mod common;
mod erts_ops;
use arinsal_term_test_symbols as _;

use arinsal_beam::parse;
use arinsal_beamops::transform_module;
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

/// The digest of the instructions this engine loads `path` into; `None` when it cannot load it.
fn our_digest(path: &Path) -> Option<String> {
    let beam = parse(&std::fs::read(path).ok()?).ok()?;
    let ops = transform_module(&beam)
        .ok()?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    Some(digest(erts_ops::our_spellings(&ops)))
}

fn erl_output(expression: &str) -> Option<String> {
    let output = std::process::Command::new("erl")
        .args(["-noshell", "-eval", expression])
        .output()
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
        .join("tests/fixtures")
        .join(arch)
        .join(name)
}

/// Records the digest of erts' listing of every module in `files`.
fn record(path: &Path, files: &BTreeMap<String, PathBuf>) {
    assert!(files.len() > 200, "modules found: {}", files.len());
    let dir = std::env::temp_dir().join(format!("arinsal-golden-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let modules = files
        .iter()
        .map(|(name, file)| (name.clone(), file.as_path()))
        .collect::<Vec<_>>();
    erts_ops::dump_listings(&modules, &dir).expect("erl +JDdump");
    let mut lines = String::new();
    for name in files.keys() {
        let listing = std::fs::read(dir.join(format!("{name}.asm")))
            .unwrap_or_else(|error| panic!("no erts listing of {name}: {error}"));
        let ops = erts_ops::listing_ops(&String::from_utf8_lossy(&listing));
        let spellings = ops
            .iter()
            .map(|op| erts_ops::spelling(&op.name, &op.suffix));
        lines.push_str(&format!("{name} {}\n", digest(spellings)));
    }
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, lines).unwrap();
}

/// Loads every recorded module found in `files` and compares its digest with erts'. A recorded
/// module missing here belongs to an application this OTP was built without.
fn check(fixture_name: &str, files: &BTreeMap<String, PathBuf>) {
    let path = fixture(fixture_name);
    if std::env::var_os("BEAMOPS_GOLDEN_WRITE").is_some() {
        record(&path, files);
        return;
    }
    let expected =
        std::fs::read_to_string(&path).expect("fixture (BEAMOPS_GOLDEN_WRITE=1 makes it)");
    let mut absent = Vec::new();
    let mut differing = Vec::new();
    let mut checked = 0;
    for line in expected.lines() {
        let (name, recorded) = line.split_once(' ').unwrap();
        let Some(file) = files.get(name) else {
            absent.push(name);
            continue;
        };
        checked += 1;
        if our_digest(file).as_deref() != Some(recorded) {
            differing.push(name);
        }
    }
    if !absent.is_empty() {
        eprintln!(
            "{fixture_name}: {} recorded modules are not on this code path: {:?}",
            absent.len(),
            &absent[..absent.len().min(20)]
        );
    }
    assert!(checked > 200, "{fixture_name}: modules checked: {checked}");
    assert!(
        differing.is_empty(),
        "{fixture_name}: {} modules load differently from erts: {:?}",
        differing.len(),
        &differing[..differing.len().min(20)]
    );
}

#[test]
fn otp_modules_load_as_erts() {
    common::init_test_runtime();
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
    common::init_test_runtime();
    let Some(dir) = erl_output("halt().").and_then(|_| {
        std::process::Command::new("elixir")
            .args(["-e", "IO.write(:code.lib_dir(:elixir))"])
            .output()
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
