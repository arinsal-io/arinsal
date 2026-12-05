use arinsal_difftest::child::CommandExt as _;
use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;

use arinsal_difftest::ScratchDir;
use similar_asserts::assert_eq;

const EVAL: &str = r#"
    process_flag(trap_exit, true),
    ok = erl_ddll:load_driver(".", "halt_reap_drv"),
    Creator = open_port({spawn_driver, "halt_reap_drv P"}, []),
    true = port_command(Creator, <<"create">>),
    Child = receive {P, {data, "created"}} when is_port(P) -> P after 30000 -> error(no_child) end,
    true = port_close(Child),
    true = port_close(Creator),
    Failed = open_port({spawn_driver, "halt_reap_drv F"}, []),
    FailedRef = monitor(port, Failed),
    port_command(Failed, <<"fail from output">>),
    receive {'DOWN', FailedRef, port, Failed, shutdown} -> ok after 30000 -> error(no_failure) end,
    Closing = open_port({spawn_driver, "halt_reap_drv C"}, []),
    open_port({spawn_driver, "halt_reap_drv N"}, []),
    true = register(heart_port, open_port({spawn_driver, "halt_reap_drv H"}, [])),
    Ref = monitor(port, Closing),
    exit(Closing, shutdown),
    receive {'DOWN', Ref, port, Closing, shutdown} -> ok after 30000 -> error(no_down) end,
    true = lists:member(Closing, erlang:ports()),
    halt(17).
"#;

const EVAL_WITHOUT_FLUSH: &str = r#"
    ok = erl_ddll:load_driver(".", "halt_reap_drv"),
    open_port({spawn_driver, "halt_reap_drv N"}, []),
    {_, Ref} = spawn_monitor(fun() -> halt(17, [{flush, false}]) end),
    receive {'DOWN', Ref, process, _, Reason} -> error(Reason) end.
"#;

fn run_halt(program: &OsStr, dir: &Path, eval: &str) {
    let child = arinsal_difftest::child::timeout()
        .args(["120"])
        .arg(program)
        .args(["+S", "4:2", "+n", "a", "-noshell", "-eval", eval])
        .current_dir(dir)
        .output_polled()
        .expect("start halt probe");
    assert_eq!(
        child.status.code(),
        Some(17),
        "{program:?}: {}{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr),
    );
}

fn compile_reap_driver(dir: &Path) {
    let otp = arinsal_difftest::child::timeout()
        .args([
            "60",
            "erl",
            "-noshell",
            "-eval",
            "io:put_chars(code:root_dir()), halt().",
        ])
        .output_polled()
        .expect("locate OTP headers");
    assert!(otp.status.success());
    let root = String::from_utf8(otp.stdout).unwrap();
    let compiled = Command::new("cc")
        .args([
            "-shared",
            "-fPIC",
            #[cfg(target_os = "macos")]
            "-undefined",
            #[cfg(target_os = "macos")]
            "dynamic_lookup",
            "-I",
        ])
        .arg(Path::new(&root).join("usr/include"))
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/ports/fixtures/halt_reap_drv.c"))
        .arg("-o")
        .arg(dir.join("halt_reap_drv.so"))
        .status_polled()
        .expect("compile halt probe driver");
    assert!(compiled.success());
}

#[test]
fn halt_reap_waits_for_closing_driver_and_preserves_heart() {
    let dir = ScratchDir::new("arinsal-halt-reap");
    compile_reap_driver(&dir);
    let marker = dir.join("stopped");
    run_halt(OsStr::new("erl"), &dir, EVAL);
    let expected = std::fs::read(&marker).expect("OTP driver stop log");
    std::fs::remove_file(&marker).unwrap();
    // X is the callback-created port. F fails from output, and N lets C drain.
    assert_eq!(expected, b"XPFNC");
    let arinsal = crate::common::arinsal_binary().expect("Arinsal CLI built for the gate");
    run_halt(arinsal.as_os_str(), &dir, EVAL);
    assert_eq!(
        std::fs::read(marker).expect("Arinsal driver stop log"),
        expected
    );
}

#[test]
fn halt_without_flush_leaves_open_ports_unreaped() {
    let dir = ScratchDir::new("arinsal-halt-without-flush");
    compile_reap_driver(&dir);
    let marker = dir.join("stopped");
    run_halt(OsStr::new("erl"), &dir, EVAL_WITHOUT_FLUSH);
    assert!(!marker.exists());
    let arinsal = crate::common::arinsal_binary().expect("Arinsal CLI built for the gate");
    run_halt(arinsal.as_os_str(), &dir, EVAL_WITHOUT_FLUSH);
    assert!(!marker.exists());
}
