/* Test NIF for the rt_corpus differential suites: a term copied into a process-independent
 * environment (enif_alloc_env + enif_make_copy) held by a resource whose destructor counts,
 * and map reads/writes through the NIF API (enif_get_map_value, map iterators,
 * enif_make_map_put). */
#include <erl_nif.h>
#include <stdatomic.h>

typedef struct {
    ErlNifEnv *env;
    ERL_NIF_TERM term;
} Kept;

static ErlNifResourceType *kept_type;
static atomic_long destroyed_count;

static void kept_dtor(ErlNifEnv *env, void *obj) {
    Kept *kept = obj;
    (void)env;
    enif_free_env(kept->env);
    atomic_fetch_add(&destroyed_count, 1);
}

static int load(ErlNifEnv *env, void **priv, ERL_NIF_TERM info) {
    (void)priv;
    (void)info;
    kept_type = enif_open_resource_type(env, NULL, "rt_corpus_kept", kept_dtor,
                                        ERL_NIF_RT_CREATE, NULL);
    return kept_type == NULL;
}

static ERL_NIF_TERM env_keep(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc;
    Kept *kept = enif_alloc_resource(kept_type, sizeof(Kept));
    kept->env = enif_alloc_env();
    kept->term = enif_make_copy(kept->env, argv[0]);
    ERL_NIF_TERM res = enif_make_resource(env, kept);
    enif_release_resource(kept);
    return res;
}

static ERL_NIF_TERM env_get(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    Kept *kept;
    (void)argc;
    if (!enif_get_resource(env, argv[0], kept_type, (void **)&kept))
        return enif_make_badarg(env);
    return enif_make_copy(env, kept->term);
}

static ERL_NIF_TERM destroyed(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc;
    (void)argv;
    return enif_make_long(env, atomic_load(&destroyed_count));
}

static ERL_NIF_TERM map_get(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    ERL_NIF_TERM value;
    (void)argc;
    if (!enif_is_map(env, argv[0]))
        return enif_make_badarg(env);
    if (!enif_get_map_value(env, argv[0], argv[1], &value))
        return enif_make_atom(env, "error");
    return enif_make_tuple2(env, enif_make_atom(env, "ok"), value);
}

/* The pairs in iterator order, reversed into a list as enif iterates. */
static ERL_NIF_TERM map_pairs(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    ErlNifMapIterator iter;
    ERL_NIF_TERM key, value, list = enif_make_list(env, 0);
    (void)argc;
    if (!enif_map_iterator_create(env, argv[0], &iter, ERL_NIF_MAP_ITERATOR_FIRST))
        return enif_make_badarg(env);
    while (enif_map_iterator_get_pair(env, &iter, &key, &value)) {
        list = enif_make_list_cell(env, enif_make_tuple2(env, key, value), list);
        enif_map_iterator_next(env, &iter);
    }
    enif_map_iterator_destroy(env, &iter);
    return list;
}

static ERL_NIF_TERM cons_pair(ErlNifEnv *env, ErlNifMapIterator *iter, ERL_NIF_TERM list) {
    ERL_NIF_TERM key, value;
    if (!enif_map_iterator_get_pair(env, iter, &key, &value))
        return enif_make_list_cell(env, enif_make_atom(env, "none"), list);
    return enif_make_list_cell(env, enif_make_tuple2(env, key, value), list);
}

/* Every pair and both ends: from the first pair past the last one, back past the first one, to
 * the second pair; then from the last pair back. Results of the calls go into the last list. */
static ERL_NIF_TERM map_walk(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    ErlNifMapIterator iter;
    ERL_NIF_TERM nil = enif_make_list(env, 0), up = nil, down = nil, last = nil, ends = nil;
    int i, more;
    (void)argc;
#define RESULT(x) ends = enif_make_list_cell(env, enif_make_int(env, (x)), ends)
#define ENDS() RESULT(enif_map_iterator_is_head(env, &iter)); RESULT(enif_map_iterator_is_tail(env, &iter))
    RESULT(enif_map_iterator_create(env, argv[0], &iter, 3));
    if (!enif_map_iterator_create(env, argv[0], &iter, ERL_NIF_MAP_ITERATOR_FIRST))
        return enif_make_badarg(env);
    ENDS();
    do { up = cons_pair(env, &iter, up); more = enif_map_iterator_next(env, &iter); } while (more);
    ENDS();
    RESULT(enif_map_iterator_next(env, &iter));
    RESULT(enif_map_iterator_prev(env, &iter));
    do { down = cons_pair(env, &iter, down); more = enif_map_iterator_prev(env, &iter); } while (more);
    ENDS();
    RESULT(enif_map_iterator_prev(env, &iter));
    for (i = 0; i < 2; i++) {
        RESULT(enif_map_iterator_next(env, &iter));
        down = cons_pair(env, &iter, down);
    }
    enif_map_iterator_destroy(env, &iter);
    if (!enif_map_iterator_create(env, argv[0], &iter, ERL_NIF_MAP_ITERATOR_LAST))
        return enif_make_badarg(env);
    ENDS();
    do { last = cons_pair(env, &iter, last); more = enif_map_iterator_prev(env, &iter); } while (more);
    ENDS();
    enif_map_iterator_destroy(env, &iter);
    return enif_make_tuple4(env, up, down, last, ends);
}

/* The pairs of a copy of the map in an environment of its own, walked there from the last pair
 * to the first, with a guard word on each side of the iterator: the library reserves for it
 * what erl_nif.h declares. The environment is freed after the iterator is destroyed. */
static ERL_NIF_TERM map_walk_env(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    const ERL_NIF_TERM guard = (ERL_NIF_TERM)0x5a5a5a5a5a5a5a5aULL;
    struct { ERL_NIF_TERM before; ErlNifMapIterator iter; ERL_NIF_TERM after; } own;
    ErlNifEnv *other = enif_alloc_env();
    ERL_NIF_TERM map = enif_make_copy(other, argv[0]);
    ERL_NIF_TERM key, value, list = enif_make_list(env, 0);
    (void)argc;
    own.before = own.after = guard;
    if (!enif_map_iterator_create(other, map, &own.iter, ERL_NIF_MAP_ITERATOR_LAST)) {
        enif_free_env(other);
        return enif_make_badarg(env);
    }
    while (enif_map_iterator_get_pair(other, &own.iter, &key, &value)) {
        list = enif_make_list_cell(env, enif_make_tuple2(env, enif_make_copy(env, key),
                                                         enif_make_copy(env, value)), list);
        enif_map_iterator_prev(other, &own.iter);
    }
    enif_map_iterator_destroy(other, &own.iter);
    enif_free_env(other);
    return enif_make_tuple2(env, list, enif_make_atom(env, own.before == guard && own.after == guard
                                                               ? "true" : "false"));
}

static ERL_NIF_TERM map_put(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    ERL_NIF_TERM out;
    (void)argc;
    if (!enif_make_map_put(env, argv[0], argv[1], argv[2], &out))
        return enif_make_badarg(env);
    return out;
}

static ErlNifFunc funcs[] = {
    {"env_keep", 1, env_keep, 0},
    {"env_get", 1, env_get, 0},
    {"destroyed", 0, destroyed, 0},
    {"map_get", 2, map_get, 0},
    {"map_pairs", 1, map_pairs, 0},
    {"map_walk", 1, map_walk, 0},
    {"map_walk_env", 1, map_walk_env, 0},
    {"map_put", 3, map_put, 0},
};

ERL_NIF_INIT(rt_corpus_nif, funcs, load, NULL, NULL, NULL)
