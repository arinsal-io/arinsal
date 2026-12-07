#define _GNU_SOURCE
#include "erl_nif.h"
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <unistd.h>

typedef struct {
    int read_fd;
    int write_fd;
} Pipe;

static ErlNifResourceType *pipe_type;
static volatile int last_stop_direct = -1;

static void destroy(ErlNifEnv *env, void *obj) {
    Pipe *pipe = obj;
    if (pipe->read_fd >= 0) close(pipe->read_fd);
    if (pipe->write_fd >= 0) close(pipe->write_fd);
}

static void on_stop(ErlNifEnv *env, void *obj, ErlNifEvent event, int direct) {
    Pipe *pipe = obj;
    int fd = (int)(long)event;
    last_stop_direct = direct;
    close(fd);
    if (pipe->read_fd == fd) pipe->read_fd = -1;
    if (pipe->write_fd == fd) pipe->write_fd = -1;
}

static int load(ErlNifEnv *env, void **priv, ERL_NIF_TERM info) {
    ErlNifResourceTypeInit opts = {destroy, on_stop, NULL, 3};
    pipe_type = enif_init_resource_type(env, "probe_pipe", &opts, ERL_NIF_RT_CREATE, NULL);
    return pipe_type == NULL;
}

static ERL_NIF_TERM make_pipe(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    int fds[2];
    if (pipe2(fds, O_CLOEXEC | O_NONBLOCK) != 0) return enif_make_badarg(env);
    Pipe *pipe = enif_alloc_resource(pipe_type, sizeof(Pipe));
    pipe->read_fd = fds[0];
    pipe->write_fd = fds[1];
    ERL_NIF_TERM term = enif_make_resource(env, pipe);
    enif_release_resource(pipe);
    return term;
}

/* A regular file: epoll rejects it, so check-io keeps it in the fallback poll set. */
static ERL_NIF_TERM open_file(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    int fd = open("/dev/null", O_RDONLY | O_CLOEXEC);
    if (fd < 0) return enif_make_badarg(env);
    Pipe *pipe = enif_alloc_resource(pipe_type, sizeof(Pipe));
    pipe->read_fd = fd;
    pipe->write_fd = -1;
    last_stop_direct = -1;
    ERL_NIF_TERM term = enif_make_resource(env, pipe);
    enif_release_resource(pipe);
    return term;
}

static ERL_NIF_TERM stop_direct(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    return enif_make_int(env, last_stop_direct);
}

static ERL_NIF_TERM select_fd(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    Pipe *pipe;
    int output, mode;
    if (!enif_get_resource(env, argv[0], pipe_type, (void **)&pipe)
        || !enif_get_int(env, argv[1], &output) || !enif_get_int(env, argv[2], &mode)) {
        return enif_make_badarg(env);
    }
    int fd = output ? pipe->write_fd : pipe->read_fd;
    return enif_make_int(env, enif_select(env, fd, mode, pipe, NULL, argv[3]));
}

static ERL_NIF_TERM select_x(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    Pipe *pipe;
    int output, mode, use_env;
    if (!enif_get_resource(env, argv[0], pipe_type, (void **)&pipe)
        || !enif_get_int(env, argv[1], &output)
        || !enif_get_int(env, argv[2], &mode)
        || !enif_get_int(env, argv[4], &use_env)) {
        return enif_make_badarg(env);
    }
    int fd = output < 0 ? output : (output ? pipe->write_fd : pipe->read_fd);
    if (use_env == 0) {
        return enif_make_int(env, enif_select_x(env, fd, mode, pipe, NULL, argv[3], NULL));
    }
    ErlNifEnv *msg_env = enif_alloc_env();
    ERL_NIF_TERM copied = enif_make_copy(msg_env, argv[3]);
    int res = enif_select_x(env, fd, mode, pipe, NULL, copied, msg_env);
    if (use_env == 2) {
        enif_clear_env(msg_env);
        (void)enif_make_list1(msg_env, enif_make_int(msg_env, 42));
    }
    enif_free_env(msg_env);
    return enif_make_int(env, res);
}

static ERL_NIF_TERM close_end(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    Pipe *pipe;
    int output;
    if (!enif_get_resource(env, argv[0], pipe_type, (void **)&pipe)
        || !enif_get_int(env, argv[1], &output)) {
        return enif_make_badarg(env);
    }
    int *fdp = output ? &pipe->write_fd : &pipe->read_fd;
    int fd = *fdp;
    *fdp = -1;
    return enif_make_int(env, fd >= 0 ? close(fd) : -1);
}

static ERL_NIF_TERM transfer(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    Pipe *pipe;
    int output;
    char byte = 'x';
    if (!enif_get_resource(env, argv[0], pipe_type, (void **)&pipe)
        || !enif_get_int(env, argv[1], &output)) {
        return enif_make_badarg(env);
    }
    int result = output ? write(pipe->write_fd, &byte, 1) : read(pipe->read_fd, &byte, 1);
    return enif_make_int(env, result < 0 ? -errno : result);
}

static ERL_NIF_TERM pollsets(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    Pipe *pipe;
    if (!enif_get_resource(env, argv[0], pipe_type, (void **)&pipe)) return enif_make_badarg(env);
    DIR *dir = opendir("/proc/self/fdinfo");
    if (!dir) return enif_make_badarg(env);
    int count = 0;
    struct dirent *entry;
    while ((entry = readdir(dir))) {
        if (entry->d_name[0] < '0' || entry->d_name[0] > '9') continue;
        int info = openat(dirfd(dir), entry->d_name, O_RDONLY | O_CLOEXEC);
        if (info < 0) continue;
        FILE *file = fdopen(info, "r");
        if (!file) { close(info); continue; }
        char line[256];
        while (fgets(line, sizeof(line), file)) {
            int fd;
            if (sscanf(line, "tfd: %d", &fd) == 1 && fd == pipe->read_fd) ++count;
        }
        fclose(file);
    }
    closedir(dir);
    return enif_make_int(env, count);
}

static ErlNifFunc funcs[] = {
    {"make_pipe", 0, make_pipe},
    {"open_file", 0, open_file},
    {"stop_direct", 0, stop_direct},
    {"select_fd", 4, select_fd},
    {"select_x", 5, select_x},
    {"close_end", 2, close_end},
    {"transfer", 2, transfer},
    {"pollsets", 1, pollsets}
};

ERL_NIF_INIT(nif_select_probe, funcs, load, NULL, NULL, NULL)
