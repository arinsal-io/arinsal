//! Beyond erts: differential VM tests for tier-2 invalidation hooks: trace patterns (all match-spec
//! kinds, local/global/meta/on_load, `erts_debug:breakpoint/2`),
//! `call_count`/`call_time`/`call_memory`, hot code reload (old vs new, local vs qualified),
//! soft/hard purge, and `load_nif` over a tiered function. Every test compares results, trace
//! messages, and counts against `arinsal_difftest::RefErl`.

use arinsal_difftest::child::CommandExt as _;
use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use std::path::{Path, PathBuf};
use std::process::Command;

fn expect_ok(res: CallResult, label: &str) -> OwnedTerm {
    match res {
        CallResult::Ok(term) => term,
        other => panic!("{label}: expected Ok, got {other:?}"),
    }
}

const TRACE_TARGET_SRC: &str = r#"
-module(t2_inv_trace).
-export([run/1, loop_sum/2, work/2, ext_loop/2, worker/2]).

loop_sum(0, Acc) -> Acc;
loop_sum(N, Acc) -> loop_sum(N - 1, Acc + N).

ext_loop(0, Acc) -> Acc;
ext_loop(N, Acc) -> t2_inv_trace:ext_loop(N - 1, Acc + 1).

work(crash, _) -> erlang:error(badarith);
work(0, Acc) -> Acc;
work(N, Acc) -> work(N - 1, Acc + 2).

worker(Parent, N) ->
    Sum = loop_sum(N, 0),
    Parent ! {chunk, Sum},
    receive
        {next, M} -> worker(Parent, M);
        {work, X} ->
            Res = try {ok, work(X, 1)} catch C:R -> {caught, C, R} end,
            Parent ! {work_res, Res},
            worker(Parent, 0);
        {ext, K} ->
            Res = ext_loop(K, 0),
            Parent ! {ext_res, Res},
            worker(Parent, 0);
        stop -> ok
    end.

unlinks_bp() ->
    {_, _, _, _, _, Unlinks} = erts_debug:get_internal_state(tier2_regions),
    proplists:get_value(breakpoint, Unlinks).

%% A compile of M:F/A requested as for a hot function; returns whether its region is installed
%% once the compiler thread has served the request.
install(M, F, A) ->
    _ = erts_debug:get_internal_state({tier2_install, M, F, A}),
    ok = erts_debug:get_internal_state(tier2_idle),
    erts_debug:get_internal_state({tier2_installed, M, F, A}).

ensure_installed(true, M, F, A) ->
    true = install(M, F, A);
ensure_installed(false, _M, _F, _A) ->
    ok.

%% The pattern just set unlinked exactly the region of M:F/A.
check_unlinked(true, M, F, A, BpBefore) ->
    false = erts_debug:get_internal_state({tier2_installed, M, F, A}),
    BpAfter = BpBefore + 1,
    BpAfter = unlinks_bp();
check_unlinked(false, _M, _F, _A, _BpBefore) ->
    ok.

bp_count(true) -> unlinks_bp();
bp_count(false) -> 0.

collect_traces(Worker) ->
    Ref = erlang:trace_delivered(Worker),
    receive {trace_delivered, Worker, Ref} -> ok end,
    collect_traces(Worker, []).

collect_traces(Worker, Acc) ->
    receive
        {trace, Worker, Tag, MFA} ->
            collect_traces(Worker, [{Tag, MFA} | Acc]);
        {trace, Worker, Tag, MFA, Extra} ->
            collect_traces(Worker, [{Tag, MFA, Extra} | Acc]);
        {trace_ts, Worker, Tag, MFA, _Ts} ->
            collect_traces(Worker, [{meta, Tag, MFA} | Acc]);
        {trace_ts, Worker, Tag, MFA, Extra, _Ts} ->
            collect_traces(Worker, [{meta, Tag, MFA, Extra} | Acc])
    after 0 ->
        lists:reverse(Acc)
    end.

