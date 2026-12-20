//! Beyond erts: a region that schedules out resumes in its own code.
//!
//! A worker module (compiled from source at run time, so the harness can load it again) has a
//! loop over a list (`sum/2`), a body recursion that builds a list (`cat/2`, run as a loop
//! whose returns schedule out in the region and resume there) and a binary scan (`scan/2`).
//! On one scheduler (`+S 1`), a high-priority sampler that traces the worker's `running` and `procs`
//! events from its spawn reads `process_info/2` at every schedule-out; the samples, the trace
//! events and the results equal erl 29.1.1's. Then the worker is suspended at a schedule-out in its returns
//! and, while suspended: collected, given `call_count` on the loop (which unlinks its region),
//! given a local trace pattern (a breakpoint, which unlinks it too; no process is traced, so
//! erl runs on unchanged), its module loaded again
//! (`check_process_code` and `soft_purge` while it runs old code, then after it ends), and
//! purged (the worker is killed). `max_heap_size` kills across the returns end the run. An
//! Arinsal-only probe shows that the worker was suspended in region code and that an unlink
//! moved it to the baseline; several workers suspended in it all move. Each part runs in its
//! own pair of nodes, so no one run is long.

use arinsal_etf::OwnedTerm;

const RESUME_SOURCE: &str = r#"
-module(tier2_resume).
-export([run/1]).

-define(W, tier2_resume_w).

w_source() -> "
-module(tier2_resume_w).
-export([sum/2, cat/2, scan/2]).

sum([], A) -> A;
sum([H | T], A) -> sum(T, A + H).

cat([], L) -> L;
cat([H | T], L) -> [H | cat(T, L)].

scan(<<>>, N) -> N;
scan(<<B, R/binary>>, N) when B > 100 -> scan(R, N + 1);
scan(<<_, R/binary>>, N) -> scan(R, N).
".

%% Loads the worker module again through the tier-2 load barrier: on Arinsal its three loops
%% are requested as hot functions and the barrier returns those with a region once the compiler
%% thread served them (erl: `none`).
load_w() ->
    tier2_sync:install(fun load_raw/0, [{?W, sum, 2}, {?W, cat, 2}, {?W, scan, 2}]).

load_raw() ->
    {ok, Toks, _} = erl_scan:string(w_source()),
    {ok, Mod, Bin} = compile:forms(forms(Toks, [], []), [binary, report_errors]),
    {module, Mod} = code:load_binary(Mod, "tier2_resume_w.erl", Bin).

forms([{dot, _} = D | T], Cur, Acc) ->
    {ok, F} = erl_parse:parse_form(lists:reverse([D | Cur])),
    forms(T, [], [F | Acc]);
forms([Tok | T], Cur, Acc) -> forms(T, [Tok | Cur], Acc);
forms([], [], Acc) -> lists:reverse(Acc).

%% A local trace pattern on `cat/2`: a breakpoint in its code, which unlinks its region on
%% Arinsal. No process is traced, so it changes nothing the workers do.
trace_on() ->
    1 = erlang:trace_pattern({?W, cat, 2}, true, [local]),
    ok.

trace_off() ->
    erlang:trace_pattern({?W, cat, 2}, false, [local]).

%% Locations without the file: the two nodes compile the fixture in different directories.
strip(St) -> [{M, F, A, proplists:get_value(line, Loc)} || {M, F, A, Loc} <- St].

info(W) ->
    case process_info(W, [current_function, current_location, current_stacktrace, stack_size,
                          heap_size, reductions, status]) of
        undefined -> undefined;
        [{current_function, Cf}, {current_location, Cl}, {current_stacktrace, St},
         {stack_size, S}, {heap_size, H}, {reductions, R}, {status, Status}] ->
            {Cf, hd(strip([Cl])), strip(St), S, H, {reductions, R}, Status}
    end.

%% Run with `+S 1`: the sampler, at high priority, reads the worker before it runs again.
run(samples) ->
    load_w(),
    Bin = list_to_binary([I rem 251 || I <- lists:seq(1, 300000)]),
    [{F, samples(F, Args)} || {F, Args} <- [{sum, [lists:seq(1, 300000), 0]},
                                            {cat, [lists:seq(1, 40000), []]},
                                            {scan, [Bin, 0]}]];
run({suspended, Action}) ->
    suspended(Action);
run({parked, N}) ->
    parked(N);
run(kills) ->
    load_w(),
    [heap_kill(S) || S <- lists:seq(580000, 720000, 10000)].

