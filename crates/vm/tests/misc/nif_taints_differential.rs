//! `erlang:system_info(taints)` and the crash dump `Taints:` line against reference `erl`.
//!
//! Port of erts/emulator/beam/erl_nif.c (erts_add_taint, erts_nif_taints,
//! erts_print_nif_taints), OTP-29.1.1: the list is prepended, so `system_info(taints)` is
//! oldest first and the crash dump prints newest first.

use arinsal_difftest::child::ChildExt as _;
use arinsal_difftest::child::CommandExt as _;
use similar_asserts::assert_eq;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const LOAD: &str = "crypto:info_lib(), asn1rt_nif:module_info(module)";

fn run(program: &Path, dump: &Path, eval: &str) -> (bool, String) {
    let mut child = Command::new(program)
        .args(["-noshell", "-eval", eval])
        .env("ERL_CRASH_DUMP", dump)
        .env("ERL_CRASH_DUMP_SECONDS", "10")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_reaped()
        .unwrap_or_else(|error| panic!("spawn {}: {error}", program.display()));
    let started = Instant::now();
    while child.try_wait().expect("wait").is_none() {
        if started.elapsed() > Duration::from_secs(120) {
            drop(child.kill());
            drop(child.wait_polled());
            panic!("{} did not finish", program.display());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let output = child.wait_with_output_polled().expect("output");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).trim().to_string(),
    )
}

fn both(eval: &str, f: impl Fn(&Path, &Path) -> String) {
    if Command::new("erl").arg("-version").output().is_err() {
        eprintln!("erl unavailable; skipping taints differential test");
        return;
    }
    let dir = std::env::temp_dir().join(format!("arinsal-taints-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let expected = f(Path::new("erl"), &dir.join("erl.dump"));
    let arinsal = crate::common::arinsal_binary()
        .expect("arinsal binary not found; run `cargo build -p arinsal_erl_main`");
    let actual = f(&arinsal, &dir.join("arinsal.dump"));
    drop(std::fs::remove_dir_all(&dir));
    assert_eq!(actual, expected, "eval={eval}");
}

#[test]
fn system_info_taints_oldest_first_matches_erl() {
    let eval = format!("{LOAD}, io:format(\"~p~n\", [erlang:system_info(taints)]), halt().");
    both(&eval, |program, dump| {
        let (ok, out) = run(program, dump, &eval);
        assert!(ok, "{} failed: {out}", program.display());
        out
    });
}

#[test]
fn crash_dump_taints_newest_first_matches_erl() {
    let eval = format!("{LOAD}, erlang:halt(\"taints\").");
    both(&eval, |program, dump| {
        let _ = run(program, dump, &eval);
        let text = std::fs::read(dump)
            .unwrap_or_else(|error| panic!("{} wrote no dump: {error}", program.display()));
        String::from_utf8_lossy(&text)
            .lines()
            .find(|line| line.starts_with("Taints: "))
            .expect("Taints line")
            .to_string()
    });
}

/// `erts_load_nif` adds the taint before it calls the library's `nif_init`, so a library whose
/// init returns NULL still taints the calling module (erl_nif.c:4794). A library with no init
/// function is found missing first and does not taint.
#[test]
fn failed_nif_init_taints_before_the_call_matches_erl() {
    if Command::new("cc").arg("--version").output().is_err() {
        eprintln!("cc unavailable; skipping failed-init taint differential test");
        return;
    }
    let dir = std::env::temp_dir().join(format!("arinsal-taint-init-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let source = dir.join("bad.c");
    std::fs::write(&source, "void *nif_init(void) { return 0; }\n").expect("write source");
    let status = Command::new("cc")
        .args(["-shared", "-fPIC", "-o"])
        .arg(dir.join("bad.so"))
        .arg(&source)
        .status()
        .expect("cc");
    assert!(status.success(), "cc failed");
    let none = dir.join("none.c");
    std::fs::write(&none, "int not_a_nif;\n").expect("write source");
    let status = Command::new("cc")
        .args(["-shared", "-fPIC", "-o"])
        .arg(dir.join("noinit.so"))
        .arg(&none)
        .status()
        .expect("cc");
    assert!(status.success(), "cc failed");
    for lib in ["bad", "noinit"] {
        let path = dir.join(lib);
        let eval = format!(
            "{{ok,M,B}} = compile:forms([{{attribute,1,module,tm}},{{attribute,1,export,[{{f,1}}]}},\
             {{function,1,f,1,[{{clause,1,[{{var,1,'P'}}],[],[{{call,1,{{remote,1,{{atom,1,erlang}},\
             {{atom,1,load_nif}}}},[{{var,1,'P'}},{{nil,1}}]}}]}}]}}]), \
             {{module,M}} = code:load_binary(M,\"tm.erl\",B), \
             R = (catch tm:f(\"{}\")), \
             io:format(\"~p~n~p~n\", [R, erlang:system_info(taints)]), halt().",
            path.display()
        );
        both(&eval, |program, dump| {
            let (ok, out) = run(program, dump, &eval);
            assert!(ok, "{} failed: {out}", program.display());
            // The dlopen error text carries the full path; only the result tag matters here.
            out.lines()
                .map(|line| line.split(':').next().unwrap_or(line).to_string())
                .collect::<Vec<_>>()
                .join("\n")
        });
    }
    drop(std::fs::remove_dir_all(&dir));
}