run(CheckTier2) ->
    case CheckTier2 of
        true -> false = erts_debug:set_internal_state(available_internal_state, true);
        false -> ok
    end,
    ensure_installed(CheckTier2, t2_inv_trace, loop_sum, 2),
    ensure_installed(CheckTier2, t2_inv_trace, work, 2),
    ensure_installed(CheckTier2, t2_inv_trace, ext_loop, 2),

    Self = self(),
    Worker = spawn_link(fun() -> worker(Self, 10) end),
    receive {chunk, 55} -> ok end,
    1 = erlang:trace(Worker, true, [call]),

    %% An untraced process keeps calling the targets while their patterns change.
    {Runner, RunnerRef} = spawn_monitor(fun() -> spin(Self) end),
    receive {running, Runner} -> ok end,

    %% 1. Local `true`, then clear it.
    Bp0 = bp_count(CheckTier2),
    1 = erlang:trace_pattern({t2_inv_trace, loop_sum, 2}, true, [local]),
    check_unlinked(CheckTier2, t2_inv_trace, loop_sum, 2, Bp0),
    Worker ! {next, 3},
    receive {chunk, 6} -> ok end,
    LocalTrue = collect_traces(Worker),
    1 = erlang:trace_pattern({t2_inv_trace, loop_sum, 2}, false, [local]),
    ensure_installed(CheckTier2, t2_inv_trace, loop_sum, 2),
    Worker ! {next, 3},
    receive {chunk, 6} -> ok end,
    LocalCleared = collect_traces(Worker),

    %% 2. Local `return_trace` match spec.
    Bp1 = bp_count(CheckTier2),
    1 = erlang:trace_pattern({t2_inv_trace, loop_sum, 2}, [{'_', [], [{return_trace}]}], [local]),
    check_unlinked(CheckTier2, t2_inv_trace, loop_sum, 2, Bp1),
    Worker ! {next, 2},
    receive {chunk, 3} -> ok end,
    LocalRet = collect_traces(Worker),
    1 = erlang:trace_pattern({t2_inv_trace, loop_sum, 2}, false, [local]),

    %% 3. Local `exception_trace` match spec.
    Bp2 = bp_count(CheckTier2),
    1 = erlang:trace_pattern({t2_inv_trace, work, 2}, [{'_', [], [{exception_trace}]}], [local]),
    check_unlinked(CheckTier2, t2_inv_trace, work, 2, Bp2),
    Worker ! {work, 5},
    receive {work_res, {ok, 11}} -> ok end,
    Worker ! {work, crash},
    receive {work_res, {caught, error, badarith}} -> ok end,
    LocalExc = collect_traces(Worker),
    1 = erlang:trace_pattern({t2_inv_trace, work, 2}, false, [local]),

    %% 4. Local `{message, {caller}}` and `{message, false}` match specs.
    ensure_installed(CheckTier2, t2_inv_trace, work, 2),
    1 = erlang:trace_pattern({t2_inv_trace, work, 2}, [{'_', [], [{message, {caller}}]}], [local]),
    Worker ! {work, 7},
    receive {work_res, {ok, 15}} -> ok end,
    LocalCaller = collect_traces(Worker),
    1 = erlang:trace_pattern({t2_inv_trace, work, 2}, [{'_', [], [{message, false}]}], [local]),
    Worker ! {work, 8},
    receive {work_res, {ok, 17}} -> ok end,
    LocalSilent = collect_traces(Worker),
    1 = erlang:trace_pattern({t2_inv_trace, work, 2}, false, [local]),

    %% 5. Meta trace pattern with `return_trace`.
    ensure_installed(CheckTier2, t2_inv_trace, loop_sum, 2),
    Bp3 = bp_count(CheckTier2),
    MetaSpec = [{'_', [{'=:=', {self}, {const, Worker}}], [{return_trace}]}],
    1 = erlang:trace_pattern({t2_inv_trace, loop_sum, 2}, MetaSpec, [meta]),
    check_unlinked(CheckTier2, t2_inv_trace, loop_sum, 2, Bp3),
    Worker ! {next, 2},
    receive {chunk, 3} -> ok end,
    MetaRet = collect_traces(Worker),
    1 = erlang:trace_pattern({t2_inv_trace, loop_sum, 2}, false, [meta]),

    %% 6. Global trace pattern (`true`, `return_trace`, `exception_trace`, `false`).
    ensure_installed(CheckTier2, t2_inv_trace, ext_loop, 2),
    ensure_installed(CheckTier2, t2_inv_trace, work, 2),
    1 = erlang:trace_pattern({t2_inv_trace, ext_loop, 2}, true, [global]),
    case CheckTier2 of
        true -> true = erts_debug:get_internal_state({tier2_installed, t2_inv_trace, ext_loop, 2});
        false -> ok
    end,
    Worker ! {ext, 3},
    receive {ext_res, 3} -> ok end,
    GlobalTrue = collect_traces(Worker),
    1 = erlang:trace_pattern({t2_inv_trace, ext_loop, 2}, [{'_', [], [{return_trace}]}], [global]),
    Worker ! {ext, 3},
    receive {ext_res, 3} -> ok end,
    GlobalExt = collect_traces(Worker),
    1 = erlang:trace_pattern({t2_inv_trace, ext_loop, 2}, false, [global]),
    1 = erlang:trace_pattern({t2_inv_trace, work, 2}, [{'_', [], [{exception_trace}]}], [global]),
    %% Local calls from worker/2 and work/2 itself do not trigger the global pattern.
    Worker ! {work, 4},
    receive {work_res, {ok, 9}} -> ok end,
    GlobalLocalCall = collect_traces(Worker),
    1 = erlang:trace_pattern({t2_inv_trace, work, 2}, false, [global]),

    Runner ! stop,
    receive {'DOWN', RunnerRef, process, Runner, normal} -> ok end,

    %% 7. `erts_debug:breakpoint/2` set and clear on an installed region.
    ensure_installed(CheckTier2, t2_inv_trace, loop_sum, 2),
    Bp4 = bp_count(CheckTier2),
    1 = erts_debug:breakpoint({t2_inv_trace, loop_sum, 2}, true),
    check_unlinked(CheckTier2, t2_inv_trace, loop_sum, 2, Bp4),
    1 = erts_debug:breakpoint({t2_inv_trace, loop_sum, 2}, false),
    ensure_installed(CheckTier2, t2_inv_trace, loop_sum, 2),
    Worker ! {next, 4},
    receive {chunk, 10} -> ok end,

    1 = erlang:trace(Worker, false, [call]),
    Worker ! stop,
    {LocalTrue, LocalCleared, LocalRet, LocalExc, LocalCaller, LocalSilent,
     MetaRet, GlobalTrue, GlobalExt, GlobalLocalCall}.

spin(Parent) ->
    125250 = loop_sum(500, 0),
    Parent ! {running, self()},
    spin().

spin() ->
    125250 = loop_sum(500, 0),
    11 = work(5, 1),
    3 = ext_loop(3, 0),
    receive stop -> ok after 0 -> spin() end.
"#;

const ON_LOAD_PLAIN_SRC: &str = r#"
-module(t2_inv_ol_plain).
-export([f/2]).
f(0, Acc) -> Acc;
f(N, Acc) -> f(N - 1, Acc + 1).
"#;

const ON_LOAD_ATTR_SRC: &str = r#"
-module(t2_inv_ol_attr).
-on_load(init/0).
-export([g/2]).
init() -> ok.
g(0, Acc) -> Acc;
g(N, Acc) -> g(N - 1, Acc + 2).
"#;

