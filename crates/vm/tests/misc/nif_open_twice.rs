//! A library that opens a resource type more than once in one load: the callbacks of the first
//! opening are in effect, as `prepare_opened_rt`, `commit_opened_rt` and `cleanup_opened_rt` of
//! OTP walk the opened types from the last to the first.

use super::nif_dynamic::{compile_so, work_dir};
use arinsal_difftest::child::CommandExt as _;
use std::path::Path;
use std::process::Command;

const LIBRARY: &str = r#"
#include <erl_nif.h>

static ErlNifResourceType *type;

static void first(ErlNifEnv *env, void *obj, void *data) { (void)env; (void)obj; *(int *)data = 10 * GENERATION + 1; }
static void second(ErlNifEnv *env, void *obj, void *data) { (void)env; (void)obj; *(int *)data = 10 * GENERATION + 2; }

static int open_twice(ErlNifEnv *env, ErlNifResourceFlags flags) {
    ErlNifResourceTypeInit one = {NULL, NULL, NULL, 4, first};
    ErlNifResourceTypeInit two = {NULL, NULL, NULL, 4, second};
    type = enif_init_resource_type(env, "type", &one, flags, NULL);
    return type == NULL || enif_init_resource_type(env, "type", &two, flags, NULL) == NULL;
}

static int load(ErlNifEnv *env, void **priv, ERL_NIF_TERM info) {
    (void)priv; (void)info;
    return open_twice(env, ERL_NIF_RT_CREATE);
}

static int upgrade(ErlNifEnv *env, void **priv, void **old, ERL_NIF_TERM info) {
    (void)priv; (void)old; (void)info;
    return open_twice(env, ERL_NIF_RT_TAKEOVER);
}

static ERL_NIF_TERM new(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    void *obj = enif_alloc_resource(type, 1);
    ERL_NIF_TERM term = enif_make_resource(env, obj);
    (void)argc; (void)argv;
    enif_release_resource(obj);
    return term;
}

static ERL_NIF_TERM call(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    int seen = 0;
    int failed = enif_dynamic_resource_call(env, enif_make_atom(env, "nif_open_twice"),
                                            enif_make_atom(env, "type"), argv[0], &seen);
    (void)argc;
    return failed ? enif_make_atom(env, "no_type") : enif_make_int(env, seen);
}

static ErlNifFunc functions[] = {{"new", 0, new, 0}, {"call", 1, call, 0}};

ERL_NIF_INIT(nif_open_twice, functions, load, NULL, upgrade, NULL)
"#;

#[test]
fn a_type_opened_twice_has_the_callbacks_of_the_first_opening() {
    let dir = work_dir("nif-open-twice");
    let file = dir.join("nif_open_twice.erl");
    std::fs::write(&file, include_str!("nif_open_twice.erl")).expect("write source");
    let status = Command::new("erlc")
        .arg("-o")
        .arg(&*dir)
        .arg(&file)
        .status_polled()
        .expect("erlc");
    assert!(status.success(), "erlc");
    let libraries: Vec<_> = (1..=4)
        .map(|generation| {
            let source = format!("#define GENERATION {generation}\n{LIBRARY}");
            compile_so(&dir, &format!("library{generation}"), &source)
        })
        .collect();
    let run = format!("nif_open_twice:run({libraries:?})");
    let expected =
        crate::common::eval_once(Path::new("erl"), &[], &dir, &run).expect("reference erl");
    let actual = crate::common::peer_eval_dir(&[], &dir, &run);
    similar_asserts::assert_eq!(expected, actual);
}
