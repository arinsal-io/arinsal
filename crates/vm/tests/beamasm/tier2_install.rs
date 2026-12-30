//! Beyond erts: tier-2 prologue installation through the compiler thread, unlinking by a
//! breakpoint, NIF and purge, breakpoint/NIF exclusion and thread-progress deferred free.
//!
//! Every region here is installed as production installs it: the function becomes hot
//! (`{tier2_install, M, F, A}`), the compiler thread builds and admits its region, and
//! `tier2_idle` waits until it is served. Every target is a loop, the shape the install rule
//! admits; a function it rejects (`call_out/1`) gets no region.

use arinsal_difftest::child::CommandExt as _;
use arinsal_etf::OwnedTerm;
use std::path::{Path, PathBuf};
use std::process::Command;

const TARGET_SOURCE: &str = r#"
-module(tier2_install_target).
-export([rev/2, sum/2, call_out/1, helper/1]).

rev([], Acc) -> Acc;
rev([H | T], Acc) -> rev(T, [H | Acc]).

sum(0, Acc) -> Acc;
sum(N, Acc) when is_integer(N), N > 0 -> sum(N - 1, Acc + N).

call_out(X) ->
    A = helper(X),
    {ok, A}.

helper(X) -> X + 1.
"#;

/// The Arinsal-only probes the tests use.
const PROBE_SOURCE: &str = r#"
-module(tier2_probe).
-export([install/3, installed/3, unlinks/1, counter/1, regions/0]).

%% `M:F/A` becomes hot; returns whether it has a region once the compiler thread served it.
install(M, F, A) ->
    _ = erts_debug:get_internal_state({tier2_install, M, F, A}),
    ok = erts_debug:get_internal_state(tier2_idle),
    installed(M, F, A).

installed(M, F, A) -> erts_debug:get_internal_state({tier2_installed, M, F, A}).

unlinks(Cause) ->
    proplists:get_value(Cause, proplists:get_value(unlinks, erts_debug:get_internal_state(tier2))).

counter(Name) -> proplists:get_value(Name, erts_debug:get_internal_state(tier2)).

%% `{Allocations, TableLen, Retired}`.
regions() ->
    {Allocs, _, Table, Retired, _, _} = erts_debug:get_internal_state(tier2_regions),
    {Allocs, Table, Retired}.
"#;

const PURGE_SOURCE: &str = r#"
-module(tier2_purge_target).
-export([f1/2, f2/2]).

f1(0, Acc) -> Acc;
f1(N, Acc) -> f1(N - 1, Acc + 1).

f2([], Acc) -> Acc;
f2([H | T], Acc) -> f2(T, [{H} | Acc]).
"#;

const NIF_ERL_SOURCE: &str = r#"
-module(tier2_nif_target).
-export([init_nif/1, nif_add/2, pure_add/2]).

init_nif(Path) ->
    erlang:load_nif(Path, 0).

nif_add(A, 0) -> A;
nif_add(A, B) -> nif_add(A + 1, B - 1).

pure_add(A, 0) -> A;
pure_add(A, B) -> pure_add(A + 1, B - 1).
"#;

const NIF_C_SOURCE: &str = r#"
#include "erl_nif.h"

static ERL_NIF_TERM nif_add(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    int a = 0, b = 0;
    if (argc != 2 || !enif_get_int(env, argv[0], &a) || !enif_get_int(env, argv[1], &b)) {
        return enif_make_badarg(env);
    }
    return enif_make_int(env, a + b + 100);
}

static ErlNifFunc nif_funcs[] = {
    {"nif_add", 2, nif_add, 0}
};

ERL_NIF_INIT(tier2_nif_target, nif_funcs, NULL, NULL, NULL, NULL)
"#;

/// `expr` on a fresh arinsal node with `beams` and the probe module on the code path.
fn eval(flags: &[&str], beams: &[&[u8]], expr: &str) -> OwnedTerm {
    let probe =
        crate::common::erl_beam("tier2_probe", PROBE_SOURCE).expect("erlc compiles the probe");
    let mut all = beams.to_vec();
    all.push(&probe);
    crate::common::peer_eval(
        flags,
        &all,
        &format!(
            "begin false = erts_debug:set_internal_state(available_internal_state, true), {expr} end"
        ),
    )
}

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

