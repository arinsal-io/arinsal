//! Counter-examples to the per-process map token against erl 29.1.1
//! (`fixtures/rt_map_token.erl`): linear funs and threading sites (lists:foldl/3, maps:fold/3,
//! user loops handing a fun's result back to themselves) run while the accumulator is also
//! reachable from the process dictionary, ETS, a message, a stack trace, a trace message, a
//! fun environment, a replaced error handler, an iterator, or a BIF/NIF result that is the
//! argument itself, and across GC, save_calls, return_trace, reload and hibernate. Every
//! retained version, the final values and the identities erl_map.c keeps must equal erl's.

use crate::rt_corpus_driver::Corpus;
use arinsal_difftest::{CallOptions, CallResult, RefErl};
use arinsal_etf::OwnedTerm;

fn classify(case: &OwnedTerm) -> Option<&'static str> {
    matches!(case, OwnedTerm::Atom(_)).then_some("token")
}

#[test]
fn rt_corpus_map_token_match_erl() {
    Corpus {
        module: "rt_map_token",
        source: include_str!("../fixtures/rt_map_token.erl"),
        group: "token",
        groups: &["token"],
        classify,
        op_shapes: false,
        code_path: false,
    }
    .run();
}

/// A nested fold and an owned loop replace the outer fun's token state. The outer lambda
/// returns to the wrapper's caller, so its copies must remain separate from the maps the
/// wrapper kept. Exercise the saved frame pointer as well as the return address.
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
#[test]
fn map_token_nested_updates_with_frame_pointers_match_erl() {
    let flags = ["+JPperf", "fp"];
    let Ok(reference) = RefErl::start_with_erl_args(&flags) else {
        eprintln!("erl unavailable; skipping the frame-pointer token test");
        return;
    };
    let beam =
        crate::common::erl_beam("rt_map_token", include_str!("../fixtures/rt_map_token.erl"))
            .expect("compile the token corpus");
    reference
        .load("rt_map_token", &beam)
        .expect("load the token corpus");
    let expr = "[rt_map_token:run(fold_in_refused_fun), rt_map_token:run(refused_fun_runs_loop),
                 rt_map_token:run(verified_then_wrapped)]";
    let expected = reference.eval(expr).expect("erl frame-pointer result");
    let actual = crate::common::peer_eval(&flags, &[&beam], expr);
    similar_asserts::assert_eq!(expected, actual);
}

/// Counter-examples to the entry sites (`fixtures/rt_map_entry.erl`): a function that calls a
/// fun and hands its result on to a loop of the module, against a loop or a function that
/// keeps what it is handed, a loop that iterates another fun, a result handed to another
/// parameter, exceptions, a collection, a trace match program and a reload of the module or of
/// `lists` between the entry call and the loop. Every retained version and the final values
/// must equal erl's.
#[test]
fn rt_corpus_map_entry_match_erl() {
    Corpus {
        module: "rt_map_entry",
        source: include_str!("../fixtures/rt_map_entry.erl"),
        group: "token",
        groups: &["token"],
        classify,
        op_shapes: false,
        code_path: true,
    }
    .run();
}

/// A linear fun whose module is loaded again from the same binary (the same MD5, so the same
/// fun entry) after the node's debugger instrumentation changed. The fold's threading site
/// hands its token block to the new instance, whose `stash` clause lets it escape; a linear
/// loop of another module then updates the stashed map. Every instance of one MD5 must carry
/// the same marks and clears, or that update writes the stashed map in place.
const DEBUGGER_FUN: &str = r#"-module(rt_map_token_dbg).
-export([run/1, fold_fun/0]).

fold_fun() ->
    fun(stash, Acc) -> put(stashed, Acc), Acc;
       (bump, Acc) ->
            S = get(stashed),
            R = rt_map_token_dbg_site:bump(S, 1),
            put(probe, {erts_debug:same(R, S), erts_debug:same(S, Acc)}),
            Acc;
       (reload, Acc) -> rt_map_token_dbg_site:reload(), Acc;
       (X, Acc) when is_integer(X) -> Acc#{k := X}
    end.

run(Bin) ->
    Parent = self(),
    Loader = spawn_link(fun() -> rt_map_token_dbg_site:loader(Bin) end),
    spawn_opt(fun() ->
                      put(loader, Loader),
                      Seed = maps:from_list([{k, 0}, {a, 1}]),
                      Final = rt_map_token_dbg_site:thread(
                                fold_fun(), Seed, [1, 2, reload, stash, bump, 5]),
                      Parent ! {result, lists:sort(maps:to_list(Final)),
                                lists:sort(maps:to_list(get(stashed))), get(probe)}
              end, [{min_heap_size, 100000}]),
    receive {result, Final, Stashed, Probe} -> {Final, Stashed, Probe} end.
