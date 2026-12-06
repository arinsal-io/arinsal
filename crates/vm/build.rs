use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    system_info_build_constants();
    match env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("macos") => {
            println!("cargo:rustc-link-arg-examples=-Wl,-export_dynamic");
            println!("cargo:rustc-link-arg-tests=-Wl,-export_dynamic");
        }
        Ok("linux") => {
            println!("cargo:rustc-link-arg-examples=-rdynamic");
            println!("cargo:rustc-link-arg-tests=-rdynamic");
        }
        _ => {}
    }
    so_bindtodevice_cfg();
    driver_layout();
}

/// Layout constants of `erl_driver.h` from `third_party/otp` for the driver ABI (`drv`).
fn driver_layout() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let beam_include = root.join("third_party/otp/erts/emulator/beam");
    assert!(
        beam_include.join("erl_driver.h").is_file(),
        "OTP headers missing at {}; run ./tools/otp_sources.sh build",
        beam_include.display()
    );
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    println!("cargo:rerun-if-changed=drv_layout.c");
    for header in [
        "erl_driver.h",
        "erl_drv_nif.h",
        "erl_nif.h",
        "erl_nif_api_funcs.h",
    ] {
        println!(
            "cargo:rerun-if-changed={}",
            beam_include.join(header).display()
        );
    }
    let compiler = cc::Build::new().get_compiler();
    write_int_sizes_config(&compiler, &out);
    let probe = out.join("drv_layout_probe");
    let status = compiler
        .to_command()
        .arg("-I")
        .arg(&beam_include)
        .arg("-I")
        .arg(&out)
        .arg("drv_layout.c")
        .arg("-o")
        .arg(&probe)
        .status()
        .expect("compile layout probe");
    assert!(status.success(), "layout probe compilation failed");
    let output = Command::new(probe).output().expect("run layout probe");
    assert!(output.status.success(), "layout probe failed");
    let mut layout = String::from("// Generated from third_party/otp erl_driver.h.\n");
    for line in String::from_utf8(output.stdout)
        .expect("UTF-8 layout")
        .lines()
    {
        let (name, value) = line.split_once('=').expect("layout pair");
        let ty = if name.starts_with("SIZE_") || name.starts_with("OFF_") {
            "usize"
        } else {
            "i64"
        };
        layout.push_str(&format!("pub const {name}: {ty} = {value};\n"));
    }
    fs::write(out.join("drv_layout.rs"), layout).expect("write layout");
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

/// Configure-time values read by `erlang:system_info/1` in erts are compiled into the runtime.
// Port of erts/emulator/beam/erl_bif_info.c (system_architecture, system_info_1, c_compiler_used),
// OTP-29.1.1, and erts/emulator/utils/make_version (ERLANG_ARCHITECTURE).
fn system_info_build_constants() {
    println!("cargo:rerun-if-env-changed=CC");
    let target = env::var("TARGET").expect("Cargo provides the target triple");
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_else(|_| "unknown".into());
    let architecture = build_target_architecture(&target);
    let (otp_version, otp_release, erts_version) = read_otp_versions();
    println!("cargo:rustc-env=ARINSAL_SYSTEM_ARCHITECTURE={architecture}");
    println!("cargo:rustc-env=ARINSAL_OTP_VERSION={otp_version}");
    println!("cargo:rustc-env=ARINSAL_OTP_RELEASE={otp_release}");
    println!("cargo:rustc-env=ARINSAL_ERTS_VERSION={erts_version}");
    println!("cargo:rerun-if-env-changed=ARINSAL_RELEASE_VERSION");
    // Release builds name the release (<OTP>-<revision>); other builds are <OTP>-dev.
    let version =
        env::var("ARINSAL_RELEASE_VERSION").unwrap_or_else(|_| format!("{otp_version}-dev"));
    println!("cargo:rustc-env=ARINSAL_VERSION={version}");
    println!(
        "cargo:rustc-env=ARINSAL_BUILD_TYPE={}",
        if env::var("PROFILE").as_deref() == Ok("debug") {
            "debug"
        } else {
            "opt"
        }
    );
    println!(
        "cargo:rustc-env=ARINSAL_KERNEL_POLL={}",
        matches!(
            target_os.as_str(),
            "macos" | "linux" | "freebsd" | "openbsd" | "netbsd"
        )
    );
    let (compiler, version) = c_compiler_used();
    println!("cargo:rustc-env=ARINSAL_C_COMPILER={compiler}");
    println!("cargo:rustc-env=ARINSAL_C_COMPILER_VERSION={version}");
    glibc_version();
}