%% A worker on `F(Args)` that waits for `go`, its `running` traced from its spawn: erl_process.c
%% (erl_create_process) gives it the flags of `set_on_first_spawn` before it is runnable, so
%% its first `in` is at the initial `erlang:apply/2` whenever it is scheduled. `procs` is set
%% after the spawn: the worker sends no `procs` event before `go`.
samples(F, Args) ->
    Self = self(),
    1 = erlang:trace(Self, true, [set_on_first_spawn, running]),
    {W, Ref} = spawn_opt(fun() ->
        receive go -> ok end,
        Self ! {self(), erlang:phash2(apply(?W, F, Args))}
    end, [monitor]),
    1 = erlang:trace(Self, false, [running]),
    1 = erlang:trace(W, true, [procs]),
    Prio = process_flag(priority, high),
    Res = collect(W, Ref, []),
    process_flag(priority, Prio),
    Res.

%% The worker's first `out` is its wait for `go`: sent after that sample, it cannot arrive
%% before the wait.
collect(W, Ref, Acc) ->
    receive
        {trace, W, out, Mfa} ->
            Info = info(W),
            [W ! go || not lists:keymember(out, 1, Acc)],
            collect(W, Ref, [{out, Mfa, Info} | Acc]);
        {trace, W, in, Mfa} -> collect(W, Ref, [{in, Mfa} | Acc]);
        {trace, W, Event, _} -> collect(W, Ref, [Event | Acc]);
        {trace, W, Event, _, _} -> collect(W, Ref, [Event | Acc]);
        {W, Hash} -> collect(W, Ref, [{result, Hash} | Acc]);
        {'DOWN', Ref, process, W, Why} ->
            T = erlang:trace_delivered(W),
            receive {trace_delivered, W, T} -> ok end,
            drain(W, [{down, Why} | Acc])
    end.

drain(W, Acc) ->
    receive
        {trace, W, out, Mfa} -> drain(W, [{out, Mfa} | Acc]);
        {trace, W, in, Mfa} -> drain(W, [{in, Mfa} | Acc]);
        {trace, W, Event, _} -> drain(W, [Event | Acc]);
        {trace, W, Event, _, _} -> drain(W, [Event | Acc]);
        {W, Hash} -> drain(W, [{result, Hash} | Acc])
    after 0 -> lists:reverse(Acc)
    end.

%% The worker on `cat/2`, suspended in its returns (its stack well below the deepest seen),
%% then `Action` on it while it is suspended. The worker's `running` is traced from its spawn
%% and this process, at high priority on the one scheduler, reads its stack at every
%% schedule-out before it runs again: it is suspended at the first schedule-out of its returns
%% past the mark, never after its returns (in `erlang:phash2/1`, which yields with collection
%% disabled, so a `garbage_collect/1` request would wait for the end of a suspended call).
suspended(Action) ->
    Installed = load_w(),
    Self = self(),
    1 = erlang:trace(Self, true, [set_on_first_spawn, running]),
    {W, Ref} = spawn_opt(fun() ->
        Self ! {self(), erlang:phash2(?W:cat(lists:seq(1, 1000000), []))}
    end, [monitor]),
    1 = erlang:trace(Self, false, [running]),
    Prio = process_flag(priority, high),
    Seen = until_returns(W, 0),
    process_flag(priority, Prio),
    1 = erlang:trace(W, false, [running]),
    flush_trace(W),
    Before = probe(W),
    During = act(Action, W),
    After = settled(Action, W),
    %% A purge kills the worker.
    try erlang:resume_process(W) catch error:badarg -> gone end,
    Res = receive {W, Hash} -> {result, Hash}; {'DOWN', Ref, _, _, Why} -> {down, Why} end,
    receive {'DOWN', Ref, _, _, _} -> ok after 0 -> ok end,
    {{Seen, During, Res, after_end(Action)}, {Installed, Before, After}}.

%% `N` workers on `cat/2`, each suspended in its returns as in `suspended/1`, among enough idle
%% processes that the resume scan walks the process table in several reduction budgets; then
%% the region unlinked while all of them are suspended in it, and the workers resumed.
parked(N) ->
    Installed = load_w(),
    Idle = [spawn(fun() -> receive stop -> ok end end) || _ <- lists:seq(1, 20000)],
    Ws = [park() || _ <- lists:seq(1, N)],
    Before = [probe(W) || {W, _, _} <- Ws],
    trace_on(),
    After = [settled(trace, W) || {W, _, _} <- Ws],
    [true = erlang:resume_process(W) || {W, _, _} <- Ws],
    Res = [receive {W, Hash} -> {result, Hash}; {'DOWN', Ref, _, _, Why} -> {down, Why} end
           || {W, Ref, _} <- Ws],
    [I ! stop || I <- Idle],
    {{[Seen || {_, _, Seen} <- Ws], Res, trace_off()}, {Installed, Before, After}}.