const ON_LOAD_DRIVER_SRC: &str = r#"
-module(t2_inv_ol_driver).
-export([run/3]).

%% A compile of M:F/A requested as for a hot function; returns whether its region is installed
%% once the compiler thread has served the request.
install(M, F, A) ->
    _ = erts_debug:get_internal_state({tier2_install, M, F, A}),
    ok = erts_debug:get_internal_state(tier2_idle),
    erts_debug:get_internal_state({tier2_installed, M, F, A}).

excluded() ->
    proplists:get_value(excluded, erts_debug:get_internal_state(tier2)).

run(CheckTier2, PlainBeam, AttrBeam) ->
    case CheckTier2 of
        true -> false = erts_debug:set_internal_state(available_internal_state, true);
        false -> ok
    end,
    0 = erlang:trace_pattern(on_load, true, [local, call_count]),
    {module, t2_inv_ol_plain} = code:load_binary(t2_inv_ol_plain, "t2_inv_ol_plain.beam", PlainBeam),
    {module, t2_inv_ol_attr} = code:load_binary(t2_inv_ol_attr, "t2_inv_ol_attr.beam", AttrBeam),
    case CheckTier2 of
        true ->
            %% The `on_load` pattern armed both loops at load: a compile of either is
            %% excluded and installs nothing.
            Excluded0 = excluded(),
            false = install(t2_inv_ol_plain, f, 2),
            false = install(t2_inv_ol_attr, g, 2),
            Excluded2 = Excluded0 + 2,
            Excluded2 = excluded();
        false -> ok
    end,
    5 = t2_inv_ol_plain:f(5, 0),
    10 = t2_inv_ol_attr:g(5, 0),
    PlainCount = erlang:trace_info({t2_inv_ol_plain, f, 2}, call_count),
    AttrCount = erlang:trace_info({t2_inv_ol_attr, g, 2}, call_count),
    0 = erlang:trace_pattern(on_load, false, [local, call_count]),
    true = code:delete(t2_inv_ol_plain),
    false = code:purge(t2_inv_ol_plain),
    true = code:delete(t2_inv_ol_attr),
    false = code:purge(t2_inv_ol_attr),
    {PlainCount, AttrCount}.
"#;

const COUNTS_SRC: &str = r#"
-module(t2_inv_counts).
-export([run/1, loop_sum/2, alloc_loop/2, worker/1]).

loop_sum(0, Acc) -> Acc;
loop_sum(N, Acc) -> loop_sum(N - 1, Acc + N).

alloc_loop(0, Acc) -> Acc;
alloc_loop(N, Acc) -> alloc_loop(N - 1, [N | Acc]).

worker(Parent) ->
    receive
        {sum, N} ->
            Parent ! {sum_res, loop_sum(N, 0)},
            worker(Parent);
        {alloc, N} ->
            Parent ! {alloc_res, length(alloc_loop(N, []))},
            worker(Parent);
        stop -> ok
    end.

unlinks_bp() ->
    {_, _, _, _, _, Unlinks} = erts_debug:get_internal_state(tier2_regions),
    proplists:get_value(breakpoint, Unlinks).

%% A compile of M:F/A requested as for a hot function; returns whether its region is installed
%% once the compiler thread has served the request.
install(M, F, A) ->
    _ = erts_debug:get_internal_state({tier2_install, M, F, A}),
    ok = erts_debug:get_internal_state(tier2_idle),
    erts_debug:get_internal_state({tier2_installed, M, F, A}).

