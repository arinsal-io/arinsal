/* erl_drv_output_term specifications that leave driver_deliver_term's fixed-size parts (io.c):
 * more ERL_DRV_EXT2TERM operands than ERTS_B2T_STATES_DEF_STATES_SZ, a build stack deeper than
 * DEF_ESTACK_SIZE, flatmaps and hashmaps, and a duplicate map key (ERTS_DDT_FAIL). After each
 * term the driver sends {Port, res, Result} with erl_drv_output_term's return value. */
#include "erl_driver.h"
#include <stdint.h>
#include <string.h>

typedef struct {
    ErlDrvPort port;
    ErlDrvTermData port_term;
} DeliverTermData;

static ErlDrvData deliver_term_start(ErlDrvPort port, char *command) {
    DeliverTermData *data = driver_alloc(sizeof(*data));
    (void)command;
    if (data == NULL) {
        return ERL_DRV_ERROR_GENERAL;
    }
    data->port = port;
    data->port_term = driver_mk_port(port);
    return (ErlDrvData)data;
}

static void deliver_term_stop(ErlDrvData drv_data) {
    driver_free(drv_data);
}

static void report(DeliverTermData *data, int res) {
    ErlDrvTermData spec[] = {
        ERL_DRV_PORT, data->port_term,
        ERL_DRV_ATOM, driver_mk_atom("res"),
        ERL_DRV_INT, (ErlDrvTermData)res,
        ERL_DRV_TUPLE, 3,
    };
    erl_drv_output_term(data->port_term, spec, sizeof(spec) / sizeof(spec[0]));
}

#define EXT_COUNT 12
#define DEEP 40
#define HASH_KEYS 40

/* {Port, ext, [T1..T12], {1..40}}: twelve EXT2TERM states and a 40-deep build stack. */
static int ext_and_deep(DeliverTermData *data, char *ext, ErlDrvSizeT len) {
    ErlDrvTermData spec[2 + 2 + 3 * EXT_COUNT + 3 + 2 * DEEP + 2 + 2];
    int i = 0, j;
    spec[i++] = ERL_DRV_PORT;
    spec[i++] = data->port_term;
    spec[i++] = ERL_DRV_ATOM;
    spec[i++] = driver_mk_atom("ext");
    for (j = 0; j < EXT_COUNT; j++) {
        spec[i++] = ERL_DRV_EXT2TERM;
        spec[i++] = (ErlDrvTermData)ext;
        spec[i++] = (ErlDrvTermData)len;
    }
    spec[i++] = ERL_DRV_NIL;
    spec[i++] = ERL_DRV_LIST;
    spec[i++] = EXT_COUNT + 1;
    for (j = 1; j <= DEEP; j++) {
        spec[i++] = ERL_DRV_INT;
        spec[i++] = (ErlDrvTermData)j;
    }
    spec[i++] = ERL_DRV_TUPLE;
    spec[i++] = DEEP;
    spec[i++] = ERL_DRV_TUPLE;
    spec[i++] = 4;
    return erl_drv_output_term(data->port_term, spec, i);
}

/* {Port, flat, #{30 => c, 10 => a, 20 => b}} from unsorted keys, or with 30 twice (`dup`).
 * Integer keys: atom keys sort by atom index (erts_cmp_flatmap_keys), which depends on boot. */
static int flatmap(DeliverTermData *data, int dup) {
    ErlDrvTermData spec[] = {
        ERL_DRV_PORT, data->port_term,
        ERL_DRV_ATOM, driver_mk_atom(dup ? "dup" : "flat"),
        ERL_DRV_INT, 30, ERL_DRV_ATOM, driver_mk_atom("c"),
        ERL_DRV_INT, 10, ERL_DRV_ATOM, driver_mk_atom("a"),
        ERL_DRV_INT, dup ? 30 : 20, ERL_DRV_ATOM, driver_mk_atom("b"),
        ERL_DRV_MAP, 3,
        ERL_DRV_TUPLE, 3,
    };
    return erl_drv_output_term(data->port_term, spec, sizeof(spec) / sizeof(spec[0]));
}

