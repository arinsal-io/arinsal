/* Attacks the state a NIF call leaves behind (docs/runtime/nif-call.md). */
#include <erl_nif.h>
#include <string.h>
#include <limits.h>

static ErlNifResourceType *res_type;
static ERL_NIF_TERM am_ok;
static int destroyed;

/* A destructor that raises, makes terms and temporary objects in its own environment. */
static void dtor(ErlNifEnv *env, void *obj) {
    ErlNifBinary bin;
    ERL_NIF_TERM t = enif_make_list(env, 0);
    for (int i = 0; i < 100; i++) t = enif_make_list_cell(env, enif_make_int(env, i), t);
    enif_inspect_iolist_as_binary(env, t, &bin);
    enif_raise_exception(env, t);
    if (*(int *)obj) {
        ErlNifEnv *me = enif_alloc_env();
        enif_send(env, (ErlNifPid *)((char *)obj + 8), me, enif_make_int(me, *(int *)obj));
        enif_free_env(me);
    }
    __atomic_add_fetch(&destroyed, 1, __ATOMIC_SEQ_CST);
}

static ERL_NIF_TERM one(ErlNifEnv *env, int op, ERL_NIF_TERM a) {
    ERL_NIF_TERM t = am_ok, k[3], v[3];
    ErlNifBinary bin;
    ErlNifPid self;
    void *r;
    switch (op) {
    case 0: return am_ok;
    case 1: return enif_make_int64(env, LLONG_MIN);
    case 2: return enif_make_uint64(env, ULLONG_MAX);
    case 3: return enif_make_double(env, 1.5);
    case 4: return enif_make_list_cell(env, a, a);
    case 5: return enif_make_tuple2(env, a, a);
    case 6: return enif_make_ref(env);
    case 7: return enif_make_string(env, "ab", ERL_NIF_LATIN1);
    case 8: memset(enif_make_new_binary(env, 9, &t), 1, 9); return t;
    case 9: memset(enif_make_new_binary(env, 99, &t), 1, 99); return t;
    case 10: enif_alloc_binary(99, &bin); memset(bin.data, 1, 99); return enif_make_binary(env, &bin);
    case 11: return enif_make_sub_binary(env, a, 1, 70);
    case 12: enif_term_to_binary(env, a, &bin); enif_binary_to_term(env, bin.data, bin.size, &t, 0); enif_release_binary(&bin); return t;
    case 13: return enif_make_new_map(env);
    case 14: enif_make_map_put(env, enif_make_new_map(env), a, a, &t); return t;
    case 15: k[0] = enif_make_int(env, 1); k[1] = enif_make_int(env, 2); k[2] = am_ok; v[0] = v[1] = v[2] = a;
        enif_make_map_from_arrays(env, k, v, 3, &t); return t;
    case 16: r = enif_alloc_resource(res_type, 32); memset(r, 0, 32); t = enif_make_resource(env, r); enif_release_resource(r); return t;
    case 17: r = enif_alloc_resource(res_type, 32); memset(r, 0, 32); t = enif_make_resource_binary(env, r, r, 32); enif_release_resource(r); return t;
    case 18: return enif_make_copy(env, a);
    case 19: enif_make_reverse_list(env, enif_make_list3(env, a, a, a), &t); return t;
    case 20: return enif_make_unique_integer(env, ERL_NIF_UNIQUE_POSITIVE);
    case 21: enif_self(env, &self); enif_send(env, &self, NULL, a); return am_ok;
    case 22: enif_whereis_pid(env, enif_make_atom(env, "init"), &self); return am_ok;
    case 23: { ErlNifIOVec *iov = NULL; ERL_NIF_TERM tail; enif_inspect_iovec(env, 64, enif_make_list2(env, a, a), &tail, &iov); return enif_make_uint64(env, iov->size); }
    case 24: { ErlNifIOQueue *q = enif_ioq_create(ERL_NIF_IOQ_NORMAL); size_t sz; enif_alloc_binary(300, &bin); memset(bin.data, 3, 300);
        enif_ioq_enq_binary(q, &bin, 0); enif_ioq_peek_head(env, q, &sz, &t); enif_ioq_destroy(q); return t; }
    case 25: return enif_now_time(env);
    case 26: return enif_cpu_time(env);
    case 27: enif_inspect_iolist_as_binary(env, enif_make_list2(env, a, a), &bin); return enif_make_uint64(env, bin.size);
    case 28: return enif_make_tuple(env, 0);
    case 29: return enif_make_list_from_array(env, NULL, 0);
    case 30: return enif_make_badarg(env);
    case 31: return enif_make_double(env, 1e308 * 10);
    case 32: return enif_raise_exception(env, enif_make_tuple2(env, a, a));
    }
    return am_ok;
}

