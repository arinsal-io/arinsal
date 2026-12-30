//! What a match specification of a trace pattern reads from the stack of the traced process.

/// `run/0` of the module `match_spec_stack` in `source`, on erl and on Arinsal, both started with
/// `flags`.
#[track_caller]
fn results(source: &str, flags: &[&str]) -> [arinsal_etf::OwnedTerm; 2] {
    const MODULE: &str = "match_spec_stack";
    static RUN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let run = RUN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("{MODULE}-{}-{run}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create the code directory");
    let beam = crate::common::erl_beam(MODULE, source).expect("erlc");
    std::fs::write(dir.join(format!("{MODULE}.beam")), beam).expect("write beam");
    let cli = crate::common::arinsal_binary()
        .expect("arinsal CLI not built; run `cargo build -p arinsal_erl_main`");
    let results = [std::path::Path::new("erl"), &cli].map(|program| {
        crate::common::eval_once(program, flags, &dir, "match_spec_stack:run()")
            .unwrap_or_else(|| panic!("no result from {}", program.display()))
    });
    std::fs::remove_dir_all(&dir).expect("remove the code directory");
    results
}

/// `{current_stacktrace}` and `{current_stacktrace, N}` give at most as many frames as the
/// `backtrace_depth` of the time when the specification was compiled.
#[test]
fn current_stacktrace_depth_is_backtrace_depth() {
    let [erl, arinsal] = results(
        r#"
-module(match_spec_stack).
-export([run/0, f/1, g/1, h/1]).
f(0) -> 0; f(N) -> 1 + g(N - 1).
g(0) -> 0; g(N) -> 1 + h(N - 1).
h(0) -> 0; h(N) -> 1 + f(N - 1).
run() -> [{Depth, Action, trace(Depth, Action)}
          || Depth <- [default, 0, 3, 12],
             Action <- [{current_stacktrace}, {current_stacktrace, 5}, {current_stacktrace, 40}]].
trace(Depth, Action) ->
    Me = self(),
    Pid = spawn(fun() -> receive go -> f(20) end, Me ! done, receive stop -> ok end end),
    Session = trace:session_create(?MODULE, Me, []),
    Old = Depth =:= default orelse erlang:system_flag(backtrace_depth, Depth),
    [trace:function(Session, {?MODULE, F, 1}, [{'_', [], [{message, Action}]}], [local]) || F <- [f, g, h]],
    Depth =:= default orelse erlang:system_flag(backtrace_depth, Old),
    trace:process(Session, Pid, true, [call]),
    Pid ! go,
    receive done -> ok end,
    Ref = trace:delivered(Session, Pid),
    receive {trace_delivered, Pid, Ref} -> ok end,
    trace:session_destroy(Session),
    Pid ! stop,
    events().
events() -> receive {trace, _, call, {_, F, _}, Stack} -> [{F, Stack} | events()] after 0 -> [] end.
"#,
        &[],
    );
    similar_asserts::assert_eq!(erl: erl, arinsal: arinsal);
}

/// `{current_stacktrace}` of a call whose caller has a trace frame on top of the stack, with and
/// without frame pointers, is that of a call without any trace frame. Everything else is as on
/// erl.
///
/// In erl 29.1.1 the stack differs: the specification runs with the return address of the trace
/// frame replaced, and the scan of the stack takes the function kept in the frame for a caller
/// (beam_bp.c, fixup_cp_before_trace; beam_common.c, gather_stacktrace).
#[test]
fn current_stacktrace_under_a_trace_frame() {
    let source = r#"
-module(match_spec_stack).
-export([run/0, f/1, g/1, h/1]).
f(0) -> 0; f(N) -> 1 + g(N - 1).
g(0) -> 0; g(N) -> h(N - 1).
h(0) -> 0; h(N) -> 2 + f(N - 1).
%% The other events and results, the stacks, and the stacks without trace frames.
run() ->
    [begin
         {Others, Stacks} = split(trace([{Return}], Counter, [call | To], Stack)),
         {{Return, Counter, To, Stack}, Others, Stacks, element(2, split(trace([], [], [call], Stack)))}
     end || Return <- [return_trace, exception_trace], Counter <- [[call_memory], [call_time], []],
            To <- [[return_to], []], Stack <- [{current_stacktrace}, {current_stacktrace, 2}]].
trace(Return, Counter, Flags, Stack) ->
    Me = self(),
    Pid = spawn(fun() -> receive go -> f(11) end, Me ! done, receive stop -> ok end end),
    Session = trace:session_create(?MODULE, Me, []),
    Spec = [{'_', [], Return ++ [{message, {{{caller}, Stack}}}]}],
    Counter =:= [] orelse trace:function(Session, {?MODULE, '_', '_'}, true, Counter),
    trace:function(Session, {?MODULE, '_', '_'}, Spec, [local]),
    trace:function(Session, {?MODULE, '_', '_'}, Spec, [meta]),
    trace:process(Session, Pid, true, Flags),
    Pid ! go,
    receive done -> ok end,
    Ref = trace:delivered(Session, Pid),
    receive {trace_delivered, Pid, Ref} -> ok end,
    trace:session_destroy(Session),
    Pid ! stop,
    events().
events() ->
    receive
        {trace, _, What, X} -> [{What, X} | events()];
        {trace, _, What, X, Y} -> [{What, X, Y} | events()];
        {trace_ts, _, What, X, Y, _} -> [{ts, What, X, Y} | events()]
    after 0 -> []
    end.
split(Events) ->
    {[case E of
          {call, F, {Caller, _}} -> {call, F, Caller};
          {ts, call, F, {Caller, _}} -> {ts, call, F, Caller};
          _ -> E
      end || E <- Events],
     [{F, Stack} || E <- Events, {F, {_, Stack}} <- case E of
                                                       {call, F, R} -> [{F, R}];
                                                       {ts, call, F, R} -> [{F, R}];
                                                       _ -> []
                                                   end]}.
"#;
    for flags in [&[][..], &["+JPperf", "fp"]] {
        let [erl, arinsal] = results(source, flags).map(|runs| {
            let arinsal_etf::OwnedTerm::List { elems, .. } = &runs else {
                panic!("not a list of runs: {runs:?}");
            };
            elems.iter().map(fields).collect::<Vec<_>>()
        });
        similar_asserts::assert_eq!(erl.len(), 24);
        similar_asserts::assert_eq!(arinsal.len(), erl.len());
        for (erl, arinsal) in erl.iter().zip(&arinsal) {
            let [run, erl_others, erl_stacks, plain] = erl;
            let [_, others, stacks, arinsal_plain] = arinsal;
            similar_asserts::assert_eq!(erl: erl_others, arinsal: others, "{flags:?} {run:?}");
            similar_asserts::assert_eq!(erl: plain, arinsal: arinsal_plain, "{flags:?} {run:?}");
            similar_asserts::assert_eq!(without_frames: plain, stacks: stacks, "{flags:?} {run:?}");
            // As long as erl has the entries, the runs above have trace frames to pass over.
            assert_ne!(plain, erl_stacks, "{flags:?} {run:?}");
        }
    }
}

/// The four elements of the tuple of a run.
fn fields(run: &arinsal_etf::OwnedTerm) -> [arinsal_etf::OwnedTerm; 4] {
    let arinsal_etf::OwnedTerm::Tuple(fields) = run else {
        panic!("not the tuple of a run: {run:?}");
    };
    fields.clone().try_into().expect("four elements")
}
