//! Beyond erts: a region's frame in a `max_heap_size` report, and installs across a purge and a
//! reload at the same address.

use arinsal_etf::OwnedTerm;

/// `dup/2` runs entirely inside its region (list test, `test_heap`, two `put_list`, self tail
/// call), so its garbage collections start from the region's `test_heap`.
const MHS_SOURCE: &str = r#"
-module(tier2_mhs_report).
-export([dup/2, log/2, run/0]).

dup([], Acc) -> Acc;
dup([H | T], Acc) -> dup(T, [H, H | Acc]).

log(Event, #{config := #{pid := Pid}}) -> Pid ! {log, Event}.

run() ->
    Self = self(),
    ok = logger:add_handler(tier2_mhs_report, ?MODULE, #{config => #{pid => Self}}),
    L = lists:seq(1, 20000),
    {P, R} = spawn_opt(fun() -> dup(L, []) end,
                       [monitor, {max_heap_size, #{size => 30000, kill => true,
                                                   error_logger => true}}]),
    Reason = receive {'DOWN', R, process, P, Rsn} -> Rsn end,
    %% The max_heap_size report: eight format arguments, the last is the stacktrace.
    St = receive {log, #{msg := {_, [_, _, _, _, _, _, _ | _] = Args}}} -> lists:last(Args)
         after 10000 -> no_report
         end,
    ok = logger:remove_handler(tier2_mhs_report),
    {Reason, [{M, F, A, proplists:get_value(line, Loc)} || {M, F, A, Loc} <- St]}.
"#;

/// A garbage collection started by a `test_heap` inside a region stores the region return
/// address in `c_p->i` (`emit_garbage_collect`), and the max_heap_size report builds its
/// stacktrace from `c_p->i` (`erts_build_stacktrace`, `include_i`): the region address resolves
/// to its function, so the report keeps erl's top frame `{tier2_mhs_report, dup, 2, ...}`.
#[test]
fn region_gc_max_heap_size_report_keeps_top_frame() {
    let actual = crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_mhs_report", MHS_SOURCE)],
        flags: &[],
        hot: "[{tier2_mhs_report, dup, 2}]",
        expr: "tier2_mhs_report:run()",
    }
    .assert_matches_erl(&["tier2_mhs_report:dup/2"]);
    similar_asserts::assert_eq!(
        actual,
        OwnedTerm::Tuple(vec![
            OwnedTerm::atom("killed"),
            OwnedTerm::list(vec![OwnedTerm::Tuple(vec![
                OwnedTerm::atom("tier2_mhs_report"),
                OwnedTerm::atom("dup"),
                OwnedTerm::Int(2),
                OwnedTerm::Int(5),
            ])]),
        ])
    );
}

/// Loads `tier2_reload_aba` v1, installs the region of its loop `f/2`, deletes and purges it,
/// loads v2 (at the same address when the allocator reuses it), installs `f/2` again and calls
/// it: ten times. Every call runs the reloaded code (v2's `f/2` returns `Acc + 2`), never a
/// region of the purged instance; every install succeeds, and once deallocations have run every
/// region of the purged instances is freed. Compared with erl, where the installs are no-ops.
const ABA_DRIVER: &str = r#"
-module(tier2_reload_aba_driver).
-export([run/0, total/2]).

v(Vsn) ->
    "-module(tier2_reload_aba).\n-export([f/2]).\n"
    "f(0, Acc) -> Acc + " ++ integer_to_list(Vsn) ++ ";\n"
    "f(N, Acc) -> f(N - 1, Acc).\n".

compile(Source) ->
    {ok, Toks, _} = erl_scan:string(Source),
    Forms = forms(Toks, [], []),
    {ok, tier2_reload_aba, Bin} = compile:forms(Forms, [binary, report_errors]),
    Bin.

forms([{dot, _} = D | T], Cur, Acc) ->
    {ok, F} = erl_parse:parse_form(lists:reverse([D | Cur])),
    forms(T, [], [F | Acc]);
forms([Tok | T], Cur, Acc) -> forms(T, [Tok | Cur], Acc);
forms([], [], Acc) -> lists:reverse(Acc).

tier2() ->
    try erts_debug:get_internal_state(tier2) of _ -> true catch error:badarg -> false end.

%% Arinsal: `f/2` becomes hot and gets its region through the compiler thread.
install(false) -> ok;
install(true) ->
    true = erts_debug:get_internal_state({tier2_install, tier2_reload_aba, f, 2}),
    ok = erts_debug:get_internal_state(tier2_idle),
    true = erts_debug:get_internal_state({tier2_installed, tier2_reload_aba, f, 2}),
    ok.

allocations(false) -> 0;
allocations(true) -> element(1, erts_debug:get_internal_state(tier2_regions)).

one(Tier2, B1, B2) ->
    {module, _} = erlang:load_module(tier2_reload_aba, B1),
    ok = install(Tier2),
    1 = tier2_reload_aba:f(10, 0),
    true = erlang:delete_module(tier2_reload_aba),
    true = erlang:purge_module(tier2_reload_aba),
    {module, _} = erlang:load_module(tier2_reload_aba, B2),
    ok = install(Tier2),
    V = tier2_reload_aba:f(10, 0),
    true = erlang:delete_module(tier2_reload_aba),
    true = erlang:purge_module(tier2_reload_aba),
    V.

%% The sum of the values, in a loop that runs in its own region on Arinsal.
total([V | Vs], Acc) -> total(Vs, Acc + V);
total([], Acc) -> Acc.

run() ->
    Tier2 = tier2(),
    B1 = compile(v(1)),
    B2 = compile(v(2)),
    ok = erts_debug:set_internal_state(wait, deallocations),
    A0 = allocations(Tier2),
    Vs = [one(Tier2, B1, B2) || _ <- lists:seq(1, 10)],
    ok = erts_debug:set_internal_state(wait, deallocations),
    A0 = allocations(Tier2),
    {lists:usort(Vs), total(Vs, 0)}.
"#;

#[test]
fn region_installs_follow_purge_and_reload() {
    let actual = crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_reload_aba_driver", ABA_DRIVER)],
        flags: &[],
        hot: "[{tier2_reload_aba_driver, total, 2}]",
        expr: "tier2_reload_aba_driver:run()",
    }
    .assert_matches_erl(&["tier2_reload_aba_driver:total/2"]);
    similar_asserts::assert_eq!(
        actual,
        OwnedTerm::Tuple(vec![
            OwnedTerm::list(vec![OwnedTerm::Int(2)]),
            OwnedTerm::Int(20)
        ])
    );
}
