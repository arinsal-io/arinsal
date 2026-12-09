// Port of erts/emulator/beam/erl_init.c (the `erts_atom_put` / `am_atom_put` /
// `driver_mk_atom` / `ERTS_MAKE_AM` / `ERTS_DECL_AM` / `mkatom` calls between
// `init_atom_table` and `load_preloaded`), OTP-29.1.1.
//! The atom intern sequence of `erl_init` after the static table, and `erts_exit` (which lives
//! in `arinsal_thr_progress::erl_init`) for the term-level runtime code.

use crate::atom::{AtomError, AtomTable};

pub use arinsal_thr_progress::erl_init::{ExitMode, erts_exit};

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