/* fill(N, Op, A): a tuple of N words, then one operation. */
static ERL_NIF_TERM fill(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    static ERL_NIF_TERM zero[5000];
    int n, op;
    if (enif_has_pending_exception(env, NULL)) return enif_make_atom(env, "stale_exception");
    enif_get_int(env, argv[0], &n);
    enif_get_int(env, argv[1], &op);
    if (!zero[0]) for (int i = 0; i < 5000; i++) zero[i] = enif_make_int(env, 0);
    ERL_NIF_TERM t = n ? enif_make_tuple_from_array(env, zero, n - 1) : am_ok;
    ERL_NIF_TERM r = one(env, op, argv[2]);
    if (enif_has_pending_exception(env, NULL)) return r;
    return op == 0 ? t : r;
}

/* What the getters return, and what they leave in the variable. */
static ERL_NIF_TERM get(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    int i = 77; unsigned u = 77; long l = 77; unsigned long ul = 77; ErlNifSInt64 s = 77; ErlNifUInt64 w = 77; double d = 77;
    ERL_NIF_TERM h = argv[0], t = argv[0]; const ERL_NIF_TERM *e; ErlNifPid pid; ErlNifPort port;
    ERL_NIF_TERM r[] = {
        enif_make_int(env, enif_get_int(env, argv[0], &i)), enif_make_int(env, i),
        enif_make_int(env, enif_get_uint(env, argv[0], &u)), enif_make_uint(env, u),
        enif_make_int(env, enif_get_long(env, argv[0], &l)), enif_make_long(env, l),
        enif_make_int(env, enif_get_ulong(env, argv[0], &ul)), enif_make_ulong(env, ul),
        enif_make_int(env, enif_get_int64(env, argv[0], &s)), enif_make_int64(env, s),
        enif_make_int(env, enif_get_uint64(env, argv[0], &w)), enif_make_uint64(env, w),
        enif_make_int(env, enif_get_double(env, argv[0], &d)), enif_make_double(env, d),
        enif_make_int(env, enif_get_list_cell(env, argv[0], &h, &t)), h, t,
        enif_make_int(env, enif_get_local_pid(env, argv[0], &pid)),
        enif_make_int(env, enif_get_local_port(env, argv[0], &port)),
        enif_make_int(env, enif_is_atom(env, argv[0])), enif_make_int(env, enif_is_binary(env, argv[0])),
        enif_make_int(env, enif_is_empty_list(env, argv[0])), enif_make_int(env, enif_is_fun(env, argv[0])),
        enif_make_int(env, enif_is_list(env, argv[0])), enif_make_int(env, enif_is_map(env, argv[0])),
        enif_make_int(env, enif_is_number(env, argv[0])), enif_make_int(env, enif_is_pid(env, argv[0])),
        enif_make_int(env, enif_is_port(env, argv[0])), enif_make_int(env, enif_is_ref(env, argv[0])),
        enif_make_int(env, enif_is_tuple(env, argv[0])), enif_make_int(env, enif_term_type(env, argv[0])),
        enif_make_int(env, enif_get_tuple(env, argv[0], &i, &e)), enif_make_int(env, i)};
    return enif_make_list_from_array(env, r, sizeof r / sizeof *r);
}

/* The makers at the ends of their ranges. */
static ERL_NIF_TERM ends(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    ERL_NIF_TERM r = enif_make_list(env, 0);
    static const ErlNifSInt64 v[] = {0, 1, -1, INT_MIN, INT_MAX, UINT_MAX, (1LL << 59) - 1, 1LL << 59, -(1LL << 59), -(1LL << 59) - 1, LLONG_MIN, LLONG_MIN + 1, LLONG_MAX};
    for (unsigned i = 0; i < sizeof v / sizeof *v; i++)
        r = enif_make_list_cell(env, enif_make_tuple6(env, enif_make_int(env, (int)v[i]), enif_make_uint(env, (unsigned)v[i]), enif_make_long(env, v[i]),
                                                      enif_make_ulong(env, v[i]), enif_make_int64(env, v[i]), enif_make_uint64(env, v[i])), r);
    return r;
}

