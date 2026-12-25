/*
 * Input events against the calls that cancel them: a port that selects on eight pipes and writes
 * to them itself. A control runs in the calling process while the port is idle, so the event of a
 * write in it is scheduled during the callback, and the callback can cancel it.
 *   'A' W  write to every pipe, wait W us, deselect all, read them: no callback may follow
 *   'R' W  the same without reading, then select again: every byte comes by a callback
 *   'E'    select all
 *   'S' W  write to every pipe, wait W us
 *   'X' W  write to every pipe, wait W us, and end the port
 *   'Q'    <<Written:32, Read by callbacks:32, Read by controls:32, Stray:32>>
 * Stray counts ready_input callbacks of a pipe that is not selected.
 */
#include <fcntl.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include "erl_driver.h"

#define PIPES 8

typedef struct {
    ErlDrvPort port;
    int in[PIPES], out[PIPES], selected[PIPES];
    unsigned written, by_callback, by_control, stray;
} SlotDrv;

static void wait_us(unsigned us)
{
    struct timespec from, now;
    clock_gettime(CLOCK_MONOTONIC, &from);
    do {
        clock_gettime(CLOCK_MONOTONIC, &now);
    } while ((now.tv_sec - from.tv_sec) * 1000000L + (now.tv_nsec - from.tv_nsec) / 1000 < us);
}

static void select_all(SlotDrv *d, int on)
{
    int i;
    for (i = 0; i < PIPES; i++) {
        driver_select(d->port, (ErlDrvEvent)(long)d->in[i],
                      on ? ERL_DRV_READ | ERL_DRV_USE : ERL_DRV_READ, on);
        d->selected[i] = on;
    }
}

static unsigned read_pipe(int fd)
{
    char buf[256];
    ssize_t n = read(fd, buf, sizeof(buf));
    return n > 0 ? (unsigned)n : 0;
}

static void write_all(SlotDrv *d, unsigned us)
{
    int i;
    for (i = 0; i < PIPES; i++)
        d->written += write(d->out[i], "x", 1) == 1;
    wait_us(us);
}

static ErlDrvData slot_start(ErlDrvPort port, char *command)
{
    SlotDrv *d = driver_alloc(sizeof(SlotDrv));
    int i;
    (void)command;
    memset(d, 0, sizeof(*d));
    d->port = port;
    for (i = 0; i < PIPES; i++) {
        int fds[2];
        if (pipe(fds) != 0)
            return ERL_DRV_ERROR_ERRNO;
        fcntl(fds[0], F_SETFL, O_NONBLOCK);
        fcntl(fds[1], F_SETFL, O_NONBLOCK);
        d->in[i] = fds[0];
        d->out[i] = fds[1];
    }
    set_port_control_flags(port, PORT_CONTROL_FLAG_BINARY);
    select_all(d, 1);
    return (ErlDrvData)d;
}

static void slot_stop(ErlDrvData drv_data)
{
    SlotDrv *d = (SlotDrv *)drv_data;
    int i;
    for (i = 0; i < PIPES; i++) {
        close(d->out[i]);
        driver_select(d->port, (ErlDrvEvent)(long)d->in[i], ERL_DRV_READ | ERL_DRV_USE, 0);
    }
    driver_free(d);
}

static void slot_stop_select(ErlDrvEvent event, void *reserved)
{
    (void)reserved;
    close((int)(long)event);
}

static void slot_ready_input(ErlDrvData drv_data, ErlDrvEvent event)
{
    SlotDrv *d = (SlotDrv *)drv_data;
    int i;
    for (i = 0; i < PIPES; i++)
        if (d->in[i] == (int)(long)event && d->selected[i]) {
            d->by_callback += read_pipe(d->in[i]);
            return;
        }
    d->stray++;
}

static void slot_output(ErlDrvData drv_data, char *buf, ErlDrvSizeT len)
{
    (void)drv_data;
    (void)buf;
    (void)len;
}

static void put32(unsigned char *to, unsigned n)
{
    to[0] = n >> 24, to[1] = n >> 16, to[2] = n >> 8, to[3] = n;
}

static ErlDrvSSizeT slot_control(ErlDrvData drv_data, unsigned int command, char *buf,
                                 ErlDrvSizeT len, char **rbuf, ErlDrvSizeT rlen)
{
    SlotDrv *d = (SlotDrv *)drv_data;
    unsigned us = len == 2 ? (unsigned char)buf[0] << 8 | (unsigned char)buf[1] : 0;
    int i;
    ErlDrvBinary *answer;
    (void)rlen;
    *rbuf = NULL;
    switch (command) {
    case 'A':
        write_all(d, us);
        select_all(d, 0);
        for (i = 0; i < PIPES; i++)
            d->by_control += read_pipe(d->in[i]);
        return 0;
    case 'R':
        write_all(d, us);
        select_all(d, 0);
        select_all(d, 1);
        return 0;
    case 'E':
        select_all(d, 1);
        return 0;
    case 'S':
        write_all(d, us);
        return 0;
    case 'X':
        write_all(d, us);
        driver_exit(d->port, 0);
        return 0;
    default:
        answer = driver_alloc_binary(16);
        put32((unsigned char *)answer->orig_bytes, d->written);
        put32((unsigned char *)answer->orig_bytes + 4, d->by_callback);
        put32((unsigned char *)answer->orig_bytes + 8, d->by_control);
        put32((unsigned char *)answer->orig_bytes + 12, d->stray);
        *rbuf = (char *)answer;
        return 16;
    }
}

static ErlDrvEntry slot_drv_entry = {
    NULL, slot_start, slot_stop, slot_output, slot_ready_input, NULL, "slot_drv", NULL, NULL,
    slot_control, NULL, NULL, NULL, NULL, NULL, NULL,
    ERL_DRV_EXTENDED_MARKER, ERL_DRV_EXTENDED_MAJOR_VERSION, ERL_DRV_EXTENDED_MINOR_VERSION,
    ERL_DRV_FLAG_USE_PORT_LOCKING, NULL, NULL, slot_stop_select, NULL
};

DRIVER_INIT(slot_drv)
{
    return &slot_drv_entry;
}