"#;

const DEBUGGER_SITE: &str = r#"-module(rt_map_token_dbg_site).
-export([thread/3, bump/2, reload/0, loader/1]).

thread(F, Acc, [H | T]) -> thread(F, F(H, Acc), T);
thread(F, Acc, []) when is_function(F, 2) -> Acc.

bump(M, 0) -> M;
bump(M, N) -> bump(M#{k := N}, N - 1).

reload() ->
    get(loader) ! {reload, self()},
    receive reloaded -> ok end.

loader(Bin) ->
    receive
        {reload, From} ->
            ok = erl_debugger:toggle_instrumentations(#{line_breakpoint => true}),
            {module, rt_map_token_dbg} =
                code:load_binary(rt_map_token_dbg, "rt_map_token_dbg.beam", Bin),
            From ! reloaded
    end.
"#;

#[test]
fn map_token_same_md5_reload_under_debugger_flags_matches_erl() {
    let Ok(reference) = RefErl::start_with_erl_args(&["+D"]) else {
        eprintln!("erl unavailable; skipping the debugger reload token test");
        return;
    };
    let fun_beam = reference
        .compile_named("rt_map_token_dbg", DEBUGGER_FUN, &[])
        .expect("compile the linear fun module");
    let site_beam = reference
        .compile_named("rt_map_token_dbg_site", DEBUGGER_SITE, &[])
        .expect("compile the site module");
    // Both modules are loaded with the instrumentation off, the fun's again with it on.
    let off = "ok = erl_debugger:toggle_instrumentations(#{line_breakpoint => false})";
    reference.eval(off).expect("instrumentation off on erl");
    reference
        .load("rt_map_token_dbg_site", &site_beam)
        .expect("load the site module on erl");
    reference
        .load("rt_map_token_dbg", &fun_beam)
        .expect("load the linear fun module on erl");
    let expected = reference
        .call_opts(
            "rt_map_token_dbg",
            "run",
            &[OwnedTerm::Binary(fun_beam.clone())],
            &CallOptions {
                timeout_ms: Some(30_000),
                ..CallOptions::default()
            },
        )
        .result;
    assert!(matches!(&expected, CallResult::Ok(_)), "erl: {expected:?}");

    let actual = crate::common::peer_eval(
        &["+D"],
        &[&fun_beam, &site_beam],
        &format!(
            "begin {off}, {{module, _}} = code:ensure_loaded(rt_map_token_dbg_site), \
             {{module, _}} = code:ensure_loaded(rt_map_token_dbg), \
             {{_, Bin, _}} = code:get_object_code(rt_map_token_dbg), \
             rt_map_token_dbg:run(Bin) end"
        ),
    );
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
}

/// A fold primes the process's caller metadata before its site module is purged. The next
/// load reuses the site's return address for a continuation that retains each accumulator.
/// The returned map, the retained accumulators, and the seed must match erl.
const REUSE: &str = r#"-module(rt_map_token_reuse).
-export([run/0]).

site_src(V) ->
    Next = case V of 1 -> "thread"; 2 -> "retain" end,
    "-module(rt_map_token_reuse_site).\n"
    "-export([thread/3, retain/3, version/0]).\n"
    "thread(F, Acc, [H | T]) -> " ++ Next ++ "(F, F(H, Acc), T);\n"
    "thread(_F, Acc, []) -> Acc.\n"
    "retain(F, Acc, T) -> put(saved, [Acc | get(saved)]), thread(F, Acc, T).\n"
    "version() -> " ++ integer_to_list(V) ++ ".\n".

load_site(V) ->
    {ok, Toks, _} = erl_scan:string(site_src(V)),
    {ok, _, Bin} = compile:forms(forms(Toks, [], []), []),
    {module, rt_map_token_reuse_site} = code:load_binary(rt_map_token_reuse_site, "rt_map_token_reuse_site.erl", Bin),
    ok.

forms([], [], Acc) -> lists:reverse(Acc);
forms([{dot, _} = Dot | Rest], Cur, Acc) ->
    {ok, Form} = erl_parse:parse_form(lists:reverse([Dot | Cur])),
    forms(Rest, [], [Form | Acc]);
forms([T | Rest], Cur, Acc) -> forms(Rest, [T | Cur], Acc).

%% The return address of the site in thread/3, from the backtrace of the fun it calls.
site_cp() ->
    try rt_map_token_reuse_site:thread(fun(probe, _) -> throw({cp, backtrace_cp()}) end,
                                      none, [probe])
    catch throw:{cp, Cp} -> Cp
    end.

backtrace_cp() ->
    {backtrace, Bt} = process_info(self(), backtrace),
    {match, [Cp]} = re:run(Bt, "Return addr 0x([0-9A-Fa-f]+) \\(rt_map_token_reuse_site:thread/3",
                           [{capture, all_but_first, list}]),
    list_to_integer(Cp, 16).

%% Purges the site module and loads version V until its site is at Cp again.
reload_at(V, Cp, Attempt) when Attempt =< 20 ->
    true = code:delete(rt_map_token_reuse_site),
    _ = code:purge(rt_map_token_reuse_site),
    load_site(V),
    case site_cp() of
        Cp -> {reused, Attempt};
        _ -> reload_at(V, Cp, Attempt + 1)
    end;
reload_at(_V, _Cp, _Attempt) ->
    not_reused.

layout(M) -> lists:sort(maps:to_list(M)).

%% A fold of the reloaded site whose seed is the outer fold's accumulator.
inner(Seed) ->
    R = rt_map_token_reuse_site:thread(fun(X, A) -> A#{k := X} end, Seed, [10, 20, 30]),
    {layout(Seed), layout(R), erts_debug:same(Seed, R)}.

run() ->
    load_site(1),
    Cp = site_cp(),
    Seed = maps:from_list([{k, 0}, {a, 1}]),
    Before = inner(Seed),
    Parent = self(),
    Ref = make_ref(),
    spawn(fun() -> Parent ! {Ref, reload_at(2, Cp, 1)} end),
    Reuse = receive {Ref, Result} -> Result end,
    put(saved, []),
    After = inner(Seed),
    {[{before, Before}, {after_reload, After}, {seed, layout(Seed)},
      {saved, [layout(M) || M <- get(saved)]},
      {version, rt_map_token_reuse_site:version()}],
     Reuse}.
"#;

#[test]
fn map_token_purge_then_reload_at_reused_addresses_matches_erl() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping the purge and reuse token test");
        return;
    };
    let beam = reference
        .compile_named("rt_map_token_reuse", REUSE, &[])
        .expect("compile the reuse module");
    reference
        .load("rt_map_token_reuse", &beam)
        .expect("load the reuse module on erl");
    let expected = reference
        .call_opts(
            "rt_map_token_reuse",
            "run",
            &[],
            &CallOptions {
                timeout_ms: Some(60_000),
                ..CallOptions::default()
            },
        )
        .result;
    let CallResult::Ok(OwnedTerm::Tuple(expected)) = &expected else {
        panic!("erl: {expected:?}");
    };
    let actual = crate::common::peer_eval(&[], &[&beam], "rt_map_token_reuse:run()");
    let OwnedTerm::Tuple(actual) = &actual else {
        panic!("arinsal: {actual:?}");
    };
    // Where erl places reloaded code is its allocator's business; the values must agree.
    similar_asserts::assert_eq!(expected[0], actual[0]);
    assert!(
        matches!(&actual[1], OwnedTerm::Tuple(reuse)
            if matches!(&reuse[0], OwnedTerm::Atom(a) if a == "reused")),
        "the reloaded site never landed on the purged code's address: {:?}",
        actual[1]
    );
}

/// A linear fun compiled with `+line_coverage` (as `cover` compiles): its body has an
/// `executable_line` per line between the updates. A `badkey` raised by the first update, on
/// its first call (copy path) and after the token threads (in-place path), must carry the
/// update's own line in the stack trace, as erl's.
const COVERAGE: &str = r#"-module(rt_map_token_cov).
-export([run/0]).

fold(L) ->
    lists:foldl(fun(K, Acc) ->
                        A1 = Acc#{K := 1},
                        A1#{z => 2}
                end, #{a => 0}, L).

once(L) ->
    try fold(L) of
        R -> {ok, lists:sort(maps:to_list(R))}
    catch
        error:Reason:St -> {Reason, [{M, F, A, proplists:get_value(line, Loc)} || {M, F, A, Loc} <- St, M =/= erl_eval, M =/= difftest_server]}
    end.

run() -> [once(L) || L <- [[b], [a, b], [a, a, a, b], [a], [a, a]]].
"#;

#[test]
fn map_token_line_coverage_stacktrace_matches_erl() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping the line coverage token test");
        return;
    };
    let beam = reference
        .compile_named(
            "rt_map_token_cov",
            COVERAGE,
            &[OwnedTerm::atom("line_coverage")],
        )
        .expect("compile the coverage module");
    reference
        .load("rt_map_token_cov", &beam)
        .expect("load the coverage module on erl");
    let expected = reference.call("rt_map_token_cov", "run", &[]);
    assert!(matches!(&expected, CallResult::Ok(_)), "erl: {expected:?}");
    let actual = crate::common::peer_eval(&[], &[&beam], "rt_map_token_cov:run()");
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
}