run(CheckTier2) ->
    case CheckTier2 of
        true ->
            false = erts_debug:set_internal_state(available_internal_state, true),
            true = install(t2_inv_counts, loop_sum, 2),
            true = install(t2_inv_counts, alloc_loop, 2);
        false -> ok
    end,
    Self = self(),
    W = spawn_link(fun() -> worker(Self) end),

    %% Warm call inside region before tracing.
    W ! {sum, 100},
    receive {sum_res, 5050} -> ok end,

    %% call_count: true -> pause -> restart -> false
    Bp0 = case CheckTier2 of true -> unlinks_bp(); false -> 0 end,
    1 = erlang:trace_pattern({t2_inv_counts, loop_sum, 2}, true, [local, call_count]),
    case CheckTier2 of
        true ->
            false = erts_debug:get_internal_state({tier2_installed, t2_inv_counts, loop_sum, 2}),
            Bp0After = Bp0 + 1,
            Bp0After = unlinks_bp();
        false -> ok
    end,
    W ! {sum, 10},
    receive {sum_res, 55} -> ok end,
    CC1 = erlang:trace_info({t2_inv_counts, loop_sum, 2}, call_count),
    1 = erlang:trace_pattern({t2_inv_counts, loop_sum, 2}, pause, [local, call_count]),
    W ! {sum, 10},
    receive {sum_res, 55} -> ok end,
    CC2 = erlang:trace_info({t2_inv_counts, loop_sum, 2}, call_count),
    1 = erlang:trace_pattern({t2_inv_counts, loop_sum, 2}, restart, [local, call_count]),
    W ! {sum, 4},
    receive {sum_res, 10} -> ok end,
    CC3 = erlang:trace_info({t2_inv_counts, loop_sum, 2}, call_count),
    1 = erlang:trace_pattern({t2_inv_counts, loop_sum, 2}, false, [local, call_count]),
    CCOff = erlang:trace_info({t2_inv_counts, loop_sum, 2}, call_count),

    %% call_time: re-install region, then toggle true -> pause -> restart -> false
    1 = erlang:trace(W, true, [call]),
    case CheckTier2 of
        true ->
            true = install(t2_inv_counts, loop_sum, 2);
        false -> ok
    end,
    1 = erlang:trace_pattern({t2_inv_counts, loop_sum, 2}, true, [call_time]),
    W ! {sum, 20},
    receive {sum_res, 210} -> ok end,
    {call_time, [{W, CT1Calls, S1, U1}]} = erlang:trace_info({t2_inv_counts, loop_sum, 2}, call_time),
    true = (S1 >= 0 andalso U1 >= 0),
    1 = erlang:trace_pattern({t2_inv_counts, loop_sum, 2}, pause, [call_time]),
    W ! {sum, 20},
    receive {sum_res, 210} -> ok end,
    {call_time, [{W, CT2Calls, _, _}]} = erlang:trace_info({t2_inv_counts, loop_sum, 2}, call_time),
    1 = erlang:trace_pattern({t2_inv_counts, loop_sum, 2}, restart, [call_time]),
    W ! {sum, 5},
    receive {sum_res, 15} -> ok end,
    {call_time, [{W, CT3Calls, _, _}]} = erlang:trace_info({t2_inv_counts, loop_sum, 2}, call_time),
    1 = erlang:trace_pattern({t2_inv_counts, loop_sum, 2}, false, [call_time]),
    CTOff = erlang:trace_info({t2_inv_counts, loop_sum, 2}, call_time),

    %% call_memory: toggle true -> pause -> restart -> false
    Bp1 = case CheckTier2 of true -> unlinks_bp(); false -> 0 end,
    1 = erlang:trace_pattern({t2_inv_counts, alloc_loop, 2}, true, [call_memory]),
    case CheckTier2 of
        true ->
            false = erts_debug:get_internal_state({tier2_installed, t2_inv_counts, alloc_loop, 2}),
            Bp1After = Bp1 + 1,
            Bp1After = unlinks_bp();
        false -> ok
    end,
    W ! {alloc, 10},
    receive {alloc_res, 10} -> ok end,
    {call_memory, [{W, CM1Calls, CM1Words}]} = erlang:trace_info({t2_inv_counts, alloc_loop, 2}, call_memory),
    true = (CM1Words > 0),
    1 = erlang:trace_pattern({t2_inv_counts, alloc_loop, 2}, pause, [call_memory]),
    W ! {alloc, 10},
    receive {alloc_res, 10} -> ok end,
    {call_memory, [{W, CM2Calls, CM2Words}]} = erlang:trace_info({t2_inv_counts, alloc_loop, 2}, call_memory),
    true = (CM2Words =:= CM1Words),
    1 = erlang:trace_pattern({t2_inv_counts, alloc_loop, 2}, restart, [call_memory]),
    W ! {alloc, 3},
    receive {alloc_res, 3} -> ok end,
    {call_memory, [{W, CM3Calls, CM3Words}]} = erlang:trace_info({t2_inv_counts, alloc_loop, 2}, call_memory),
    true = (CM3Words > 0),
    1 = erlang:trace_pattern({t2_inv_counts, alloc_loop, 2}, false, [call_memory]),
    CMOff = erlang:trace_info({t2_inv_counts, alloc_loop, 2}, call_memory),
    1 = erlang:trace(W, false, [call]),

    %% Concurrent tight loop in a region while call_count and call_time are toggled.
    case CheckTier2 of
        true ->
            true = install(t2_inv_counts, loop_sum, 2);
        false -> ok
    end,
    Expected = 50000 * 50001 div 2,
    Runner = spawn_link(fun() ->
        Expected = loop_sum(50000, 0),
        Self ! {runner_started, self()},
        counted_loop(Self, Expected)
    end),
    receive {runner_started, Runner} -> ok end,
    1 = erlang:trace_pattern({t2_inv_counts, loop_sum, 2}, true, [local, call_count]),
    1 = erlang:trace_pattern({t2_inv_counts, loop_sum, 2}, true, [call_time]),
    1 = erlang:trace_pattern({t2_inv_counts, loop_sum, 2}, false, [call_time]),
    1 = erlang:trace_pattern({t2_inv_counts, loop_sum, 2}, false, [local, call_count]),
    Runner ! stop,
    receive {runner_done, true} -> ok end,

    W ! stop,
    {CC1, CC2, CC3, CCOff,
     CT1Calls, CT2Calls, CT3Calls, CTOff,
     CM1Calls, CM2Calls, CM3Calls, CMOff}.

counted_loop(Parent, Expected) ->
    Res = [loop_sum(50000, 0) || _ <- lists:seq(1, 10)],
    true = lists:all(fun(X) -> X =:= Expected end, Res),
    receive
        stop -> Parent ! {runner_done, true}
    after 0 ->
        counted_loop(Parent, Expected)
    end.
"#;

const RELOAD_V1_SRC: &str = r#"
-module(t2_inv_reload).
-export([version/0, calc/1, loop/2]).

version() -> v1.

calc(N) -> sum_local(N, 10).

sum_local(0, Acc) -> {v1, Acc};
sum_local(N, Acc) -> sum_local(N - 1, Acc + N).

loop(Parent, N) ->
    receive
        {local_call, X} ->
            Parent ! {local_res, calc(X)},
            loop(Parent, N + 1);
        {remote_call, X} ->
            Parent ! {remote_res, t2_inv_reload:calc(X)},
            loop(Parent, N + 1);
        upgrade ->
            Parent ! {upgrading, version(), N},
            t2_inv_reload:loop(Parent, N);
        stop ->
            Parent ! {stopped, version(), N}
    after 0 ->
        {v1, 125260} = calc(500),
        loop(Parent, N)
    end.
"#;

const RELOAD_V2_SRC: &str = r#"
-module(t2_inv_reload).
-export([version/0, calc/1, loop/2]).

version() -> v2.

calc(N) -> sum_local(N, 200).

sum_local(0, Acc) -> {v2, Acc};
sum_local(N, Acc) -> sum_local(N - 1, Acc + N).