/// Install through the compiler thread, live execution through the linked prologues (results,
/// yields, `function_clause` stacktrace), the install rule's rejection of a function that removes
/// no work, an unlink by `call_count` restoring the baseline, and freeing of the region memory
/// only after thread progress (`wait, deallocations`).
#[test]
fn install_unlink_live_execution_and_deferred_free() {
    let beam = crate::common::erl_beam("tier2_install_target", TARGET_SOURCE)
        .expect("erlc compiles the test module");
    let actual = eval(
        &[],
        &[&beam],
        "M = tier2_install_target, \
         {module, M} = code:ensure_loaded(M), \
         false = tier2_probe:installed(M, rev, 2), \
         true = tier2_probe:install(M, rev, 2), \
         false = tier2_probe:install(M, call_out, 1), \
         false = erts_debug:get_internal_state({tier2_install, M, rev, 2}), \
         Expected = lists:reverse(lists:seq(1, 5000)), \
         Expected = M:rev(lists:seq(1, 5000), []), \
         {ok, 42} = M:call_out(41), \
         {error, function_clause, [{M, rev, [bad, []], _} | _]} = \
             try M:rev(bad, []) catch C:E:St -> {C, E, St} end, \
         {AllocsBefore, TableBefore, _} = tier2_probe:regions(), \
         Bp0 = tier2_probe:unlinks(breakpoint), \
         1 = erlang:trace_pattern({M, rev, 2}, true, [local, call_count]), \
         false = tier2_probe:installed(M, rev, 2), \
         ok = erts_debug:set_internal_state(wait, deallocations), \
         {AllocsAfter, TableAfter, RetiredAfter} = tier2_probe:regions(), \
         [3, 2, 1] = M:rev([1, 2, 3], []), \
         {call_count, 4} = erlang:trace_info({M, rev, 2}, call_count), \
         {tier2_probe:unlinks(breakpoint) - Bp0, \
          TableBefore - TableAfter, AllocsBefore - AllocsAfter, RetiredAfter}",
    );
    similar_asserts::assert_eq!(
        actual,
        OwnedTerm::Tuple(vec![
            OwnedTerm::Int(1),
            OwnedTerm::Int(1),
            OwnedTerm::Int(1),
            OwnedTerm::Int(0),
        ])
    );
}

/// Worker processes call `sum/2` and `rev/2` across schedulers while the main process installs
/// both (through the compiler thread) and unlinks both (`call_count` on, then off) forty times:
/// every round finds both installed and unlinks both, readers never observe a torn prologue or freed region
/// memory, and every retired region is freed after thread progress.
#[test]
fn concurrent_install_unlink_under_active_callers() {
    let beam = crate::common::erl_beam("tier2_install_target", TARGET_SOURCE)
        .expect("erlc compiles the test module");
    let actual = eval(
        &["+S", "4"],
        &[&beam],
        "M = tier2_install_target, \
         {module, M} = code:ensure_loaded(M), \
         Self = self(), \
         SumExpected = 500 * 501 div 2, \
         Worker = fun W(0) -> Self ! {done, self()}; \
                      W(K) -> \
                          SumExpected = M:sum(500, 0), \
                          [5, 4, 3, 2, 1] = M:rev([1, 2, 3, 4, 5], []), \
                          W(K - 1) \
                  end, \
         Pids = [spawn_monitor(fun() -> Worker(400) end) || _ <- lists:seq(1, 4)], \
         Installed0 = tier2_probe:counter(installed), \
         Bp0 = tier2_probe:unlinks(breakpoint), \
         lists:foreach(fun(_) -> \
             _ = erts_debug:get_internal_state({tier2_install, M, sum, 2}), \
             _ = erts_debug:get_internal_state({tier2_install, M, rev, 2}), \
             ok = erts_debug:get_internal_state(tier2_idle), \
             true = tier2_probe:installed(M, sum, 2), \
             true = tier2_probe:installed(M, rev, 2), \
             [1 = erlang:trace_pattern({M, F, 2}, true, [local, call_count]) || F <- [sum, rev]], \
             [1 = erlang:trace_pattern({M, F, 2}, false, [local, call_count]) || F <- [sum, rev]] \
         end, lists:seq(1, 40)), \
         [begin receive {done, P} -> ok end, \
                receive {'DOWN', R, _, _, normal} -> ok end \
          end || {P, R} <- Pids], \
         ok = erts_debug:set_internal_state(wait, deallocations), \
         {_, _, Retired} = tier2_probe:regions(), \
         {tier2_probe:counter(installed) - Installed0 >= 80, \
          tier2_probe:unlinks(breakpoint) - Bp0, \
          tier2_probe:installed(M, sum, 2), tier2_probe:installed(M, rev, 2), Retired}",
    );
    // The hot sampling may install regions of other modules meanwhile (the evaluator's own
    // code): only this module's installs and unlinks are counted exactly.
    similar_asserts::assert_eq!(
        actual,
        OwnedTerm::Tuple(vec![
            OwnedTerm::atom("true"),
            OwnedTerm::Int(80),
            OwnedTerm::atom("false"),
            OwnedTerm::atom("false"),
            OwnedTerm::Int(0),
        ])
    );
}

