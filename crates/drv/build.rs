use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::PathBuf;

#[path = "../../build_support/c_probe.rs"]
mod c_probe;

fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let compiler = cc::Build::new().get_compiler();
    println!("cargo:rerun-if-changed=errno_probe.c");
    println!("cargo:rerun-if-changed=../../build_support/c_probe.h");
    println!("cargo:rerun-if-changed=../../build_support/c_probe.rs");
    println!("cargo:rustc-check-cfg=cfg(erts_have_strerrorname_np)");
    let mut errno = String::from(
        "// Generated from errno_probe.c (erl_errno_str.c names on this platform).\n\
         pub(crate) const ERRNO_NAMES: &[(i32, &str)] = &[\n",
    );
    // The first name compiled for a value wins, as the collision guards in errno_name arrange.
    let mut seen = HashSet::new();
    for probe in c_probe::read_probe(
        &compiler,
        &[],
        "errno_probe.c",
        &out.join("drv_errno_probe.o"),
    ) {
        if probe.name == "HAVE_STRERRORNAME_NP" {
            println!("cargo:rustc-cfg=erts_have_strerrorname_np");
            continue;
        }
        let code = probe.value;
        if code <= 0 || code >= 4096 || !seen.insert(code) {
            continue;
        }
        errno.push_str(&format!(
            "    ({code}, \"{}\"),\n",
            probe.name.to_ascii_lowercase()
        ));
    }
    errno.push_str("];\n");
    fs::write(out.join("errno.rs"), errno).expect("write errno names");
}
