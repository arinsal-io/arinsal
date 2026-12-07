// Port of erts/emulator/beam/erl_init.c (erts_exit, erts_exit_vv, erts_exit_epilogue,
// and the `erts_atom_put` / `am_atom_put` / `driver_mk_atom` / `ERTS_MAKE_AM` /
// `ERTS_DECL_AM` / `mkatom` calls between `init_atom_table` and `load_preloaded`),
// OTP-29.1.1.
//! `erts_exit` for the term-level runtime code (heap sizing, index tables) that ends the node
//! the way erts does when an invariant it cannot recover from breaks, and the atom intern
//! sequence of `erl_init` after the static table.

use std::io::Write;

use crate::atom::{AtomError, AtomTable};

/// `erts_exit` modes (sys.h `ERTS_DUMP_EXIT`, `ERTS_ERROR_EXIT`, `ERTS_ABORT_EXIT`).
#[derive(Clone, Copy)]
pub(crate) enum ExitMode {
    /// `ERTS_DUMP_EXIT`: crash dump, then `exit(1)`.
    Dump,
    /// `ERTS_ERROR_EXIT`: crash dump, then `abort()`.
    Error,
    /// `ERTS_ABORT_EXIT`: no crash dump, only `abort()`.
    Abort,
}

/// `erts_exit(mode, slogan)`: print the slogan (`erl_error`) and the crash dump banner
/// (erl_crash_dump.c:509), then end the OS process as `erts_exit_epilogue`.
pub(crate) fn erts_exit(mode: ExitMode, slogan: &str) -> ! {
    // erts_fprintf writes `\r\n` on this platform.
    let message = match mode {
        ExitMode::Abort => format!("{slogan}\r\n"),
        ExitMode::Dump | ExitMode::Error => {
            format!("{slogan}\r\n\r\nCrash dump is being written to: erl_crash.dump...done\r\n")
        }
    };
    let mut stderr = std::io::stderr().lock();
    let _ = stderr.write_all(message.as_bytes());
    let _ = stderr.flush();
    match mode {
        ExitMode::Dump => std::process::exit(1),
        ExitMode::Error | ExitMode::Abort => std::process::abort(),
    }
}

/// `os_flavor` of `os_info_init` (`sys.c`): lower-cased `uname` sysname.
fn os_flavor() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "freebsd") {
        "freebsd"
    } else if cfg!(target_os = "openbsd") {
        "openbsd"
    } else if cfg!(target_os = "netbsd") {
        "netbsd"
    } else {
        std::env::consts::OS
    }
}

/// Run the term-level portion of `erl_init.c` (`early_init` + `erl_init`: ethread, allocators,
/// global literals, atom table, and `erts_bif_unique_init` magic-ref tables) once for a
/// standalone test process that constructs terms or magic binaries without booting the VM.
// Port of erts/emulator/beam/erl_init.c (early_init, erl_init), OTP-29.1.1.
pub fn init_term_test_runtime() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        arinsal_alloc::ethread::erts_thr_init();
        arinsal_alloc::typed::start_test_allocators();
        arinsal_alloc::ethread::erts_thr_late_init(0, 1);
        crate::init_global_literals();
        crate::init_atom_table();
        arinsal_alloc::magic_ref::init_magic_ref_tables(1);
    });
}

/// Intern the atoms `erl_init` creates after `init_atom_table` and before `load_preloaded`,
/// in `erl_init()` call order, into the process-wide table.
///
/// Atom indices decide flatmap key order, HAMT hashes of atom keys, and the x86
/// `emit_optimized_two_way_select` one-bit-XOR predicate.
pub fn intern_erl_init_atoms() -> Result<(), AtomError> {
    intern_erl_init_atoms_into(crate::atom::global_atoms())
}

