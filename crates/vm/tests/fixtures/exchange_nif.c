#define _GNU_SOURCE
#include "erl_nif.h"
#include <sys/resource.h>

static ERL_NIF_TERM dirty_send(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    ErlNifPid to;
    if (!enif_get_local_pid(env, argv[0], &to)) return enif_make_badarg(env);
    enif_send(env, &to, NULL, argv[1]);
    return enif_make_atom(env, "ok");
}

/* How often the calling thread has gone to sleep in the kernel, and how often the kernel has taken its core away. */
static ERL_NIF_TERM switches(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
#ifdef RUSAGE_THREAD
    struct rusage usage;
    if (getrusage(RUSAGE_THREAD, &usage) == 0)
        return enif_make_tuple2(env, enif_make_long(env, usage.ru_nvcsw), enif_make_long(env, usage.ru_nivcsw));
#endif
    return enif_make_atom(env, "unknown");
}

static ErlNifFunc functions[] = {{"dirty_send", 2, dirty_send, ERL_NIF_DIRTY_JOB_IO_BOUND}, {"switches", 0, switches, 0}};
ERL_NIF_INIT(exchange_nif, functions, NULL, NULL, NULL, NULL)