loop(Parent, N) ->
    receive
        {local_call, X} ->
            Parent ! {local_res, calc(X)},
            loop(Parent, N + 1);
        {remote_call, X} ->
            Parent ! {remote_res, t2_inv_reload:calc(X)},
            loop(Parent, N + 1);
        upgrade ->
            Parent ! {upgrading, version(), N},
            t2_inv_reload:loop(Parent, N);
        stop ->
            Parent ! {stopped, version(), N}
    end.
"#;

const RELOAD_DRIVER_SRC: &str = r#"
-module(t2_inv_reload_driver).
-export([run/3]).

unlinks_purge() ->
    {_, _, _, _, _, Unlinks} = erts_debug:get_internal_state(tier2_regions),
    proplists:get_value(purge, Unlinks).

%% A compile of M:F/A requested as for a hot function; returns whether its region is installed
%% once the compiler thread has served the request.
install(M, F, A) ->
    _ = erts_debug:get_internal_state({tier2_install, M, F, A}),
    ok = erts_debug:get_internal_state(tier2_idle),
    erts_debug:get_internal_state({tier2_installed, M, F, A}).

%% The number of regions a compile of M:F/A installed (0 or 1).
region(M, F, A) ->
    case install(M, F, A) of
        true -> 1;
        false -> 0
    end.

run(CheckTier2, V1Beam, V2Beam) ->
    case CheckTier2 of
        true -> false = erts_debug:set_internal_state(available_internal_state, true);
        false -> ok
    end,
    {module, t2_inv_reload} = code:load_binary(t2_inv_reload, "t2_inv_reload.beam", V1Beam),
    Regions = case CheckTier2 of
        true ->
            %% `sum_local/2` is a loop the install rule admits; `loop/2` (`receive`) has no IR
            %% and gets no region.
            1 = region(t2_inv_reload, sum_local, 2),
            0 = region(t2_inv_reload, loop, 2),
            1;
        false -> 0
    end,
    Self = self(),
    W = spawn_link(fun() -> t2_inv_reload:loop(Self, 0) end),

    W ! {local_call, 5},
    R1 = receive {local_res, V1} -> V1 end,
    W ! {remote_call, 5},
    R2 = receive {remote_res, V2} -> V2 end,

    %% Reload with v2: the old instance's regions stay valid until purge.
    PurgeBefore = case CheckTier2 of true -> unlinks_purge(); false -> 0 end,
    {module, t2_inv_reload} = code:load_binary(t2_inv_reload, "t2_inv_reload.beam", V2Beam),
    case CheckTier2 of
        true ->
            %% Old instance has not been purged yet.
            true = (unlinks_purge() =:= PurgeBefore);
        false -> ok
    end,

    %% Worker is still in v1: local call uses v1, remote call uses v2!
    W ! {local_call, 5},
    R3 = receive {local_res, V3} -> V3 end,
    W ! {remote_call, 5},
    R4 = receive {remote_res, V4} -> V4 end,

    %% Upgrade worker via fully-qualified tail call into v2.
    W ! upgrade,
    U1 = receive {upgrading, Ver, Cnt} -> {Ver, Cnt} end,
    W ! {local_call, 5},
    R5 = receive {local_res, V5} -> V5 end,
    W ! {remote_call, 5},
    R6 = receive {remote_res, V6} -> V6 end,

    %% Now no process is in v1: purge v1 and verify purge unlink counter increments.
    PurgeRes = code:soft_purge(t2_inv_reload),
    case CheckTier2 of
        true ->
            PurgeAfter = PurgeBefore + Regions,
            PurgeAfter = unlinks_purge();
        false -> ok
    end,
    W ! stop,
    S1 = receive {stopped, Ver2, Cnt2} -> {Ver2, Cnt2} end,
    {R1, R2, R3, R4, U1, R5, R6, PurgeRes, S1}.
"#;

const PURGE_V1_SRC: &str = r#"
-module(t2_inv_purge).
-export([tag/0, burn/2, spin_old/1]).

tag() -> v1.

burn(0, Acc) -> Acc;
burn(N, Acc) -> burn(N - 1, Acc + N).

spin_old(Parent) ->
    Sum = burn(2000, 0),
    receive
        {ping, Ref} ->
            Parent ! {pong, Ref, tag(), Sum},
            spin_old(Parent);
        stop ->
            Parent ! {stopped, tag(), Sum}
    after 0 ->
        spin_old(Parent)
    end.
"#;

const PURGE_V2_SRC: &str = r#"
-module(t2_inv_purge).
-export([tag/0, burn/2]).

tag() -> v2.

burn(0, Acc) -> Acc;
burn(N, Acc) -> burn(N - 1, Acc + N).
"#;

const PURGE_DRIVER_SRC: &str = r#"
-module(t2_inv_purge_driver).
-export([run/3]).

unlinks_purge() ->
    {_, _, _, _, _, Unlinks} = erts_debug:get_internal_state(tier2_regions),
    proplists:get_value(purge, Unlinks).

%% A compile of M:F/A requested as for a hot function; returns whether its region is installed
%% once the compiler thread has served the request.
install(M, F, A) ->
    _ = erts_debug:get_internal_state({tier2_install, M, F, A}),
    ok = erts_debug:get_internal_state(tier2_idle),
    erts_debug:get_internal_state({tier2_installed, M, F, A}).

%% The number of regions a compile of M:F/A installed (0 or 1).
region(M, F, A) ->
    case install(M, F, A) of
        true -> 1;
        false -> 0
    end.

