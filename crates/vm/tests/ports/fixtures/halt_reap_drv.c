#include "erl_driver.h"
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

typedef struct {
    ErlDrvPort port;
    char name;
} ReapPort;

static int drain_pipe[2];

static int reap_init(void) {
    return pipe(drain_pipe);
}

static ErlDrvData reap_start(ErlDrvPort port, char *command) {
    ReapPort *state = driver_alloc(sizeof(*state));
    if (!state)
        return ERL_DRV_ERROR_GENERAL;
    state->port = port;
    state->name = command[strlen(command) - 1];
    if (state->name == 'C' && driver_enq(port, "x", 1) != 0)
        abort();
    return (ErlDrvData)state;
}

static void reap_output(ErlDrvData data, char *buf, ErlDrvSizeT len) {
    ReapPort *state = (ReapPort *)data;
    (void)buf;
    (void)len;
    if (state->name == 'F') {
        /* The port stops inside driver_failure_atom (reap_stop frees `state`). */
        driver_failure_atom(state->port, "shutdown");
        return;
    }
    if (state->name == 'P') {
        ReapPort *child = driver_alloc(sizeof(*child));
        if (!child)
            abort();
        child->name = 'X';
        child->port = driver_create_port(state->port, driver_caller(state->port),
                                         "halt_reap_drv", (ErlDrvData)child);
        if (child->port == (ErlDrvPort)(intptr_t)-1 ||
            driver_output(child->port, "created", 7) != 0)
            abort();
    }
}

static void reap_flush(ErlDrvData data) {
    ReapPort *state = (ReapPort *)data;
    ErlDrvEvent event = (ErlDrvEvent)(intptr_t)drain_pipe[0];
    if (driver_select(state->port, event, ERL_DRV_READ, 1) != 0)
        abort();
}

static void reap_ready_input(ErlDrvData data, ErlDrvEvent event) {
    ReapPort *state = (ReapPort *)data;
    char byte;
    if (read(drain_pipe[0], &byte, 1) != 1 ||
        driver_select(state->port, event, ERL_DRV_READ, 0) != 0)
        abort();
    driver_deq(state->port, 1);
}

static void reap_stop(ErlDrvData data) {
    ReapPort *state = (ReapPort *)data;
    FILE *log = fopen("stopped", "a");
    if (!log || fputc(state->name, log) == EOF || fclose(log) != 0)
        abort();
    if (state->name == 'N' && write(drain_pipe[1], "x", 1) != 1)
        abort();
    driver_free(state);
}

static ErlDrvEntry entry = {
    .init = reap_init,
    .start = reap_start,
    .stop = reap_stop,
    .output = reap_output,
    .ready_input = reap_ready_input,
    .driver_name = "halt_reap_drv",
    .flush = reap_flush,
    .extended_marker = ERL_DRV_EXTENDED_MARKER,
    .major_version = ERL_DRV_EXTENDED_MAJOR_VERSION,
    .minor_version = ERL_DRV_EXTENDED_MINOR_VERSION,
    .driver_flags = ERL_DRV_FLAG_USE_PORT_LOCKING,
};

DRIVER_INIT(halt_reap_drv) {
    return &entry;
}
