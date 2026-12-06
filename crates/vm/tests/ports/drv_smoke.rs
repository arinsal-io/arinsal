//! Linked-in driver smoke test against erl 29.1.1: erl_ddll load/unload/info/monitor,
//! open_port, port_command (output/outputv), port_control, port_call, port_close and
//! driver failures. Fixtures: crates/drv/tests/fixtures/{smoke_drv.c,drv_smoke.erl}.

use arinsal_difftest::child::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use arinsal_difftest::{CallOptions, CallResult, RefErl, pretty};
use arinsal_etf::OwnedTerm;
use similar_asserts::assert_eq;

use crate::common;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../drv/tests/fixtures")
}

fn otp_include() -> PathBuf {
    let output = Command::new("erl")
        .args([
            "-noshell",
            "-eval",
            "io:format(\"~s/usr/include\",[code:root_dir()]),halt().",
        ])
        .output_polled()
        .expect("erl on PATH");
    assert!(output.status.success());
    PathBuf::from(String::from_utf8(output.stdout).unwrap())
}

fn compile_driver(dir: &Path, name: &str, defines: &[&str]) {
    let status = Command::new("cc")
        .args([
            "-shared",
            "-fPIC",
            #[cfg(target_os = "macos")]
            "-undefined",
            #[cfg(target_os = "macos")]
            "dynamic_lookup",
            "-I",
        ])
        .arg(otp_include())
        .args(defines)
        .arg(fixtures().join("smoke_drv.c"))
        .arg("-o")
        .arg(dir.join(format!("{name}.so")))
        .status_polled()
        .expect("cc");
    assert!(status.success(), "compile {name}.so");
}

