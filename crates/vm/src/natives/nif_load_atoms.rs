//! Atoms created by the `load` callbacks of the static NIF libraries.
//!
//! erts creates them with `enif_make_atom` (and resource type names in
//! `enif_open_resource_type`) when `erlang:load_nif/2` runs the callback; their
//! table indices decide flatmap key order and atom-key HAMT hashes.

/// Atoms the static NIF library of `module` creates while loading, in creation order.
pub(crate) fn load_atoms(module: &str) -> &'static [&'static str] {
    match module {
        "zstd" => ZSTD,
        "erl_tracer" => ERL_TRACER,
        _ => &[],
    }
}

const ZSTD: &[&str] = &[
    "ZstdCompressContext",
    "ZstdDecompressContext",
    "ZstdCompressDict",
    "ZstdCompressDict",
    "true",
    "false",
    "undefined",
    "badarg",
    "error",
    "ok",
    "continue",
    "flush",
    "done",
];
// Port of erts/emulator/nifs/common/erl_tracer_nif.c:89 (load), OTP-29.1.1.
const ERL_TRACER: &[&str] = &[
    "call",
    "command",
    "cpu_timestamp",
    "discard",
    "exception_from",
    "extra",
    "match_spec_result",
    "monotonic",
    "ok",
    "remove",
    "return_from",
    "scheduler_id",
    "send",
    "send_to_non_existing_process",
    "seq_trace",
    "spawn",
    "strict_monotonic",
    "timestamp",
    "trace",
    "trace_status",
    "trace_ts",
    "true",
    "gc_minor_start",
    "gc_minor_end",
    "gc_major_start",
    "gc_major_end",
];
