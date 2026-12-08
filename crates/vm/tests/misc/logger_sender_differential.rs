//! The sender and level of emulator log events against OTP 29.1.1: utils.c names
//! `erts_get_current_pid()`, and `+W` picks the level of warnings.

use arinsal_difftest::child::CommandExt as _;
use similar_asserts::assert_eq;
use std::path::{Path, PathBuf};

#[test]
fn logger_events_match_erl() {
    let Some(otp) = arinsal_difftest::reference::otp_root() else {
        eprintln!("erl unavailable; skipping logger sender differential test");
        return;
    };
    let cli = crate::common::arinsal_binary().expect("build target/debug/arinsal first");
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fixtures = manifest.join("tests/fixtures/logger_sender");
    let tmp = manifest.join(format!("../../tmp/logger_sender_{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let status = arinsal_difftest::child::timeout()
        .args(["60", "cc", "-shared", "-fPIC"])
        .args(if cfg!(target_os = "macos") {
            &["-undefined", "dynamic_lookup"][..]
        } else {
            &[]
        })
        .arg("-I")
        .arg(otp.join("usr/include"))
        .arg(fixtures.join("logger_sender.c"))
        .arg("-o")
        .arg(tmp.join("logger_sender.so"))
        .status_polled()
        .expect("run cc");
    assert!(status.success(), "compile the NIF");
    let status = arinsal_difftest::child::timeout()
        .args(["60", "erlc", "-o"])
        .arg(&tmp)
        .arg(fixtures.join("logger_sender.erl"))
        .status_polled()
        .expect("run erlc");
    assert!(status.success(), "compile logger_sender.erl");

    let eval = format!("logger_sender:run(\"{}\")", tmp.display());
    for flags in [&[][..], &["+We"], &["+W", "i"]] {
        let expected =
            crate::common::eval_once(Path::new("erl"), flags, &tmp, &eval).expect("eval on erl");
        let actual = crate::common::eval_once(&cli, flags, &tmp, &eval).expect("eval on arinsal");
        assert_eq!(actual, expected, "{flags:?}");
    }
    let _ = std::fs::remove_dir_all(&tmp);
}