/// `maps:put/3` in a linear fun of `lists:foldl/3` whose value equals the key's, so the stock
/// BIF returns its argument: the caller's own map. With the export traced (`call_light_bif`
/// calls the export) and with save_calls on, the result must never become the token, or a
/// later update writes the caller's map in place. Every retained map and the trace messages
/// must equal erl's.
const TRACED_PUT: &str = r#"-module(rt_map_token_put).
-export([run/0]).

layout(M) -> lists:sort(maps:to_list(M)).

fold(Seed) ->
    lists:foldl(fun(X, A) -> put({seen, X}, A), maps:put(k, X, A) end, Seed, [1, 1, 2, 2, 3]).

case_run() ->
    Seed = maps:from_list([{k, 1}, {a, 1}]),
    Final = fold(Seed),
    {layout(Seed), layout(Final), [layout(get({seen, X})) || X <- [1, 2, 3]],
     erts_debug:same(get({seen, 1}), Seed)}.

traced() ->
    Self = self(),
    Tracer = spawn(fun() -> collect(Self, 0) end),
    1 = erlang:trace_pattern({maps, put, 3}, true, [global]),
    1 = erlang:trace(self(), true, [call, {tracer, Tracer}]),
    R = case_run(),
    erlang:trace(self(), false, [call]),
    erlang:trace_pattern({maps, put, 3}, false, [global]),
    Tracer ! {done, Self},
    N = receive {calls, C} -> C end,
    {R, N}.

