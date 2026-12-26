//! What a match specification of a trace pattern reads from the stack of the traced process.

/// `run/0` of the module `match_spec_stack` in `source`, on erl and on Arinsal, both started with
/// `flags`.
#[track_caller]
fn compare(source: &str, flags: &[&str]) {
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
    let run = |program| crate::common::eval_once(program, flags, &dir, "match_spec_stack:run()");
    let (erl, arinsal) = (run(std::path::Path::new("erl")), run(&cli));
    assert!(erl.is_some(), "no result from erl");
    similar_asserts::assert_eq!(erl: erl, arinsal: arinsal, "{flags:?}");
    std::fs::remove_dir_all(&dir).expect("remove the code directory");
}

/// `{current_stacktrace}` and `{current_stacktrace, N}` give at most as many frames as the
/// `backtrace_depth` of the time when the specification was compiled.
#[test]
fn current_stacktrace_depth_is_backtrace_depth() {
    compare(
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
}

/// `{current_stacktrace}` of a call whose caller has a trace frame on top of the stack, with and
/// without frame pointers. The specification runs with the return address of that frame replaced,
/// and erl then takes the function kept in the frame for a caller.
#[test]
fn current_stacktrace_under_a_trace_frame() {
    let source = r#"
-module(match_spec_stack).
-export([run/0, f/1, g/1]).
f(0) -> 0; f(N) -> 1 + g(N - 1).
g(0) -> 0; g(N) -> f(N - 1).
run() -> [run(Return, Counter) || Return <- [return_trace, exception_trace], Counter <- [true, false]].
run(Return, Counter) ->
    Me = self(),
    Pid = spawn(fun() -> receive go -> f(7) end, Me ! done, receive stop -> ok end end),
    Session = trace:session_create(?MODULE, Me, []),
    Spec = [{'_', [], [{Return}, {message, {{{caller}, {current_stacktrace}}}}]}],
    trace:function(Session, {?MODULE, '_', '_'}, Counter, [call_memory]),
    trace:function(Session, {?MODULE, '_', '_'}, Spec, [local]),
    trace:function(Session, {?MODULE, '_', '_'}, Spec, [meta]),
    trace:process(Session, Pid, true, [call, return_to]),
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
"#;
    compare(source, &[]);
    compare(source, &["+JPperf", "fp"]);
}
