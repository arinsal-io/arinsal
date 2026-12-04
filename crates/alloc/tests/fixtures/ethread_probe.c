/* Exercise the libethread built into the installed OTP release. */
#include <assert.h>
#include <errno.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>

#include "ethread.h"

static ethr_mutex plain;
static ethr_rwmutex lock;
static atomic_int readers_entered, release_readers, writer_entered;

static void *contend(void *unused)
{
    ethr_ts_event *first;
    ethr_ts_event *second;
    ethr_ts_event *peek;
    (void)unused;
    assert(ethr_rwmutex_set_reader_group(2) == 0);
    assert(ethr_set_main_thr_status(1, 5) == 0);
    first = ethr_get_ts_event();
    second = ethr_get_ts_event();
    peek = ethr_peek_ts_event();
    printf("event %d %d %d %d %d\n", first != second, first == peek,
           second->rgix, second->mtix, !!(second->iflgs & ETHR_TS_EV_TMP));
    ethr_unpeek_ts_event(peek);
    ethr_leave_ts_event(second);
    ethr_leave_ts_event(first);
    printf("busy %d %d %d\n", ethr_mutex_trylock(&plain) == EBUSY,
           ethr_rwmutex_tryrlock(&lock) == EBUSY,
           ethr_rwmutex_tryrwlock(&lock) == EBUSY);
    return NULL;
}

static void *queue_reader(void *index)
{
    assert(ethr_rwmutex_set_reader_group(2) == 0);
    assert(ethr_set_main_thr_status(1, *(int *)index) == 0);
    ethr_rwmutex_rlock(&lock);
    atomic_fetch_add(&readers_entered, 1);
    while (!atomic_load(&release_readers))
        sched_yield();
    ethr_rwmutex_runlock(&lock);
    return NULL;
}

static void *queue_writer(void *unused)
{
    (void)unused;
    ethr_rwmutex_rwlock(&lock);
    atomic_store(&writer_entered, 1);
    ethr_rwmutex_rwunlock(&lock);
    return NULL;
}

static void queue_trace(void)
{
    int indices[] = {5, 7};
    int waiting, group, last;
    ethr_tid readers[2], writer;
    atomic_store(&readers_entered, 0);
    atomic_store(&release_readers, 0);
    atomic_store(&writer_entered, 0);
    ethr_rwmutex_rwlock(&lock);
    for (int i = 0; i < 2; i++)
        assert(ethr_thr_create(&readers[i], queue_reader, &indices[i], NULL) == 0);
    do {
        assert(pthread_mutex_lock(&lock.mtxb.qlck) == 0);
        switch (lock.type) {
        case ETHR_RWMUTEX_TYPE_NORMAL:
            waiting = lock.tdata.rs;
            break;
        case ETHR_RWMUTEX_TYPE_FREQUENT_READ:
            waiting = lock.tdata.ra[2].data.waiting_readers;
            break;
        default:
            waiting = lock.tdata.ra[5].data.waiting_readers + lock.tdata.ra[7].data.waiting_readers;
            break;
        }
        assert(pthread_mutex_unlock(&lock.mtxb.qlck) == 0);
        if (waiting != 2)
            sched_yield();
    } while (waiting != 2);
    assert(ethr_thr_create(&writer, queue_writer, NULL, NULL) == 0);
    while (!(ethr_atomic32_read(&lock.mtxb.flgs) & ETHR_RWMTX_W_WAIT_FLG__))
        sched_yield();
    ethr_rwmutex_rwunlock(&lock);
    while (atomic_load(&readers_entered) != 2)
        sched_yield();
    switch (lock.type) {
    case ETHR_RWMUTEX_TYPE_NORMAL:
        group = ethr_atomic32_read(&lock.mtxb.flgs) & ETHR_RWMTX_RS_MASK__;
        last = 0;
        break;
    case ETHR_RWMUTEX_TYPE_FREQUENT_READ:
        group = ethr_atomic32_read(&lock.tdata.ra[2].data.readers);
        last = ethr_atomic32_read(&lock.tdata.ra[0].data.readers);
        break;
    default:
        group = ethr_atomic32_read(&lock.tdata.ra[5].data.readers);
        last = ethr_atomic32_read(&lock.tdata.ra[7].data.readers);
        break;
    }
    printf("queued %d %d %d %d ", group, last, ethr_rwmutex_tryrlock(&lock) == EBUSY,
           atomic_load(&writer_entered));
    atomic_store(&release_readers, 1);
    for (int i = 0; i < 2; i++)
        assert(ethr_thr_join(readers[i], NULL) == 0);
    assert(ethr_thr_join(writer, NULL) == 0);
    printf("%d\n", atomic_load(&writer_entered));
}

int main(int argc, char **argv)
{
    ethr_late_init_data config = ETHR_LATE_INIT_DATA_DEFAULT_INITER;
    int kind;
    assert(argc == 3);
    config.reader_groups = atoi(argv[1]);
    config.main_threads = atoi(argv[2]);
    assert(ethr_init(NULL) == 0);
    assert(ethr_late_init(&config) == 0);
    assert(ethr_mutex_init(&plain) == 0);
    printf("layout %zu %zu %zu\n", sizeof(ethr_mutex), sizeof(ethr_rwmutex), sizeof(ethr_ts_event));
    for (kind = ETHR_RWMUTEX_TYPE_NORMAL; kind <= ETHR_RWMUTEX_TYPE_EXTREMELY_FREQUENT_READ; ++kind) {
        ethr_rwmutex_opt options = ETHR_RWMUTEX_OPT_DEFAULT_INITER;
        int read, blocked, write;
        options.type = kind;
        assert(ethr_rwmutex_init_opt(&lock, &options) == 0);
        read = ethr_rwmutex_tryrlock(&lock);
        blocked = ethr_rwmutex_tryrwlock(&lock);
        ethr_rwmutex_runlock(&lock);
        write = ethr_rwmutex_tryrwlock(&lock);
        printf("rw %d %zu %d %d %d\n", lock.type, ethr_rwmutex_size(&lock),
               read == 0, blocked == EBUSY, write == 0);
        if (kind == ETHR_RWMUTEX_TYPE_EXTREMELY_FREQUENT_READ && config.reader_groups >= 2 && config.main_threads >= 5) {
            ethr_tid thread;
            ethr_mutex_lock(&plain);
            assert(ethr_thr_create(&thread, contend, NULL, NULL) == 0);
            assert(ethr_thr_join(thread, NULL) == 0);
            ethr_mutex_unlock(&plain);
        }
        ethr_rwmutex_rwunlock(&lock);
        if (config.reader_groups >= 2 && config.main_threads >= 7)
            queue_trace();
        assert(ethr_rwmutex_destroy(&lock) == 0);
    }
    assert(ethr_mutex_destroy(&plain) == 0);
    return 0;
}