collect(Parent, N) ->
    receive
        {trace, Parent, call, {maps, put, [k, _, _]}} -> collect(Parent, N + 1);
        {trace, _, _, _} -> collect(Parent, N);
        {done, P} -> P ! {calls, N}
    end.

saved() ->
    process_flag(save_calls, 10),
    R = case_run(),
    process_flag(save_calls, 0),
    R.

run() ->
    Parent = self(),
    [begin
         spawn(fun() -> Parent ! {self(), F()} end),
         receive {_, Res} -> {Name, Res} end
     end || {Name, F} <- [{plain, fun case_run/0}, {traced, fun traced/0}, {saved, fun saved/0}]].
"#;

#[test]
fn map_token_traced_and_saved_maps_put_matches_erl() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping the traced maps:put token test");
        return;
    };
    let beam = reference
        .compile_named("rt_map_token_put", TRACED_PUT, &[])
        .expect("compile the traced maps:put module");
    reference
        .load("rt_map_token_put", &beam)
        .expect("load the traced maps:put module on erl");
    let expected = reference.call("rt_map_token_put", "run", &[]);
    assert!(matches!(&expected, CallResult::Ok(_)), "erl: {expected:?}");
    let actual = crate::common::peer_eval(&[], &[&beam], "rt_map_token_put:run()");
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
}

/// A loop whose first updates of two keys store the values the map has, on a heap that fills
/// at one of them: the collection moves the map, and the update returns it unchanged, at its
/// new address. It is still the caller's map and must not become the token, or the last
/// iteration, which changes the values, writes the map the caller holds.
const UNCHANGED: &str = r#"-module(rt_map_token_unchanged).
-export([run/0]).

exact(0, M) -> M;
exact(N, M) -> exact(N - 1, M#{1 := a(N), 2 := b(N)}).

assoc(0, M) -> M;
assoc(N, M) -> assoc(N - 1, M#{1 => a(N), 2 => b(N)}).

a(N) when N > 1 -> 1; a(_) -> 99.
b(N) when N > 1 -> 1; b(_) -> 98.

one(Loop, Garbage) ->
    Parent = self(),
    {Pid, Ref} = spawn_monitor(
                   fun() ->
                           G = lists:seq(1, Garbage),
                           Kept = maps:from_list([{1, 1}, {2, 1}, {3, length(G)}]),
                           New = Loop(200, Kept),
                           Parent ! {self(), Kept, New}
                   end),
    receive {'DOWN', Ref, _, _, normal} -> ok end,
    receive {Pid, Kept, New} -> {Kept, New} end.

run() ->
    [one(Loop, Garbage) || Garbage <- lists:seq(1, 200), Loop <- [fun exact/2, fun assoc/2]].
"#;

#[test]
fn map_token_unchanged_update_that_collects_matches_erl() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping the unchanged update token test");
        return;
    };
    let beam = reference
        .compile_named("rt_map_token_unchanged", UNCHANGED, &[])
        .expect("compile the unchanged update module");
    reference
        .load("rt_map_token_unchanged", &beam)
        .expect("load the unchanged update module on erl");
    let expected = reference.call("rt_map_token_unchanged", "run", &[]);
    assert!(matches!(&expected, CallResult::Ok(_)), "erl: {expected:?}");
    let actual = crate::common::peer_eval(&[], &[&beam], "rt_map_token_unchanged:run()");
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
}
