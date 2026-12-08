#define _GNU_SOURCE
#include <pthread.h>
#include <erl_nif.h>
#include <string.h>

static ErlNifResourceType *counter_type;
static ErlNifResourceType *dynamic_type;
static unsigned destructors;
static const char external_resource_bytes[] = "xyz";
static const char external_resource_large[128] = "xyz";
static void counter_dtor(ErlNifEnv *env, void *object) { (void)env; (void)object; destructors++; }
static void dynamic_call(ErlNifEnv *env, void *object, void *call_data) {
    (void)env;
    *(int *)call_data += *(int *)object;
}
static int load(ErlNifEnv *env, void **priv, ERL_NIF_TERM info) {
    (void)priv; (void)info;
    counter_type = enif_open_resource_type(env, NULL, "counter", counter_dtor, ERL_NIF_RT_CREATE, NULL);
    ErlNifResourceTypeInit init = {0};
    init.members = 4;
    init.dyncall = dynamic_call;
    dynamic_type = enif_init_resource_type(env, "dynamic", &init, ERL_NIF_RT_CREATE, NULL);
    return counter_type && dynamic_type ? 0 : 1;
}
static ERL_NIF_TERM basic(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    int n;
    if (argc != 1 || !enif_get_int(env, argv[0], &n)) return enif_make_badarg(env);
    ERL_NIF_TERM a = enif_make_atom(env, "ok");
    ERL_NIF_TERM list = enif_make_list(env, 2, enif_make_int(env, 1), enif_make_int(env, 2));
    return enif_make_tuple(env, 3, a, enif_make_int(env, n), list);
}
static ERL_NIF_TERM atom_string_probe(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    ERL_NIF_TERM atom;
    int existing = enif_make_new_atom(env, "ok", &atom, ERL_NIF_LATIN1);
    ERL_NIF_TERM string = enif_make_string(env, "abcd", ERL_NIF_LATIN1);
    unsigned length = 0;
    char buffer[3];
    int valid = enif_get_string_length(env, string, &length, ERL_NIF_LATIN1);
    int truncated = enif_get_string(env, string, buffer, sizeof(buffer), ERL_NIF_LATIN1);
    return enif_make_tuple(env, 4, enif_make_int(env, existing), atom,
                           enif_make_int(env, valid ? (int)length : -1),
                           enif_make_tuple(env, 2, enif_make_int(env, truncated),
                                           enif_make_string(env, buffer, ERL_NIF_LATIN1)));
}
static ERL_NIF_TERM compare_probe(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    ERL_NIF_TERM one = enif_make_int(env, 1);
    ERL_NIF_TERM two = enif_make_int(env, 2);
    return enif_make_tuple(env, 3, enif_make_int(env, enif_compare(one, two)),
                           enif_make_int(env, enif_compare(two, one)),
                           enif_make_int(env, enif_is_identical(one, enif_make_int(env, 1))));
}
static ERL_NIF_TERM system_info_probe(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    ErlNifSysInfo info;
    enif_system_info(&info, sizeof(info));
    return enif_make_tuple(env, 5, enif_make_int(env, info.nif_major_version),
                           enif_make_int(env, info.nif_minor_version),
                           enif_make_int(env, info.scheduler_threads),
                           enif_make_int(env, info.async_threads),
                           enif_make_int(env, info.dirty_scheduler_support));
}
static ERL_NIF_TERM map_probe(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    ERL_NIF_TERM keys[2] = {enif_make_int(env, 1), enif_make_int(env, 2)};
    ERL_NIF_TERM values[2] = {enif_make_int(env, 10), enif_make_int(env, 20)};
    ERL_NIF_TERM map, key, value, entries[2];
    ErlNifMapIterator iter;
    if (!enif_make_map_from_arrays(env, keys, values, 2, &map)) return enif_make_badarg(env);
    if (!enif_map_iterator_create(env, map, &iter, ERL_NIF_MAP_ITERATOR_FIRST)) return enif_make_badarg(env);
    for (int i = 0; i < 2; i++) {
        if (!enif_map_iterator_get_pair(env, &iter, &key, &value)) return enif_make_badarg(env);
        entries[i] = enif_make_tuple(env, 2, key, value);
        if (i == 0 && !enif_map_iterator_next(env, &iter)) return enif_make_badarg(env);
    }
    enif_map_iterator_destroy(env, &iter);
    return enif_make_list_from_array(env, entries, 2);
}
static ERL_NIF_TERM iolist_probe(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    ERL_NIF_TERM binary;
    unsigned char *bytes = enif_make_new_binary(env, 2, &binary);
    if (!bytes) return enif_make_badarg(env);
    bytes[0] = 1; bytes[1] = 2;
    ERL_NIF_TERM list = enif_make_list(env, 2, binary, enif_make_int(env, 3));
    ErlNifBinary inspected;
    if (!enif_inspect_iolist_as_binary(env, list, &inspected)) return enif_make_badarg(env);
    return enif_make_int(env, (int)(inspected.data[0] + inspected.data[1] + inspected.data[2]));
}
/* The temporary objects of an environment (alloc_tmp_obj): an unaligned binary, an iolist and
 * an I/O vector (a list of binaries) in a process environment, then an independent one cleared
 * and used again. */
