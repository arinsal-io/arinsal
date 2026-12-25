/* A NIF that does what the list of numbers in its first argument says. */
#include <erl_nif.h>
#include <string.h>

static ErlNifResourceType *res_type;
static ERL_NIF_TERM am_msg, am_foreign;

static ERL_NIF_TERM run(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]);

static unsigned long sum(const ErlNifBinary *b) {
    unsigned long s = b->size;
    for (size_t i = 0; i < b->size; i++) s = (s * 31 + b->data[i]) & 0xffffff;
    return s;
}

/* One step; the result becomes the head of the accumulator. */
static ERL_NIF_TERM step(ErlNifEnv *env, unsigned op, ERL_NIF_TERM a, ERL_NIF_TERM acc) {
    ErlNifSInt64 i64;
    ErlNifUInt64 u64;
    int i;
    unsigned u;
    long l;
    double d;
    ErlNifBinary bin;
    ERL_NIF_TERM t, k, v;
    ErlNifPid self;
    unsigned char *p;

    switch (op) {
    case 0: return enif_get_int64(env, a, &i64) ? enif_make_int64(env, i64 ^ 1) : enif_make_int(env, -1);
    case 1: return enif_get_uint64(env, a, &u64) ? enif_make_uint64(env, u64 | 1) : enif_make_int(env, -2);
    case 2: return enif_get_int(env, a, &i) ? enif_make_int(env, i) : enif_make_int(env, -3);
    case 3: return enif_get_uint(env, a, &u) ? enif_make_uint(env, u) : enif_make_int(env, -4);
    case 4: return enif_get_long(env, a, &l) ? enif_make_long(env, l) : enif_make_int(env, -5);
    case 5: return enif_get_double(env, a, &d) ? enif_make_double(env, d * 2) : enif_make_int(env, -6);
    case 6: return enif_make_int64(env, (ErlNifSInt64)0x7fffffffffffff00LL);
    case 7: return enif_make_uint64(env, 0xfffffffffffffff0ULL);
    case 8: return enif_make_tuple3(env, a, acc, enif_make_atom(env, "three"));
    case 9: return enif_make_list_cell(env, a, enif_make_list2(env, a, a));
    case 10: /* the bytes, in place or through a temporary object */
        return enif_inspect_binary(env, a, &bin) ? enif_make_ulong(env, sum(&bin)) : enif_make_atom(env, "nobin");
    case 11: return enif_inspect_iolist_as_binary(env, a, &bin) ? enif_make_ulong(env, sum(&bin)) : enif_make_atom(env, "noio");
    case 12: p = enif_make_new_binary(env, 17, &t); memset(p, 'x', 17); return t;
    case 13: p = enif_make_new_binary(env, 300, &t); memset(p, 'y', 300); return t;
    case 14: enif_alloc_binary(100, &bin); memset(bin.data, 'z', 100); return enif_make_binary(env, &bin);
    case 15: enif_alloc_binary(90000, &bin); memset(bin.data, 'w', 90000); return enif_make_binary(env, &bin);
    case 16: return enif_inspect_binary(env, a, &bin) && bin.size > 3 ? enif_make_sub_binary(env, a, 1, bin.size - 2) : enif_make_int(env, -7);
    case 17: /* more than the free heap: a heap fragment */
        t = enif_make_list(env, 0);
        for (i = 0; i < 1500; i++) t = enif_make_list_cell(env, enif_make_int(env, i), t);
        return t;
    case 18: { ERL_NIF_TERM e[400]; for (i = 0; i < 400; i++) e[i] = a; return enif_make_tuple_from_array(env, e, 400); }
    case 19: { void *r = enif_alloc_resource(res_type, 64); memset(r, 7, 64); t = enif_make_resource(env, r); enif_release_resource(r);
        void *q; return enif_get_resource(env, t, res_type, &q) && q == r ? enif_make_tuple2(env, enif_make_atom(env, "res"), t) : enif_make_atom(env, "nores"); }
    case 20: /* a message in an environment of its own */
        { ErlNifEnv *me = enif_alloc_env(); enif_self(env, &self);
          i = enif_send(env, &self, me, enif_make_tuple2(me, enif_make_atom(me, "msg"), enif_make_copy(me, a)));
          enif_free_env(me); return enif_make_int(env, i); }
    case 21: enif_self(env, &self); return enif_make_int(env, enif_send(env, &self, NULL, enif_make_tuple2(env, enif_make_atom(env, "own"), acc)));
    case 22: k = enif_make_atom(env, "k"); v = enif_make_new_map(env); enif_make_map_put(env, v, k, a, &t); enif_make_map_put(env, t, a, acc, &v); return v;
    case 23: return enif_term_to_binary(env, a, &bin) && enif_binary_to_term(env, bin.data, bin.size, &t, 0) ? (enif_release_binary(&bin), t) : enif_make_int(env, -8);
    case 24: t = enif_make_ref(env); return enif_make_int(env, enif_is_ref(env, t));
    case 25: enif_consume_timeslice(env, 1 + op % 7); return enif_make_atom(env, "slice");
    case 26: { ErlNifEnv *me = enif_alloc_env(); t = enif_make_copy(me, a); v = enif_make_copy(env, t); enif_free_env(me); return v; }
    case 27: return enif_get_list_cell(env, a, &k, &v) ? enif_make_tuple2(env, v, k) : enif_make_int(env, -9);
    case 28: { const ERL_NIF_TERM *e; return enif_get_tuple(env, a, &i, &e) ? enif_make_list_from_array(env, e, i) : enif_make_int(env, -10); }
    case 29: return enif_make_int(env, enif_is_atom(env, a) | enif_is_binary(env, a) << 1 | enif_is_list(env, a) << 2 | enif_is_tuple(env, a) << 3
                 | enif_is_map(env, a) << 4 | enif_is_number(env, a) << 5 | enif_is_empty_list(env, a) << 6 | enif_is_pid(env, a) << 7
                 | enif_is_fun(env, a) << 8 | enif_is_identical(a, acc) << 9 | enif_is_exception(env, a) << 10
                 | enif_has_pending_exception(env, NULL) << 11);
    case 30: { char s[8]; return enif_get_atom(env, a, s, sizeof s, ERL_NIF_LATIN1) ? enif_make_string(env, s, ERL_NIF_LATIN1) : enif_make_int(env, -11); }
    case 31: return enif_make_reverse_list(env, a, &t) ? t : enif_make_int(env, -12);
    case 32: return enif_make_int(env, enif_thread_type());
    case 33: { ErlNifMonitor m; void *r = enif_alloc_resource(res_type, 64); enif_self(env, &self);
        i = enif_monitor_process(env, r, &self, &m); if (!i) i = 10 + enif_demonitor_process(env, r, &m); enif_release_resource(r); return enif_make_int(env, i); }
    case 34: return enif_make_int64(env, *(int *)enif_priv_data(env));
    default: return am_foreign;
    }
}

