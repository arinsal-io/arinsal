#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <erl_nif.h>

/* The number of the version that loaded the library is the private data of its instance. */
static ERL_NIF_TERM answer(ErlNifEnv *env, ERL_NIF_TERM arg) {
    int *version = enif_priv_data(env);
    return enif_make_tuple3(env, enif_make_int(env, version ? *version : -1),
                            enif_make_atom(env, "nif"), arg);
}

static ERL_NIF_TERM fn(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc;
    return answer(env, argv[0]);
}

static ERL_NIF_TERM dirty(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc;
    usleep(200);
    return answer(env, argv[0]);
}

/* load_nif(Path, {Version, ok | refuse}) */
static int load(ErlNifEnv *env, void **priv, ERL_NIF_TERM info) {
    const ERL_NIF_TERM *elements;
    char how[8];
    int arity, version;
    if (!enif_get_tuple(env, info, &arity, &elements) || arity != 2
        || !enif_get_int(env, elements[0], &version)
        || !enif_get_atom(env, elements[1], how, sizeof how, ERL_NIF_LATIN1))
        return -1;
    if (strcmp(how, "ok") != 0)
        return 1;
    *priv = malloc(sizeof(int));
    *(int *)*priv = version;
    return 0;
}

/* One that refuses has already taken the data of the old instance, which gets it back. */
static int upgrade(ErlNifEnv *env, void **priv, void **old, ERL_NIF_TERM info) {
    int result = load(env, priv, info);
    if (result != 0)
        *old = NULL;
    return result;
}

static void unload(ErlNifEnv *env, void *priv) {
    (void)env;
    free(priv);
}

static ErlNifFunc functions[] = {
    {"fn", 1, fn, 0},
    {"qfn", 1, fn, 0},
    {"dirty", 1, dirty, ERL_NIF_DIRTY_JOB_IO_BOUND},
};

ERL_NIF_INIT(code_model_target, functions, load, NULL, upgrade, unload)
