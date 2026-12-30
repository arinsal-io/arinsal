//! What the node tells about a module whose functions `load_nif` replaces is what `erl` tells
//! (docs/runtime/code-changes.md): `process_info` of the processes that wait inside a replaced
//! function or below it, the names and arguments in the stack trace of a native function that
//! raises, the call trace of the first native calls, and the coverage counters of every mode.
//!
//! The Erlang body of a replaced function lies behind the native code here and under it in
//! OTP 29.1.1, so every address the answers are computed from differs between the two.

use super::nif_dynamic::{compile_so, work_dir};
use arinsal_difftest::child::CommandExt as _;
use std::path::Path;
use std::process::Command;

const LIBRARY: &str = r#"
#include <erl_nif.h>

static ERL_NIF_TERM tagged(ErlNifEnv *env, const char *tag, ERL_NIF_TERM value) {
    return enif_make_tuple2(env, enif_make_atom(env, tag), value);
}
static ERL_NIF_TERM waits(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc;
    return tagged(env, "nif_waits", argv[0]);
}
static ERL_NIF_TERM calls_out(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc;
    return tagged(env, "nif_calls_out", argv[0]);
}
static ERL_NIF_TERM raises(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc;
    (void)argv;
    return enif_make_badarg(env);
}
static ERL_NIF_TERM raises_term(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc;
    return enif_raise_exception(env, tagged(env, "nif_raises_term", argv[0]));
}
static ERL_NIF_TERM id(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc;
    return tagged(env, "nif_id", argv[0]);
}

static ErlNifFunc functions[] = {
    {"waits", 1, waits, 0},
    {"calls_out", 1, calls_out, 0},
    {"raises", 1, raises, 0},
    {"raises_term", 1, raises_term, 0},
    {"id", 1, id, 0},
};

ERL_NIF_INIT(nif_replaced_info_target, functions, NULL, NULL, NULL, NULL)
"#;

#[test]
fn process_info_trace_and_coverage_of_replaced_functions_as_in_erl() {
    let dir = work_dir("nif-replaced-info");
    for (module, source) in [
        ("nif_replaced_info", include_str!("nif_replaced_info.erl")),
        (
            "nif_replaced_info_target",
            include_str!("nif_replaced_info_target.erl"),
        ),
    ] {
        let file = dir.join(format!("{module}.erl"));
        std::fs::write(&file, source).expect("write source");
        // `line_coverage` puts `executable_line` into the bodies, for the line modes below.
        let status = Command::new("erlc")
            .args(["+line_coverage", "-o"])
            .arg(&*dir)
            .arg(&file)
            .status_polled()
            .expect("erlc");
        assert!(status.success(), "erlc {module}");
    }
    let library = compile_so(&dir, "nif_replaced_info_nif", LIBRARY);
    let run = format!("nif_replaced_info:run({library:?})");
    for flags in [
        &[][..],
        &["+JPcover", "function"],
        &["+JPcover", "function_counters"],
        &["+JPcover", "line"],
        &["+JPcover", "line_counters"],
        &["+JPperf", "true"],
    ] {
        let expected =
            crate::common::eval_once(Path::new("erl"), flags, &dir, &run).expect("reference erl");
        let actual = crate::common::peer_eval_dir(flags, &dir, &run);
        similar_asserts::assert_eq!(expected, actual, "{flags:?}");
    }
}