/// Breakpoint / `call_count` exclusion: a local `call_count` pattern on an installed function
/// unlinks it (`unlinks.breakpoint`), a compile requested while it is armed installs nothing
/// (its instance excludes it: `excluded`), and once the pattern is cleared the function installs
/// again.
#[test]
fn breakpoint_and_call_count_exclusion() {
    let beam = crate::common::erl_beam("tier2_install_target", TARGET_SOURCE)
        .expect("erlc compiles the test module");
    let actual = eval(
        &[],
        &[&beam],
        "M = tier2_install_target, \
         {module, M} = code:ensure_loaded(M), \
         true = tier2_probe:install(M, rev, 2), \
         Bp0 = tier2_probe:unlinks(breakpoint), \
         1 = erlang:trace_pattern({M, rev, 2}, true, [local, call_count]), \
         false = tier2_probe:installed(M, rev, 2), \
         Bp1 = tier2_probe:unlinks(breakpoint), \
         Excluded0 = tier2_probe:counter(excluded), \
         false = tier2_probe:install(M, rev, 2), \
         Excluded1 = tier2_probe:counter(excluded), \
         [3, 2, 1] = M:rev([1, 2, 3], []), \
         {call_count, 4} = erlang:trace_info({M, rev, 2}, call_count), \
         1 = erlang:trace_pattern({M, rev, 2}, false, [local, call_count]), \
         true = tier2_probe:install(M, rev, 2), \
         [4, 3, 2, 1] = M:rev([1, 2, 3, 4], []), \
         {Bp1 - Bp0, Excluded1 - Excluded0}",
    );
    similar_asserts::assert_eq!(
        actual,
        OwnedTerm::Tuple(vec![OwnedTerm::Int(1), OwnedTerm::Int(1)])
    );
}

/// NIF exclusion: `erlang:load_nif/2` unlinks the
/// region of the NIF function (`unlinks.nif`) while the other function keeps its region; after
/// `load_nif` finishes, a compile of the NIF function installs nothing (`excluded`).
#[test]
fn load_nif_exclusion_and_unlink() {
    let dir = arinsal_difftest::ScratchDir::new("arinsal-tier2-nif");
    let beam = crate::common::erl_beam("tier2_nif_target", NIF_ERL_SOURCE)
        .expect("erlc compiles the test module");
    let so_base = compile_nif_so(dir.path(), "tier2_nif_target", NIF_C_SOURCE);
    let actual = eval(
        &[],
        &[&beam],
        &format!(
            "M = tier2_nif_target, \
             {{module, M}} = code:ensure_loaded(M), \
             true = tier2_probe:install(M, nif_add, 2), \
             true = tier2_probe:install(M, pure_add, 2), \
             3 = M:nif_add(1, 2), \
             Nif0 = tier2_probe:unlinks(nif), \
             ok = M:init_nif(\"{}\"), \
             false = tier2_probe:installed(M, nif_add, 2), \
             true = tier2_probe:installed(M, pure_add, 2), \
             Nif1 = tier2_probe:unlinks(nif), \
             103 = M:nif_add(1, 2), \
             ok = erts_debug:set_internal_state(wait, deallocations), \
             Excluded0 = tier2_probe:counter(excluded), \
             false = tier2_probe:install(M, nif_add, 2), \
             Excluded1 = tier2_probe:counter(excluded), \
             130 = M:nif_add(10, 20), \
             30 = M:pure_add(10, 20), \
             {{Nif1 - Nif0, Excluded1 - Excluded0}}",
            so_base.display()
        ),
    );
    similar_asserts::assert_eq!(
        actual,
        OwnedTerm::Tuple(vec![OwnedTerm::Int(1), OwnedTerm::Int(1)])
    );
}

const NIF_RUNNING_ERL_SOURCE: &str = r#"
-module(tier2_nif_running).
-nifs([count/2]).
-export([load/1, count/2, run/2]).

load(Path) -> erlang:load_nif(Path, 0).

count(0, Acc) -> {erl, Acc};
count(N, Acc) -> count(N - 1, Acc + 1).

