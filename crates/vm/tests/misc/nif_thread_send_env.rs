//! `enif_send` from a NIF-created (non-scheduler) thread, with `env == NULL` and with an
//! `enif_alloc_env` (process-independent) env.
//
// Port of erts/emulator/beam/erl_nif.c:860-1075 (enif_send) and erl_trace.c:887-895
// (trace_receive_session), OTP-29.1.1. Both envs have `c_p == NULL`, so `from` is
// `am_undefined` and `erts_queue_message` forces the seq token to `am_undefined` (the
// receiver keeps its token; there is no `send` trace, because there is no caller).
// A receive match spec `[{['$1','$2','_'],[],[{message,{{'$1','$2'}}}]}]` appends
// `{undefined, undefined}`. A process-bound env sends as the caller pid.

use arinsal_difftest::child::CommandExt as _;
use std::path::Path;

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;

fn otp_include() -> std::path::PathBuf {
    let root = std::env::var_os("ARINSAL_OTP_ROOT")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            let output = std::process::Command::new("erl")
                .args([
                    "-noshell",
                    "-eval",
                    "io:format(\"~s\",[code:root_dir()]),halt().",
                ])
                .output_polled()
                .ok()?;
            output
                .status
                .success()
                .then(|| String::from_utf8(output.stdout).ok())
                .flatten()
                .map(std::path::PathBuf::from)
        })
        .expect("OTP root: set ARINSAL_OTP_ROOT or put erl on PATH");
    root.join("usr/include")
}

fn work_dir(name: &str) -> arinsal_difftest::ScratchDir {
    arinsal_difftest::ScratchDir::new(&format!("arinsal-nifthr-env-{name}"))
}

fn compile_so(dir: &Path, name: &str, source: &str) -> std::path::PathBuf {
    let source_path = dir.join(format!("{name}.c"));
    let object = dir.join(name);
    std::fs::write(&source_path, source).unwrap();
    let status = std::process::Command::new("cc")
        .args([
            "-shared",
            "-fPIC",
            #[cfg(target_os = "macos")]
            "-undefined",
            #[cfg(target_os = "macos")]
            "dynamic_lookup",
            "-I",
        ])
        .arg(otp_include())
        .arg(&source_path)
        .arg("-o")
        .arg(object.with_extension("so"))
        .status_polled()
        .expect("cc");
    assert!(status.success(), "compile {name}.so");
    object
}

fn compile_beam(erl: &RefErl, dir: &Path, module: &str, source: &str) {
    let bytes = erl
        .compile_named(module, source, &[])
        .unwrap_or_else(|error| panic!("compile {module}: {error}"));
    std::fs::write(dir.join(format!("{module}.beam")), &bytes).unwrap();
    erl.load(module, &bytes).unwrap();
}

/// The tracer and NIF callbacks are node-global: each case runs in a node of its own.
fn scheduled(dir: &Path, module: &str) -> OwnedTerm {
    crate::common::peer_eval_dir(&[], dir, &format!("{module}:run()"))
}

fn reference(erl: &RefErl, module: &str) -> OwnedTerm {
    match erl.call(module, "run", &[]) {
        CallResult::Ok(term) => term,
        other => panic!("{module}:run/0 on erl: {other:?}"),
    }
}