run(CheckTier2, V1Beam, V2Beam) ->
    case CheckTier2 of
        true -> false = erts_debug:set_internal_state(available_internal_state, true);
        false -> ok
    end,
    Self = self(),

    %% --- Part 1: Soft purge ---
    {module, t2_inv_purge} = code:load_binary(t2_inv_purge, "t2_inv_purge.beam", V1Beam),
    Regions = case CheckTier2 of
        true ->
            %% `burn/2` is a loop the install rule admits; `spin_old/1` (`receive`) has no IR
            %% and gets no region.
            1 = region(t2_inv_purge, burn, 2),
            0 = region(t2_inv_purge, spin_old, 1),
            1;
        false -> 0
    end,
    {W1, Mon1} = spawn_monitor(fun() -> t2_inv_purge:spin_old(Self) end),
    Ref1 = make_ref(),
    W1 ! {ping, Ref1},
    receive {pong, Ref1, v1, _} -> ok end,

    {module, t2_inv_purge} = code:load_binary(t2_inv_purge, "t2_inv_purge.beam", V2Beam),
    Purge0 = case CheckTier2 of true -> unlinks_purge(); false -> 0 end,
    SoftWhileBusy = code:soft_purge(t2_inv_purge),
    case CheckTier2 of
        true -> true = (unlinks_purge() =:= Purge0);
        false -> ok
    end,
    Ref2 = make_ref(),
    W1 ! {ping, Ref2},
    PongAfterSoftFail = receive {pong, Ref2, Tag, Sum} -> {Tag, Sum} end,
    W1 ! stop,
    Stopped1 = receive {stopped, Tag2, Sum2} -> {Tag2, Sum2} end,
    receive {'DOWN', Mon1, process, W1, normal} -> ok end,
    SoftAfterExit = code:soft_purge(t2_inv_purge),
    case CheckTier2 of
        true -> Purge0After = Purge0 + Regions, Purge0After = unlinks_purge();
        false -> ok
    end,
    V2AfterSoft = {t2_inv_purge:tag(), t2_inv_purge:burn(10, 0)},

    %% --- Part 2: Hard purge ---
    {module, t2_inv_purge} = code:load_binary(t2_inv_purge, "t2_inv_purge.beam", V1Beam),
    true = code:soft_purge(t2_inv_purge),
    Regions2 = case CheckTier2 of
        true ->
            1 = region(t2_inv_purge, burn, 2),
            0 = region(t2_inv_purge, spin_old, 1),
            1;
        false -> 0
    end,
    {W2, Mon2} = spawn_monitor(fun() -> t2_inv_purge:spin_old(Self) end),
    Ref3 = make_ref(),
    W2 ! {ping, Ref3},
    receive {pong, Ref3, v1, _} -> ok end,

    {module, t2_inv_purge} = code:load_binary(t2_inv_purge, "t2_inv_purge.beam", V2Beam),
    Purge1 = case CheckTier2 of true -> unlinks_purge(); false -> 0 end,
    HardRes = code:purge(t2_inv_purge),
    DownReason = receive {'DOWN', Mon2, process, W2, Reason} -> Reason end,
    case CheckTier2 of
        true -> Purge1After = Purge1 + Regions2, Purge1After = unlinks_purge();
        false -> ok
    end,
    V2AfterHard = {t2_inv_purge:tag(), t2_inv_purge:burn(10, 0)},
    {SoftWhileBusy, PongAfterSoftFail, Stopped1, SoftAfterExit, V2AfterSoft,
     HardRes, DownReason, V2AfterHard}.
"#;

const NIF_ERL_SRC: &str = r#"
-module(t2_inv_nif).
-export([run/2, init_nif/1, nif_add/2, pure_add/2, caller_loop/3]).

init_nif(Path) ->
    erlang:load_nif(Path, 0).

nif_add(A, 0) -> A;
nif_add(A, B) -> nif_add(A + 1, B - 1).

pure_add(A, 0) -> A;
pure_add(A, B) -> pure_add(A + 1, B - 1).

caller_loop(Parent, Pre, Post) ->
    Seen = case nif_add(3, 4) of
        7 when Post =:= 0 -> {Pre + 1, Post};
        1007 when Post =:= 0 ->
            Parent ! {nif_seen, self()},
            {Pre, 1};
        1007 -> {Pre, Post + 1}
    end,
    receive
        stop -> Parent ! {loop_done, Seen}
    after 0 ->
        {NextPre, NextPost} = Seen,
        caller_loop(Parent, NextPre, NextPost)
    end.

unlinks_nif() ->
    {_, _, _, _, _, Unlinks} = erts_debug:get_internal_state(tier2_regions),
    proplists:get_value(nif, Unlinks).

%% A compile of M:F/A requested as for a hot function; returns whether its region is installed
%% once the compiler thread has served the request.
install(M, F, A) ->
    _ = erts_debug:get_internal_state({tier2_install, M, F, A}),
    ok = erts_debug:get_internal_state(tier2_idle),
    erts_debug:get_internal_state({tier2_installed, M, F, A}).

excluded() ->
    proplists:get_value(excluded, erts_debug:get_internal_state(tier2)).

