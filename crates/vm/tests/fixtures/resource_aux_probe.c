#include <erl_nif.h>

typedef struct Resource {
    ErlNifPid receiver;
    ErlNifMonitor monitor;
    struct Resource *peer;
    int mode;
} Resource;

static ErlNifResourceType *type;

static void down(ErlNifEnv *env, void *obj, ErlNifPid *pid, ErlNifMonitor *mon)
{
    Resource *resource = obj;
    ErlNifEnv *message = enif_alloc_env();
    enif_send(env, &resource->receiver, message, enif_make_atom(message, "unexpected_down"));
    enif_free_env(message);
}

static void destroy(ErlNifEnv *env, void *obj)
{
    Resource *resource = obj;
    ErlNifPid self;
    int result = resource->peer ? enif_demonitor_process(env, resource->peer, &resource->peer->monitor) : 0;
    ErlNifEnv *message = enif_alloc_env();
    ERL_NIF_TERM fields[] = {
        enif_make_atom(message, "resource_destroyed"),
        enif_make_int(message, resource->mode),
        enif_make_int(message, enif_thread_type()),
        enif_make_int(message, enif_self(env, &self) != NULL),
        enif_make_int(message, result)
    };
    enif_send(env, &resource->receiver, message, enif_make_tuple_from_array(message, fields, 5));
    enif_free_env(message);
    if (resource->peer)
        enif_release_resource(resource->peer);
}

static int load(ErlNifEnv *env, void **priv, ERL_NIF_TERM info)
{
    ErlNifResourceTypeInit init = {.dtor = destroy, .down = down, .members = 3};
    type = enif_init_resource_type(env, "deferred_resource", &init, ERL_NIF_RT_CREATE, NULL);
    return type ? 0 : -1;
}

static void *release_thread(void *ptr)
{
    enif_release_resource(ptr);
    return NULL;
}

static ERL_NIF_TERM release(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[], int mode)
{
    ErlNifPid target;
    ErlNifPid receiver;
    if (!enif_get_local_pid(env, argv[0], &target) || !enif_self(env, &receiver))
        return enif_make_badarg(env);

    Resource *peer = enif_alloc_resource(type, sizeof(*peer));
    peer->receiver = receiver;
    peer->mode = mode + 10;
    peer->peer = NULL;
    Resource *resource = enif_alloc_resource(type, sizeof(*resource));
    resource->receiver = receiver;
    resource->mode = mode;
    resource->peer = peer;
    if (enif_monitor_process(env, peer, &target, &peer->monitor)) {
        resource->peer = NULL;
        enif_release_resource(peer);
        enif_release_resource(resource);
        return enif_make_badarg(env);
    }

    if (mode == 3) {
        ErlNifTid tid;
        if (enif_thread_create("resource_release", &tid, release_thread, resource, NULL)) {
            enif_release_resource(resource);
            return enif_make_badarg(env);
        }
        enif_thread_join(tid, NULL);
    } else {
        enif_release_resource(resource);
    }
    return enif_make_atom(env, "ok");
}

static ERL_NIF_TERM normal(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[])
{
    return release(env, argc, argv, 1);
}

static ERL_NIF_TERM dirty(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[])
{
    return release(env, argc, argv, 2);
}

static ERL_NIF_TERM unmanaged(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[])
{
    return release(env, argc, argv, 3);
}

static ErlNifFunc functions[] = {
    {"normal", 1, normal, 0},
    {"dirty", 1, dirty, ERL_NIF_DIRTY_JOB_CPU_BOUND},
    {"unmanaged", 1, unmanaged, 0}
};

ERL_NIF_INIT(resource_aux_probe, functions, load, NULL, NULL, NULL)
