//! `load_nif` writes the native code of the functions it replaces and nothing else
//! (docs/runtime/code-changes.md).
//!
//! A process that does not run can hold an address of the Erlang body of any function: the
//! entry behind the time-slice test, a return address, the label of a `receive`. The body of a
//! function `load_nif` can replace starts behind the native code, `NIFABLE_BODY_OFFSET` bytes
//! after the entry, so a byte that changes at or behind that offset, or in any other function,
//! in a CodeInfo, in the header or in the footer of the module, is a byte such a process can
//! execute. The node reads its own code before and after the load through a native function;
//! `+JPperf map` names the ranges.

use super::nif_dynamic::{compile_so, work_dir};
use arinsal_beamasm::common::beam_asm_h::{BEAM_ASM_FUNC_PROLOGUE_SIZE, NIF_STUB_CODE_BYTES};
use arinsal_difftest::child::CommandExt as _;
use arinsal_etf::OwnedTerm;
use std::process::Command;

const PEEK: &str = r#"
#include <erl_nif.h>
#include <stdint.h>
#include <string.h>

static ERL_NIF_TERM peek(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    ErlNifUInt64 address, size;
    ERL_NIF_TERM binary;
    (void)argc;
    if (!enif_get_uint64(env, argv[0], &address) || !enif_get_uint64(env, argv[1], &size))
        return enif_make_badarg(env);
    memcpy(enif_make_new_binary(env, size, &binary), (const void *)(uintptr_t)address, size);
    return binary;
}

static ErlNifFunc functions[] = {{"peek", 2, peek, 0}};

ERL_NIF_INIT(nif_replaced_bytes, functions, NULL, NULL, NULL, NULL)
"#;

const LISTED: &str = r#"
#include <erl_nif.h>

static ERL_NIF_TERM native(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argv;
    return enif_make_int(env, argc);
}

static ErlNifFunc functions[] = {
    {"n1", 0, native, 0},
    {"n2", 1, native, ERL_NIF_DIRTY_JOB_CPU_BOUND},
    {"n3", 2, native, 0},
};

ERL_NIF_INIT(nif_replaced_bytes_listed, functions, NULL, NULL, NULL, NULL)
"#;

const ANY: &str = r#"
#include <erl_nif.h>

static ERL_NIF_TERM native(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argv;
    return enif_make_int(env, argc);
}

static ErlNifFunc functions[] = {
    {"b", 1, native, 0},
    {"c", 2, native, ERL_NIF_DIRTY_JOB_IO_BOUND},
};

ERL_NIF_INIT(nif_replaced_bytes_any, functions, NULL, NULL, NULL, NULL)
"#;

#[test]
fn load_nif_writes_only_the_native_code_of_the_functions_it_replaces() {
    let dir = work_dir("nif-replaced-bytes");
    for (module, source) in [
        ("nif_replaced_bytes", include_str!("nif_replaced_bytes.erl")),
        (
            "nif_replaced_bytes_listed",
            include_str!("nif_replaced_bytes_listed.erl"),
        ),
        (
            "nif_replaced_bytes_any",
            include_str!("nif_replaced_bytes_any.erl"),
        ),
    ] {
        let file = dir.join(format!("{module}.erl"));
        std::fs::write(&file, source).expect("write source");
        let status = Command::new("erlc")
            .arg("-o")
            .arg(&*dir)
            .arg(&file)
            .status_polled()
            .expect("erlc");
        assert!(status.success(), "erlc {module}");
    }
    let peek = compile_so(&dir, "nif_replaced_bytes_peek", PEEK);
    let listed = compile_so(&dir, "nif_replaced_bytes_listed_nif", LISTED);
    let any = compile_so(&dir, "nif_replaced_bytes_any_nif", ANY);
    // The ranges of `+JPperf map` begin behind the prologue of each function.
    let limit = NIF_STUB_CODE_BYTES - BEAM_ASM_FUNC_PROLOGUE_SIZE;
    let directory = dir.to_str().expect("UTF-8 scratch directory");
    let run = format!(
        "begin \
           ok = nif_replaced_bytes:load({peek:?}), \
           {{nif_replaced_bytes:run({directory:?}, nif_replaced_bytes_listed, {listed:?}, {limit}, \
                                   [\"n1/0\", \"n2/1\", \"n3/2\"]), \
             nif_replaced_bytes:run({directory:?}, nif_replaced_bytes_any, {any:?}, {limit}, \
                                   [\"b/1\", \"c/2\"])}} \
         end"
    );
    for flags in [
        &["+JPperf", "map"][..],
        &["+JPperf", "true"],
        &["+JPperf", "map", "+JPcover", "function_counters"],
        &["+JPperf", "map", "+JPcover", "line_counters"],
    ] {
        let mut all = flags.to_vec();
        all.extend(["+JPperfdirectory", directory]);
        let actual = crate::common::peer_eval_dir(&all, &dir, &run);
        similar_asserts::assert_eq!(
            actual,
            OwnedTerm::Tuple(vec![
                OwnedTerm::Atom("ok".into()),
                OwnedTerm::Atom("ok".into())
            ]),
            "{flags:?}"
        );
    }
}
