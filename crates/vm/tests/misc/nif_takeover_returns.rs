//! The callbacks of a resource type that `load_nif` takes over (docs/runtime/code-changes.md): a
//! callback has the private data of its own library, the load waits for none that runs on a dirty
//! scheduler, and the library of a running callback stays loaded.

use super::nif_dynamic::{compile_so, work_dir};
use arinsal_difftest::child::CommandExt as _;
use arinsal_etf::OwnedTerm;
use std::path::Path;
use std::process::Command;

const LIBRARIES: usize = 9;

/// What the libraries share with the helper. The event tells the callback who calls it.
const SHARED: &str = r#"
#include <stdatomic.h>
#include <fcntl.h>
#include <stdio.h>
#include <unistd.h>
#include <erl_nif.h>
#ifdef __APPLE__
#include <mach/mach.h>
#include <pthread.h>
#else
#include <sys/syscall.h>
#endif

struct shared {
    int during, before;                   /* the events of call_during and call_before */
    atomic_int generation;                /* that the round loads */
    atomic_int began, upgraded, holds, inside, caught, checked, released, answered, seen;
    atomic_int stopped, mixed;
    atomic_int loader;                    /* the thread that loads */
};
"#;

const HELPER: &str = r#"
static struct shared s;

static int load(ErlNifEnv *env, void **priv, ERL_NIF_TERM info) {
    (void)env; (void)priv; (void)info;
    s.during = open("/dev/null", O_RDONLY);
    s.before = open("/dev/null", O_RDONLY);
    return s.during < 0 || s.before < 0;
}

/* Nobody selected on the event: `stop` is called on this thread. */
static void call_stop(ErlNifEnv *env, ERL_NIF_TERM address, int event) {
    ErlNifUInt64 obj = 0;
    enif_get_uint64(env, address, &obj);
    enif_select(env, (ErlNifEvent)event, ERL_NIF_SELECT_STOP, (void *)obj, NULL,
                enif_make_atom(env, "undefined"));
}

static ERL_NIF_TERM boolean(ErlNifEnv *env, int value) {
    return enif_make_atom(env, value ? "true" : "false");
}

static ERL_NIF_TERM shared(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    return enif_make_uint64(env, (ErlNifUInt64)&s);
}

static ERL_NIF_TERM calls(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    int event = open("/dev/null", O_RDONLY);
    (void)argc;
    while (!atomic_load(&s.stopped)) call_stop(env, argv[0], event);
    close(event);
    return enif_make_atom(env, "true");
}

static ERL_NIF_TERM stop(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    atomic_store(&s.stopped, 1);
    return enif_make_int(env, atomic_load(&s.mixed));
}

static ERL_NIF_TERM reset(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    int generation;
    (void)argc;
    if (!enif_get_int(env, argv[0], &generation)) return enif_make_badarg(env);
    atomic_store(&s.began, 0);
    atomic_store(&s.upgraded, 0);
    atomic_store(&s.holds, 0);
    atomic_store(&s.caught, 0);
    atomic_store(&s.checked, 0);
    atomic_store(&s.released, 0);
    atomic_store(&s.seen, 0);
    atomic_store(&s.generation, generation);
    return enif_make_atom(env, "ok");
}

static ERL_NIF_TERM hold(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    if (!atomic_load(&s.upgraded)) return enif_make_atom(env, "again");
    atomic_store(&s.holds, 1);
    while (!atomic_load(&s.caught) && !atomic_load(&s.checked)) usleep(10);
    return enif_make_atom(env, "ok");
}

/* Whether the thread that loads sleeps. */
static int loader_sleeps(void) {
#ifdef __APPLE__
    thread_basic_info_data_t info;
    mach_msg_type_number_t count = THREAD_BASIC_INFO_COUNT;
    return thread_info((mach_port_t)atomic_load(&s.loader), THREAD_BASIC_INFO,
                       (thread_info_t)&info, &count) == KERN_SUCCESS
        && info.run_state == TH_STATE_WAITING;
#else
    char path[64], state = 0;
    FILE *stat;
    snprintf(path, sizeof path, "/proc/self/task/%d/stat", atomic_load(&s.loader));
    stat = fopen(path, "r");
    if (stat == NULL) return 0;
    if (fscanf(stat, "%*d (%*[^)]) %c", &state) != 1) state = 0;
    fclose(stat);
    return state == 'S';
#endif
}

