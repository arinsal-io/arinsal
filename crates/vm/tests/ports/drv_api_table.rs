//! The linked-in driver ABI is available directly from the executable.
use arinsal_difftest::child::CommandExt as _;
use arinsal_vm as _;
use similar_asserts::assert_eq;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::process::Command;

fn otp_include() -> PathBuf {
    let output = Command::new("erl")
        .args([
            "-noshell",
            "-eval",
            "io:format(\"~s/usr/include\",[code:root_dir()]), halt().",
        ])
        .output_polled()
        .expect("erl on PATH");
    assert!(output.status.success());
    PathBuf::from(String::from_utf8(output.stdout).unwrap())
}

/// Names of all `EXTERN` declarations; a declaration may span lines.
fn declared(header: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut pending = String::new();
    for line in header.lines() {
        if pending.is_empty() && !line.starts_with("EXTERN") {
            continue;
        }
        pending.push_str(line);
        pending.push(' ');
        if !pending.contains(';') {
            continue;
        }
        let decl = std::mem::take(&mut pending);
        let head = decl.split('(').next().unwrap();
        let head = head.split(';').next().unwrap();
        let name = head
            .trim()
            .rsplit(|c: char| c.is_whitespace() || c == '*')
            .next()
            .unwrap()
            .to_owned();
        names.push(name);
    }
    names
}

#[test]
fn erl_driver_header_entries_are_dynamic_symbols() {
    let header = std::fs::read_to_string(otp_include().join("erl_driver.h")).unwrap();
    let names = declared(&header);
    assert!(names.len() > 100, "erl_driver.h ABI declarations");
    for name in names {
        let symbol = CString::new(name.as_str()).unwrap();
        // SAFETY: dlsym with RTLD_DEFAULT only reads the symbol tables.
        let address = unsafe { libc::dlsym(libc::RTLD_DEFAULT, symbol.as_ptr()) };
        assert!(
            !address.is_null(),
            "{name} missing from the dynamic symbol table"
        );
    }
}

#[test]
fn otp_ddll_echo_driver_matches_erl() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../third_party/otp/erts/emulator/test/ddll_SUITE_data/echo_drv.c");
    let dir = std::env::temp_dir().join(format!("arinsal-otp-ddll-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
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
        .arg(source)
        .arg("-o")
        .arg(dir.join("echo_drv.so"))
        .status_polled()
        .expect("cc");
    assert!(status.success(), "compile OTP echo_drv.c");

    let expr = format!(
        r#"begin
           ok = erl_ddll:load_driver({:?}, "echo_drv"),
           P = open_port({{spawn_driver, "echo_drv"}}, [binary]),
           true = port_command(P, <<"OTP driver">>),
           <<"OTP driver">> = Data =
               receive {{P, {{data, Bytes}}}} -> Bytes after 5000 -> timeout end,
           true = port_close(P),
           ok = erl_ddll:unload_driver("echo_drv"),
           {{Data, driver_unloaded}}
           end"#,
        dir.to_str().unwrap()
    );
    let expected =
        crate::common::eval_once(Path::new("erl"), &[], &dir, &expr).expect("OTP ddll echo driver");
    let actual = crate::common::peer_eval_dir(&[], &dir, &expr);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(actual, expected);
}
