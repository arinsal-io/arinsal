use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn main() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let beam_include = root.join("third_party/otp/erts/emulator/beam");
    assert!(
        beam_include.join("erl_nif.h").is_file(),
        "OTP headers missing at {}; run ./tools/otp_sources.sh build",
        beam_include.display()
    );
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=layout.c");
    println!("cargo:rerun-if-changed=shim.c");
    for header in ["erl_nif.h", "erl_nif_api_funcs.h", "erl_drv_nif.h"] {
        println!(
            "cargo:rerun-if-changed={}",
            beam_include.join(header).display()
        );
    }
    let compiler = cc::Build::new().get_compiler();
    write_int_sizes_config(&compiler, &out);
    let probe = out.join("nif_layout_probe");
    let status = compiler
        .to_command()
        .arg("-I")
        .arg(&beam_include)
        .arg("-I")
        .arg(&out)
        .arg("layout.c")
        .arg("-o")
        .arg(&probe)
        .status()
        .expect("compile layout probe");
    assert!(status.success(), "layout probe compilation failed");
    let output = Command::new(probe).output().expect("run layout probe");
    assert!(output.status.success(), "layout probe failed");
    let mut layout = String::from("// Generated from third_party/otp erl_nif.h.\n");
    for line in String::from_utf8(output.stdout)
        .expect("UTF-8 layout")
        .lines()
    {
        let (name, value) = line.split_once('=').expect("layout pair");
        layout.push_str(&format!("pub const {name}: usize = {value};\n"));
    }
    fs::write(out.join("layout.rs"), layout).expect("write layout");
    let (otp_release, erts_version) = read_otp_versions(&root);
    cc::Build::new()
        .include(&beam_include)
        .include(&out)
        .define(
            "ARINSAL_ERTS_VERSION",
            format!("\"{erts_version}\"").as_str(),
        )
        .define("ARINSAL_OTP_RELEASE", format!("\"{otp_release}\"").as_str())
        .file("shim.c")
        .compile("arinsal_nif_shim");
}

/// Read `(OTP_MAJOR, ERTS_VSN)` from `third_party/otp`.
fn read_otp_versions(root: &Path) -> (String, String) {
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
        .unwrap_or_else(|| panic!("invalid OTP_VERSION: {otp_version:?}"))
        .to_owned();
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
    (otp_release, erts_version)
}

/// Generate `erl_int_sizes_config.h` for `erl_drv_nif.h` from the target C compiler's
/// built-in type sizes (replaces OTP's configure step on `erts/include/erl_int_sizes_config.h.in`).
fn write_int_sizes_config(compiler: &cc::Tool, out: &Path) {
    let output = compiler
        .to_command()
        .args(["-dM", "-E", "-x", "c", "-"])
        .stdin(Stdio::null())
        .output()
        .expect("query target C compiler predefined macros");
    assert!(
        output.status.success(),
        "C compiler macro query failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let macros = String::from_utf8(output.stdout).expect("UTF-8 compiler macros");
    let size_of = |macro_name: &str| -> String {
        macros
            .lines()
            .find_map(|line| line.strip_prefix(&format!("#define {macro_name} ")))
            .map(|v| v.trim().to_owned())
            .unwrap_or_else(|| panic!("C compiler did not define {macro_name}"))
    };
    let config = format!(
        "/* Generated from target C compiler type sizes (erl_int_sizes_config.h.in). */\n\
         #define SIZEOF_CHAR 1\n\
         #define SIZEOF_SHORT {}\n\
         #define SIZEOF_INT {}\n\
         #define SIZEOF_LONG {}\n\
         #define SIZEOF_LONG_LONG {}\n\
         #define SIZEOF_VOID_P {}\n",
        size_of("__SIZEOF_SHORT__"),
        size_of("__SIZEOF_INT__"),
        size_of("__SIZEOF_LONG__"),
        size_of("__SIZEOF_LONG_LONG__"),
        size_of("__SIZEOF_POINTER__"),
    );
    fs::write(out.join("erl_int_sizes_config.h"), config).expect("write erl_int_sizes_config.h");
}