/* After the upgrade callback the loader sleeps only to wait for the schedulers that are in hold(). */
static ERL_NIF_TERM call_during(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    int sleeps = 0;
    (void)argc;
    atomic_fetch_add(&s.began, 1);
    while (sleeps < 2 && !atomic_load(&s.checked)) {
        usleep(1000);
        sleeps = atomic_load(&s.holds) && loader_sleeps() ? sleeps + 1 : 0;
    }
    if (sleeps == 2) call_stop(env, argv[0], s.during);
    if (!atomic_load(&s.caught)) return enif_make_atom(env, "missed");
    return enif_make_atom(env, atomic_load(&s.seen) ? "true" : "released_by_nobody");
}

static ERL_NIF_TERM call_before(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc;
    call_stop(env, argv[0], s.before);
    return enif_make_atom(env, atomic_load(&s.seen) ? "new_function_answered" : "no_answer");
}

static ERL_NIF_TERM state(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    return enif_make_int(env, atomic_load(&s.began));
}

static ERL_NIF_TERM check(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    int inside = atomic_load(&s.inside);
    (void)argc; (void)argv;
    atomic_store(&s.checked, 1);
    return boolean(env, inside);
}

static ERL_NIF_TERM release(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    atomic_store(&s.released, 1);
    return enif_make_atom(env, "ok");
}

static ErlNifFunc functions[] = {
    {"shared", 0, shared, 0},
    {"calls", 1, calls, ERL_NIF_DIRTY_JOB_IO_BOUND},
    {"stop", 0, stop, 0},
    {"reset", 1, reset, 0},
    {"hold", 0, hold, 0},
    {"call_during", 1, call_during, ERL_NIF_DIRTY_JOB_IO_BOUND},
    {"call_before", 1, call_before, ERL_NIF_DIRTY_JOB_IO_BOUND},
    {"state", 0, state, 0},
    {"check", 0, check, 0},
    {"release", 0, release, 0},
};

ERL_NIF_INIT(nif_takeover_returns, functions, load, NULL, NULL, NULL)
"#;

/// Compiled once for every load: `GENERATION` is part of the code, not of the data.
const TARGET: &str = r#"
#include <stdlib.h>

struct priv { int generation; struct shared *shared; };
static ErlNifResourceType *type;

static void on_stop(ErlNifEnv *env, void *obj, ErlNifEvent event, int is_direct_call) {
    struct priv *priv = enif_priv_data(env);
    struct shared *s = priv->shared;
    (void)obj; (void)is_direct_call;
    if (priv->generation != GENERATION) atomic_fetch_add(&s->mixed, 1);
    if (atomic_load(&s->generation) == GENERATION) return;
    if (event == s->during) {
        atomic_store(&s->inside, 1);
        atomic_store(&s->caught, 1);
        for (int ms = 0; ms < 60000 && !atomic_load(&s->released); ms++) usleep(1000);
        atomic_store(&s->seen, atomic_load(&s->released));
        atomic_store(&s->inside, 0);
    } else if (event == s->before) {
        int loads = atomic_load(&s->generation);
        atomic_fetch_add(&s->began, 1);
        for (int ms = 0; ms < 60000 && atomic_load(&s->answered) != loads; ms++) usleep(1000);
        atomic_store(&s->seen, atomic_load(&s->answered) == loads);
    }
}

static int open_type(ErlNifEnv *env, void **data, ERL_NIF_TERM info, ErlNifResourceFlags flags) {
    ErlNifResourceTypeInit init = {NULL, on_stop, NULL, 4, NULL};
    struct priv *priv = malloc(sizeof *priv);
    const ERL_NIF_TERM *tuple;
    ErlNifUInt64 address;
    int arity;
    if (!enif_get_tuple(env, info, &arity, &tuple) || arity != 2
        || !enif_get_int(env, tuple[0], &priv->generation)
        || !enif_get_uint64(env, tuple[1], &address))
        return 1;
    priv->shared = (struct shared *)address;
    *data = priv;
    type = enif_init_resource_type(env, "type", &init, flags, NULL);
    return type == NULL;
}