/// Port of the intern calls `erl_init` makes after `init_atom_table` (erl_init.c:285-330),
/// OTP-29.1.1.
pub fn intern_erl_init_atoms_into(table: &AtomTable) -> Result<(), AtomError> {
    let os_type = ["unix", os_flavor()];
    let groups: [&[&str]; 9] = [
        // Port of erts/emulator/beam/jit/beam_jit_main.cpp:273 (beamasm_init), OTP-29.1.1.
        &["erts_beamasm"],
        // Port of erts/emulator/beam/erl_bif_info.c:6418 (os_info_init), OTP-29.1.1.
        &os_type,
        // Port of erts/emulator/beam/erl_db.c:4817 (init_db trap exports), OTP-29.1.1.
        &[
            "select_delete_trap",
            "count_trap",
            "replace_trap",
            "select_trap",
            "delete_trap",
        ],
        // Port of erts/emulator/beam/io.c:3031 (erts_init_io: fd, spawn, forker, then
        // driver_tab inet_drv / ram_file_drv) and inet_drv.c:4526 (inet_init), OTP-29.1.1.
        &[
            "spawn_forker",
            "inet",
            "unspec",
            "tcp",
            "udp",
            "inet_async",
            "inet_reply",
            "tcp_passive",
            "tcp_closed",
            "tcp_error",
            "udp_passive",
            "udp_error",
            "empty_out_q",
            "tos",
            "tclass",
            "ttl",
            "sendfile",
            "tcp_inet",
            "udp_inet",
            "ram_file_drv",
        ],
        // Port of erts/emulator/beam/erl_bif_chksum.c:46 (erts_init_bif_chksum) and
        // erl_unicode.c:79 (erts_init_unicode), OTP-29.1.1.
        &[
            "md5_trap",
            "characters_to_utf8_trap",
            "characters_to_list_trap_1",
            "characters_to_list_trap_2",
            "characters_to_list_trap_3",
            "characters_to_list_trap_4",
        ],
        // Port of erts/emulator/beam/erl_process.c:781 (erts_late_init_process), OTP-29.1.1.
        &[
            "process_max",
            "process_high",
            "process_normal",
            "process_low",
        ],
        // Port of erts/emulator/beam/packet_parser.c:181 (http_init via packet_parser_init),
        // OTP-29.1.1.
        &[
            "Cache-Control",
            "Connection",
            "Date",
            "Pragma",
            "Transfer-Encoding",
            "Upgrade",
            "Via",
            "Accept",
            "Accept-Charset",
            "Accept-Encoding",
            "Accept-Language",
            "Authorization",
            "From",
            "Host",
            "If-Modified-Since",
            "If-Match",
            "If-None-Match",
            "If-Range",
            "If-Unmodified-Since",
            "Max-Forwards",
            "Proxy-Authorization",
            "Range",
            "Referer",
            "User-Agent",
            "Age",
            "Location",
            "Proxy-Authenticate",
            "Public",
            "Retry-After",
            "Server",
            "Vary",
            "Warning",
            "Www-Authenticate",
            "Allow",
            "Content-Base",
            "Content-Encoding",
            "Content-Language",
            "Content-Length",
            "Content-Location",
            "Content-Md5",
            "Content-Range",
            "Content-Type",
            "Etag",
            "Expires",
            "Last-Modified",
            "Accept-Ranges",
            "Set-Cookie",
            "Set-Cookie2",
            "X-Forwarded-For",
            "Cookie",
            "Keep-Alive",
            "Proxy-Connection",
            "OPTIONS",
            "GET",
            "HEAD",
            "POST",
            "PUT",
            "DELETE",
            "TRACE",
        ],
        // Port of erts/emulator/beam/erl_nif.c:5311 (static_nifs_init) and
        // erts/emulator/utils/make_driver_tab (erts_static_nif_tab from NIF_OBJS), OTP-29.1.1.
        &[
            "prim_tty",
            "prim_buffer",
            "zlib",
            "zstd",
            "prim_socket",
            "prim_net",
        ],
        // Port of erts/emulator/beam/erl_msacc.c:80 (erts_msacc_init) with the
        // `ERTS_ENABLE_MSACC` five-state table of erl_msacc.h:72, OTP-29.1.1.
        &["aux", "check_io", "gc", "other", "sleep"],
    ];
    for name in groups.into_iter().flatten() {
        table.intern(name)?;
    }
    Ok(())
}
