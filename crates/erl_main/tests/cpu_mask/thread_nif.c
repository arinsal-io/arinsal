/* A thread that a bound scheduler creates, and that lives until the node halts. */
#define _GNU_SOURCE
#include <erl_nif.h>
#include <semaphore.h>
#include <sys/syscall.h>
#include <unistd.h>

static sem_t started;
static long tid;

static void *wait_for_halt(void *arg)
{
    (void)arg;
    tid = syscall(SYS_gettid);
    sem_post(&started);
    for (;;)
        pause();
}

/* start() -> the id of the new thread. */
static ERL_NIF_TERM start(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[])
{
    ErlNifTid thread;
    (void)argc;
    (void)argv;
    sem_init(&started, 0, 0);
    if (enif_thread_create("cpu_mask", &thread, wait_for_halt, NULL, NULL) != 0)
        return enif_make_badarg(env);
    while (sem_wait(&started) != 0)
        ;
    return enif_make_long(env, tid);
}

static ErlNifFunc functions[] = {{"start", 0, start, 0}};
ERL_NIF_INIT(cpu_mask_nif, functions, NULL, NULL, NULL, NULL)