static int load(ErlNifEnv *env, void **priv, ERL_NIF_TERM info) {
    return open_type(env, priv, info, ERL_NIF_RT_CREATE);
}

static int upgrade(ErlNifEnv *env, void **priv, void **old, ERL_NIF_TERM info) {
    struct shared *s;
    (void)old;
    if (open_type(env, priv, info, ERL_NIF_RT_TAKEOVER)) return 1;
    s = ((struct priv *)*priv)->shared;
#ifdef __APPLE__
    atomic_store(&s->loader, (int)pthread_mach_thread_np(pthread_self()));
#else
    atomic_store(&s->loader, (int)syscall(SYS_gettid));
#endif
    atomic_store(&s->upgraded, 1);
    return 0;
}

static ERL_NIF_TERM new(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    void *obj = enif_alloc_resource(type, 1);
    ERL_NIF_TERM term = enif_make_resource(env, obj);
    (void)argc; (void)argv;
    enif_release_resource(obj);
    return enif_make_tuple2(env, term, enif_make_uint64(env, (ErlNifUInt64)obj));
}

static ERL_NIF_TERM probe(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    struct priv *priv = enif_priv_data(env);
    (void)argc; (void)argv;
    atomic_store(&priv->shared->answered, GENERATION);
    return enif_make_int(env, GENERATION);
}

static ErlNifFunc functions[] = {{"new", 0, new, 0}, {"probe", 0, probe, 0}};

ERL_NIF_INIT(nif_takeover_returns_target, functions, load, NULL, upgrade, NULL)
"#;

#[test]
fn a_takeover_waits_for_no_callback_and_each_runs_in_its_own_library() {
    let dir = work_dir("nif-takeover-returns");
    let file = dir.join("nif_takeover_returns.erl");
    std::fs::write(&file, include_str!("nif_takeover_returns.erl")).expect("write source");
    let status = Command::new("erlc")
        .arg("-o")
        .arg(&*dir)
        .arg(&file)
        .status_polled()
        .expect("erlc");
    assert!(status.success(), "erlc");
    let helper = compile_so(&dir, "helper", &format!("{SHARED}{HELPER}"));
    let targets: Vec<_> = (1..=LIBRARIES)
        .map(|generation| {
            let source = format!("#define GENERATION {generation}\n{SHARED}{TARGET}");
            compile_so(&dir, &format!("target{generation}"), &source)
        })
        .collect();
    let (rounds, last) = targets.split_at(LIBRARIES - 2);
    let run = |last: &[_], wanted: i64| {
        format!("nif_takeover_returns:run({helper:?}, {rounds:?}, {last:?}, {wanted})")
    };
    let flags = ["+S", "4:4", "+SDio", "3"];
    let expected = crate::common::eval_once(Path::new("erl"), &flags, &dir, &run(&last[..1], 0))
        .expect("reference erl");
    // OTP closes the old library at the next load, also while a callback of it that began before the
    // takeover runs on a dirty scheduler, and crashes: there one load follows such a callback, and
    // no other is called.
    let atom = |name: &str| OwnedTerm::Atom(name.into());
    let answered = atom("new_function_answered");
    let nothing = vec![OwnedTerm::Nil, OwnedTerm::Int(0), answered.clone()];
    similar_asserts::assert_eq!(expected, OwnedTerm::Tuple(nothing));
    let actual = crate::common::peer_eval_dir(&flags, &dir, &run(last, 1));
    let OwnedTerm::Tuple(parts) = &actual else {
        panic!("{actual:?}")
    };
    let [OwnedTerm::List { elems: during, .. }, mixed, before] = &parts[..] else {
        panic!("{actual:?}")
    };
    assert_eq!((mixed, before), (&OwnedTerm::Int(0), &answered));
    // Each still ran when the load had returned, and returned when it was released.
    let right = OwnedTerm::Tuple(vec![atom("true"), atom("true")]);
    assert!(
        !during.is_empty() && during.iter().all(|callback| *callback == right),
        "{during:?}"
    );
}