#[test]
fn scheduled_port_replies_match_erts() {
    if !common::isolate_dyld_environment("scheduled_port_replies_match_erts") {
        return;
    }
    let dir = std::env::temp_dir().join(format!("arinsal-port-reply-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    compile_driver(&dir, "smoke_drv", &[]);
    compile_driver(&dir, "smoke_v_drv", &["-DSMOKE_OUTPUTV"]);
    let erl = RefErl::start_with_erl_args(&["+n", "a"]).expect("erl reference node");
    let source = std::fs::read_to_string(fixtures().join("drv_smoke.erl")).unwrap();
    let beam = erl.compile_named("drv_smoke", &source, &[]).unwrap();
    std::fs::write(dir.join("drv_smoke.beam"), &beam).unwrap();
    erl.load("drv_smoke", &beam).unwrap();
    let args = [OwnedTerm::list(
        dir.to_str()
            .unwrap()
            .bytes()
            .map(|byte| OwnedTerm::Int(i64::from(byte)))
            .collect(),
    )];
    let expected = match erl.call("drv_smoke", "scheduled_replies", &args) {
        CallResult::Ok(term) => term,
        other => panic!("scheduled replies on erl: {other:?}"),
    };
    drop(erl);
    let expr = format!("drv_smoke:scheduled_replies({:?})", dir.to_str().unwrap());
    let actual = common::peer_eval_dir(&["+n", "a"], &dir, &expr);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn smoke_driver_matches_erl() {
    if !common::isolate_dyld_environment("smoke_driver_matches_erl") {
        return;
    }
    let dir = std::env::temp_dir().join(format!("arinsal-drv-smoke-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    compile_driver(&dir, "smoke_drv", &[]);
    compile_driver(&dir, "smoke_v_drv", &["-DSMOKE_OUTPUTV"]);
    compile_driver(
        &dir,
        "smoke_badver_drv",
        &["-DDRV_NAME=\"smoke_badver_drv\"", "-DDRV_MAJOR=1"],
    );
    compile_driver(&dir, "smoke_badname_drv", &[]);

    let erl = RefErl::start().expect("erl reference node");
    let source = std::fs::read_to_string(fixtures().join("drv_smoke.erl")).unwrap();
    let beam = erl
        .compile_named("drv_smoke", &source, &[])
        .unwrap_or_else(|error| panic!("compile drv_smoke: {error}"));
    std::fs::write(dir.join("drv_smoke.beam"), &beam).unwrap();
    erl.load("drv_smoke", &beam).unwrap();
    let main = format!(
        "-module(drv_smoke_main).\n-export([run/0]).\nrun() -> drv_smoke:run({:?}).\n",
        dir.to_str().unwrap()
    );
    let main_beam = erl
        .compile_named("drv_smoke_main", &main, &[])
        .unwrap_or_else(|error| panic!("compile drv_smoke_main: {error}"));
    std::fs::write(dir.join("drv_smoke_main.beam"), &main_beam).unwrap();
    erl.load("drv_smoke_main", &main_beam).unwrap();
    let options = CallOptions {
        timeout_ms: Some(30_000),
        ..CallOptions::default()
    };
    let expected = match erl.call_opts("drv_smoke_main", "run", &[], &options).result {
        CallResult::Ok(term) => term,
        other => panic!("drv_smoke:run/1 on erl: {other:?}"),
    };
    drop(erl);
    assert!(
        matches!(&expected, OwnedTerm::Map(entries) if entries.len() == 25),
        "erl reference run failed: {}",
        pretty(&expected)
    );
    if std::env::var_os("DRV_SMOKE_SHOW").is_some() {
        eprintln!("{}", pretty(&expected));
    }

    let mut vm = crate::common::node_with_dir(&dir);
    let actual = match vm.eval_scheduled("drv_smoke_main", "run", &[], 1) {
        Ok(result) => result.term,
        Err(error) => panic!("drv_smoke:run/1 on Arinsal: {error}"),
    };
    let _ = std::fs::remove_dir_all(&dir);
    let sorted = |term: &OwnedTerm| match term {
        OwnedTerm::Map(entries) => {
            let mut entries = entries.clone();
            entries.sort_by(|a, b| arinsal_etf::erl_cmp(&a.0, &b.0));
            OwnedTerm::Map(entries)
        }
        other => other.clone(),
    };
    let (actual, expected) = (sorted(&actual), sorted(&expected));
    if actual != expected {
        let (OwnedTerm::Map(a), OwnedTerm::Map(e)) = (&actual, &expected) else {
            panic!(
                "expected {}\nactual   {}",
                pretty(&expected),
                pretty(&actual)
            );
        };
        let mut diffs = Vec::new();
        for (key, value) in e {
            let other = a.iter().find(|(k, _)| k == key).map(|(_, v)| v);
            if other != Some(value) {
                diffs.push(format!(
                    "{}:\n  erl      {}\n  arinsal  {}",
                    pretty(key),
                    pretty(value),
                    other.map_or("<missing>".into(), pretty)
                ));
            }
        }
        panic!("drv_smoke differs:\n{}", diffs.join("\n"));
    }
}

#[test]
fn ddll_driver_list_reload_and_owner_exit_match_erl() {
    if !common::isolate_dyld_environment("ddll_driver_list_reload_and_owner_exit_match_erl") {
        return;
    }
    let dir = std::env::temp_dir().join(format!("arinsal-ddll-list-{}", std::process::id()));
    let reload = dir.join("reload");
    std::fs::create_dir_all(&reload).expect("create driver directories");
    compile_driver(&dir, "smoke_drv", &[]);
    compile_driver(&dir, "latiné", &[r#"-DDRV_NAME="latin\303\251""#]);
    std::fs::copy(dir.join("smoke_drv.so"), reload.join("smoke_drv.so"))
        .expect("copy reload fixture");
    let args = [
        OwnedTerm::list(
            dir.to_str()
                .unwrap()
                .bytes()
                .map(|b| OwnedTerm::Int(b.into()))
                .collect(),
        ),
        OwnedTerm::list(
            reload
                .to_str()
                .unwrap()
                .bytes()
                .map(|b| OwnedTerm::Int(b.into()))
                .collect(),
        ),
    ];

    let erl = RefErl::start().expect("erl reference node");
    let source = include_str!("../../../drv/tests/fixtures/ddll_driver_list.erl");
    let beam = erl
        .compile_named("ddll_driver_list", source, &[])
        .expect("compile DDLL lifecycle");
    erl.load("ddll_driver_list", &beam)
        .expect("load DDLL lifecycle");
    let options = CallOptions {
        timeout_ms: Some(45_000),
        ..CallOptions::default()
    };
    let expected = match erl
        .call_opts("ddll_driver_list", "run", &args, &options)
        .result
    {
        CallResult::Ok(term) => term,
        other => panic!("DDLL lifecycle on erl: {other:?}"),
    };
    drop(erl);

    std::fs::write(dir.join("ddll_driver_list.beam"), beam).expect("write fixture beam");
    let mut vm = common::node_with_dir(&dir);
    let mut heap = arinsal_term::ProcessHeap::with_words(512);
    let args = args.map(|arg| arinsal_term::from_owned(&arg, &mut heap).expect("driver path term"));
    let actual = vm
        .eval_scheduled("ddll_driver_list", "run", &args, 1)
        .expect("DDLL lifecycle on Arinsal")
        .term;
    std::fs::remove_dir_all(&dir).expect("remove driver directories");
    similar_asserts::assert_eq!(actual, expected);
}

#[test]
fn ddll_with_open_ports_matches_otp() {
    if !common::isolate_dyld_environment("ddll_with_open_ports_matches_otp") {
        return;
    }
    let dir = std::env::temp_dir().join(format!("arinsal-ddll-refs-{}", std::process::id()));
    let reload = dir.join("reload");
    std::fs::create_dir_all(&reload).expect("create driver directories");
    compile_driver(&dir, "smoke_drv", &[]);
    std::fs::copy(dir.join("smoke_drv.so"), reload.join("smoke_drv.so"))
        .expect("copy reload fixture");
    let charlist = |path: &Path| {
        OwnedTerm::list(
            path.to_str()
                .unwrap()
                .bytes()
                .map(|b| OwnedTerm::Int(b.into()))
                .collect(),
        )
    };
    let args = [charlist(&dir), charlist(&reload)];

    let erl = RefErl::start().expect("erl reference node");
    let source = include_str!("../../../drv/tests/fixtures/ddll_refs.erl");
    let beam = erl
        .compile_named("ddll_refs", source, &[])
        .expect("compile ddll_refs");
    erl.load("ddll_refs", &beam).expect("load ddll_refs");
    let options = CallOptions {
        timeout_ms: Some(90_000),
        ..CallOptions::default()
    };
    let expected = match erl.call_opts("ddll_refs", "run", &args, &options).result {
        CallResult::Ok(term) => term,
        other => panic!("ddll_refs on erl: {other:?}"),
    };
    drop(erl);

    std::fs::write(dir.join("ddll_refs.beam"), beam).expect("write fixture beam");
    let mut vm = common::node_with_dir(&dir);
    let mut heap = arinsal_term::ProcessHeap::with_words(512);
    let args = args.map(|arg| arinsal_term::from_owned(&arg, &mut heap).expect("driver path term"));
    let actual = vm
        .eval_scheduled("ddll_refs", "run", &args, 1)
        .expect("ddll_refs on Arinsal")
        .term;
    std::fs::remove_dir_all(&dir).expect("remove driver directories");
    similar_asserts::assert_eq!(actual, expected);
}