run(CheckTier2, SoPath) ->
    case CheckTier2 of
        true ->
            false = erts_debug:set_internal_state(available_internal_state, true),
            true = install(t2_inv_nif, nif_add, 2),
            true = install(t2_inv_nif, pure_add, 2),
            %% `caller_loop/3` (`receive`) has no IR and gets no region.
            false = install(t2_inv_nif, caller_loop, 3);
        false -> ok
    end,
    BeforeNif = nif_add(3, 4),
    BeforePure = pure_add(3, 4),

    Self = self(),
    W = spawn_link(fun() ->
        7 = nif_add(3, 4),
        Self ! {caller_started, self()},
        caller_loop(Self, 1, 0)
    end),
    receive {caller_started, W} -> ok end,
    Nif0 = case CheckTier2 of true -> unlinks_nif(); false -> 0 end,
    LoadRes = init_nif(SoPath),
    case CheckTier2 of
        true ->
            false = erts_debug:get_internal_state({tier2_installed, t2_inv_nif, nif_add, 2}),
            true = erts_debug:get_internal_state({tier2_installed, t2_inv_nif, pure_add, 2}),
            Nif1 = Nif0 + 1,
            Nif1 = unlinks_nif();
        false -> ok
    end,
    receive {nif_seen, W} -> ok end,
    W ! stop,
    receive {loop_done, {Pre, Post}} when Pre > 0, Post > 0 -> ok end,
    AfterNif = nif_add(3, 4),
    AfterPure = pure_add(3, 4),
    case CheckTier2 of
        true ->
            ok = erts_debug:set_internal_state(wait, deallocations),
            ok = erts_debug:set_internal_state(wait, deallocations),
            Excluded0 = excluded(),
            false = install(t2_inv_nif, nif_add, 2),
            Excluded1 = Excluded0 + 1,
            Excluded1 = excluded();
        false -> ok
    end,
    AfterWaitNif = nif_add(10, 20),
    {BeforeNif, BeforePure, LoadRes, AfterNif, AfterPure, AfterWaitNif}.
"#;

const NIF_C_SRC: &str = r#"
#include "erl_nif.h"

static ERL_NIF_TERM nif_add(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    int a = 0, b = 0;
    if (argc != 2 || !enif_get_int(env, argv[0], &a) || !enif_get_int(env, argv[1], &b)) {
        return enif_make_badarg(env);
    }
    return enif_make_int(env, a + b + 1000);
}

static ErlNifFunc nif_funcs[] = {
    {"nif_add", 2, nif_add, 0}
};

ERL_NIF_INIT(t2_inv_nif, nif_funcs, NULL, NULL, NULL, NULL)
"#;

fn otp_include() -> PathBuf {
    let root = std::env::var_os("ARINSAL_OTP_ROOT")
        .map(PathBuf::from)
        .or_else(|| {
            let output = Command::new("erl")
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
                .map(PathBuf::from)
        })
        .expect("OTP root: set ARINSAL_OTP_ROOT or put erl on PATH");
    root.join("usr/include")
}