/* run(Ops, Arg, Acc): numbers below 40 are steps, the others end the call. */
static ERL_NIF_TERM run(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    ERL_NIF_TERM ops = argv[0], acc = argv[2], head;
    unsigned op;
    while (enif_get_list_cell(env, ops, &head, &ops)) {
        if (!enif_get_uint(env, head, &op)) return enif_make_badarg(env);
        ERL_NIF_TERM next[3] = {ops, argv[1], acc};
        switch (op) {
        case 40: return enif_raise_exception(env, enif_make_tuple2(env, am_msg, acc));
        case 41: return enif_make_badarg(env);
        case 42: return enif_schedule_nif(env, "again", 0, run, 3, next);
        case 43: return enif_schedule_nif(env, "cpu", ERL_NIF_DIRTY_JOB_CPU_BOUND, run, 3, next);
        case 44: return enif_schedule_nif(env, "io", ERL_NIF_DIRTY_JOB_IO_BOUND, run, 3, next);
        case 45: enif_raise_exception(env, enif_make_tuple2(env, acc, am_msg)); return acc; /* the exception wins */
        case 46: enif_raise_exception(env, am_msg); acc = enif_make_list_cell(env, step(env, 29, argv[1], acc), acc); break;
        case 47: return enif_make_double(env, 1.0 / (argc - 3)); /* badarg */
        default: acc = enif_make_list_cell(env, step(env, op, argv[1], acc), acc);
        }
    }
    return acc;
}

static ERL_NIF_TERM echo0(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) { return am_msg; }
static ERL_NIF_TERM echo(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) { return argv[argc - 1]; }

static int load(ErlNifEnv *env, void **priv, ERL_NIF_TERM info) {
    static int data = 4711;
    ErlNifResourceTypeInit init = {0};
    *priv = &data;
    am_msg = enif_make_atom(env, "msg");
    am_foreign = enif_make_atom(env, "foreign");
    res_type = enif_open_resource_type_x(env, "r", &init, ERL_NIF_RT_CREATE, NULL);
    return res_type == NULL;
}

static ErlNifFunc funcs[] = {{"run", 3, run}, {"dirty", 3, run, ERL_NIF_DIRTY_JOB_CPU_BOUND}, {"e0", 0, echo0}, {"e1", 1, echo},
                             {"e9", 9, echo}};
ERL_NIF_INIT(nif_call, funcs, load, NULL, NULL, NULL)
