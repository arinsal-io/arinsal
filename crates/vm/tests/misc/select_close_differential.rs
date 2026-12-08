//! Differential tests against `erl` 29.1.1 for the `enif_select` / `driver_select` /
//! `erl_check_io` / `prim_socket` close paths:
//! - UDP socket select + close (sent/selected vs pending/aborted, cancel, double close);
//! - `enif_select` fast-track STOP, CANCEL, fallback STOP (`ERL_NIF_SELECT_STOP_SCHEDULED`
//!   with `is_direct_call == 0`), and resource stealing across scheduler-pollset migration;
//! - `driver_select` `ERL_DRV_USE` off: a fallback-pollset fd defers `stop_select` to the
//!   poll thread (`ERTS_EV_TYPE_STOP_USE`), a kernel-pollset fd calls it directly.

use arinsal_difftest::child::CommandExt as _;
use similar_asserts::assert_eq;
use std::path::{Path, PathBuf};

fn otp_include() -> Option<PathBuf> {
    arinsal_difftest::reference::otp_root().map(|root| root.join("usr/include"))
}

fn compile_shared(include: &Path, src: &Path, out: &Path) {
    let status = arinsal_difftest::child::timeout()
        .args([
            "30",
            "cc",
            "-shared",
            "-fPIC",
            #[cfg(target_os = "macos")]
            "-undefined",
            #[cfg(target_os = "macos")]
            "dynamic_lookup",
            "-I",
        ])
        .arg(include)
        .arg(src)
        .arg("-o")
        .arg(out)
        .status_polled()
        .expect("run cc");
    assert!(status.success(), "compile {}", out.display());
}

fn compile_erl(dir: &Path, src: &Path) {
    let status = arinsal_difftest::child::timeout()
        .args(["30", "erlc", "-o"])
        .arg(dir)
        .arg(src)
        .status_polled()
        .expect("run erlc");
    assert!(status.success(), "compile {}", src.display());
}

