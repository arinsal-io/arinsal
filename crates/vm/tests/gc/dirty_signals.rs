//! Signals to processes executing long dirty C NIFs are handled by the dirty signal
//! handler processes while the NIF runs, against erl 29.1.1.

use arinsal_difftest::child::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use arinsal_difftest::{CallOptions, CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::{Term, global_atoms};

const NIF_SOURCE: &str = r#"
#include <unistd.h>
#include "erl_nif.h"

static ERL_NIF_TERM sleep_type(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
    int ms;
    (void)argc;
    if (!enif_get_int(env, argv[0], &ms))
        return enif_make_badarg(env);
    usleep(ms * 1000);
    return enif_make_tuple2(env, enif_make_int(env, enif_thread_type()), argv[0]);
}
static ERL_NIF_TERM alive_wait(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
    int ms, waited = 0;
    ErlNifPid to;
    (void)argc;
    if (!enif_get_int(env, argv[0], &ms) || !enif_get_local_pid(env, argv[1], &to))
        return enif_make_badarg(env);
    /* DIRTY_RUNNING is set when a dirty scheduler claims the process, before it locks the
     * process and calls the NIF; a kill handled in between exits the process without ever
     * running this NIF (erl_process.c erts_schedule: EXITING at dirty schedule-in). Tell the
     * test the NIF runs. */
    {
        ErlNifEnv *start_env = enif_alloc_env();
        enif_send(NULL, &to, start_env, enif_make_atom(start_env, "nif_started"));
        enif_free_env(start_env);
    }
    while (waited < ms && enif_is_current_process_alive(env)) {
        usleep(10000);
        waited += 10;
    }
    if (!enif_is_current_process_alive(env)) {
        ErlNifEnv *msg_env = enif_alloc_env();
        enif_send(NULL, &to, msg_env, enif_make_atom(msg_env, "noticed_exit"));
        enif_free_env(msg_env);
    }
    return enif_make_int(env, waited);
}
/* Builds its result on the process heap, then sleeps while signals arrive. */
static ERL_NIF_TERM build_sleep(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
    ERL_NIF_TERM list = enif_make_list(env, 0);
    ErlNifPid to;
    int ms, i;
    (void)argc;
    if (!enif_get_int(env, argv[0], &ms) || !enif_get_local_pid(env, argv[1], &to))
        return enif_make_badarg(env);
    for (i = 200; i > 0; i--)
        list = enif_make_list_cell(env, enif_make_int(env, i), list);
    {
        ErlNifEnv *msg_env = enif_alloc_env();
        enif_send(NULL, &to, msg_env, enif_make_atom(msg_env, "nif_built"));
        enif_free_env(msg_env);
    }
    usleep(ms * 1000);
    return list;
}
static ERL_NIF_TERM tracer_enabled(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc;
    (void)argv;
    return enif_make_atom(env, "trace");
}
/* erl_tracer trace/5 with the receiver of the events as the tracer state. */
static ERL_NIF_TERM tracer_trace(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
    ErlNifPid to;
    (void)argc;
    if (enif_get_local_pid(env, argv[1], &to)) {
        ERL_NIF_TERM message =
            enif_make_tuple4(env, enif_make_atom(env, "module_trace"), argv[2], argv[0], argv[3]);
        enif_send(env, &to, NULL, enif_make_tuple2(env, message, enif_make_atom(env, "copied")));
        ErlNifEnv* msg_env = enif_alloc_env();
        ERL_NIF_TERM transferred = enif_make_tuple2(msg_env, enif_make_copy(msg_env, message),
                                                    enif_make_atom(msg_env, "transferred"));
        enif_send(env, &to, msg_env, transferred);
        enif_free_env(msg_env);
    }
    return enif_make_atom(env, "ok");
}
static ErlNifFunc funcs[] = {
    {"enabled", 3, tracer_enabled},
    {"trace", 5, tracer_trace, ERL_NIF_DIRTY_JOB_CPU_BOUND},
    {"cpu_build_sleep", 2, build_sleep, ERL_NIF_DIRTY_JOB_CPU_BOUND},
    {"io_build_sleep", 2, build_sleep, ERL_NIF_DIRTY_JOB_IO_BOUND},
    {"cpu_alive_wait", 2, alive_wait, ERL_NIF_DIRTY_JOB_CPU_BOUND},
    {"io_alive_wait", 2, alive_wait, ERL_NIF_DIRTY_JOB_IO_BOUND},
    {"cpu_sleep", 1, sleep_type, ERL_NIF_DIRTY_JOB_CPU_BOUND},
    {"io_sleep", 1, sleep_type, ERL_NIF_DIRTY_JOB_IO_BOUND},
};
ERL_NIF_INIT(dirty_signals, funcs, NULL, NULL, NULL, NULL)
"#;

const ERL_SOURCE: &str = r#"
-module(dirty_signals).
-export([enabled/3, trace/5, cpu_build_sleep/2, io_build_sleep/2, run/1, run/2, cpu_sleep/1, io_sleep/1, cpu_alive_wait/2, io_alive_wait/2]).
-nifs([cpu_sleep/1, io_sleep/1, cpu_alive_wait/2, io_alive_wait/2, enabled/3, trace/5,
       cpu_build_sleep/2, io_build_sleep/2]).

sleep_ms() -> 1500.

run(Path, Case) ->
    case erlang:load_nif(Path, []) of
        ok -> ok;
        {error, {reload, _}} -> ok
    end,
    process_flag(trap_exit, true),
    Cpu = fun cpu_sleep/1,
    Io = fun io_sleep/1,
    case Case of
        exit_kill -> {exit_kill(Cpu), exit_kill(Io)};
        info -> {info(Cpu), info(Io)};
        group_leader -> {group_leader_change(Cpu), group_leader_change(Io)};
        link_monitor -> {link_monitor(Cpu), link_monitor(Io)};
        exit_trapped -> {exit_trapped(Cpu), exit_trapped(Io)};
        high_priority -> priority(Cpu, high);
        max_priority -> priority(Cpu, max);
        alive_check -> {alive_check(fun cpu_alive_wait/2), alive_check(fun io_alive_wait/2)};
        queued_status -> queued_status(fun cpu_sleep/1);
        converted -> {converted(Cpu), converted(Io)};
        module_traced ->
            {module_traced(fun cpu_build_sleep/2), module_traced(fun io_build_sleep/2), module_call_traced()}
    end.

start(Sleep) -> start(Sleep, fun() -> ok end).

start(Sleep, Setup) ->
    Me = self(),
    P = spawn(fun() ->
                      Setup(),
                      Me ! {started, self()},
                      R = Sleep(sleep_ms()),
                      Me ! {slept, self(), R},
                      receive stop -> ok end
              end),
    receive {started, P} -> ok end,
    wait_dirty(P),
    P.

wait_dirty(P) ->
    case erts_internal:is_process_executing_dirty(P) of
        true -> ok;
        false -> receive after 1 -> wait_dirty(P) end
    end.

now_ms() -> erlang:monotonic_time(millisecond).

%% A reply that had to wait for the dirty NIF to return would take ~sleep_ms().
fast(T0) -> now_ms() - T0 < sleep_ms() div 2.

slept(P) ->
    R = receive {slept, P, X} -> X after 60000 -> timeout end,
    P ! stop,
    R.

exit_kill(Sleep) ->
    P = start(Sleep),
    M = monitor(process, P),
    T0 = now_ms(),
    exit(P, kill),
    Down = receive {'DOWN', M, process, P, R} -> R after 60000 -> timeout end,
    {Down, fast(T0), is_process_alive(P)}.

info(Sleep) ->
    P = start(Sleep),
    T0 = now_ms(),
    %% `status` is not compared here: a process executing the NIF answers `running`
    %% (ERTS_PSFLG_DIRTY_RUNNING) on OTP and Arinsal alike, see `queued_status/1`.
    Info = process_info(P, [trap_exit, priority, message_queue_len, links]),
    Fast = fast(T0),
    {Info, Fast, slept(P)}.

%% Every dirty CPU scheduler that is online sleeps in a NIF (with fewer CPUs than schedulers some
%% are offline, and a process that waits for its turn would outlive the sleep of the others), so
%% the next NIF call waits in the dirty queue:
%% that process is queued for a dirty scheduler and not executing, which erts reports as
%% `runnable` (ERTS_PSFLG_DIRTY_ACTIVE_SYS, erl_process.c:9305).
queued_status(Sleep) ->
    Me = self(),
    Busy = [spawn(fun() -> Me ! {busy_started, self()}, Sleep(sleep_ms()), Me ! {busy_done, self()} end)
            || _ <- lists:seq(1, erlang:system_info(dirty_cpu_schedulers_online))],
    [receive {busy_started, B} -> ok end || B <- Busy],
    [wait_dirty(B) || B <- Busy],
    Q = spawn(fun() -> Sleep(sleep_ms()), Me ! {queued_done, self()} end),
    Status = sample_runnable(Q, now_ms() + sleep_ms() div 2),
    receive {queued_done, Q} -> ok after 60000 -> timeout end,
    [receive {busy_done, B} -> ok after 60000 -> timeout end || B <- Busy],
    Status.

sample_runnable(Q, Deadline) ->
    {status, Status} = process_info(Q, status),
    case Status of
        runnable -> runnable;
        _ ->
            case now_ms() < Deadline of
                true -> receive after 1 -> sample_runnable(Q, Deadline) end;
                false -> {last, Status}
            end
    end.

group_leader_change(Sleep) ->
    New = spawn(fun() -> receive stop -> ok end end),
    P = start(Sleep),
    T0 = now_ms(),
    Set = group_leader(New, P),
    {group_leader, G} = process_info(P, group_leader),
    Fast = fast(T0),
    R = slept(P),
    New ! stop,
    {Set, G =:= New, Fast, R}.

link_monitor(Sleep) ->
    P = start(Sleep),
    T0 = now_ms(),
    Linked = link(P),
    M = monitor(process, P),
    {links, Links} = process_info(P, links),
    Fast = fast(T0),
    exit(P, boom),
    Exit = receive {'EXIT', P, R1} -> R1 after 60000 -> timeout end,
    Down = receive {'DOWN', M, process, P, R2} -> R2 after 60000 -> timeout end,
    {Linked, Links =:= [self()], Fast, Exit, Down, fast(T0)}.

exit_trapped(Sleep) ->
    P = start(Sleep, fun() -> process_flag(trap_exit, true) end),
    T0 = now_ms(),
    exit(P, hello),
    {message_queue_len, Len} = process_info(P, message_queue_len),
    Fast = fast(T0),
    M = monitor(process, P),
    R = slept(P),
    Down = receive {'DOWN', M, process, P, Why} -> Why after 60000 -> timeout end,
    {Len, Fast, R, Down}.

priority(Sleep, Priority) ->
    P = start(Sleep, fun() -> process_flag(priority, Priority) end),
    T0 = now_ms(),
    Info = process_info(P, priority),
    Fast = fast(T0),
    {Info, Fast, slept(P)}.

%% enif_is_current_process_alive/1 turns false in a dirty NIF once its process is killed.
alive_check(Wait) ->
    Me = self(),
    P = spawn(fun() -> Me ! {started, self()}, Wait(60000, Me) end),
    receive {started, P} -> ok end,
    %% Not wait_dirty/1: a process marked DIRTY_RUNNING may not have started its NIF yet.
    receive nif_started -> ok after 5000 -> exit(nif_not_started) end,
    T0 = now_ms(),
    exit(P, kill),
    %% The NIF polls until the kill is seen, so its budget only bounds a lost exit signal;
    %% a short one made the NIF return alive when the kill was delayed by machine load.
    receive noticed_exit -> fast(T0) after 120000 -> timeout end.

%% Signals that become messages while the NIF runs must not use the heap the NIF builds its
%% result on (erts allocates them in heap fragments): the NIF result and every message must
%% arrive intact. One signal per process, so each conversion is checked on its own.
converted(Sleep) ->
    [converted(Sleep, Case)
     || Case <- [down, down_compound, down_tag, down_name, exit_compound, alive,
                 traced, traced_match_spec]].

converted(Sleep, Case) ->
    Me = self(),
    Q = spawn(fun() -> receive {stop, Why} -> exit(Why) end end),
    Name = dirty_signals_q,
    true = register(Name, Q),
    P = spawn(fun() ->
                      process_flag(trap_exit, true),
                      Check = converted_setup(Case, Q, Name),
                      Me ! {started, self()},
                      R = Sleep(sleep_ms()),
                      Filler = lists:seq(1, 100),
                      Me ! {done, self(), R, Check(), lists:sum(Filler)}
              end),
    receive {started, P} -> ok end,
    wait_dirty(P),
    Reason = case Case of
                 down_compound -> {gone, [1, 2, 3], <<"reason">>};
                 exit_compound -> {gone, [1, 2, 3], <<"reason">>};
                 _ -> gone
             end,
    Stop = monitor(process, Q),
    %% The reply to an is_alive request, and the receive trace events of a signal, are built
    %% by the dirty process itself. A message sent first makes is_alive a request signal.
    Alive = case Case of
                alive -> P ! noise, is_process_alive(P);
                traced -> receive_traced(P, true);
                traced_match_spec ->
                    erlang:trace_pattern('receive', [{['_', '_', '_'], [], [{message, {{extra, '$_'}}}]}], []),
                    Traced = receive_traced(P, true),
                    erlang:trace_pattern('receive', true, []),
                    Traced;
                _ -> false
            end,
    Q ! {stop, Reason},
    receive {'DOWN', Stop, _, _, _} -> ok end,
    receive {done, P, R, Got, Sum} -> {Case, Alive, R, Got, Sum}
    after 60000 -> {Case, timeout}
    end.

converted_setup(down, Q, _) -> down_check(monitor(process, Q), 'DOWN');
converted_setup(down_compound, Q, _) -> down_check(monitor(process, Q), 'DOWN');
converted_setup(down_tag, Q, _) ->
    Tag = {my_down, [tag]},
    down_check(monitor(process, Q, [{tag, Tag}]), Tag);
converted_setup(down_name, _, Name) -> down_check(monitor(process, Name), 'DOWN');
converted_setup(exit_compound, Q, _) ->
    link(Q),
    fun() -> receive {'EXIT', Q, Why} -> Why after 60000 -> timeout end end;
converted_setup(Case, _, _) when Case =:= alive; Case =:= traced; Case =:= traced_match_spec ->
    fun() -> ok end.

receive_traced(P, Timestamp) ->
    1 = erlang:trace(P, Timestamp, ['receive', timestamp]),
    P ! hello,
    %% A signal that is not a message, so the dirty signal handler runs.
    M = monitor(process, P),
    Event = receive
                {trace_ts, P, 'receive', hello, {Mega, _, _}} -> {event, is_integer(Mega)};
                {trace_ts, P, 'receive', hello, {extra, [Node, From, Msg]}, {Mega, _, _}} ->
                    {event, Node =:= node(), is_pid(From), Msg, is_integer(Mega)}
            after 60000 -> no_event
            end,
    demonitor(M, [flush]),
    1 = erlang:trace(P, false, ['receive', timestamp]),
    Event.

%% A tracer module's callbacks for signals of a dirty process run without its heap: the terms
%% the NIF built before the signals arrived stay intact.
module_traced(Build) ->
    Me = self(),
    P = spawn(fun() ->
                      R = Build(sleep_ms(), Me),
                      Me ! {done, self(), R =:= lists:seq(1, 200)}
              end),
    receive nif_built -> ok end,
    1 = erlang:trace(P, true, ['receive', {tracer, dirty_signals, Me}]),
    P ! hello,
    M = monitor(process, P),
    Events = [receive {{module_trace, P, 'receive', hello}, Type} -> Type
              after 60000 -> no_event end || _ <- [1,2]],
    receive
        {done, P, Intact} -> demonitor(M, [flush]), {Events, Intact}
    after 60000 -> {Events, timeout}
    end.

%% The same tracer callback runs synchronously on the calling process, even though its
%% ordinary Erlang entry is declared as a dirty NIF.
module_call_traced() ->
    Parent = self(),
    Pid = spawn(fun() -> receive go -> Parent ! {done, self(), traced_call(hello)} end end),
    1 = erlang:trace(Pid, true, [call, {tracer, dirty_signals, Parent}]),
    1 = erlang:trace_pattern({dirty_signals, traced_call, 1}, true, [local]),
    Pid ! go,
    Events = [receive {{module_trace, Pid, call, {dirty_signals, traced_call, [hello]}}, Type} -> Type
              after 60000 -> no_event end || _ <- [1,2]],
    receive {done, Pid, Value} -> {Events, Value} after 60000 -> {Events, timeout} end.

traced_call(Value) -> Value.

down_check(M, Tag) ->
    fun() -> receive {Tag, M, process, From, Why} -> {name_or_pid(From), Why} after 60000 -> timeout end end.

name_or_pid(Pid) when is_pid(Pid) -> pid;
name_or_pid({Name, Node}) -> {Name, Node =:= node()}.

cpu_alive_wait(_, _) -> erlang:nif_error(undef).
io_alive_wait(_, _) -> erlang:nif_error(undef).
cpu_sleep(_) -> erlang:nif_error(undef).
cpu_build_sleep(_, _) -> erlang:nif_error(undef).
io_build_sleep(_, _) -> erlang:nif_error(undef).
enabled(_, _, _) -> erlang:nif_error(undef).
trace(_, _, _, _, _) -> erlang:nif_error(undef).
io_sleep(_) -> erlang:nif_error(undef).
"#;

fn otp_include() -> PathBuf {
    let output = Command::new("erl")
        .args([
            "-noshell",
            "-eval",
            "io:format(\"~s\",[code:root_dir()]),halt().",
        ])
        .output_polled()
        .expect("erl on PATH");
    PathBuf::from(String::from_utf8(output.stdout).unwrap()).join("usr/include")
}

fn compile_so(dir: &Path, name: &str, source: &str) -> PathBuf {
    let source_path = dir.join(format!("{name}.c"));
    let object = dir.join(name);
    std::fs::write(&source_path, source).unwrap();
    let status = Command::new("cc")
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

#[test]
fn signals_to_long_dirty_nifs_are_handled_while_they_run() {
    let module = "dirty_signals";
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping dirty signal differential test");
        return;
    };
    let dir = std::env::temp_dir().join(format!("arinsal-dirtysig-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(&dir).unwrap();
    let object = compile_so(&dir, module, NIF_SOURCE);
    let source = format!(
        "{ERL_SOURCE}\nrun(Case) -> run(\"{}\", Case).\n",
        object.display()
    );
    let bytes = erl.compile_named(module, &source, &[]).unwrap();
    std::fs::write(dir.join(format!("{module}.beam")), &bytes).unwrap();
    erl.load(module, &bytes).unwrap();
    // One call per case; each takes ~2 x sleep_ms() on a quiet machine, so the reference node's
    // default 5 s call budget is too tight when erl itself runs slowly on a loaded machine.
    let opts = CallOptions {
        timeout_ms: Some(300_000),
        ..CallOptions::default()
    };
    for case in [
        "exit_kill",
        "info",
        "group_leader",
        "link_monitor",
        "exit_trapped",
        "high_priority",
        "max_priority",
        "alive_check",
        "queued_status",
        "converted",
        "module_traced",
    ] {
        // Dirty scheduler wake-ups and each long NIF take seconds under machine load.
        let expected = match erl
            .call_opts(module, "run", &[OwnedTerm::Atom(case.into())], &opts)
            .result
        {
            CallResult::Ok(term) => term,
            other => panic!("{module}:run({case}) on erl: {other:?}"),
        };
        let mut vm = crate::common::node_with_dir(&dir);
        let arg = Term::atom(global_atoms().intern(case).unwrap());
        let actual = match vm.eval_scheduled(module, "run", &[arg], 4) {
            Ok(result) => result.term,
            Err(error) => panic!("{module}:run({case}) failed on Arinsal: {error}"),
        };
        similar_asserts::assert_eq!(actual, expected, "{module}:run({case})");
        if case == "queued_status" {
            // The sampled process must have been seen queued, not after its NIF ran.
            similar_asserts::assert_eq!(
                actual,
                OwnedTerm::Atom("runnable".into()),
                "queued status on OTP and Arinsal"
            );
        }
    }
    drop(std::fs::remove_dir_all(&dir));
}
