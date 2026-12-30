//! `load_nif` that takes a resource type over while a callback of the type runs on a dirty
//! scheduler and waits for an Erlang process: the schedulers go on (docs/runtime/code-changes.md).

use super::nif_dynamic::{compile_so, work_dir};
use arinsal_difftest::child::CommandExt as _;
use std::path::Path;
use std::process::Command;

const HELPER: &str = r#"
#include <stdatomic.h>
#include <unistd.h>
#include <erl_nif.h>

static atomic_int ticks;

static ERL_NIF_TERM tick(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    usleep(5000);
    atomic_fetch_add(&ticks, 1);
    return enif_make_atom(env, "ok");
}

/* {ticks, result} for the callback */
struct wait { atomic_int *ticks; int seen; };

static ERL_NIF_TERM call(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    struct wait wait = {&ticks, 0};
    (void)argc;
    if (enif_dynamic_resource_call(env, argv[0], enif_make_atom(env, "type"), argv[1], &wait) != 0)
        return enif_make_atom(env, "no_type");
    return enif_make_atom(env, wait.seen ? "true" : "no_tick");
}

static ErlNifFunc functions[] = {
    {"call", 2, call, ERL_NIF_DIRTY_JOB_IO_BOUND},
    {"tick", 0, tick, 0},
};

ERL_NIF_INIT(nif_takeover_wait, functions, NULL, NULL, NULL, NULL)
"#;

const TARGET: &str = r#"
#include <stdatomic.h>
#include <unistd.h>
#include <erl_nif.h>

struct wait { atomic_int *ticks; int seen; };
static ErlNifResourceType *type;

/* Returns after three ticks (a stop of the schedulers lets the running one end), or without them
   after a minute. */
static void dyncall(ErlNifEnv *env, void *obj, void *data) {
    struct wait *wait = data;
    int before = atomic_load(wait->ticks);
    (void)env; (void)obj;
    for (int ms = 0; ms < 60000 && !wait->seen; ms++) {
        usleep(1000);
        wait->seen = atomic_load(wait->ticks) - before >= 3;
    }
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

static ErlNifFunc functions[] = {{"new", 0, new, 0}};

ERL_NIF_INIT(nif_takeover_wait_target, functions, load, NULL, upgrade, NULL)
"#;

#[test]
fn a_callback_that_waits_for_a_process_does_not_stop_a_takeover() {
    let dir = work_dir("nif-takeover-wait");
    let file = dir.join("nif_takeover_wait.erl");
    std::fs::write(&file, include_str!("nif_takeover_wait.erl")).expect("write source");
    let status = Command::new("erlc")
        .arg("-o")
        .arg(&*dir)
        .arg(&file)
        .status_polled()
        .expect("erlc");
    assert!(status.success(), "erlc");
    let helper = compile_so(&dir, "helper", HELPER);
    let target = compile_so(&dir, "target", TARGET);
    let run = format!("nif_takeover_wait:run({helper:?}, {target:?}, 60)");
    let flags = ["+S", "2:2", "+SDio", "2"];
    let expected =
        crate::common::eval_once(Path::new("erl"), &flags, &dir, &run).expect("reference erl");
    let actual = crate::common::peer_eval_dir(&flags, &dir, &run);
    similar_asserts::assert_eq!(expected, actual);
}
