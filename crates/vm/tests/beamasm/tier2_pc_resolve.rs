//! Beyond erts: region PCs resolve like module code (`handle_error`, stack traces,
//! `process_info`, crash dumps) and body arithmetic raises `badarith` directly from a region.

use arinsal_difftest::ScratchDir;
use arinsal_difftest::child::CommandExt;
use arinsal_etf::OwnedTerm;

/// Arithmetic raising `badarith` directly from installed self loops (every op, operands of
/// every kind, the pending heap committed before the raise), guard ops failing to `func_info`,
/// adjacent static raises, `try`/`catch` and `erlang:raise/3` around them, and a stacktrace
/// saved from a region that a `call_count` pattern unlinks afterwards.
const RAISE_SOURCE: &str = r#"
-module(tier2_pc_raise).
-export([run/0]).

%% Each operation runs in a self loop over `{A, B}` pairs: a bad pair raises from the loop.
add([{A, B} | T], Acc) -> add(T, [A + B | Acc]); add([], Acc) -> Acc.
sub([{A, B} | T], Acc) -> sub(T, [A - B | Acc]); sub([], Acc) -> Acc.
mul([{A, B} | T], Acc) -> mul(T, [A * B | Acc]); mul([], Acc) -> Acc.
idiv([{A, B} | T], Acc) -> idiv(T, [A div B | Acc]); idiv([], Acc) -> Acc.
irem([{A, B} | T], Acc) -> irem(T, [A rem B | Acc]); irem([], Acc) -> Acc.
band_([{A, B} | T], Acc) -> band_(T, [A band B | Acc]); band_([], Acc) -> Acc.
bor_([{A, B} | T], Acc) -> bor_(T, [A bor B | Acc]); bor_([], Acc) -> Acc.
bxor_([{A, B} | T], Acc) -> bxor_(T, [A bxor B | Acc]); bxor_([], Acc) -> Acc.
bsl_([{A, B} | T], Acc) -> bsl_(T, [A bsl B | Acc]); bsl_([], Acc) -> Acc.
bsr_([{A, B} | T], Acc) -> bsr_(T, [A bsr B | Acc]); bsr_([], Acc) -> Acc.
neg([A | T], Acc) -> neg(T, [-A | Acc]); neg([], Acc) -> Acc.
bnot_([A | T], Acc) -> bnot_(T, [bnot A | Acc]); bnot_([], Acc) -> Acc.

%% Builds a cons cell in the region before raising `badarith`, so the pending heap must be
%% committed to `HTOP` before `handle_error` allocates the stacktrace and arglist.
alloc([{A, B} | T], Acc) ->
    Pair = [A | B],
    alloc(T, [Pair, hd(Pair) + 1 | Acc]);
alloc([], Acc) -> Acc.

%% Guard ops whose fail label is the function's `func_info`: a bad operand is a
%% `function_clause`, never a `badarith`.
g_bsr([{A, B} | T], N) when (A bsr B) == 0 -> g_bsr(T, N + 1); g_bsr([], N) -> N.
g_bnot([A | T], N) when bnot A > 0 -> g_bnot(T, N + 1); g_bnot([], N) -> N.