// Port of erts/emulator/beam/erl_nif.c (erts_fire_nif_monitor, erts_nif_demonitored),
// OTP-29.1.1. The callback messages expose delivery count and destruction order.
#[test]
fn nif_resource_monitor_exit_and_demonitor_match_erts() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping NIF resource monitor differential test");
        return;
    };
    let dir = work_dir("resource_monitor");
    let nif = compile_so(
        &dir,
        "nif_rmon",
        r#"
        #include "erl_nif.h"
        #include <string.h>
        typedef struct {
            ErlNifPid receiver;
            ErlNifMonitor monitor;
        } Resource;
        static ErlNifResourceType *type;
        static void event(ErlNifEnv *env, Resource *r, const char *tag) {
            ErlNifEnv *msg_env = enif_alloc_env();
            enif_send(env, &r->receiver, msg_env, enif_make_atom(msg_env, tag));
            enif_free_env(msg_env);
        }
        static void down(ErlNifEnv *env, void *ptr, ErlNifPid *pid, ErlNifMonitor *mon) {
            Resource *r = ptr;
            event(env, r, enif_compare_monitors(&r->monitor, mon) == 0
                ? "resource_down" : "wrong_monitor");
        }
        static void dtor(ErlNifEnv *env, void *ptr) {
            event(env, ptr, "resource_dtor");
        }
        static int load(ErlNifEnv *env, void **priv, ERL_NIF_TERM info) {
            ErlNifResourceTypeInit callbacks = {.dtor = dtor, .down = down, .members = 3};
            type = enif_init_resource_type(env, "rmon", &callbacks, ERL_NIF_RT_CREATE, NULL);
            return type ? 0 : -1;
        }
        static ERL_NIF_TERM monitor(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
            ErlNifPid target;
            if (!enif_get_local_pid(env, argv[0], &target)) return enif_make_badarg(env);
            Resource *r = enif_alloc_resource(type, sizeof(*r));
            enif_self(env, &r->receiver);
            int result = enif_monitor_process(env, r, &target, &r->monitor);
            ERL_NIF_TERM term = result ? enif_make_int(env, result) : enif_make_resource(env, r);
            enif_release_resource(r);
            return term;
        }
        static ERL_NIF_TERM demonitor(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
            Resource *r;
            if (!enif_get_resource(env, argv[0], type, (void **)&r)) return enif_make_badarg(env);
            return enif_make_int(env, enif_demonitor_process(env, r, &r->monitor));
        }
        static ERL_NIF_TERM monitor_handles(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
            ErlNifPid target;
            if (!enif_get_local_pid(env, argv[0], &target)) return enif_make_badarg(env);
            Resource *r = enif_alloc_resource(type, sizeof(*r));
            enif_self(env, &r->receiver);
            ErlNifMonitor first, second;
            memset(&first, 0xA5, sizeof(first));
            memset(&second, 0x5A, sizeof(second));
            if (enif_monitor_process(env, r, &target, &first) ||
                enif_monitor_process(env, r, &target, &second)) {
                enif_release_resource(r);
                return enif_make_atom(env, "monitor_failed");
            }
            const size_t ref_bytes = 3 * sizeof(ERL_NIF_TERM);
            /* ERTS_REF_THING_HEADER from erl_term.h. */
            ERL_NIF_TERM first_header, second_header;
            memcpy(&first_header, first.data, sizeof(first_header));
            memcpy(&second_header, second.data, sizeof(second_header));
            int ordinary_refs = first_header == 0x90 && second_header == 0x90;
            int tail_preserved = 1;
            for (size_t i = ref_bytes; i < sizeof(first.data); ++i) {
                tail_preserved &= first.data[i] == 0xA5 && second.data[i] == 0x5A;
            }
            ErlNifMonitor copy = first;
            memset(copy.data + ref_bytes, 0x3C, sizeof(copy.data) - ref_bytes);
            int self_equal = enif_compare_monitors(&first, &first) == 0;
            int cmp = enif_compare_monitors(&first, &second);
            int bytes_cmp = memcmp(first.data, second.data, ref_bytes);
            int distinct = cmp != 0 && (cmp < 0) == (bytes_cmp < 0);
            int copy_equal = enif_compare_monitors(&first, &copy) == 0;
            ERL_NIF_TERM first_ref = enif_make_monitor_term(env, &first);
            ERL_NIF_TERM copy_ref = enif_make_monitor_term(env, &copy);
            ERL_NIF_TERM second_ref = enif_make_monitor_term(env, &second);
            int removed = enif_demonitor_process(env, r, &copy);
            int missing = enif_demonitor_process(env, r, &first);
            int other_removed = enif_demonitor_process(env, r, &second);
            enif_release_resource(r);
            return enif_make_tuple(env, 11, enif_make_int(env, ordinary_refs),
                enif_make_int(env, tail_preserved),
                enif_make_int(env, self_equal), enif_make_int(env, distinct),
                enif_make_int(env, copy_equal), first_ref, copy_ref, second_ref,
                enif_make_int(env, removed), enif_make_int(env, missing),
                enif_make_int(env, other_removed));
        }
        static ErlNifFunc funcs[] = {
            {"watch", 1, monitor, 0}, {"unwatch", 1, demonitor, 0},
            {"monitor_handles", 1, monitor_handles, 0}};
        ERL_NIF_INIT(nif_rmon, funcs, load, NULL, NULL, NULL)
        "#,
    );
    let source = format!(
        r#"-module(nif_rmon).
        -export([run/0, watch/1, unwatch/1, monitor_handles/1]).
        -nifs([watch/1, unwatch/1, monitor_handles/1]).
        watch(_) -> erlang:nif_error(not_loaded).
        unwatch(_) -> erlang:nif_error(not_loaded).
        monitor_handles(_) -> erlang:nif_error(not_loaded).
        worker() -> receive stop -> ok end.
        stopped(Pid, Mon) ->
            receive {{'DOWN', Mon, process, Pid, normal}} -> ok
            after 5000 -> error(owner_exit_timeout)
            end.
        lifecycle(Mode) ->
            {{Pid, Mon}} = spawn_monitor(fun worker/0),
            Ref = watch(Pid),
            true = is_reference(Ref),
            {{monitored_by, Watchers}} = process_info(Pid, monitored_by),
            true = lists:member(Ref, Watchers),
            case Mode of
                exit_first ->
                    Pid ! stop,
                    stopped(Pid, Mon),
                    receive resource_down -> ok after 5000 -> error(down_timeout) end,
                    1 = unwatch(Ref),
                    0;
                remove_first ->
                    0 = unwatch(Ref),
                    Pid ! stop,
                    stopped(Pid, Mon),
                    0;
                race ->
                    Pid ! stop,
                    Removed = unwatch(Ref),
                    stopped(Pid, Mon),
                    Removed;
                release_first ->
                    {{Pid, Mon}}
            end.
        await_dtor(Down) ->
            receive
                resource_down -> await_dtor(Down + 1);
                wrong_monitor -> error(wrong_monitor);
                resource_dtor ->
                    receive
                        resource_down -> error(down_after_dtor);
                        resource_dtor -> error(duplicate_dtor)
                    after 0 -> Down
                    end
            after 5000 -> error(dtor_timeout)
            end.
        check(Mode) ->
            Expected = lifecycle(Mode),
            true = erlang:garbage_collect(),
            Expected = await_dtor(0),
            ok.
        release_first() ->
            {{Pid, Mon}} = lifecycle(release_first),
            true = erlang:garbage_collect(),
            0 = await_dtor(0),
            %% The live process has already consumed the target half when destruction runs.
            {{monitored_by, [Parent]}} = process_info(Pid, monitored_by),
            Parent = self(),
            Pid ! stop,
            stopped(Pid, Mon).
        dead_target() ->
            {{Pid, Mon}} = spawn_monitor(fun worker/0),
            Pid ! stop,
            stopped(Pid, Mon),
            1 = watch(Pid),
            0 = await_dtor(0),
            ok.
        check_monitor_handles() ->
            {{Pid, Mon}} = spawn_monitor(fun worker/0),
            {{1, 1, 1, 1, 1, First, First, Second, 0, 1, 0}} = monitor_handles(Pid),
            true = is_reference(First) andalso is_reference(Second) andalso First =/= Second,
            Pid ! stop,
            stopped(Pid, Mon),
            0 = await_dtor(0),
            ok.
        run() ->
            ok = erlang:load_nif("{}", 0),
            ok = check(exit_first),
            ok = check(remove_first),
            ok = release_first(),
            ok = dead_target(),
            ok = check_monitor_handles(),
            lists:foreach(fun(_) -> check(race) end, lists:seq(1, 32)),
            ok."#,
        nif.display()
    );
    compile_beam(&erl, &dir, "nif_rmon", &source);
    let expected = reference(&erl, "nif_rmon");
    similar_asserts::assert_eq!(expected, OwnedTerm::Atom("ok".to_owned()));
    similar_asserts::assert_eq!(scheduled(&dir, "nif_rmon"), expected);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn nif_resource_destructors_run_on_normal_aux_work_like_erts() {
    let erl = RefErl::start().expect("OTP 29.1.1");
    let dir = work_dir("resource_aux");
    let module = "resource_aux_probe";
    let nif = compile_so(
        &dir,
        module,
        include_str!("../fixtures/resource_aux_probe.c"),
    );
    let source = include_str!("../fixtures/resource_aux_probe.erl").replace(
        "os:getenv(\"RESOURCE_AUX_PROBE\")",
        &format!("\"{}\"", nif.display()),
    );
    compile_beam(&erl, &dir, module, &source);
    let expected = reference(&erl, module);
    similar_asserts::assert_eq!(expected, OwnedTerm::Atom("ok".to_owned()));
    similar_asserts::assert_eq!(scheduled(&dir, module), expected);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn nif_thread_send_null_and_alloc_env_match_erts() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping NIF thread send env differential test");
        return;
    };
    let dir = work_dir("thread_send_env");
    compile_so(
        &dir,
        "nifthr_env",
        r#"
        #include "erl_nif.h"
        struct send_arg { ErlNifPid to; };
        static void *send_thread(void *p) {
            struct send_arg *a = (struct send_arg *)p;
            ErlNifPid to = a->to;
            /* env == NULL: c_p == NULL, from = am_undefined. */
            {
                ErlNifEnv *msg_env = enif_alloc_env();
                ERL_NIF_TERM msg = enif_make_tuple2(msg_env,
                    enif_make_atom(msg_env, "null_env"), enif_make_int(msg_env, 1));
                enif_send(NULL, &to, msg_env, msg);
                enif_free_env(msg_env);
            }
            /* env == enif_alloc_env() (process-independent): c_p == NULL, from = am_undefined. */
            {
                ErlNifEnv *env = enif_alloc_env();
                ERL_NIF_TERM msg = enif_make_tuple2(env,
                    enif_make_atom(env, "alloc_env"), enif_make_int(env, 2));
                enif_send(env, &to, env, msg);
                enif_free_env(env);
            }
            return NULL;
        }
        static ERL_NIF_TERM send_from_proc(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
            ErlNifPid to;
            ErlNifEnv *msg_env;
            ERL_NIF_TERM msg;
            if (argc != 1 || !enif_get_local_pid(env, argv[0], &to)) return enif_make_badarg(env);
            /* Process-bound env: c_p is the caller, from = caller pid. */
            msg_env = enif_alloc_env();
            msg = enif_make_tuple2(msg_env, enif_make_atom(msg_env, "proc_env"), enif_make_int(msg_env, 3));
            enif_send(env, &to, msg_env, msg);
            enif_free_env(msg_env);
            return enif_make_atom(env, "ok");
        }
        static ERL_NIF_TERM send_from_thread(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
            struct send_arg *a;
            ErlNifTid tid;
            void *r;
            int started;
            if (argc != 1) return enif_make_badarg(env);
            a = enif_alloc(sizeof(struct send_arg));
            if (!a) return enif_make_badarg(env);
            if (!enif_get_local_pid(env, argv[0], &a->to)) { enif_free(a); return enif_make_badarg(env); }
            started = enif_thread_create("nifthr_env", &tid, send_thread, a, NULL) == 0;
            if (started) enif_thread_join(tid, &r);
            enif_free(a);
            return enif_make_atom(env, started ? "ok" : "no_thread");
        }
        static ErlNifFunc funcs[] = {
            {"send_from_thread", 1, send_from_thread, 0},
            {"send_from_proc", 1, send_from_proc, 0}};
        ERL_NIF_INIT(nifthr_env, funcs, NULL, NULL, NULL, NULL)
        "#,
    );
    let source = format!(
        r#"-module(nifthr_env).
        -export([run/0, send_from_thread/1, send_from_proc/1]).
        -nifs([send_from_thread/1, send_from_proc/1]).
        send_from_thread(_) -> erlang:nif_error(not_loaded).
        send_from_proc(_) -> erlang:nif_error(not_loaded).
        drain(Acc) ->
            receive M -> drain([M|Acc]) after 0 -> lists:reverse(Acc) end.
        tracer(Acc) ->
            receive
                {{stop, From}} -> From ! {{events, lists:reverse(Acc)}};
                E -> tracer([E|Acc])
            end.
        %% The caller's pid number differs between the two nodes. Replace that pid so the
        %% comparison is the sender identity: parent, or the atom undefined.
        norm(P, Parent) when P =:= Parent -> parent;
        norm(T, Parent) when is_tuple(T) ->
            list_to_tuple([norm(E, Parent) || E <- tuple_to_list(T)]);
        norm([H|T], Parent) -> [norm(H, Parent)|norm(T, Parent)];
        norm(T, _) -> T.
        run() ->
            ok = erlang:load_nif("{}", 0),
            Parent = self(),
            %% Load seq_trace before tracing. The first call is a code_server round trip,
            %% and those messages are not part of enif_send.
            seq_trace:set_token(label, 1),
            seq_trace:set_token([]),
            _ = drain([]),
            Tracer = spawn(fun() -> tracer([]) end),
            %% {{message, {{'$1','$2'}}}} appends {{Node, Sender}}. A thread send's from is
            %% am_undefined, so both slots are the atom undefined (erl_trace.c).
            1 = erlang:trace_pattern('receive', [{{['$1', '$2', '_'], [], [{{message, {{{{'$1', '$2'}}}}}}]}}], []),
            1 = erlang:trace(Parent, true, ['receive', send, {{tracer, Tracer}}]),
            seq_trace:set_token(label, 3),
            ok = send_from_thread(Parent),
            ThreadMsgs = drain([]),
            %% erts_queue_message forces the token to am_undefined, so the label survives.
            Label = seq_trace:get_token(label),
            seq_trace:set_token([]),
            seq_trace:set_token(label, 7),
            ok = send_from_proc(Parent),
            ProcMsgs = drain([]),
            ProcLabel = seq_trace:get_token(label),
            seq_trace:set_token([]),
            erlang:trace(Parent, false, [send, 'receive']),
            erlang:trace_pattern('receive', false, []),
            Tracer ! {{stop, self()}},
            Events = receive {{events, E}} -> E after 2000 -> timeout end,
            norm({{ThreadMsgs, Label, ProcMsgs, ProcLabel, lists:sort(Events)}}, Parent)."#,
        dir.join("nifthr_env").display()
    );
    compile_beam(&erl, &dir, "nifthr_env", &source);
    let expected = reference(&erl, "nifthr_env");
    let actual = scheduled(&dir, "nifthr_env");
    similar_asserts::assert_eq!(actual, expected, "nifthr_env:run/0");
    let _ = std::fs::remove_dir_all(&dir);
}