park() ->
    Self = self(),
    1 = erlang:trace(Self, true, [set_on_first_spawn, running]),
    {W, Ref} = spawn_opt(fun() ->
        Self ! {self(), erlang:phash2(?W:cat(lists:seq(1, 400000), []))}
    end, [monitor]),
    1 = erlang:trace(Self, false, [running]),
    Prio = process_flag(priority, high),
    Seen = until_returns(W, 0),
    process_flag(priority, Prio),
    1 = erlang:trace(W, false, [running]),
    flush_trace(W),
    {W, Ref, Seen}.

%% Arinsal only: whether the worker will resume in region code (erl: `erl`). The load barrier
%% enabled the internal state; erl has no `tier2` state.
probe(W) ->
    case tier2() of
        true -> erts_debug:get_internal_state({tier2_resume_point, W});
        false -> erl
    end.

tier2() ->
    try erts_debug:get_internal_state(tier2) of _ -> true catch error:badarg -> false end.

%% An unlink moves the worker out of the region after thread progress (a later-op): the probe
%% once it did. Nothing else moves it. Each wait is for that event, not a time.
settled(Action, W) when Action =:= count; Action =:= trace ->
    case probe(W) of
        true -> receive after 1 -> settled(Action, W) end;
        Other -> Other
    end;
settled(_, W) ->
    probe(W).

until_returns(W, Max) ->
    receive
        {trace, W, out, _} ->
            {stack_size, S} = process_info(W, stack_size),
            case S < Max - 200000 of
                true ->
                    true = erlang:suspend_process(W),
                    common(W, Max);
                false ->
                    until_returns(W, max(S, Max))
            end;
        {trace, W, in, _} ->
            until_returns(W, Max)
    end.

flush_trace(W) ->
    T = erlang:trace_delivered(W),
    receive {trace_delivered, W, T} -> ok end,
    flush_trace_msgs(W).

flush_trace_msgs(W) ->
    receive {trace, W, _, _} -> flush_trace_msgs(W) after 0 -> ok end.

%% What every suspension point in the returns shows.
common(W, Max) ->
    case info(W) of
        {Cf, Cl, St, S, _H, _R, Status} -> {Cf, Cl, St, S > 0 andalso S < Max, Status};
        undefined -> undefined
    end.

act(gc, W) ->
    {erlang:garbage_collect(W), common(W, 1 bsl 40)};
act(count, W) ->
    erlang:trace_pattern({?W, cat, 2}, true, [call_count]),
    common(W, 1 bsl 40);
act(trace, W) ->
    trace_on(),
    common(W, 1 bsl 40);
act(reload, W) ->
    load_w(),
    {erlang:check_process_code(W, ?W), code:soft_purge(?W), common(W, 1 bsl 40)};
act(purge, W) ->
    load_w(),
    {code:purge(?W), common(W, 1 bsl 40)}.

after_end(count) ->
    C = erlang:trace_info({?W, cat, 2}, call_count),
    erlang:trace_pattern({?W, cat, 2}, false, [call_count]),
    C;
after_end(trace) ->
    {erlang:trace_info({?W, cat, 2}, traced), trace_off()};
after_end(reload) ->
    code:soft_purge(?W);
after_end(purge) ->
    load_w(),
    code:soft_purge(?W);
after_end(_) ->
    ok.