/* res(N, Hold): N resources whose destructors run now, or, held by the term, in a collection. */
static ERL_NIF_TERM res(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    int n, hold;
    ERL_NIF_TERM l = enif_make_list(env, 0);
    enif_get_int(env, argv[0], &n);
    enif_get_int(env, argv[1], &hold);
    for (int i = 0; i < n; i++) {
        void *r = enif_alloc_resource(res_type, 32);
        *(int *)r = i + 1;
        enif_self(env, (ErlNifPid *)((char *)r + 8));
        if (hold) l = enif_make_list_cell(env, enif_make_resource(env, r), l);
        else l = enif_make_list_cell(env, enif_make_int64(env, LLONG_MAX - i), l);
        enif_release_resource(r);
    }
    return enif_has_pending_exception(env, NULL) ? am_ok : l;
}

static ERL_NIF_TERM reschedule(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    /* reschedule([Flag | Rest], N, Acc): N words of garbage, a message, a temporary object, then on. */
    ERL_NIF_TERM h, t; int flag, n; ErlNifBinary bin; ErlNifPid self;
    if (enif_has_pending_exception(env, NULL)) return enif_make_atom(env, "stale_exception");
    enif_get_int(env, argv[1], &n);
    ERL_NIF_TERM l = enif_make_list(env, 0);
    for (int i = 0; i < n; i++) l = enif_make_list_cell(env, enif_make_int(env, i & 255), l);
    enif_inspect_iolist_as_binary(env, l, &bin);
    enif_self(env, &self);
    enif_send(env, &self, NULL, enif_make_uint64(env, bin.size));
    ERL_NIF_TERM acc = enif_make_list_cell(env, enif_make_tuple2(env, enif_make_uint64(env, bin.size), enif_make_int(env, enif_thread_type())), argv[2]);
    if (!enif_get_list_cell(env, argv[0], &h, &t)) return acc;
    if (!enif_get_int(env, h, &flag)) return enif_raise_exception(env, acc);
    ERL_NIF_TERM next[3] = {t, argv[1], acc};
    return enif_schedule_nif(env, "reschedule", flag, reschedule, 3, next);
}

static ERL_NIF_TERM count(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    return enif_make_int(env, __atomic_load_n(&destroyed, __ATOMIC_SEQ_CST));
}
static ERL_NIF_TERM echo(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) { return argv[0]; }

/* A tracer whose callbacks use every after-effect in their own environments. */
static ERL_NIF_TERM enabled(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) { return enif_make_atom(env, "trace"); }
static ERL_NIF_TERM trace(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    ErlNifPid to; ErlNifBinary bin;
    ERL_NIF_TERM l = enif_make_list(env, 0);
    for (int i = 0; i < 300; i++) l = enif_make_list_cell(env, enif_make_int(env, i & 255), l);
    enif_inspect_iolist_as_binary(env, l, &bin);
    if (enif_get_local_pid(env, argv[1], &to))
        enif_send(env, &to, NULL, enif_make_tuple4(env, enif_make_atom(env, "seen"), argv[0], argv[3], enif_make_uint64(env, bin.size)));
    return am_ok; /* raising here leaves c_p->fvalue dangling in OTP too */
}

static int load(ErlNifEnv *env, void **priv, ERL_NIF_TERM info) {
    ErlNifBinary bin; ErlNifPid self;
    ERL_NIF_TERM l = enif_make_list(env, 0);
    am_ok = enif_make_atom(env, "ok");
    res_type = enif_open_resource_type(env, NULL, "attack", dtor, ERL_NIF_RT_CREATE | ERL_NIF_RT_TAKEOVER, NULL);
    for (int i = 0; i < 2000; i++) l = enif_make_list_cell(env, enif_make_int(env, i & 255), l);
    enif_inspect_iolist_as_binary(env, l, &bin);
    enif_self(env, &self);
    enif_send(env, &self, NULL, enif_make_tuple2(env, enif_make_atom(env, "loaded"), enif_make_uint64(env, bin.size)));
    enif_make_badarg(env); /* a load callback cannot raise */
    return 0;
}
static int upgrade(ErlNifEnv *env, void **priv, void **old, ERL_NIF_TERM info) { return load(env, priv, info); }
static void unload(ErlNifEnv *env, void *priv) { ERL_NIF_TERM l = enif_make_list(env, 0); for (int i = 0; i < 100; i++) l = enif_make_list_cell(env, l, l); enif_raise_exception(env, l); }

static ErlNifFunc funcs[] = {{"fill", 3, fill}, {"dfill", 3, fill, ERL_NIF_DIRTY_JOB_CPU_BOUND}, {"get", 1, get}, {"ends", 0, ends}, {"res", 2, res},
    {"reschedule", 3, reschedule}, {"count", 0, count}, {"echo", 1, echo}, {"enabled", 3, enabled}, {"trace", 5, trace}};
ERL_NIF_INIT(nif_attack, funcs, load, NULL, upgrade, unload)
