/* A port with a data lock whose driver thread, holding no port lock, uses the driver monitor
 * calls (io.c: "This can be called from a non scheduler thread iff a port_data_lock exists"). */
#include "erl_driver.h"
#include <unistd.h>

typedef struct {
    ErlDrvPort port;
    ErlDrvTermData port_term;
    ErlDrvTermData watched;
    ErlDrvMonitor monitor;
    ErlDrvTid tid;
    int started;
} MonitorPdlData;

static ErlDrvData monitor_pdl_start(ErlDrvPort port, char *command) {
    MonitorPdlData *data = driver_alloc(sizeof(*data));
    (void)command;
    if (data == NULL || driver_pdl_create(port) == NULL) {
        return ERL_DRV_ERROR_GENERAL;
    }
    data->port = port;
    data->port_term = driver_mk_port(port);
    data->started = 0;
    return (ErlDrvData)data;
}

static void monitor_pdl_stop(ErlDrvData drv_data) {
    MonitorPdlData *data = (MonitorPdlData *)drv_data;
    if (data->started) {
        erl_drv_thread_join(data->tid, NULL);
    }
    driver_free(data);
}

static void *monitor_pdl_thread(void *arg) {
    MonitorPdlData *data = arg;
    ErlDrvMonitor first;
    ErlDrvSInt results[6];
    /* Let the output callback return and drop the port lock. */
    usleep(100000);
    results[0] = driver_monitor_process(data->port, data->watched, &first);
    results[1] = driver_get_monitored_process(data->port, &first) == data->watched;
    results[2] = driver_demonitor_process(data->port, &first);
    results[3] = driver_get_monitored_process(data->port, &first) == driver_term_nil;
    results[4] = driver_demonitor_process(data->port, &first);
    results[5] = driver_monitor_process(data->port, data->watched, &data->monitor);
    {
        ErlDrvTermData spec[] = {
            ERL_DRV_PORT, data->port_term,
            ERL_DRV_INT, (ErlDrvTermData)results[0],
            ERL_DRV_INT, (ErlDrvTermData)results[1],
            ERL_DRV_INT, (ErlDrvTermData)results[2],
            ERL_DRV_INT, (ErlDrvTermData)results[3],
            ERL_DRV_INT, (ErlDrvTermData)results[4],
            ERL_DRV_INT, (ErlDrvTermData)results[5],
            ERL_DRV_TUPLE, 6,
            ERL_DRV_TUPLE, 2,
        };
        erl_drv_output_term(data->port_term, spec, sizeof(spec) / sizeof(spec[0]));
    }
    return NULL;
}

static void monitor_pdl_output(ErlDrvData drv_data, char *buf, ErlDrvSizeT len) {
    MonitorPdlData *data = (MonitorPdlData *)drv_data;
    (void)buf;
    (void)len;
    data->watched = driver_caller(data->port);
    data->started =
        erl_drv_thread_create("monitor_pdl", &data->tid, monitor_pdl_thread, data, NULL) == 0;
}

static void monitor_pdl_process_exit(ErlDrvData drv_data, ErlDrvMonitor *monitor) {
    MonitorPdlData *data = (MonitorPdlData *)drv_data;
    int same = driver_compare_monitors(monitor, &data->monitor) == 0;
    int watched = driver_get_monitored_process(data->port, monitor) == data->watched;
    ErlDrvTermData spec[] = {
        ERL_DRV_PORT, data->port_term,
        ERL_DRV_INT, (ErlDrvTermData)same,
        ERL_DRV_INT, (ErlDrvTermData)watched,
        ERL_DRV_TUPLE, 2,
        ERL_DRV_TUPLE, 2,
    };
    erl_drv_output_term(data->port_term, spec, sizeof(spec) / sizeof(spec[0]));
}

static ErlDrvEntry monitor_pdl_entry = {
    .start = monitor_pdl_start,
    .stop = monitor_pdl_stop,
    .output = monitor_pdl_output,
    .driver_name = "monitor_pdl_drv",
    .extended_marker = ERL_DRV_EXTENDED_MARKER,
    .major_version = ERL_DRV_EXTENDED_MAJOR_VERSION,
    .minor_version = ERL_DRV_EXTENDED_MINOR_VERSION,
    .driver_flags = ERL_DRV_FLAG_USE_PORT_LOCKING,
    .process_exit = monitor_pdl_process_exit,
};

DRIVER_INIT(monitor_pdl_drv) {
    return &monitor_pdl_entry;
}
