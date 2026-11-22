use std::{env, path::Path};

fn main() {
    // Port of erts/emulator/zlib/zlib.mk (ZLIB_FILES), OTP-29.1.1.
    let sources = [
        "vendor/adler32.c",
        "vendor/compress.c",
        "vendor/crc32.c",
        "vendor/uncompr.c",
        "vendor/deflate.c",
        "vendor/trees.c",
        "vendor/zutil.c",
        "vendor/inflate.c",
        "vendor/inftrees.c",
        "vendor/inffast.c",
    ];
    let headers = [
        "vendor/crc32.h",
        "vendor/deflate.h",
        "vendor/gzguts.h",
        "vendor/inffast.h",
        "vendor/inffixed.h",
        "vendor/inflate.h",
        "vendor/inftrees.h",
        "vendor/trees.h",
        "vendor/zconf.h",
        "vendor/zlib.h",
        "vendor/zutil.h",
    ];
    for file in sources.iter().chain(headers.iter()) {
        println!("cargo:rerun-if-changed={file}");
    }

    let target_os = env::var("CARGO_CFG_TARGET_OS").expect("Cargo sets target OS");
    let out_dir = env::var("OUT_DIR").expect("Cargo sets OUT_DIR");
    cc::Build::new()
        .include("vendor")
        .files(sources.iter().map(Path::new))
        .cargo_metadata(false)
        .compile("arinsal_otp_zlib");

    println!("cargo:rustc-link-search=native={out_dir}");
    if matches!(target_os.as_str(), "linux" | "macos") {
        println!("cargo:rustc-link-lib=static:+whole-archive=arinsal_otp_zlib");
    } else {
        println!("cargo:rustc-link-lib=static=arinsal_otp_zlib");
    }
}
