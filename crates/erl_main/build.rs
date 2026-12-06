use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("macos") => println!("cargo:rustc-link-arg-bins=-Wl,-export_dynamic"),
        Ok("linux") => println!("cargo:rustc-link-arg-bins=-rdynamic"),
        _ => {}
    }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let otp_version_path = root.join("third_party/otp/OTP_VERSION");
    let erts_vsn_path = root.join("third_party/otp/erts/vsn.mk");
    println!("cargo:rerun-if-changed={}", otp_version_path.display());
    println!("cargo:rerun-if-changed={}", erts_vsn_path.display());

    let otp_version = fs::read_to_string(&otp_version_path)
        .unwrap_or_else(|e| {
            panic!(
                "missing {} ({e}); run ./tools/otp_sources.sh build",
                otp_version_path.display()
            )
        })
        .trim()
        .to_owned();
    let otp_release = otp_version
        .split('.')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| panic!("invalid OTP_VERSION: {otp_version:?}"));
    let erts_vsn_mk = fs::read_to_string(&erts_vsn_path).unwrap_or_else(|e| {
        panic!(
            "missing {} ({e}); run ./tools/otp_sources.sh build",
            erts_vsn_path.display()
        )
    });
    let erts_version = erts_vsn_mk
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once('=')?;
            (key.trim() == "VSN").then(|| value.trim().to_owned())
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| panic!("VSN not found in {}", erts_vsn_path.display()));

    println!("cargo:rustc-env=ARINSAL_OTP_VERSION={otp_version}");
    println!("cargo:rustc-env=ARINSAL_OTP_RELEASE={otp_release}");
    println!("cargo:rustc-env=ARINSAL_ERTS_VERSION={erts_version}");
    println!("cargo:rerun-if-env-changed=ARINSAL_RELEASE_VERSION");
    // Release builds name the release (<OTP>-<revision>); other builds are <OTP>-dev.
    let version =
        std::env::var("ARINSAL_RELEASE_VERSION").unwrap_or_else(|_| format!("{otp_version}-dev"));
    println!("cargo:rustc-env=ARINSAL_VERSION={version}");
}
