//! Ports on the scheduler run queues against erl 29.1.1 with `+S 2:2`: a port runs its
//! queued tasks to the end (erl_port_task.c erts_port_task_execute), an offline scheduler's
//! run queue hands its ports over (erl_process.c evacuate_runq), and the port's reference
//! count (erl_port.h `common.refc`) drops to zero after the port timer and the queued tasks
//! release it, which is when a pending driver unload completes (io.c erts_port_free).
//! Fixtures: crates/drv/tests/fixtures/{sched_drv.c,io_drv.c} and fixtures/port_runq.erl.

use arinsal_difftest::child::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use arinsal_difftest::RefErl;
use similar_asserts::assert_eq;

fn drv_fixtures() -> PathBuf {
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

fn compile_driver(dir: &Path, name: &str) {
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
        .arg(drv_fixtures().join(format!("{name}.c")))
        .arg("-o")
        .arg(dir.join(format!("{name}.so")))
        .status_polled()
        .expect("cc");
    assert!(status.success(), "compile {name}.so");
}

#[test]
fn port_run_queue_and_refc_match_erl() {
    let dir = std::env::temp_dir().join(format!("arinsal-port-runq-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("test directory");
    compile_driver(&dir, "sched_drv");
    compile_driver(&dir, "io_drv");
    let source = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/ports/fixtures/port_runq.erl"),
    )
    .unwrap();
    let reference = RefErl::start().expect("erl reference node");
    let beam = reference
        .compile_named("port_runq", &source, &[])
        .unwrap_or_else(|error| panic!("compile port_runq: {error}"));
    drop(reference);
    std::fs::write(dir.join("port_runq.beam"), beam).unwrap();
    let expr = format!("port_runq:run({:?})", dir.to_str().unwrap());
    let flags = ["+S", "2:2"];
    let expected =
        crate::common::eval_once(Path::new("erl"), &flags, &dir, &expr).expect("erl port_runq");
    let actual = crate::common::peer_eval_dir(&flags, &dir, &expr);
    assert_eq!(expected, actual);
    let _ = std::fs::remove_dir_all(&dir);
}
