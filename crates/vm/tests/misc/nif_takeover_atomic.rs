//! `load_nif` that takes a resource type over: every process finds the callbacks of the new
//! library together with its functions, never one without the other, as in OTP
//! (docs/runtime/code-changes.md).

use super::nif_dynamic::{compile_so, work_dir};
use arinsal_difftest::child::CommandExt as _;
use arinsal_etf::OwnedTerm;
use std::path::Path;
use std::process::Command;

const HELPER: &str = r#"
#include <erl_nif.h>

static ERL_NIF_TERM call(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    int library = 0;
    (void)argc;
    if (enif_dynamic_resource_call(env, enif_make_atom(env, "nif_takeover_atomic_target"),
                                   enif_make_atom(env, "type"), argv[0], &library) != 0)
        return enif_make_atom(env, "no_type");
    return enif_make_int(env, library);
}

static ErlNifFunc functions[] = {{"call", 1, call, 0}};

ERL_NIF_INIT(nif_takeover_atomic, functions, NULL, NULL, NULL, NULL)
"#;

/// Compiled twice, as library 1 and library 2: the callback and `probe/0` answer the number.
const TARGET: &str = r#"
#include <erl_nif.h>

static ErlNifResourceType *type;

static void dyncall(ErlNifEnv *env, void *obj, void *data) {
    (void)env; (void)obj;
    *(int *)data = LIBRARY;
}

static int open_type(ErlNifEnv *env, ErlNifResourceFlags flags) {
    ErlNifResourceTypeInit init = {NULL, NULL, NULL, 4, dyncall};
    type = enif_init_resource_type(env, "type", &init, flags, NULL);
    return type == NULL;
}

static int load(ErlNifEnv *env, void **priv, ERL_NIF_TERM info) {
    (void)priv; (void)info;
    return open_type(env, ERL_NIF_RT_CREATE);
}

static int upgrade(ErlNifEnv *env, void **priv, void **old, ERL_NIF_TERM info) {
    (void)priv; (void)old; (void)info;
    return open_type(env, ERL_NIF_RT_TAKEOVER);
}

static ERL_NIF_TERM new(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    void *obj = enif_alloc_resource(type, 1);
    ERL_NIF_TERM term = enif_make_resource(env, obj);
    (void)argc; (void)argv;
    enif_release_resource(obj);
    return term;
}

static ERL_NIF_TERM probe(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    return enif_make_int(env, LIBRARY);
}

static ErlNifFunc functions[] = {{"new", 0, new, 0}, {"probe", 0, probe, 0}};

ERL_NIF_INIT(nif_takeover_atomic_target, functions, load, NULL, upgrade, NULL)
"#;

#[test]
fn a_takeover_changes_the_callbacks_and_the_functions_in_one_step() {
    let dir = work_dir("nif-takeover-atomic");
    let file = dir.join("nif_takeover_atomic.erl");
    std::fs::write(&file, include_str!("nif_takeover_atomic.erl")).expect("write source");
    let status = Command::new("erlc")
        .arg("-o")
        .arg(&*dir)
        .arg(&file)
        .status_polled()
        .expect("erlc");
    assert!(status.success(), "erlc");
    let helper = compile_so(&dir, "helper", HELPER);
    let [first, second] = [1, 2].map(|library| {
        let source = format!("#define LIBRARY {library}\n{TARGET}");
        compile_so(&dir, &format!("target{library}"), &source)
    });
    let run = format!("nif_takeover_atomic:run({helper:?}, {{{first:?}, {second:?}}}, 300)");
    let flags = ["+S", "4:4"];
    let expected =
        crate::common::eval_once(Path::new("erl"), &flags, &dir, &run).expect("reference erl");
    // Nothing out of order in OTP, so the comparison below is one of two runs that looked.
    similar_asserts::assert_eq!(
        expected,
        OwnedTerm::Tuple(vec![OwnedTerm::Nil, OwnedTerm::Int(300)])
    );
    let actual = crate::common::peer_eval_dir(&flags, &dir, &run);
    similar_asserts::assert_eq!(expected, actual);
}
