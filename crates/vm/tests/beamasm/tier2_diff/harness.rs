//! Compiles a tier-2 fixture and compares one of its functions on `erl` and `arinsal`.

use arinsal_difftest::child::CommandExt as _;
use arinsal_etf::{EncodeOptions, OwnedTerm};
use std::path::{Path, PathBuf};
use std::process::Command;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tier2");

/// The module hot code loading replaces, compiled once per `VSN` into `v<VSN>/`.
const RELOAD_TARGET: &str = "t2_reload_target";

/// A code directory inside the target directory, removed on drop.
struct CodeDir(PathBuf);

impl Drop for CodeDir {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

fn erlc(out: &Path, module: &str, defines: &[String]) {
    std::fs::create_dir_all(out).expect("create code dir");
    let output = Command::new("erlc")
        .arg("-o")
        .arg(out)
        .args(defines)
        .arg(Path::new(FIXTURES).join(format!("{module}.erl")))
        .output_polled()
        .expect("erlc on PATH");
    assert!(
        output.status.success(),
        "erlc {module}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn code_dir(module: &str, function: &str) -> CodeDir {
    let dir = CodeDir(
        Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("tier2-{}-{module}-{function}", std::process::id())),
    );
    erlc(&dir.0, "tier2_sync", &[]);
    erlc(&dir.0, module, &[]);
    if module == "t2_reload" {
        for vsn in 1..=2 {
            erlc(
                &dir.0.join(format!("v{vsn}")),
                RELOAD_TARGET,
                &[format!("-DVSN={vsn}")],
            );
        }
    }
    dir
}

/// `{Installed, Value}` of `module:function()` on `program`: `Installed` lists the functions of
/// the fixture with a region after `tier2_sync` made all of them hot (`none` on erl).
fn run(program: &Path, dir: &Path, module: &str, function: &str) -> (OwnedTerm, OwnedTerm) {
    let expr = format!("begin I = tier2_sync:load([{module}]), {{I, {module}:{function}()}} end");
    let result = crate::common::eval_once(program, &[], dir, &expr)
        .unwrap_or_else(|| panic!("{} failed to run {module}:{function}()", program.display()));
    match &result {
        OwnedTerm::Tuple(parts) if parts.len() == 2 => (parts[0].clone(), parts[1].clone()),
        other => panic!("{module}:{function}(): unexpected {other}"),
    }
}

/// `module:function()` returns the same term on erl and on arinsal (reductions may be fewer),
/// compared as external term bytes so that the sign of a float zero and the map order count. On
/// arinsal the fixture must also have run with exactly the `installed` functions (`"f/a"`, in
/// export order) in regions, installed by the compiler thread.
pub(crate) fn diff(module: &str, function: &str, installed: &[&str]) {
    let dir = code_dir(module, function);
    let cli = crate::common::arinsal_binary()
        .expect("arinsal CLI not built; run `cargo build -p arinsal_erl_main`");
    let (expected, (regions, actual)) = std::thread::scope(|scope| {
        let reference = scope.spawn(|| run(Path::new("erl"), &dir.0, module, function).1);
        let actual = run(&cli, &dir.0, module, function);
        (reference.join().expect("erl run"), actual)
    });
    let regions: Vec<String> = match &regions {
        OwnedTerm::Nil => Vec::new(),
        OwnedTerm::List { elems, .. } => elems
            .iter()
            .map(|mfa| match mfa {
                OwnedTerm::Tuple(t) => match &t[..] {
                    [OwnedTerm::Atom(_), OwnedTerm::Atom(f), OwnedTerm::Int(a)] => {
                        format!("{f}/{a}")
                    }
                    _ => panic!("{module}: installed {mfa}"),
                },
                _ => panic!("{module}: installed {mfa}"),
            })
            .collect(),
        other => panic!("{module}: installed regions {other}"),
    };
    similar_asserts::assert_eq!(installed: regions, expected: installed, "{module}: installed regions");
    let actual = crate::tier2_erl::at_most_erl_reductions(&actual, &expected);
    let encode = |term: &OwnedTerm| arinsal_etf::encode(term, EncodeOptions::default());
    if encode(&expected) != encode(&actual) {
        similar_asserts::assert_eq!(expected: expected, arinsal: actual);
        panic!("{module}:{function}(): equal terms with different external forms");
    }
}