/* {Port, hash, #{K => -K}} for K in 1..40, keys in descending order. */
static int hashmap(DeliverTermData *data, int dup) {
    ErlDrvTermData spec[2 + 2 + 4 * HASH_KEYS + 2 + 2];
    int i = 0, k;
    spec[i++] = ERL_DRV_PORT;
    spec[i++] = data->port_term;
    spec[i++] = ERL_DRV_ATOM;
    spec[i++] = driver_mk_atom("hash");
    for (k = HASH_KEYS; k >= 1; k--) {
        spec[i++] = ERL_DRV_INT;
        spec[i++] = (ErlDrvTermData)(dup && k == 1 ? 2 : k);
        spec[i++] = ERL_DRV_INT;
        spec[i++] = (ErlDrvTermData)(ErlDrvSInt)-k;
    }
    spec[i++] = ERL_DRV_MAP;
    spec[i++] = HASH_KEYS;
    spec[i++] = ERL_DRV_TUPLE;
    spec[i++] = 3;
    return erl_drv_output_term(data->port_term, spec, i);
}

static int scalars(DeliverTermData *data) {
    ErlDrvSInt64 min = INT64_MIN;
    ErlDrvUInt64 max = UINT64_MAX;
    double f = -7.25;
    ErlDrvTermData spec[] = {
        ERL_DRV_PORT, data->port_term,
        ERL_DRV_ATOM, driver_mk_atom("scalars"),
        ERL_DRV_INT64, (ErlDrvTermData)&min,
        ERL_DRV_UINT64, (ErlDrvTermData)&max,
        ERL_DRV_FLOAT, (ErlDrvTermData)&f,
        ERL_DRV_PID, driver_connected(data->port),
        ERL_DRV_TUPLE, 0,
        ERL_DRV_MAP, 0,
        ERL_DRV_STRING, (ErlDrvTermData)"cd", 2,
        ERL_DRV_STRING_CONS, (ErlDrvTermData)"ab", 2,
        ERL_DRV_TUPLE, 7,
        ERL_DRV_TUPLE, 3,
    };
    return erl_drv_output_term(data->port_term, spec, sizeof(spec) / sizeof(spec[0]));
}

static ErlDrvSSizeT deliver_term_control(ErlDrvData drv_data, unsigned command,
                                        char *buf, ErlDrvSizeT len, char **rbuf, ErlDrvSizeT rlen) {
    DeliverTermData *data = (DeliverTermData *)drv_data;
    char *result = *rbuf;
    int as_binary = command >= 2;
    set_port_control_flags(data->port, as_binary ? PORT_CONTROL_FLAG_BINARY : 0);
    if (command == 5) {
        *rbuf = NULL;
        return 0;
    }
    if (command == 6) {
        return -1;
    }
    if (command == 3 || command == 4) {
        ErlDrvBinary *binary = driver_alloc_binary(len);
        if (binary == NULL) {
            return -1;
        }
        result = binary->orig_bytes;
        *rbuf = (char *)binary;
    } else if (command == 1) {
        result = driver_alloc(len);
        if (result == NULL) {
            return -1;
        }
        *rbuf = result;
    } else if (len > rlen) {
        return -1;
    }
    memcpy(result, buf, len);
    return len;
}

static void deliver_term_output(ErlDrvData drv_data, char *buf, ErlDrvSizeT len) {
    DeliverTermData *data = (DeliverTermData *)drv_data;
    if (len == 0) {
        return;
    }
    switch (buf[0]) {
    case 'e':
        report(data, ext_and_deep(data, buf + 1, len - 1));
        break;
    case 'f':
        report(data, flatmap(data, 0));
        break;
    case 'd':
        report(data, flatmap(data, 1));
        break;
    case 'h':
        report(data, hashmap(data, 0));
        break;
    case 'j':
        report(data, hashmap(data, 1));
        break;
    case 's':
        report(data, scalars(data));
        break;
    }
}

static ErlDrvEntry deliver_term_entry = {
    .start = deliver_term_start,
    .stop = deliver_term_stop,
    .output = deliver_term_output,
    .control = deliver_term_control,
    .driver_name = "deliver_term_drv",
    .extended_marker = ERL_DRV_EXTENDED_MARKER,
    .major_version = ERL_DRV_EXTENDED_MAJOR_VERSION,
    .minor_version = ERL_DRV_EXTENDED_MINOR_VERSION,
};

DRIVER_INIT(deliver_term_drv) {
    return &deliver_term_entry;
}
