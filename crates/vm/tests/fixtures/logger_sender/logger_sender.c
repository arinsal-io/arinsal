/* Emulator log events raised from inside a NIF call: erl_check_io.c (nif_select_steal) and
 * io.c (erts_port_output_async via enif_port_command). */
#include <erl_nif.h>
#include <unistd.h>

typedef struct { int rd, wr, owner; } Pipe;

static ErlNifResourceType *pipe_type;

static void destroy(ErlNifEnv *env, void *obj) {}

static void on_stop(ErlNifEnv *env, void *obj, ErlNifEvent event, int direct) {}

static int load(ErlNifEnv *env, void **priv, ERL_NIF_TERM info) {
    ErlNifResourceTypeInit init = {destroy, on_stop, NULL, 3};
    pipe_type = enif_init_resource_type(env, "logger_pipe", &init, ERL_NIF_RT_CREATE, NULL);
    return pipe_type == NULL;
}

/* Select one fd through two resources: the second steals it from the first. */
static ERL_NIF_TERM steal(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    int fds[2];
    if (pipe(fds) != 0) return enif_make_badarg(env);
    for (int i = 0; i < 2; i++) {
        Pipe *p = enif_alloc_resource(pipe_type, sizeof(Pipe));
        p->rd = fds[0];
        p->wr = fds[1];
        p->owner = i;
        enif_select(env, fds[0], ERL_NIF_SELECT_READ, p, NULL, argv[0]);
        enif_release_resource(p);
    }
    return enif_make_atom(env, "ok");
}

static ERL_NIF_TERM bad_command(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    ErlNifPort port;
    if (!enif_get_local_port(env, argv[0], &port)) return enif_make_badarg(env);
    return enif_make_int(env, enif_port_command(env, &port, NULL, argv[1]) != 0);
}

static ErlNifFunc funcs[] = {{"steal", 1, steal}, {"bad_command", 2, bad_command}};

ERL_NIF_INIT(logger_sender, funcs, load, NULL, NULL, NULL)