%% `max_heap_size` kills the loop where erts' frames and heap reach the limit, sizes across its
%% returns (which schedule out and resume many times).
heap_kill(Size) ->
    L = lists:seq(1, 60000),
    {Pid, Ref} = spawn_opt(fun() ->
        process_flag(max_heap_size, #{size => Size, kill => true, error_logger => false}),
        _ = ?W:cat(L, []),
        exit(done)
    end, [monitor]),
    receive {'DOWN', Ref, process, Pid, Why} -> {Size, Why} end.
"#;

/// `tier2_resume:run(Part)` on erl and on Arinsal, one node each with `+S 1`.
fn run_part(part: &str) -> (OwnedTerm, OwnedTerm) {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("tier2-resume-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create code dir");
    for (module, source) in [
        ("tier2_resume", RESUME_SOURCE),
        ("tier2_sync", crate::tier2_erl::TIER2_SYNC_SOURCE),
    ] {
        let Some(beam) = crate::common::erl_beam(module, source) else {
            panic!("erlc failed on {module}");
        };
        std::fs::write(dir.join(format!("{module}.beam")), &beam).expect("write beam");
    }
    let cli = crate::common::arinsal_binary()
        .expect("arinsal CLI not built; run `cargo build -p arinsal_erl_main`");
    let flags = ["+S", "1"];
    let expr = format!("tier2_resume:run({part})");
    let expected = crate::common::eval_once(std::path::Path::new("erl"), &flags, &dir, &expr);
    let actual = crate::common::eval_once(&cli, &flags, &dir, &expr);
    drop(std::fs::remove_dir_all(&dir));
    (
        expected.unwrap_or_else(|| panic!("reference erl run of {expr} failed")),
        actual.unwrap_or_else(|| panic!("arinsal run of {expr} failed")),
    )
}

/// The worker loops the load barrier returns with a region on Arinsal: all three.
fn worker_regions() -> OwnedTerm {
    OwnedTerm::list(
        ["sum", "cat", "scan"]
            .into_iter()
            .map(|f| {
                OwnedTerm::Tuple(vec![
                    OwnedTerm::atom("tier2_resume_w"),
                    OwnedTerm::atom(f),
                    OwnedTerm::Int(2),
                ])
            })
            .collect(),
    )
}

/// Lists of equal length whose elements are equal one by one.
fn assert_lists_eq(name: &str, expected: &OwnedTerm, actual: &OwnedTerm) {
    let (OwnedTerm::List { elems: e, .. }, OwnedTerm::List { elems: a, .. }) = (expected, actual)
    else {
        panic!("{name}: erl {expected:?}, arinsal {actual:?}");
    };
    assert_eq!(e.len(), a.len(), "{name}");
    for (e, a) in e.iter().zip(a) {
        crate::tier2_erl::assert_matches_erl(a, e, &format!("{name}: arinsal vs erl"));
    }
}

/// Samples at every schedule-out, trace events and results of loops that resume in their
/// regions equal erl's.
#[test]
fn tier2_resumed_regions_samples_match_erl() {
    let (expected, actual) = run_part("samples");
    assert_lists_eq("samples", &expected, &actual);
}

/// `max_heap_size` kills across the returns of a loop that resumes in its region equal erl's.
#[test]
fn tier2_resumed_regions_kills_match_erl() {
    let (expected, actual) = run_part("kills");
    assert_lists_eq("max_heap_size kills", &expected, &actual);
}

/// The worker suspended in its returns, then `action` on it, equals erl; Arinsal's probe shows
/// the three regions installed, the worker suspended in region code (`true`) and after the action
/// `after` (an unlink moves it to the baseline, a purge kills it).
fn suspended_matches_erl(action: &str, after: &str) {
    let (expected, actual) = run_part(&format!("{{suspended, {action}}}"));
    let (OwnedTerm::Tuple(exp), OwnedTerm::Tuple(act)) = (&expected, &actual) else {
        panic!("unexpected shapes: erl {expected:?}, arinsal {actual:?}");
    };
    crate::tier2_erl::assert_matches_erl(&act[0], &exp[0], &format!("{action}: arinsal vs erl"));
    assert_eq!(
        act[1],
        OwnedTerm::Tuple(vec![
            worker_regions(),
            OwnedTerm::atom("true"),
            OwnedTerm::atom(after),
        ]),
        "{action}: region installed, resume point before and after"
    );
}

#[test]
fn tier2_resumed_region_survives_gc() {
    suspended_matches_erl("gc", "true");
}

#[test]
fn tier2_resumed_region_unlinked_by_call_count() {
    suspended_matches_erl("count", "false");
}

#[test]
fn tier2_resumed_region_unlinked_by_trace_pattern() {
    suspended_matches_erl("trace", "false");
}

#[test]
fn tier2_resumed_region_survives_reload() {
    suspended_matches_erl("reload", "true");
}

#[test]
fn tier2_resumed_region_killed_by_purge() {
    suspended_matches_erl("purge", "undefined");
}

/// Workers suspended in their returns, then the region unlinked: every one moves to the
/// baseline (the scan walks the process table in several budgets among idle processes) and
/// finishes with erl's result.
#[test]
fn tier2_resumed_regions_unlinked_while_parked() {
    let (expected, actual) = run_part("{parked, 3}");
    let (OwnedTerm::Tuple(exp), OwnedTerm::Tuple(act)) = (&expected, &actual) else {
        panic!("unexpected shapes: erl {expected:?}, arinsal {actual:?}");
    };
    assert_eq!(act[0], exp[0], "parked: arinsal vs erl");
    let all = |atom: &str| OwnedTerm::list(vec![OwnedTerm::atom(atom); 3]);
    assert_eq!(
        act[1],
        OwnedTerm::Tuple(vec![worker_regions(), all("true"), all("false")]),
        "parked: region installed, every worker at a resume point before and none after"
    );
}