// Port of erts/emulator/beam/erl_nif.c:860-1093 (enif_send), OTP-29.1.1. A process-bound env
// sends a copy of `msg` (no `msg_env`) to itself and to another process, and sends from a
// `msg_env` that is cleared and refilled between sends: the heap of each `msg_env` is the
// message, and a send to a dead pid fails without consuming the env.
#[test]
fn nif_send_copy_and_msg_env_reuse_match_erts() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping NIF send copy differential test");
        return;
    };
    let dir = work_dir("send_copy");
    compile_so(
        &dir,
        "nif_send_copy",
        r#"
        #include "erl_nif.h"
        static ERL_NIF_TERM send_copy(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
            ErlNifPid to;
            if (!enif_get_local_pid(env, argv[0], &to)) return enif_make_badarg(env);
            return enif_make_atom(env, enif_send(env, &to, NULL, argv[1]) ? "true" : "false");
        }
        static ERL_NIF_TERM send_env(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
            ErlNifPid to;
            unsigned n, i, sent = 0;
            ErlNifEnv *msg_env;
            if (!enif_get_local_pid(env, argv[0], &to) || !enif_get_uint(env, argv[1], &n))
                return enif_make_badarg(env);
            msg_env = enif_alloc_env();
            for (i = 0; i < n; i++) {
                ERL_NIF_TERM msg = enif_make_tuple2(msg_env, enif_make_uint(msg_env, i),
                    enif_make_list3(msg_env, enif_make_atom(msg_env, "x"),
                        enif_make_int(msg_env, -1), enif_make_double(msg_env, 1.5)));
                if (enif_send(env, &to, msg_env, msg)) sent++;
                enif_clear_env(msg_env);
            }
            enif_free_env(msg_env);
            return enif_make_uint(env, sent);
        }
        static ErlNifFunc funcs[] = {{"send_copy", 2, send_copy, 0}, {"send_env", 2, send_env, 0}};
        ERL_NIF_INIT(nif_send_copy, funcs, NULL, NULL, NULL, NULL)
        "#,
    );
    let source = format!(
        r#"-module(nif_send_copy).
        -export([run/0, send_copy/2, send_env/2]).
        -nifs([send_copy/2, send_env/2]).
        send_copy(_, _) -> erlang:nif_error(not_loaded).
        send_env(_, _) -> erlang:nif_error(not_loaded).
        drain(Acc) -> receive M -> drain([M|Acc]) after 0 -> lists:reverse(Acc) end.
        run() ->
            ok = erlang:load_nif("{}", 0),
            Me = self(),
            Big = {{lists:seq(1, 300), list_to_binary(lists:duplicate(100, 7)), #{{a => 1, b => [x]}}}},
            T1 = send_copy(Me, Big),
            T2 = send_copy(Me, atom),
            Echo = spawn(fun() -> receive M -> Me ! {{echo, M}} end end),
            T3 = send_copy(Echo, Big),
            Echoed = receive {{echo, E}} -> E after 2000 -> timeout end,
            Dead = spawn(fun() -> ok end),
            MRef = erlang:monitor(process, Dead),
            receive {{'DOWN', MRef, _, _, _}} -> ok end,
            T4 = send_copy(Dead, Big),
            Own = drain([]),
            N1 = send_env(Me, 50),
            N2 = send_env(Dead, 5),
            Env = drain([]),
            {{T1, T2, T3, T4, Echoed =:= Big, Own =:= [Big, atom], N1, N2, length(Env), lists:last(Env)}}."#,
        dir.join("nif_send_copy").display()
    );
    compile_beam(&erl, &dir, "nif_send_copy", &source);
    let expected = reference(&erl, "nif_send_copy");
    let actual = scheduled(&dir, "nif_send_copy");
    similar_asserts::assert_eq!(actual, expected, "nif_send_copy:run/0");
    let _ = std::fs::remove_dir_all(&dir);
}