/// `ERLANG_ARCHITECTURE` describes the target passed to erts configure.
fn build_target_architecture(target: &str) -> String {
    let mut parts = target.split('-');
    let cpu = parts.next().expect("Cargo target triple has a CPU");
    let vendor = parts.next().expect("Cargo target triple has a vendor");
    let os = parts.next().expect("Cargo target triple has an OS");
    match os {
        "darwin" => format!("{cpu}-apple-darwin{}", darwin_release()),
        "linux" => {
            let environment = parts.next().unwrap_or("gnu");
            let vendor = if matches!(cpu, "x86_64" | "i386" | "i486" | "i586" | "i686") {
                "pc"
            } else {
                "unknown"
            };
            format!("{cpu}-{vendor}-linux-{environment}")
        }
        _ => format!("{cpu}-{vendor}-{os}"),
    }
}

/// `config.guess` includes the build host's kernel release in Darwin's triplet.
fn darwin_release() -> String {
    let output = Command::new("uname")
        .arg("-r")
        .output()
        .expect("uname -r must be available when building for a Darwin host");
    assert!(output.status.success(), "uname -r failed");
    String::from_utf8(output.stdout)
        .expect("uname -r output is UTF-8")
        .trim()
        .to_owned()
}

/// `__GLIBC__` / `__GLIBC_MINOR__` of the C headers erts compiles `erts_allocator_options` against.
// Port of erts/emulator/beam/erl_alloc.c:3029-3048 (`#if defined(__GLIBC__)`), OTP-29.1.1.
fn glibc_version() {
    let Some(macros) = cc_preprocessor_macros(Some("#include <features.h>\n")) else {
        return;
    };
    let value = |name: &str| {
        macros
            .lines()
            .find_map(|line| line.strip_prefix(&format!("#define {name} ")))
            .map(str::trim)
    };
    let (Some(major), Some(minor)) = (value("__GLIBC__"), value("__GLIBC_MINOR__")) else {
        return;
    };
    if major.bytes().all(|b| b.is_ascii_digit()) && minor.bytes().all(|b| b.is_ascii_digit()) {
        println!("cargo:rustc-env=ARINSAL_GLIBC_MAJOR={major}");
        println!("cargo:rustc-env=ARINSAL_GLIBC_MINOR={minor}");
    }
}

fn cc_preprocessor_macros(source: Option<&str>) -> Option<String> {
    let compiler = env::var("CC").unwrap_or_else(|_| "cc".into());
    let mut child = Command::new(compiler)
        .args(["-dM", "-E", "-x", "c", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Some(mut stdin) = child.stdin.take()
        && let Some(source) = source
    {
        stdin.write_all(source.as_bytes()).ok()?;
    }
    let output = child.wait_with_output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Match the compiler preprocessor macros that select the `c_compiler_used` tuple in erts.
fn c_compiler_used() -> (String, String) {
    let Some(macros) = cc_preprocessor_macros(None) else {
        return ("undefined".into(), "undefined".into());
    };
    let value = |name: &str| {
        macros
            .lines()
            .find_map(|line| line.strip_prefix(&format!("#define {name} ")))
    };
    if let Some(major) = value("__GNUC__") {
        let mut version = vec![major.to_owned()];
        if let Some(minor) = value("__GNUC_MINOR__") {
            version.push(minor.to_owned());
            if let Some(patch) = value("__GNUC_PATCHLEVEL__") {
                version.push(patch.to_owned());
            }
        }
        return ("gnuc".into(), version.join(","));
    }
    if let Some(version) = value("_MSC_VER") {
        return ("msc".into(), version.to_owned());
    }
    ("undefined".into(), "undefined".into())
}

/// erts handles `bind_to_device` only `#ifdef SO_BINDTODEVICE` (inet_drv.c:7847, 9598,
/// OTP-29.1.1), so the option exists exactly when the platform headers define it.
/// Linux always does; macOS SDKs added it recently.
fn so_bindtodevice_cfg() {
    println!("cargo:rustc-check-cfg=cfg(have_so_bindtodevice)");
    println!("cargo:rerun-if-env-changed=SDKROOT");
    let defined = match env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("linux") => true,
        Ok("macos") => macos_sdk_root().is_some_and(|sdk| {
            fs::read_to_string(sdk.join("usr/include/sys/socket.h")).is_ok_and(|header| {
                header.lines().any(|line| {
                    let mut words = line.split_whitespace();
                    words.next() == Some("#define") && words.next() == Some("SO_BINDTODEVICE")
                })
            })
        }),
        _ => false,
    };
    if defined {
        println!("cargo:rustc-cfg=have_so_bindtodevice");
    }
}

fn macos_sdk_root() -> Option<PathBuf> {
    if let Some(sdk) = env::var_os("SDKROOT") {
        return Some(PathBuf::from(sdk));
    }
    let output = std::process::Command::new("xcrun")
        .arg("--show-sdk-path")
        .output()
        .ok()?;
    let path = String::from_utf8(output.stdout).ok()?;
    output.status.success().then(|| PathBuf::from(path.trim()))
}

/// Read `(OTP_VERSION, OTP_MAJOR, ERTS_VSN)` from `third_party/otp`.
fn read_otp_versions() -> (String, String, String) {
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
    (otp_version, otp_release, erts_version)
}
