/* Differential test driver for erts_port_output (outputv and flat output).
 * Built as `outputv_drv` with -DOUTPUTV_MODE, and as `output_flat_drv` without it. */
#include <erl_driver.h>
#include <stdio.h>
#include <string.h>

#ifndef DRV_NAME
#ifdef OUTPUTV_MODE
#define DRV_NAME "outputv_drv"
#else
#define DRV_NAME "output_flat_drv"
#endif
#endif

typedef struct {
    ErlDrvPort port;
    int retain_mode;
} State;

static ErlDrvData drv_start(ErlDrvPort port, char *command) {
    (void)command;
    State *st = driver_alloc(sizeof(State));
    st->port = port;
    st->retain_mode = 0;
    return (ErlDrvData)st;
}

static void drv_stop(ErlDrvData data) {
    driver_free(data);
}

#ifdef OUTPUTV_MODE
static void drv_outputv(ErlDrvData data, ErlIOVec *ev) {
    State *st = (State *)data;
    if (st->retain_mode) {
        int enq_rc = driver_enqv(st->port, ev, 0);
        int all_refc_ok = 1;
        for (int i = 1; i < ev->vsize; i++) {
            if (ev->iov[i].iov_len > 0 && ev->binv[i] != NULL) {
                if (driver_binary_get_refc(ev->binv[i]) < 2) {
                    all_refc_ok = 0;
                }
            }
        }
        char msg[128];
        int n = snprintf(msg, sizeof(msg), "enqv=%d sizeq=%lu refc_ok=%d",
                         enq_rc, (unsigned long)driver_sizeq(st->port), all_refc_ok);
        driver_output(st->port, msg, n);
        return;
    }

    char meta[1024];
    int n = snprintf(meta, sizeof(meta), "vsize=%d size=%lu",
                     ev->vsize, (unsigned long)ev->size);
    for (int i = 0; i < ev->vsize && n < (int)sizeof(meta) - 64; i++) {
        int group = -1;
        if (ev->binv[i] != NULL) {
            group = i;
            for (int j = 0; j < i; j++) {
                if (ev->binv[j] == ev->binv[i]) {
                    group = j;
                    break;
                }
            }
        }
        if (ev->binv[i] != NULL) {
            n += snprintf(meta + n, sizeof(meta) - n, " %lu:b%d:%ld",
                          (unsigned long)ev->iov[i].iov_len, group,
                          (long)ev->binv[i]->orig_size);
        } else {
            n += snprintf(meta + n, sizeof(meta) - n, " %lu:-",
                          (unsigned long)ev->iov[i].iov_len);
        }
    }
    driver_output(st->port, meta, n);

    char *flat = ev->size > 0 ? driver_alloc(ev->size) : NULL;
    ErlDrvSizeT pos = 0;
    for (int i = 0; i < ev->vsize; i++) {
        if (ev->iov[i].iov_len > 0) {
            memcpy(flat + pos, ev->iov[i].iov_base, ev->iov[i].iov_len);
            pos += ev->iov[i].iov_len;
        }
    }
    driver_output(st->port, flat ? flat : "", pos);
    if (flat) {
        driver_free(flat);
    }
}
#else
static void drv_output(ErlDrvData data, char *buf, ErlDrvSizeT len) {
    State *st = (State *)data;
    driver_output(st->port, buf, len);
}
#endif

static ErlDrvSSizeT drv_control(ErlDrvData data, unsigned int cmd, char *buf,
                                ErlDrvSizeT len, char **rbuf, ErlDrvSizeT rlen) {
    (void)buf;
    (void)len;
    State *st = (State *)data;
    switch (cmd) {
    case 1:
        set_port_control_flags(st->port, 0);
        st->retain_mode = 1;
        return snprintf(*rbuf, rlen, "retain");
    case 2:
        set_port_control_flags(st->port, 0);
        st->retain_mode = 0;
        return snprintf(*rbuf, rlen, "inspect");
    case 3: {
        ErlDrvSizeT qsz = driver_sizeq(st->port);
        set_port_control_flags(st->port, PORT_CONTROL_FLAG_BINARY);
        ErlDrvBinary *out = driver_alloc_binary(qsz);
        if (!out)
            return -1;
        if (qsz > 0) {
            ErlIOVec qev;
            driver_peekqv(st->port, &qev);
            ErlDrvSizeT copied = driver_vec_to_buf(&qev, out->orig_bytes, qsz);
            driver_deq(st->port, qsz);
            if (copied != qsz) {
                driver_free_binary(out);
                return -1;
            }
        }
        *rbuf = (char *)out;
        return (ErlDrvSSizeT)qsz;
    }
    case 4:
        set_port_control_flags(st->port, 0);
        set_busy_port(st->port, 1);
        return snprintf(*rbuf, rlen, "busy");
    case 5:
        set_port_control_flags(st->port, 0);
        set_busy_port(st->port, 0);
        return snprintf(*rbuf, rlen, "unbusy");
    case 6:
        set_port_control_flags(st->port, 0);
        return snprintf(*rbuf, rlen, "%lu", (unsigned long)driver_sizeq(st->port));
    default:
        return -1;
    }
}

static ErlDrvEntry drv_entry = {
    NULL,
    drv_start,
    drv_stop,
#ifdef OUTPUTV_MODE
    NULL,
#else
    drv_output,
#endif
    NULL,
    NULL,
    DRV_NAME,
    NULL,
    NULL,
    drv_control,
    NULL,
#ifdef OUTPUTV_MODE
    drv_outputv,
#else
    NULL,
#endif
    NULL,
    NULL,
    NULL,
    NULL,
    ERL_DRV_EXTENDED_MARKER,
    ERL_DRV_EXTENDED_MAJOR_VERSION,
    ERL_DRV_EXTENDED_MINOR_VERSION,
    ERL_DRV_FLAG_USE_PORT_LOCKING,
    NULL,
    NULL,
    NULL,
    NULL,
};

DRIVER_INIT(outputv_drv) { return &drv_entry; }