%% `Workers` processes count inside the region of `count/2` while the library replaces it.
run(Path, Workers) ->
    Total = 1 bsl 40,
    Self = self(),
    Pids = [spawn(fun() -> Self ! {self(), count(Total, 0)} end) || _ <- lists:seq(1, Workers)],
    receive after 100 -> ok end,
    Running = [process_info(P, current_function) || P <- Pids],
    ok = load(Path),
    Results = [receive {P, R} -> R after 60000 -> timeout end || P <- Pids],
    {lists:usort(Running),
     lists:usort([case R of
                      {nif, N, A} when N + A =:= Total, A > 0 -> ok;
                      Other -> Other
                  end || R <- Results])}.
"#;

const NIF_RUNNING_C_SOURCE: &str = r#"
#include "erl_nif.h"

static ERL_NIF_TERM count(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    return enif_make_tuple3(env, enif_make_atom(env, "nif"), argv[0], argv[1]);
}

static ErlNifFunc nif_funcs[] = {
    {"count", 2, count, 0}
};

ERL_NIF_INIT(tier2_nif_running, nif_funcs, NULL, NULL, NULL, NULL)
"#;

/// `load_nif` replaces a function while processes run inside its region: some are scheduled
/// out at a yield of the region, some run it on another scheduler until the stop. Every one of
/// them leaves the region through the baseline body behind the native stub and makes its next
/// call into the library, so each result is `{nif, N, Acc}` with nothing counted twice or lost.
fn load_nif_with_processes_inside_the_region(flags: &[&str]) {
    let dir = arinsal_difftest::ScratchDir::new("arinsal-tier2-nif-running");
    let beam = crate::common::erl_beam("tier2_nif_running", NIF_RUNNING_ERL_SOURCE)
        .expect("erlc compiles the test module");
    let so_base = compile_nif_so(dir.path(), "tier2_nif_running", NIF_RUNNING_C_SOURCE);
    let actual = eval(
        flags,
        &[&beam],
        &format!(
            "M = tier2_nif_running, \
             {{module, M}} = code:ensure_loaded(M), \
             true = tier2_probe:install(M, count, 2), \
             {{erl, 1000}} = M:count(1000, 0), \
             Nif0 = tier2_probe:unlinks(nif), \
             {{Running, Results}} = M:run(\"{}\", 12), \
             {{case Running of [{{current_function, {{M, count, 2}}}}] -> in_count; _ -> Running end, \
               case Results of [ok] -> ok; _ -> Results end, \
               tier2_probe:installed(M, count, 2), tier2_probe:unlinks(nif) - Nif0}}",
            so_base.display()
        ),
    );
    similar_asserts::assert_eq!(
        actual,
        OwnedTerm::Tuple(vec![
            OwnedTerm::Atom("in_count".into()),
            OwnedTerm::Atom("ok".into()),
            OwnedTerm::Atom("false".into()),
            OwnedTerm::Int(1),
        ])
    );
}

#[test]
fn load_nif_with_processes_inside_the_region_on_one_scheduler() {
    load_nif_with_processes_inside_the_region(&["+S", "1:1"]);
}

#[test]
fn load_nif_with_processes_inside_the_region_on_many_schedulers() {
    load_nif_with_processes_inside_the_region(&["+S", "8:8"]);
}

/// Module purge removes every installed region of the purged instance from `RegionTable`,
/// counts `unlinks.purge`, and frees its region memory after thread progress.
/// The second region may join the pending batch while the first grace period is in flight.
#[test]
fn purge_frees_installed_regions() {
    let beam = crate::common::erl_beam("tier2_purge_target", PURGE_SOURCE)
        .expect("erlc compiles the test module");
    let actual = eval(
        &[],
        &[&beam],
        "M = tier2_purge_target, \
         {module, M} = code:ensure_loaded(M), \
         true = tier2_probe:install(M, f1, 2), \
         true = tier2_probe:install(M, f2, 2), \
         5 = M:f1(5, 0), \
         [{b}, {a}] = M:f2([a, b], []), \
         Purge0 = tier2_probe:unlinks(purge), \
         {Allocs0, Table0, _} = tier2_probe:regions(), \
         true = code:delete(M), \
         false = code:purge(M), \
         {_, Table1, _} = tier2_probe:regions(), \
         Purges = tier2_probe:unlinks(purge) - Purge0, \
         ok = erts_debug:set_internal_state(wait, thread_progress), \
         ok = erts_debug:set_internal_state(wait, thread_progress), \
         {Allocs1, _, Retired} = tier2_probe:regions(), \
         {Purges, Table0 - Table1, Allocs0 - Allocs1, Retired}",
    );
    similar_asserts::assert_eq!(
        actual,
        OwnedTerm::Tuple(vec![
            OwnedTerm::Int(2),
            OwnedTerm::Int(2),
            OwnedTerm::Int(2),
            OwnedTerm::Int(0),
        ])
    );
}