%% Always-`badarith` operations in adjacent clauses: each raise resolves to its own line, not
%% to the next one's.
two_static([x | T], N) -> two_static(T, N + 1);
two_static([e | _], _) -> -(#{b => []});
two_static([g | _], _) -> +(#{});
two_static([], N) -> N.

try_badarith(L) ->
    try idiv(L, []) of
        V -> {ok, V}
    catch
        Class:Reason:St ->
            {Class, Reason, norm_st(St)}
    end.

reraise_badarith(L) ->
    try
        try add(L, [])
        catch
            Class:Reason:St ->
                erlang:raise(Class, Reason, St)
        end
    catch
        C2:R2:St2 ->
            {C2, R2, norm_st(St2)}
    end.

norm_st(St) ->
    [case Frame of
         {M, F, Args, Loc} when is_list(Args) ->
             {M, F, Args, proplists:get_value(line, Loc), proplists:is_defined(error_info, Loc)};
         {M, F, A, Loc} ->
             {M, F, A, proplists:get_value(line, Loc), proplists:is_defined(error_info, Loc)}
     end || Frame <- lists:sublist(St, 3)].

capture(Fun) ->
    try {ok, Fun()}
    catch Class:Reason:St -> {Class, Reason, norm_st(St)}
    end.

run() ->
    Ok = [{1, 2}, {3, 4}],
    Cases = [
        capture(fun() -> idiv(Ok ++ [{10, 0}], []) end),
        capture(fun() -> irem(Ok ++ [{10, 0}], []) end),
        capture(fun() -> add(Ok ++ [{foo, 1}], []) end),
        capture(fun() -> add(Ok ++ [{1, []}], []) end),
        capture(fun() -> sub(Ok ++ [{[1], 2}], []) end),
        capture(fun() -> mul(Ok ++ [{bar, 3}], []) end),
        capture(fun() -> idiv(Ok ++ [{foo, 2}], []) end),
        capture(fun() -> irem(Ok ++ [{2, bar}], []) end),
        capture(fun() -> band_(Ok ++ [{foo, 1}], []) end),
        capture(fun() -> bor_(Ok ++ [{1, []}], []) end),
        capture(fun() -> bxor_(Ok ++ [{[a], 1}], []) end),
        capture(fun() -> bsl_(Ok ++ [{foo, 2}], []) end),
        capture(fun() -> bsr_(Ok ++ [{2, bar}], []) end),
        capture(fun() -> neg([1, 2, foo], []) end),
        capture(fun() -> bnot_([1, 2, []], []) end),
        capture(fun() -> g_bsr([{0, 1}, {[], 1}], 0) end),
        capture(fun() -> g_bsr([{1, 3}, {1, foo}], 0) end),
        capture(fun() -> g_bnot([-5, foo], 0) end),
        capture(fun() -> two_static([x, x, e], 0) end),
        capture(fun() -> two_static([x, g], 0) end),
        capture(fun() -> alloc(Ok ++ [{foo, 2}], []) end),
        %% Boxed operands: the baseline raises.
        capture(fun() -> add(Ok ++ [{1.5, 2}, {{}, 1}], []) end),
        capture(fun() -> idiv(Ok ++ [{1.5, 2}], []) end),
        %% Results the loops compute.
        capture(fun() -> {add(Ok, []), mul(Ok, []), bsl_(Ok, []), neg([1, -2], [])} end),
        try_badarith(Ok ++ [{7, 0}]),
        try_badarith(Ok ++ [{foo, 3}]),
        reraise_badarith(Ok ++ [{foo, 1}])
    ],
    %% A stacktrace saved while `idiv/2` had its region still resolves after a `call_count`
    %% pattern unlinked the region (on erl, the pattern only counts).
    Saved = try idiv(Ok ++ [{9, 0}], []) catch C:R:St -> {C, R, St} end,
    1 = erlang:trace_pattern({?MODULE, idiv, 2}, true, [local, call_count]),
    {SC, SR, SSt} = Saved,
    {Cases, {SC, SR, norm_st(SSt)}}.
"#;

/// Every arithmetic loop of `tier2_pc_raise` gets its region through the compiler thread; the
/// results, exceptions and stack traces equal erl's.
#[test]
fn region_badarith_raises_directly_matching_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_pc_raise", RAISE_SOURCE)],
        flags: &[],
        hot: "[tier2_pc_raise]",
        expr: "tier2_pc_raise:run()",
    }
    .assert_matches_erl(&[
        "tier2_pc_raise:add/2",
        "tier2_pc_raise:sub/2",
        "tier2_pc_raise:mul/2",
        "tier2_pc_raise:idiv/2",
        "tier2_pc_raise:irem/2",
        "tier2_pc_raise:band_/2",
        "tier2_pc_raise:bor_/2",
        "tier2_pc_raise:bxor_/2",
        "tier2_pc_raise:bsl_/2",
        "tier2_pc_raise:bsr_/2",
        "tier2_pc_raise:neg/2",
        "tier2_pc_raise:bnot_/2",
        "tier2_pc_raise:alloc/2",
        "tier2_pc_raise:g_bsr/2",
        "tier2_pc_raise:g_bnot/2",
        "tier2_pc_raise:two_static/2",
    ]);
}

/// Process sampled with `process_info(P, [current_function, current_location, current_stacktrace])`
/// while running inside an installed region loop.
const PROC_INFO_SOURCE: &str = r#"
-module(tier2_pc_procinfo).
-export([spin/2, run/0]).

spin(0, Acc) ->
    Acc;
spin(N, Acc) ->
    spin(N - 1, Acc + 1).

sample_ok(Pid) ->
    true = erlang:suspend_process(Pid),
    Info = process_info(Pid, [current_function, current_location, current_stacktrace]),
    true = erlang:resume_process(Pid),
    [{current_function, CF}, {current_location, CL}, {current_stacktrace, St}] = Info,
    CF =:= {?MODULE, spin, 2}
        andalso element(1, CL) =:= ?MODULE
        andalso element(2, CL) =:= spin
        andalso element(3, CL) =:= 2
        andalso is_integer(proplists:get_value(line, element(4, CL)))
        andalso St =/= []
        andalso element(1, hd(St)) =:= ?MODULE
        andalso element(2, hd(St)) =:= spin
        andalso element(3, hd(St)) =:= 2
        andalso is_integer(proplists:get_value(line, element(4, hd(St)))).

%% Every sample finds the spinner inside `spin/2`.
samples(_, 0) ->
    true;