fn compile_nif_so(dir: &Path, name: &str, source: &str) -> PathBuf {
    let source_path = dir.join(format!("{name}.c"));
    let object = dir.join(name);
    std::fs::write(&source_path, source).expect("write NIF C source");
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

/// (a) A loop running in a tier-2 region while every trace-pattern kind (local `true`/`false`,
/// `return_trace`, `exception_trace`, `{message, {caller}}`, `{message, false}`, `meta`,
/// `global`, `on_load`, and `erts_debug:breakpoint/2`) is set and cleared: results and trace
/// messages match `RefErl` identically.
#[test]
fn trace_patterns_all_match_spec_kinds_match_erl() {
    let erl = RefErl::start().expect("reference erl");
    let beam = erl
        .compile_named("t2_inv_trace", TRACE_TARGET_SRC, &[])
        .expect("compile t2_inv_trace");
    erl.load("t2_inv_trace", &beam).expect("load t2_inv_trace");
    let expected = erl
        .eval("t2_inv_trace:run(false)")
        .expect("erl t2_inv_trace:run");

    let actual = crate::common::peer_eval(&[], &[&beam], "t2_inv_trace:run(true)");
    similar_asserts::assert_eq!(actual, expected);

    // `on_load` trace pattern over both a plain module and a module with `-on_load(init/0)`.
    let plain_beam = erl
        .compile_named("t2_inv_ol_plain", ON_LOAD_PLAIN_SRC, &[])
        .expect("compile t2_inv_ol_plain");
    let attr_beam = erl
        .compile_named("t2_inv_ol_attr", ON_LOAD_ATTR_SRC, &[])
        .expect("compile t2_inv_ol_attr");
    let driver_beam = erl
        .compile_named("t2_inv_ol_driver", ON_LOAD_DRIVER_SRC, &[])
        .expect("compile t2_inv_ol_driver");
    erl.load("t2_inv_ol_driver", &driver_beam)
        .expect("load driver");
    let expected_ol = expect_ok(
        erl.call(
            "t2_inv_ol_driver",
            "run",
            &[
                OwnedTerm::atom("false"),
                OwnedTerm::Binary(plain_beam.clone()),
                OwnedTerm::Binary(attr_beam.clone()),
            ],
        ),
        "erl on_load driver",
    );

    let dir = arinsal_difftest::ScratchDir::new("arinsal-t2-inv-trace");
    let plain_path = dir.path().join("t2_inv_ol_plain.beam");
    let attr_path = dir.path().join("t2_inv_ol_attr.beam");
    std::fs::write(&plain_path, &plain_beam).expect("write plain beam");
    std::fs::write(&attr_path, &attr_beam).expect("write attr beam");
    let actual_ol = crate::common::peer_eval(
        &[],
        &[&driver_beam],
        &format!(
            "begin {{ok, P}} = file:read_file(\"{}\"), {{ok, A}} = file:read_file(\"{}\"), \
             t2_inv_ol_driver:run(true, P, A) end",
            plain_path.display(),
            attr_path.display()
        ),
    );
    similar_asserts::assert_eq!(actual_ol, expected_ol);
}

/// (b) `call_count`, `call_time`, and `call_memory` toggled (`true`/`pause`/`restart`/`false`)
/// and read while a loop runs in a tier-2 region: counts and results match `RefErl`.
#[test]
fn call_count_time_memory_toggle_during_region_loop_matches_erl() {
    let erl = RefErl::start().expect("reference erl");
    let beam = erl
        .compile_named("t2_inv_counts", COUNTS_SRC, &[])
        .expect("compile t2_inv_counts");
    erl.load("t2_inv_counts", &beam)
        .expect("load t2_inv_counts");
    let expected = erl
        .eval("t2_inv_counts:run(false)")
        .expect("erl t2_inv_counts:run");

    let actual = crate::common::peer_eval(&["+S", "4"], &[&beam], "t2_inv_counts:run(true)");
    similar_asserts::assert_eq!(actual, expected);
}

/// (c) Hot code reload (`finish_loading`) while a process runs in a tier-2 region: old-code
/// regions remain valid for local calls until purge, fully-qualified calls switch to the new
/// instance, and purging old code frees its regions (`unlinks.purge`); matches `RefErl`.
#[test]
fn hot_reload_old_and_new_code_local_and_qualified_matches_erl() {
    let erl = RefErl::start().expect("reference erl");
    let v1_beam = erl
        .compile_named("t2_inv_reload", RELOAD_V1_SRC, &[])
        .expect("compile reload v1");
    let v2_beam = erl
        .compile_named("t2_inv_reload", RELOAD_V2_SRC, &[])
        .expect("compile reload v2");
    let driver_beam = erl
        .compile_named("t2_inv_reload_driver", RELOAD_DRIVER_SRC, &[])
        .expect("compile reload driver");
    erl.load("t2_inv_reload_driver", &driver_beam)
        .expect("load reload driver");
    let expected = expect_ok(
        erl.call(
            "t2_inv_reload_driver",
            "run",
            &[
                OwnedTerm::atom("false"),
                OwnedTerm::Binary(v1_beam.clone()),
                OwnedTerm::Binary(v2_beam.clone()),
            ],
        ),
        "erl reload driver",
    );

    let dir = arinsal_difftest::ScratchDir::new("arinsal-t2-inv-reload");
    let v1_path = dir.path().join("v1.beam");
    let v2_path = dir.path().join("v2.beam");
    std::fs::write(&v1_path, &v1_beam).expect("write v1");
    std::fs::write(&v2_path, &v2_beam).expect("write v2");
    let actual = crate::common::peer_eval(
        &[],
        &[&driver_beam],
        &format!(
            "begin {{ok, V1}} = file:read_file(\"{}\"), {{ok, V2}} = file:read_file(\"{}\"), \
             t2_inv_reload_driver:run(true, V1, V2) end",
            v1_path.display(),
            v2_path.display()
        ),
    );
    similar_asserts::assert_eq!(actual, expected);
}

/// (d) Soft and hard purge while a process is looping inside an old-code tier-2 region:
/// `code:soft_purge` refuses while running and succeeds after exit, `code:purge` kills the
/// old-code process and frees its regions (`unlinks.purge`), and new code stays intact;
/// matches `RefErl`.
#[test]
fn soft_and_hard_purge_during_old_code_region_loop_matches_erl() {
    let erl = RefErl::start().expect("reference erl");
    let v1_beam = erl
        .compile_named("t2_inv_purge", PURGE_V1_SRC, &[])
        .expect("compile purge v1");
    let v2_beam = erl
        .compile_named("t2_inv_purge", PURGE_V2_SRC, &[])
        .expect("compile purge v2");
    let driver_beam = erl
        .compile_named("t2_inv_purge_driver", PURGE_DRIVER_SRC, &[])
        .expect("compile purge driver");
    erl.load("t2_inv_purge_driver", &driver_beam)
        .expect("load purge driver");
    let expected = expect_ok(
        erl.call(
            "t2_inv_purge_driver",
            "run",
            &[
                OwnedTerm::atom("false"),
                OwnedTerm::Binary(v1_beam.clone()),
                OwnedTerm::Binary(v2_beam.clone()),
            ],
        ),
        "erl purge driver",
    );

    let dir = arinsal_difftest::ScratchDir::new("arinsal-t2-inv-purge");
    let v1_path = dir.path().join("v1.beam");
    let v2_path = dir.path().join("v2.beam");
    std::fs::write(&v1_path, &v1_beam).expect("write v1");
    std::fs::write(&v2_path, &v2_beam).expect("write v2");
    let actual = crate::common::peer_eval(
        &["+S", "4"],
        &[&driver_beam],
        &format!(
            "begin {{ok, V1}} = file:read_file(\"{}\"), {{ok, V2}} = file:read_file(\"{}\"), \
             t2_inv_purge_driver:run(true, V1, V2) end",
            v1_path.display(),
            v2_path.display()
        ),
    );
    similar_asserts::assert_eq!(actual, expected);
}

/// (e) `erlang:load_nif/2` over a function with an installed tier-2 region while a worker
/// loops calling it: unlinks the NIF function (`unlinks.nif` in `tier2_regions`), keeps
/// non-NIF functions installed, and produces results identical to `RefErl`.
#[test]
fn load_nif_over_function_with_region_matches_erl() {
    let erl = RefErl::start().expect("reference erl");
    let dir = arinsal_difftest::ScratchDir::new("arinsal-t2-inv-nif");
    let so_base = compile_nif_so(dir.path(), "t2_inv_nif", NIF_C_SRC);
    let beam = erl
        .compile_named("t2_inv_nif", NIF_ERL_SRC, &[])
        .expect("compile t2_inv_nif");
    erl.load("t2_inv_nif", &beam).expect("load t2_inv_nif");
    let so_str = so_base.to_string_lossy().into_owned();
    let expected = expect_ok(
        erl.call(
            "t2_inv_nif",
            "run",
            &[OwnedTerm::atom("false"), OwnedTerm::charlist(&so_str)],
        ),
        "erl t2_inv_nif:run",
    );

    let actual = crate::common::peer_eval(
        &["+S", "4"],
        &[&beam],
        &format!("t2_inv_nif:run(true, \"{so_str}\")"),
    );
    similar_asserts::assert_eq!(actual, expected);
}