static ERL_NIF_TERM tmp_obj_probe(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc;
    ErlNifBinary unaligned, flat, again;
    ERL_NIF_TERM tail, out_unaligned, out_flat;
    ErlNifIOVec *vec = NULL;
    if (!enif_inspect_binary(env, argv[0], &unaligned)
        || !enif_inspect_iolist_as_binary(env, argv[1], &flat)
        || !enif_inspect_iovec(env, 16, argv[2], &tail, &vec))
        return enif_make_badarg(env);
    ErlNifEnv *other = enif_alloc_env();
    unsigned long total = 0;
    for (int round = 0; round < 2; round++) {
        ERL_NIF_TERM copy = enif_make_copy(other, argv[1]);
        if (!enif_inspect_iolist_as_binary(other, copy, &again) || again.size != flat.size
            || memcmp(again.data, flat.data, flat.size))
            return enif_make_badarg(env);
        total += again.size;
        enif_clear_env(other);
    }
    enif_free_env(other);
    memcpy(enif_make_new_binary(env, unaligned.size, &out_unaligned), unaligned.data, unaligned.size);
    memcpy(enif_make_new_binary(env, flat.size, &out_flat), flat.data, flat.size);
    return enif_make_tuple4(env, out_unaligned, out_flat, enif_make_ulong(env, vec->size),
                            enif_make_ulong(env, total));
}
static ERL_NIF_TERM env_probe(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    ErlNifEnv *other = enif_alloc_env();
    if (!other) return enif_make_badarg(env);
    ERL_NIF_TERM pair = enif_make_tuple(other, 2, enif_make_atom(other, "copied"), enif_make_long(other, 123));
    ERL_NIF_TERM copied = enif_make_copy(env, pair);
    enif_clear_env(other);
    enif_free_env(other);
    return copied;
}
static ERL_NIF_TERM binary_probe(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    ErlNifBinary binary;
    if (!enif_alloc_binary(3, &binary)) return enif_make_badarg(env);
    binary.data[0] = 1; binary.data[1] = 2; binary.data[2] = 3;
    ERL_NIF_TERM full = enif_make_binary(env, &binary);
    ERL_NIF_TERM slice = enif_make_sub_binary(env, full, 1, 2);
    ERL_NIF_TERM samples = enif_make_list(env, 0);
    const unsigned int sizes[] = {0, 1, 64, 65};
    for (unsigned int i = 0; i < sizeof(sizes) / sizeof(sizes[0]); i++) {
        ERL_NIF_TERM sample;
        unsigned char *data = enif_make_new_binary(env, sizes[i], &sample);
        if (!data) return enif_make_badarg(env);
        memset(data, sizes[i], sizes[i]);
        ERL_NIF_TERM footprint = enif_make_ulong(env, enif_term_size(sample));
        samples = enif_make_list_cell(env, enif_make_tuple2(env, sample, footprint), samples);
    }
    return enif_make_tuple2(env, slice, samples);
}
static ERL_NIF_TERM resource_probe(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    int *object = enif_alloc_resource(counter_type, sizeof(int));
    if (!object) return enif_make_badarg(env);
    *object = 42;
    ERL_NIF_TERM reference = enif_make_resource(env, object);
    int *read = NULL;
    int result = enif_get_resource(env, reference, counter_type, (void **)&read) && read == object ? *read : -1;
    enif_release_resource(object);
    enif_keep_resource(object);
    enif_release_resource(object);
    ERL_NIF_TERM second = enif_make_resource(env, object);
    void *second_read = NULL;
    if (!enif_get_resource(env, second, counter_type, &second_read) || second_read != object) result = -1;
    return enif_make_tuple(env, 2, enif_make_int(env, result),
                           enif_make_ulong(env, enif_sizeof_resource(object)));
}
static ERL_NIF_TERM resource_binary_probe(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argv;
    char *object = enif_alloc_resource(counter_type, 4);
    if (!object) return enif_make_badarg(env);
    ERL_NIF_TERM binary = argc == 0
        ? enif_make_resource_binary(env, object, external_resource_bytes, 3)
        : enif_make_resource_binary(env, object, external_resource_large, sizeof(external_resource_large));
    enif_release_resource(object);
    return binary;
}
static ERL_NIF_TERM dtor_count(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    return enif_make_uint(env, destructors);
}
static ERL_NIF_TERM dynamic_probe(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    int *object = enif_alloc_resource(dynamic_type, sizeof(int));
    if (!object) return enif_make_badarg(env);
    *object = 7;
    ERL_NIF_TERM reference = enif_make_resource(env, object);
    enif_release_resource(object);
    int value = 3;
    int ok = enif_dynamic_resource_call(env, enif_make_atom(env, "test_nif"),
                                        enif_make_atom(env, "dynamic"), reference, &value);
    return enif_make_tuple(env, 2, enif_make_int(env, ok), enif_make_int(env, value));
}
static ERL_NIF_TERM format_probe(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    char buffer[64];
    if (enif_snprintf(buffer, sizeof(buffer), "v=%T", enif_make_int(env, 42)) != 4) return enif_make_badarg(env);
    return enif_make_string(env, buffer, ERL_NIF_LATIN1);
}
static ERL_NIF_TERM etf_probe(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    ERL_NIF_TERM original = enif_make_tuple(env, 3, enif_make_atom(env, "etf"), enif_make_int(env, 77),
                                            enif_make_list2(env, enif_make_string(env, "str", ERL_NIF_LATIN1),
                                                            enif_make_double(env, 1.5)));
    ErlNifBinary binary;
    if (!enif_term_to_binary(env, original, &binary)) return enif_make_badarg(env);
    unsigned char buf[256];
    if (binary.size + 3 > sizeof(buf)) return enif_make_badarg(env);
    memcpy(buf, binary.data, binary.size);
    memcpy(buf + binary.size, "\x01\x02\x03", 3);
    ERL_NIF_TERM decoded, trailing, safe_old, ignored;
    size_t consumed = enif_binary_to_term(env, binary.data, binary.size, &decoded, 0);
    /* Trailing bytes are not consumed. */
    size_t with_trailing = enif_binary_to_term(env, buf, binary.size + 3, &trailing, 0);
    size_t size = binary.size;
    enif_release_binary(&binary);
    /* ERL_NIF_BIN2TERM_SAFE: an existing atom decodes, a new one fails. */
    static const unsigned char old_atom[] = {131, 119, 3, 'e', 't', 'f'};
    static const unsigned char new_atom[] = {131, 119, 21, 'n', 'e', 'v', 'e', 'r', '_', 's', 'e', 'e', 'n', '_',
                                             'b', '2', 't', '_', 's', 'a', 'f', 'e', '_', 'q', 'z'};
    static const unsigned char small[] = {131, 97, 7};
    static const unsigned char bad_magic[] = {130, 97, 7};
    static const unsigned char truncated[] = {131, 104, 2, 97, 1};
    size_t safe_old_n = enif_binary_to_term(env, old_atom, sizeof(old_atom), &safe_old, ERL_NIF_BIN2TERM_SAFE);
    size_t safe_new_n = enif_binary_to_term(env, new_atom, sizeof(new_atom), &ignored, ERL_NIF_BIN2TERM_SAFE);
    size_t bad_opts_n = enif_binary_to_term(env, small, sizeof(small), &ignored, 1);
    size_t bad_magic_n = enif_binary_to_term(env, bad_magic, sizeof(bad_magic), &ignored, 0);
    size_t truncated_n = enif_binary_to_term(env, truncated, sizeof(truncated), &ignored, 0);
    if (!consumed || !with_trailing || !safe_old_n) return enif_make_badarg(env);
    ERL_NIF_TERM counts[] = {
        enif_make_int(env, (int)(consumed - size)), enif_make_int(env, (int)(with_trailing - size)),
        enif_make_int(env, (int)safe_old_n), enif_make_int(env, (int)safe_new_n),
        enif_make_int(env, (int)bad_opts_n), enif_make_int(env, (int)bad_magic_n),
        enif_make_int(env, (int)truncated_n)};
    return enif_make_tuple4(env, decoded, trailing, safe_old, enif_make_tuple_from_array(env, counts, 7));
}
static ERL_NIF_TERM time_probe(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    return enif_make_long(env, enif_convert_time_unit(-1500, ERL_NIF_MSEC, ERL_NIF_SEC));
}
static ERL_NIF_TERM hash_probe(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    ERL_NIF_TERM t = enif_make_int(env, 42);
    return enif_make_uint(env, (unsigned)enif_hash(ERL_NIF_PHASH2, t, 0));
}
static ERL_NIF_TERM ioq_probe(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    ErlNifIOQueue *q = enif_ioq_create(ERL_NIF_IOQ_NORMAL);
    ErlNifBinary bin;
    if (!q || !enif_alloc_binary(3, &bin)) return enif_make_badarg(env);
    memcpy(bin.data, "abc", 3);
    if (!enif_ioq_enq_binary(q, &bin, 1)) return enif_make_badarg(env);
    int count;
    SysIOVec *iov = enif_ioq_peek(q, &count);
    int first = count && iov ? ((unsigned char *)iov[0].iov_base)[0] : 0;
    size_t remaining;
    if (!enif_ioq_deq(q, 1, &remaining)) return enif_make_badarg(env);
    enif_ioq_destroy(q);
    return enif_make_tuple(env, 2, enif_make_int(env, first), enif_make_ulong(env, remaining));
}
static ERL_NIF_TERM iovec_probe(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    ERL_NIF_TERM one, two, tail;
    unsigned char *a = enif_make_new_binary(env, 1, &one);
    unsigned char *b = enif_make_new_binary(env, 2, &two);
    a[0] = 1; b[0] = 2; b[1] = 3;
    ERL_NIF_TERM list = enif_make_list(env, 2, one, two);
    ErlNifIOVec *vec = NULL;
    if (!enif_inspect_iovec(NULL, 2, list, &tail, &vec)) return enif_make_badarg(env);
    size_t size = vec->size;
    enif_free_iovec(vec);
    return tail == enif_make_list(env, 0) ? enif_make_ulong(env, size) : enif_make_badarg(env);
}
typedef struct {
    ErlNifMutex *mutex;
    ErlNifCond *cond;
    ErlNifTSDKey key;
    ErlNifTid tid;
    int go, self_equal, tsd_empty, tsd_own;
    char system_name[32];
    size_t stack_size;
} ThreadJob;
static void *thread_fn(void *arg) {
    ThreadJob *job = arg;
    enif_mutex_lock(job->mutex);
    while (!job->go) enif_cond_wait(job->cond, job->mutex);
    enif_mutex_unlock(job->mutex);
    job->self_equal = enif_equal_tids(enif_thread_self(), job->tid);
    job->tsd_empty = enif_tsd_get(job->key) == NULL;
    enif_tsd_set(job->key, (void *)7);
    job->tsd_own = enif_tsd_get(job->key) == (void *)7;
#ifdef __linux__
    pthread_getname_np(pthread_self(), job->system_name, sizeof(job->system_name));
    pthread_attr_t attr;
    if (!pthread_getattr_np(pthread_self(), &attr)) {
        pthread_attr_getstacksize(&attr, &job->stack_size);
        pthread_attr_destroy(&attr);
    }
#endif
    return (void *)2;
}
static void *exit_fn(void *arg) {
    enif_thread_exit(arg);
    return NULL;
}
static ERL_NIF_TERM str(ErlNifEnv *env, const char *s) {
    return enif_make_string(env, s, ERL_NIF_LATIN1);
}
static ERL_NIF_TERM num(ErlNifEnv *env, long n) { return enif_make_long(env, n); }
static ERL_NIF_TERM thread_probe(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    ERL_NIF_TERM r[32];
    unsigned n = 0;
    ErlNifMutex *mutex = enif_mutex_create("test");
    ErlNifMutex *anonymous = enif_mutex_create(NULL);
    if (!mutex || !anonymous) return enif_make_badarg(env);
    r[n++] = str(env, enif_mutex_name(mutex));
    r[n++] = str(env, enif_mutex_name(anonymous));
    enif_mutex_destroy(anonymous);
    r[n++] = num(env, enif_mutex_trylock(mutex));
    r[n++] = num(env, enif_mutex_trylock(mutex));
    enif_mutex_unlock(mutex);
    ErlNifCond *cond = enif_cond_create("condition");
    ErlNifRWLock *lock = enif_rwlock_create("rwlock");
    ErlNifTSDKey key, other, again;
    if (!cond || !lock || enif_tsd_key_create("tsd", &key) || enif_tsd_key_create(NULL, &other))
        return enif_make_badarg(env);
    r[n++] = str(env, enif_cond_name(cond));
    r[n++] = str(env, enif_rwlock_name(lock));
    enif_cond_signal(cond);
    enif_cond_broadcast(cond);
    enif_rwlock_rlock(lock);
    r[n++] = num(env, enif_rwlock_tryrlock(lock));
    r[n++] = num(env, enif_rwlock_tryrwlock(lock));
    enif_rwlock_runlock(lock);
    enif_rwlock_runlock(lock);
    enif_rwlock_rwlock(lock);
    r[n++] = num(env, enif_rwlock_tryrlock(lock));
    r[n++] = num(env, enif_rwlock_tryrwlock(lock));
    enif_rwlock_rwunlock(lock);
    r[n++] = num(env, enif_rwlock_tryrwlock(lock));
    enif_rwlock_rwunlock(lock);
    enif_rwlock_destroy(lock);

    enif_tsd_set(key, (void *)1);
    r[n++] = num(env, enif_tsd_get(key) == (void *)1);
    r[n++] = num(env, enif_tsd_get(other) == NULL);

    ErlNifThreadOpts *opts = enif_thread_opts_create("opts");
    r[n++] = num(env, opts->suggested_stack_size);
    opts->suggested_stack_size = 128;
    ThreadJob job = {0};
    job.mutex = mutex;
    job.cond = cond;
    job.key = key;
    void *result = NULL;
    const char *name = "a_rather_long_worker_name";
    enif_mutex_lock(mutex);
    if (enif_thread_create((char *)name, &job.tid, thread_fn, &job, opts))
        return enif_make_badarg(env);
    r[n++] = str(env, enif_thread_name(job.tid));
    r[n++] = num(env, enif_equal_tids(enif_thread_self(), job.tid));
    r[n++] = num(env, enif_equal_tids(enif_thread_self(), enif_thread_self()));
    job.go = 1;
    enif_cond_broadcast(cond);
    enif_mutex_unlock(mutex);
    r[n++] = num(env, enif_thread_join(job.tid, &result));
    r[n++] = num(env, (long)result);
    r[n++] = num(env, job.self_equal);
    r[n++] = num(env, job.tsd_empty);
    r[n++] = num(env, job.tsd_own);
    r[n++] = num(env, enif_tsd_get(key) == (void *)1);
    r[n++] = str(env, job.system_name);
    r[n++] = num(env, (long)job.stack_size);
    enif_thread_opts_destroy(opts);

    ErlNifTid exiter;
    result = NULL;
    if (enif_thread_create("exiter", &exiter, exit_fn, (void *)99, NULL))
        return enif_make_badarg(env);
    r[n++] = num(env, enif_thread_join(exiter, &result));
    r[n++] = num(env, (long)result);
    r[n++] = num(env, enif_thread_join(enif_thread_self(), NULL));

    /* A destroyed key is the next one handed out; threads keep the value stored under it. */
    enif_tsd_key_destroy(key);
    if (enif_tsd_key_create("again", &again)) return enif_make_badarg(env);
    r[n++] = num(env, again == key);
    r[n++] = num(env, enif_tsd_get(again) == (void *)1);
    enif_tsd_set(again, NULL);
    enif_tsd_key_destroy(again);
    enif_tsd_key_destroy(other);
    enif_cond_destroy(cond);
    enif_mutex_destroy(mutex);
    return enif_make_list_from_array(env, r, n);
}
static ERL_NIF_TERM exception_probe(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    return enif_raise_exception(env, enif_make_atom(env, "test_exception"));
}
static ErlNifFunc funcs[] = {
    {"basic",1,basic,0}, {"atom_string_probe",0,atom_string_probe,0},
    {"compare_probe",0,compare_probe,0}, {"system_info_probe",0,system_info_probe,0},
    {"map_probe",0,map_probe,0}, {"iolist_probe",0,iolist_probe,0},
    {"env_probe",0,env_probe,0}, {"binary_probe",0,binary_probe,0},
    {"tmp_obj_probe",3,tmp_obj_probe,0},
    {"resource_probe",0,resource_probe,0}, {"resource_binary_probe",0,resource_binary_probe,0},
    {"resource_binary_probe",1,resource_binary_probe,0},
    {"dynamic_probe",0,dynamic_probe,0}, {"dtor_count",0,dtor_count,0},
    {"format_probe",0,format_probe,0}, {"etf_probe",0,etf_probe,0},
    {"time_probe",0,time_probe,0}, {"hash_probe",0,hash_probe,0},
    {"ioq_probe",0,ioq_probe,0}, {"iovec_probe",0,iovec_probe,0},
    {"thread_probe",0,thread_probe,0},
    {"exception_probe",0,exception_probe,0}
};
ERL_NIF_INIT(test_nif, funcs, load, NULL, NULL, NULL)
