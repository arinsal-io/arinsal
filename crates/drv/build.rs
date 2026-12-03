use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let compiler = cc::Build::new().get_compiler();
    println!("cargo:rerun-if-changed=errno_probe.c");
    let errno_probe = out.join("drv_errno_probe");
    let status = compiler
        .to_command()
        .arg("errno_probe.c")
        .arg("-o")
        .arg(&errno_probe)
        .status()
        .expect("compile errno probe");
    assert!(status.success(), "errno probe compilation failed");
    let output = Command::new(errno_probe).output().expect("run errno probe");
    assert!(output.status.success(), "errno probe failed");
    let mut errno = String::from(
        "// Generated from errno_probe.c (erl_errno_str.c names on this platform).\n\
         pub(crate) const ERRNO_NAMES: &[(i32, &str)] = &[\n",
    );
    for line in String::from_utf8(output.stdout)
        .expect("UTF-8 errno names")
        .lines()
    {
        let (code, name) = line.split_once('=').expect("errno pair");
        errno.push_str(&format!("    ({code}, \"{name}\"),\n"));
    }
    errno.push_str("];\n");
    fs::write(out.join("errno.rs"), errno).expect("write errno names");
}