samples(Pid, Left) ->
    case sample_ok(Pid) of
        true ->
            samples(Pid, Left - 1);
        false ->
            false
    end.

%% Returns once the spinner has entered `spin/2`.
started(Pid) ->
    case process_info(Pid, current_function) of
        {current_function, {?MODULE, spin, 2}} -> ok;
        _ -> erlang:yield(), started(Pid)
    end.

run() ->
    %% Counting down from -1 never reaches the `0` clause: the spinner runs until killed, so
    %% it outlives every sample however fast its region is.
    Pid = spawn_link(fun() -> spin(-1, 0) end),
    ok = started(Pid),
    Ok = samples(Pid, 20),
    unlink(Pid),
    exit(Pid, kill),
    Ok.
"#;

/// The spinner runs in the region of `spin/2`, installed through the compiler thread; every
/// sample reads `spin/2` as on erl.
#[test]
fn region_process_info_current_location_and_stacktrace_match_erl() {
    let actual = crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_pc_procinfo", PROC_INFO_SOURCE)],
        flags: &[],
        hot: "[{tier2_pc_procinfo, spin, 2}]",
        expr: "tier2_pc_procinfo:run()",
    }
    .assert_matches_erl(&["tier2_pc_procinfo:spin/2"]);
    similar_asserts::assert_eq!(actual, OwnedTerm::atom("true"));
}

/// `cat/2` is a body recursion that builds a list, run as a loop whose returns schedule out
/// in the region and resume there: the worker is suspended at such a schedule-out, so its
/// `c_p->i` is a region PC when the node halts and dumps.
const CRASH_DUMP_SOURCE: &str = r#"
-module(tier2_pc_dump).
-export([cat/2, run/0]).

cat([], L) -> L;
cat([H | T], L) -> [H | cat(T, L)].

work(L) ->
    _ = cat(L, []),
    work(L).

run() ->
    false = erts_debug:set_internal_state(available_internal_state, true),
    true = erts_debug:get_internal_state({tier2_install, ?MODULE, cat, 2}),
    ok = erts_debug:get_internal_state(tier2_idle),
    true = erts_debug:get_internal_state({tier2_installed, ?MODULE, cat, 2}),
    L = lists:seq(1, 200000),
    Pid = spawn(fun() -> work(L) end),
    register(tier2_pc_dump_worker, Pid),
    ok = suspend_in_region(Pid),
    erlang:halt("tier2_region_dump").

%% Suspends the worker once it is scheduled out at a resume point of the region.
suspend_in_region(Pid) ->
    true = erlang:suspend_process(Pid),
    case erts_debug:get_internal_state({tier2_resume_point, Pid}) of
        true ->
            ok;
        false ->
            true = erlang:resume_process(Pid),
            erlang:yield(),
            suspend_in_region(Pid)
    end.
"#;

#[test]
fn region_crash_dump_resolves_region_pc() {
    let beam = crate::common::erl_beam("tier2_pc_dump", CRASH_DUMP_SOURCE)
        .expect("erlc compiles the test module");
    let arinsal = crate::common::arinsal_binary().expect("build arinsal first");
    let scratch = ScratchDir::new("tier2-pc-dump");
    std::fs::write(scratch.path().join("tier2_pc_dump.beam"), &beam).expect("write beam");
    let dump_path = scratch.path().join("erl_crash.dump");

    let output = arinsal_difftest::child::timeout()
        .arg("60")
        .arg(&arinsal)
        .args([
            "+S",
            "2",
            "-noshell",
            "-pa",
            scratch.path().to_str().expect("utf8 path"),
            "-eval",
            "tier2_pc_dump:run().",
        ])
        .env("ERL_CRASH_DUMP", &dump_path)
        .env("ERL_CRASH_DUMP_SECONDS", "30")
        .output_polled()
        .expect("run crash dump probe");
    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let dump = std::fs::read_to_string(&dump_path).expect("read crash dump");
    // Locate the worker process section and verify its Program counter, a region PC, resolves
    // to `tier2_pc_dump:cat/2 + <non-negative offset>` (never `unknown function`).
    let worker_idx = dump
        .find("Name: tier2_pc_dump_worker")
        .expect("worker process in crash dump");
    let section = &dump[worker_idx..(worker_idx + 1024).min(dump.len())];
    let pc_line = section
        .lines()
        .find(|l| l.starts_with("Program counter:"))
        .unwrap_or_else(|| panic!("no Program counter line in worker section:\n{section}"));
    assert!(
        pc_line.contains("tier2_pc_dump:cat/2"),
        "expected resolved tier2_pc_dump:cat/2 in crash dump, got: {pc_line}"
    );
    assert!(
        !pc_line.contains("unknown function"),
        "crash dump failed to resolve region PC: {pc_line}"
    );
}