#[test]
fn socket_select_close_cycle_matches_erl() {
    if otp_include().is_none() {
        eprintln!("erl unavailable; skipping socket select/close differential test");
        return;
    }
    let cli = crate::common::arinsal_binary().expect("build target/debug/arinsal first");
    let tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!(
        "../../tmp/selclose_sock_diff_{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&tmp).unwrap();

    // Exercises both branches of `select_close_hang::socket_nif_select_close_loops_finish`
    // (sent+selected before close, and pending-select aborted by close), plus cancel+close
    // and double close. Loopback 127.0.0.1 only.
    let eval = "begin \
        {ok, S1} = socket:open(inet, dgram, udp, #{owner => self()}), \
        ok = socket:bind(S1, #{family => inet, addr => {127,0,0,1}, port => 0}), \
        {select, {select_info, _, R1}} = socket:recvfrom(S1, 0, nowait), \
        {ok, Addr1} = socket:sockname(S1), \
        ok = socket:sendto(S1, <<\"x\">>, Addr1), \
        Got1 = receive {'$socket', S1, select, R1} -> selected after 5000 -> timeout end, \
        Close1 = socket:close(S1), \
        Abort1 = receive {'$socket', S1, abort, {R1, Reason1}} -> {abort, Reason1} after 20 -> none end, \
        Close1Again = socket:close(S1), \
        \
        {ok, S2} = socket:open(inet, dgram, udp, #{owner => self()}), \
        ok = socket:bind(S2, #{family => inet, addr => {127,0,0,1}, port => 0}), \
        {select, {select_info, _, R2}} = socket:recvfrom(S2, 0, nowait), \
        Close2 = socket:close(S2), \
        Abort2 = receive {'$socket', S2, abort, {R2, Reason2}} -> {abort, Reason2} after 5000 -> none end, \
        \
        {ok, S3} = socket:open(inet, dgram, udp, #{owner => self()}), \
        ok = socket:bind(S3, #{family => inet, addr => {127,0,0,1}, port => 0}), \
        {select, Info3} = socket:recvfrom(S3, 0, nowait), \
        Cancel3 = socket:cancel(S3, Info3), \
        Close3 = socket:close(S3), \
        Abort3 = receive {'$socket', S3, abort, _} -> abort after 20 -> none end, \
        \
        {{Got1, Close1, Abort1, Close1Again}, {Close2, Abort2}, {Cancel3, Close3, Abort3}} \
    end";

    for polling in ["true", "false"] {
        let flags = ["+S", "2:2", "+IOs", polling];
        let expected = crate::common::eval_once(Path::new("erl"), &flags, &tmp, eval)
            .expect("eval socket select/close on erl");
        let actual = crate::common::eval_once(&cli, &flags, &tmp, eval)
            .expect("eval socket select/close on arinsal");
        assert_eq!(actual, expected, "+IOs {polling}");
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

const NIF_CLOSE_C: &str = r#"
#include <erl_nif.h>
#include <fcntl.h>
#include <unistd.h>

typedef struct {
    int rd;
    int wr;
    int owns_rd;
} Holder;

static ErlNifResourceType *holder_type;
static volatile int stop_calls = 0;
static volatile int last_direct = -1;

static void holder_dtor(ErlNifEnv *env, void *obj) {
    Holder *h = obj;
    if (h->wr >= 0) close(h->wr);
    if (h->owns_rd && h->rd >= 0) close(h->rd);
}

static void holder_stop(ErlNifEnv *env, void *obj, ErlNifEvent ev, int direct) {
    Holder *h = obj;
    int fd = (int)(long)ev;
    __atomic_store_n(&last_direct, direct, __ATOMIC_SEQ_CST);
    __atomic_add_fetch(&stop_calls, 1, __ATOMIC_SEQ_CST);
    if (h->owns_rd && h->rd == fd) {
        close(fd);
        h->rd = -1;
    }
}

static int load(ErlNifEnv *env, void **priv, ERL_NIF_TERM info) {
    ErlNifResourceTypeInit init = {holder_dtor, holder_stop, NULL, 3};
    holder_type = enif_init_resource_type(env, "selclose_holder", &init, ERL_NIF_RT_CREATE, NULL);
    return holder_type == NULL;
}

static ERL_NIF_TERM new_pipe(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    int fds[2];
    if (pipe(fds) != 0) return enif_make_badarg(env);
    for (int i = 0; i < 2; i++) {
        fcntl(fds[i], F_SETFD, FD_CLOEXEC);
        fcntl(fds[i], F_SETFL, O_NONBLOCK);
    }
    Holder *h = enif_alloc_resource(holder_type, sizeof(Holder));
    h->rd = fds[0];
    h->wr = fds[1];
    h->owns_rd = 1;
    ERL_NIF_TERM t = enif_make_resource(env, h);
    enif_release_resource(h);
    return t;
}

static ERL_NIF_TERM alias_rd(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    Holder *src;
    if (!enif_get_resource(env, argv[0], holder_type, (void **)&src))
        return enif_make_badarg(env);
    Holder *h = enif_alloc_resource(holder_type, sizeof(Holder));
    h->rd = src->rd;
    h->wr = -1;
    h->owns_rd = 0;
    ERL_NIF_TERM t = enif_make_resource(env, h);
    enif_release_resource(h);
    return t;
}

static ERL_NIF_TERM open_null(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    int fd = open("/dev/null", O_RDONLY | O_CLOEXEC);
    if (fd < 0) return enif_make_badarg(env);
    Holder *h = enif_alloc_resource(holder_type, sizeof(Holder));
    h->rd = fd;
    h->wr = -1;
    h->owns_rd = 1;
    ERL_NIF_TERM t = enif_make_resource(env, h);
    enif_release_resource(h);
    return t;
}

static ERL_NIF_TERM reset_stats(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    __atomic_store_n(&stop_calls, 0, __ATOMIC_SEQ_CST);
    __atomic_store_n(&last_direct, -1, __ATOMIC_SEQ_CST);
    return enif_make_atom(env, "ok");
}

static ERL_NIF_TERM stats(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    int c = __atomic_load_n(&stop_calls, __ATOMIC_SEQ_CST);
    int d = __atomic_load_n(&last_direct, __ATOMIC_SEQ_CST);
    return enif_make_tuple2(env, enif_make_int(env, c), enif_make_int(env, d));
}

static ERL_NIF_TERM sel(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    Holder *h;
    int flags;
    if (!enif_get_resource(env, argv[0], holder_type, (void **)&h)
        || !enif_get_int(env, argv[1], &flags))
        return enif_make_badarg(env);
    return enif_make_int(env, enif_select(env, h->rd, flags, h, NULL, argv[2]));
}

static ERL_NIF_TERM poke(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    Holder *h;
    if (!enif_get_resource(env, argv[0], holder_type, (void **)&h))
        return enif_make_badarg(env);
    return enif_make_int(env, (int)write(h->wr, "x", 1));
}

static ERL_NIF_TERM drain(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    Holder *h;
    char b;
    if (!enif_get_resource(env, argv[0], holder_type, (void **)&h))
        return enif_make_badarg(env);
    return enif_make_int(env, (int)read(h->rd, &b, 1));
}

static ErlNifFunc funcs[] = {
    {"new_pipe", 0, new_pipe},
    {"alias_rd", 1, alias_rd},
    {"open_null", 0, open_null},
    {"reset_stats", 0, reset_stats},
    {"stats", 0, stats},
    {"sel", 3, sel},
    {"poke", 1, poke},
    {"drain", 1, drain},
};

ERL_NIF_INIT(selclose_nif_diff, funcs, load, NULL, NULL, NULL)
"#;

const NIF_CLOSE_ERL: &str = r#"
-module(selclose_nif_diff).
-export([run/0]).
-nifs([new_pipe/0, alias_rd/1, open_null/0, reset_stats/0, stats/0, sel/3, poke/1, drain/1]).
-on_load(init/0).

init() -> erlang:load_nif(filename:rootname(code:which(?MODULE)), 0).
new_pipe() -> erlang:nif_error(not_loaded).
alias_rd(_) -> erlang:nif_error(not_loaded).
open_null() -> erlang:nif_error(not_loaded).
reset_stats() -> erlang:nif_error(not_loaded).
stats() -> erlang:nif_error(not_loaded).
sel(_, _, _) -> erlang:nif_error(not_loaded).
poke(_) -> erlang:nif_error(not_loaded).
drain(_) -> erlang:nif_error(not_loaded).

wait_stop(0) -> timeout;
wait_stop(N) ->
    case stats() of
        {0, _} -> receive after 10 -> wait_stop(N - 1) end;
        Res -> Res
    end.

reselect(_, 0) -> ok;
reselect(P, N) ->
    R = make_ref(),
    0 = sel(P, 1, R),
    1 = poke(P),
    receive {select, P, R, ready_input} -> ok after 2000 -> exit({reselect_timeout, N}) end,
    1 = drain(P),
    reselect(P, N - 1).

run() ->
    %% 1. Fast-track STOP on never-selected fd.
    ok = reset_stats(),
    P0 = new_pipe(),
    FastStop = sel(P0, 4, undefined),
    FastStats = stats(),

    %% 2. STOP while READ is armed -> STOP_CALLED | READ_CANCELLED (17).
    ok = reset_stats(),
    P1 = new_pipe(),
    0 = sel(P1, 1, make_ref()),
    ArmedStop = sel(P1, 4, undefined),
    ArmedStats = stats(),

    %% 3. READ -> CANCEL -> STOP.
    ok = reset_stats(),
    P2 = new_pipe(),
    0 = sel(P2, 1, make_ref()),
    CancelRet = sel(P2, 1 bor 8, undefined),
    AfterCancelStop = sel(P2, 4, undefined),
    AfterCancelStats = stats(),

    %% 4. Fallback fd (/dev/null): READ -> CANCEL -> STOP -> STOP_SCHEDULED (2), direct=0.
    ok = reset_stats(),
    F = open_null(),
    0 = sel(F, 1, make_ref()),
    _ = sel(F, 1 bor 8, undefined),
    FlbkStop = sel(F, 4, undefined),
    FlbkStats = wait_stop(200),

    %% 5. Steal an active selection after scheduler-pollset migration (> 10 reselects):
    %%    alias steals the armed fd from P3.
    ok = reset_stats(),
    P3 = new_pipe(),
    ok = reselect(P3, 14),
    0 = sel(P3, 1, make_ref()),
    Alias = alias_rd(P3),
    StealRef = make_ref(),
    0 = sel(Alias, 1, StealRef),
    1 = poke(P3),
    StealGot = receive {select, Alias, StealRef, ready_input} -> ok after 2000 -> timeout end,
    1 = drain(P3),
    AliasStop = sel(Alias, 4, undefined),
    P3Stop = sel(P3, 4, undefined),

    {{FastStop, FastStats},
     {ArmedStop, ArmedStats},
     {CancelRet, AfterCancelStop, AfterCancelStats},
     {FlbkStop band 3, FlbkStats},
     {StealGot, AliasStop, P3Stop}}.
"#;

#[test]
fn nif_select_stop_steal_and_fallback_matches_erl() {
    let Some(include) = otp_include() else {
        eprintln!("erl unavailable; skipping NIF select/close differential test");
        return;
    };
    let cli = crate::common::arinsal_binary().expect("build target/debug/arinsal first");
    let tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!(
        "../../tmp/selclose_nif_diff_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let c_path = tmp.join("selclose_nif_diff.c");
    let erl_path = tmp.join("selclose_nif_diff.erl");
    std::fs::write(&c_path, NIF_CLOSE_C).unwrap();
    std::fs::write(&erl_path, NIF_CLOSE_ERL).unwrap();
    compile_shared(&include, &c_path, &tmp.join("selclose_nif_diff.so"));
    compile_erl(&tmp, &erl_path);

    for polling in ["true", "false"] {
        let flags = ["+S", "1:1", "+IOs", polling];
        let expected =
            crate::common::eval_once(Path::new("erl"), &flags, &tmp, "selclose_nif_diff:run()")
                .expect("eval selclose_nif_diff on erl");
        let actual = crate::common::eval_once(&cli, &flags, &tmp, "selclose_nif_diff:run()")
            .expect("eval selclose_nif_diff on arinsal");
        assert_eq!(actual, expected, "+IOs {polling}");
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

const DRV_STOP_USE_C: &str = r#"
#include <erl_driver.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdio.h>
#include <unistd.h>

typedef struct {
    ErlDrvPort port;
    int null_fd;
    int pipe_fds[2];
} St;

static volatile int stop_count = 0;
static volatile int null_fd = -1;
static volatile int null_direct = -1;
static volatile int pipe_direct = -1;
static pthread_t caller;

static ErlDrvData drv_start(ErlDrvPort port, char *cmd) {
    (void)cmd;
    St *st = driver_alloc(sizeof(St));
    st->port = port;
    st->null_fd = open("/dev/null", O_RDONLY | O_CLOEXEC);
    null_fd = st->null_fd;
    if (pipe(st->pipe_fds) != 0) return ERL_DRV_ERROR_GENERAL;
    fcntl(st->pipe_fds[0], F_SETFL, O_NONBLOCK);
    return (ErlDrvData)st;
}

static void drv_stop(ErlDrvData data) {
    St *st = (St *)data;
    close(st->pipe_fds[1]);
    driver_free(data);
}

static void drv_ready_input(ErlDrvData data, ErlDrvEvent ev) {
    (void)data; (void)ev;
}

/* Records whether stop_select ran inside the driver_select call that turned
   ERL_DRV_USE off (direct) or later on another thread (deferred). */
static void drv_stop_select(ErlDrvEvent ev, void *reserved) {
    (void)reserved;
    int fd = (int)(long)ev;
    int direct = pthread_equal(pthread_self(), caller) ? 1 : 0;
    if (fd == null_fd) null_direct = direct; else pipe_direct = direct;
    close(fd);
    __atomic_add_fetch(&stop_count, 1, __ATOMIC_SEQ_CST);
}

static ErlDrvSSizeT drv_control(ErlDrvData data, unsigned int cmd, char *buf, ErlDrvSizeT len,
                                char **rbuf, ErlDrvSizeT rlen) {
    (void)buf; (void)len;
    St *st = (St *)data;
    ErlDrvEvent null_ev = (ErlDrvEvent)(long)st->null_fd;
    ErlDrvEvent pipe_ev = (ErlDrvEvent)(long)st->pipe_fds[0];
    switch (cmd) {
    case 1: { /* select a fallback-pollset fd and a kernel-pollset fd with ERL_DRV_USE */
        int r1 = driver_select(st->port, null_ev, ERL_DRV_READ | ERL_DRV_USE, 1);
        int r2 = driver_select(st->port, pipe_ev, ERL_DRV_READ | ERL_DRV_USE, 1);
        return snprintf(*rbuf, rlen, "%d,%d", r1, r2);
    }
    case 2: { /* ERL_DRV_USE off on both */
        caller = pthread_self();
        int r1 = driver_select(st->port, null_ev, ERL_DRV_USE, 0);
        int r2 = driver_select(st->port, pipe_ev, ERL_DRV_USE, 0);
        return snprintf(*rbuf, rlen, "%d,%d", r1, r2);
    }
    case 3:
        return snprintf(*rbuf, rlen, "%d,%d,%d", __atomic_load_n(&stop_count, __ATOMIC_SEQ_CST),
                        null_direct, pipe_direct);
    default:
        return -1;
    }
}

static ErlDrvEntry entry = {
    NULL, drv_start, drv_stop, NULL, drv_ready_input, NULL,
    "selclose_drv_diff", NULL, NULL, drv_control, NULL, NULL,
    NULL, NULL, NULL, NULL,
    ERL_DRV_EXTENDED_MARKER, ERL_DRV_EXTENDED_MAJOR_VERSION, ERL_DRV_EXTENDED_MINOR_VERSION,
    ERL_DRV_FLAG_USE_PORT_LOCKING, NULL, NULL, drv_stop_select, NULL,
};

DRIVER_INIT(selclose_drv_diff) { return &entry; }
"#;

#[test]
fn driver_select_fallback_stop_use_matches_erl() {
    let Some(include) = otp_include() else {
        eprintln!("erl unavailable; skipping driver_select STOP_USE differential test");
        return;
    };
    let cli = crate::common::arinsal_binary().expect("build target/debug/arinsal first");
    let tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!(
        "../../tmp/selclose_drv_diff_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let c_path = tmp.join("selclose_drv_diff.c");
    std::fs::write(&c_path, DRV_STOP_USE_C).unwrap();
    compile_shared(&include, &c_path, &tmp.join("selclose_drv_diff.so"));

    let eval = format!(
        "begin \
            ok = erl_ddll:load_driver({dir:?}, selclose_drv_diff), \
            P = open_port({{spawn_driver, \"selclose_drv_diff\"}}, [binary]), \
            R1 = port_control(P, 1, []), \
            R2 = port_control(P, 2, []), \
            Wait = fun F(0) -> timeout; F(N) -> \
                case port_control(P, 3, []) of \
                    \"2\" ++ _ = C -> C; \
                    _ -> receive after 10 -> F(N - 1) end \
                end \
            end, \
            Final = Wait(200), \
            port_close(P), \
            {{R1, R2, Final}} \
        end",
        dir = tmp.to_str().unwrap()
    );

    let flags = ["+S", "1:1"];
    let expected = crate::common::eval_once(Path::new("erl"), &flags, &tmp, &eval)
        .expect("eval driver_select STOP_USE on erl");
    let actual = crate::common::eval_once(&cli, &flags, &tmp, &eval)
        .expect("eval driver_select STOP_USE on arinsal");
    assert_eq!(actual, expected);
    let _ = std::fs::remove_dir_all(&tmp);
}
