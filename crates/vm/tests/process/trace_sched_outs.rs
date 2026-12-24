//! A process traced with the `running` flag reports the same `in` and `out` events, with the same
//! function in each, as in erts: one `out`/`in` pair per slice that is really used up, per
//! trapped BIF slice and per receive wait, and none for anything else. Compared with erl.
//!
//! Regression: the first `in` of a spawned process carried `0` instead of its initial function.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;

const MODULE: &str = "trace_sched_outs";
const CASES: &[&str] = &[
    "empty",
    "loop",
    "loop_y",
    "member_y",
    "recv_wait",
    "send",
    "mixed",
    "ext_loop",
    "spawned_reverse",
];

const SOURCE: &str = r#"-module(trace_sched_outs).
-export([run/1]).

%% The `in`/`out` events of a traced child doing a fixed workload, as text.
%%   loop, member, ...  the child traces itself; a `_y` suffix starts the slice afresh first
%%   ext_...            the parent traces the child before it starts the work
%%   spawned_reverse    a list copied into a child by spawn, reversed by a trapping BIF
run(spawned_reverse) ->
    Me = self(),
    L = lists:seq(1, 800000),
    %% erl_process.c (erl_create_process, erts_schedule): inherit tracing before
    %% the child is runnable, so its first 'in' still sees the initial apply/2 MFA.
    1 = erlang:trace(Me, true, [set_on_first_spawn, running, {tracer, Me}]),
    {Pid, Mon} = spawn_opt(fun() -> lists:reverse(L, []), ok end,
                           [monitor, {min_heap_size, 4000000}]),
    1 = erlang:trace(Me, false, [running]),
    events(Pid, Mon);
run(Case) ->
    Me = self(),
    {Pid, Mon} = spawn_monitor(fun() -> child(Me, Case) end),
    case parse(Case) of
        {_, ext} ->
            receive {ready, Pid} -> ok end,
            erlang:trace(Pid, true, [running, {tracer, Me}]),
            Pid ! go;
        _ -> ok
    end,
    events(Pid, Mon).

events(Pid, Mon) ->
    iolist_to_binary(lists:join(" ", [fmt(E) || E <- collect(Pid, Mon, [])])).

collect(Pid, End, Acc) ->
    receive
        {trace, Pid, in, MFA} -> collect(Pid, End, [{in, MFA} | Acc]);
        {trace, Pid, out, MFA = {trace_sched_outs, wait_for_go, 0}} ->
            Pid ! go,
            collect(Pid, End, [{out, MFA} | Acc]);
        {trace, Pid, out, MFA} -> collect(Pid, End, [{out, MFA} | Acc]);
        {trace, Pid, _, _} -> collect(Pid, End, Acc);
        {'DOWN', End, process, Pid, normal} ->
            %% erl_bif_trace.c (erts_internal_trace_3, trace_delivered_1):
            %% clearing the child's flag can yield with running tracing still
            %% enabled. Drain from the tracer once the child's work has ended.
            collect(Pid, erlang:trace_delivered(Pid), Acc);
        {trace_delivered, Pid, End} -> lists:reverse(Acc)
    end.

fmt({Dir, {M, F, A}}) -> io_lib:format("~s:~s:~s/~w", [Dir, M, F, A]);
fmt({Dir, Other}) -> io_lib:format("~s:~w", [Dir, Other]).

child(Tracer, Case) ->
    {Kind, Mode} = parse(Case),
    Data = data(Kind),
    case Mode of
        ext ->
            Tracer ! {ready, self()},
            receive go -> ok end,
            work(Kind, Data);
        yield ->
            erlang:yield(),
            self_traced(Tracer, Kind, Data);
        plain ->
            self_traced(Tracer, Kind, Data)
    end.

self_traced(Tracer, Kind, Data) ->
    erlang:trace(self(), true, [running, {tracer, Tracer}]),
    work(Kind, Data).

parse(Case) ->
    case atom_to_list(Case) of
        "ext_" ++ Rest -> {list_to_atom(Rest), ext};
        Name ->
            case lists:reverse(Name) of
                "y_" ++ Base -> {list_to_atom(lists:reverse(Base)), yield};
                _ -> {Case, plain}
            end
    end.

data(member) -> lists:seq(1, 1000000);
data(_) -> [].

work(empty, _) -> ok;
work(loop, _) -> loop(200000);
work(member, L) -> false = lists:member(x, L), ok;
work(recv_wait, _) -> wait_for_go();
work(send, _) ->
    Me = self(),
    Me ! a, Me ! b,
    P = spawn(fun() -> receive _ -> ok end end),
    P ! hello,
    receive a -> ok end,
    receive b -> ok end,
    ok;
work(mixed, _) ->
    loop(100000),
    Me = self(),
    wait_for_go(),
    Me ! x,
    loop(100000),
    ok.

%% The tracer sends go on the wait's 'out' so the message cannot arrive before the wait.
wait_for_go() -> receive go -> ok end.

loop(0) -> ok;
loop(N) -> loop(N - 1).
"#;

/// The trace text of a case. erl 29.1.1 itself reports the wait for `go` twice in about one run
/// of a hundred, so a wait reported twice in a row counts as one.
fn trace_text(term: OwnedTerm) -> String {
    const WAIT: &str = "out:trace_sched_outs:wait_for_go/0 in:trace_sched_outs:wait_for_go/0";
    let OwnedTerm::Binary(ref bytes) = term else {
        panic!("expected trace text, got {term:?}");
    };
    std::str::from_utf8(bytes)
        .expect("UTF-8 trace text")
        .replace(&format!("{WAIT} {WAIT}"), WAIT)
}

#[test]
fn running_trace_reports_the_erts_in_and_out_events() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping trace_sched_outs differential test");
        return;
    };
    let beam = reference
        .compile_named(MODULE, SOURCE, &[])
        .expect("compile trace_sched_outs");
    reference.load(MODULE, &beam).expect("load into erl");
    let expected: Vec<_> = CASES
        .iter()
        .map(
            |case| match reference.call(MODULE, "run", &[OwnedTerm::Atom((*case).into())]) {
                CallResult::Ok(term) => (*case, trace_text(term)),
                other => panic!("{MODULE}:run({case}) on erl: {other:?}"),
            },
        )
        .collect();

    let actual: Vec<_> = CASES
        .iter()
        .map(|case| {
            let term = crate::common::peer_eval(&[], &[&beam], &format!("{MODULE}:run('{case}')"));
            (*case, trace_text(term))
        })
        .collect();

    similar_asserts::assert_eq!(actual, expected);
}
