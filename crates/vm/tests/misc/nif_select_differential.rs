use arinsal_difftest::child::CommandExt as _;
use arinsal_etf::OwnedTerm::{Atom, Int, Tuple};
use similar_asserts::assert_eq;
use std::path::{Path, PathBuf};

// Linux exposes both epoll registrations through /proc/self/fdinfo.
#[test]
fn nif_select_migrates_read_interest_at_otp_boundary() {
    let Some(otp) = arinsal_difftest::reference::otp_root() else {
        eprintln!("erl unavailable; skipping the NIF select differential test");
        return;
    };
    let cli = crate::common::arinsal_binary().expect("build the arinsal CLI first");
    let vm = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fixture = vm.join("tests/fixtures/nif_select");
    let tmp = vm.join(format!(
        "../../tmp/nif_select_differential_{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&tmp).expect("create probe directory");
    let compiled_nif = arinsal_difftest::child::timeout()
        .args(["30", "cc", "-shared", "-fPIC", "-I"])
        .arg(otp.join("usr/include"))
        .arg(fixture.join("nif_select_probe.c"))
        .arg("-o")
        .arg(tmp.join("nif_select_probe.so"))
        .status_polled()
        .expect("run C compiler");
    assert!(compiled_nif.success(), "compile the pipe NIF");
    let compiled_beam = arinsal_difftest::child::timeout()
        .args(["30", "erlc", "-o"])
        .arg(&tmp)
        .arg(fixture.join("nif_select_probe.erl"))
        .status_polled()
        .expect("run Erlang compiler");
    assert!(compiled_beam.success(), "compile the NIF select probe");

    let probe = "{nif_select_probe:run(), nif_select_probe:migration_boundary(), \
                 nif_select_probe:fallback_stop(), nif_select_probe:select_error(), \
                 nif_select_probe:select_msg_env()}";
    for (polling, migrated) in [("true", 2), ("false", 1)] {
        let flags = ["+S", "1:1", "+IOs", polling];
        let expected = crate::common::eval_once(Path::new("erl"), &flags, &tmp, probe)
            .expect("run the NIF select probe on OTP");
        let actual = crate::common::eval_once(&cli, &flags, &tmp, probe)
            .expect("run the NIF select probe on Arinsal");
        let err_default = Tuple(vec![
            Atom("ready_error".into()),
            Int(64),
            Atom("ready_error".into()),
            Int(1),
        ]);
        let err_custom = Tuple(vec![
            Atom("custom_ok".into()),
            Int(64),
            Atom("custom_ok".into()),
            Int(1),
        ]);
        let result = Tuple(vec![
            Tuple(vec![
                Atom("ready_input".into()),
                Atom("ready_output".into()),
                Int(16),
                Int(1),
                Int(1),
                Tuple(vec![
                    Atom("epoll_memberships".into()),
                    Int(1),
                    Int(migrated),
                ]),
            ]),
            Tuple(vec![Int(1), Int(migrated)]),
            // epoll rejects /dev/null: STOP is scheduled and the fallback poller calls
            // the stop callback (is_direct_call = 0).
            Tuple(vec![Int(0), Int(2), Int(0)]),
            // ERL_NIF_SELECT_ERROR: default, custom (no env), custom (msg_env),
            // custom (msg_env + clear/reuse), and STOP while ERROR is armed.
            Tuple(vec![
                err_default,
                err_custom.clone(),
                err_custom.clone(),
                err_custom,
                Int(1),
            ]),
            // msg_env consumption across READ (Signal::NifSelect), WRITE | ERROR (multi-dir),
            // and invalid fd (-1 -> INT_MIN | ERL_NIF_SELECT_INVALID_EVENT).
            Tuple(vec![
                Atom("true".into()),
                Atom("true".into()),
                Atom("true".into()),
                Atom("true".into()),
                Int(i64::from(i32::MIN | 4)),
            ]),
        ]);
        assert_eq!(expected, result, "OTP +IOs {polling}");
        assert_eq!(actual, expected, "Arinsal +IOs {polling}");
    }
    std::fs::remove_dir_all(tmp).expect("remove probe directory");
}
