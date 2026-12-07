use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::{Term, VecHeap, from_owned, to_owned};

const SOURCE: &str = r#"
-module(raise_stacktrace_differential).
-compile(nowarn_deprecated_catch).
-export([explicit/0, explicit_classes/0, explicit_fun_frames/0,
         reraise_after_bif_trap/0, limited/1, invalid_frame/0,
         error3_none/2, error3_list/2, error3_empty/2, error_none/0, raise_catch_state/0,
         clamped_depth/0]).

explicit() ->
    try erlang:raise(error, reason,
                     [{legacy_module, legacy_function, 2},
                      {modern_module, modern_function, 1,
                       [{file, "trace.erl"}, {line, 7}]}])
    catch Class:Reason:Stack -> {Class, Reason, Stack}
    end.

explicit_classes() ->
    [try erlang:raise(Class, {raised, Class}, [])
     catch C:R:S -> {C, R, S}
     end || Class <- [error, exit, throw]].

explicit_fun_frames() ->
    Fun = fun lists:reverse/1,
    Frames = [{Fun, [[value]]}, {Fun, [[other]], [{line, 7}]}],
    try erlang:raise(error, reason, Frames)
    catch error:reason:Stack ->
        [case Frame of
             {Fun, Args, Location} -> {Args, Location};
             Other -> Other
         end || Frame <- Stack]
    end.

reraise_after_bif_trap() ->
    Bytes = lists:duplicate(400000, $a),
    try lists:map(fun(_) ->
        try list_to_binary([Bytes, oops])
        catch Class:Reason:Stack -> erlang:raise(Class, Reason, Stack)
        end
    end, [one])
    catch Class:Reason:Stack -> {Class, Reason, Stack}
    end.

limited(Depth) ->
    Old = erlang:system_flag(backtrace_depth, Depth),
    try explicit()
    after erlang:system_flag(backtrace_depth, Old)
    end.

%% `erts_backtrace_depth` is an int, clamped to MAX_BACKTRACE_SIZE.
clamped_depth() ->
    Old = erlang:system_flag(backtrace_depth, 1 bsl 40),
    Max = erlang:system_flag(backtrace_depth, 0),
    Zero = erlang:system_flag(backtrace_depth, Old),
    {Max, Zero}.

invalid_frame() ->
    Fun = fun lists:reverse/1,
    [erlang:raise(error, reason, Stack) ||
        Stack <- [[invalid_frame],
                  [{not_a_fun, []}],
                  [{Fun, [], not_a_location}],
                  [{module, function, 0, not_a_location}],
                  [{module, function, 0, []} | improper_tail]]].

error3_none(_Left, _Right) ->
    try erlang:error(reason, none, [{error_info, #{module => raise_stacktrace_differential}}])
    catch error:reason:Stack -> hd(Stack)
    end.

error3_list(Left, Right) ->
    try erlang:error(reason, [Left, Right], [{error_info, #{module => raise_stacktrace_differential}}])
    catch error:reason:Stack -> hd(Stack)
    end.

error3_empty(_Left, _Right) ->
    try erlang:error(reason, [], [{error_info, #{module => raise_stacktrace_differential}}])
    catch error:reason:Stack -> hd(Stack)
    end.

error_none() ->
    try erlang:error(reason, none, [{error_info, #{module => exception}}])
    catch Class:Reason:Stack -> {Class, Reason, hd(Stack)}
    end.

raise_catch_state() ->
    {catchlevel, Level} = process_info(self(), catchlevel),
    Results = [raise_catch_state(Class) || Class <- [error, exit, throw]],
    {catchlevel, Level} = process_info(self(), catchlevel),
    Results.

raise_catch_state(Class) ->
    First = try
        try erlang:raise(Class, {first, Class}, [{first_module, first_function, 1, []}])
        catch C1:R1:S1 -> erlang:raise(C1, R1, S1)
        end
    catch C2:R2:S2 -> {C2, R2, S2}
    end,
    Caught = catch erlang:raise(Class, {second, Class}, [{second_module, second_function, 2, []}]),
    Fresh = try erlang:error(fresh, [Class], [{error_info, #{cause => Class}}])
            catch C3:R3:S3 -> {C3, R3, hd(S3)}
            end,
    {Pid, Ref} = spawn_monitor(fun() ->
        erlang:raise(Class, {uncaught, Class}, [{last_module, last_function, 0, []}])
    end),
    receive
        {'DOWN', Ref, process, Pid, Down} -> {First, Caught, Fresh, Down}
    end.
"#;

fn vm_call(vm: &mut crate::common::Vm, function: &str, args: &[OwnedTerm]) -> CallResult {
    let mut heap = VecHeap::new();
    let args = args
        .iter()
        .map(|arg| from_owned(arg, &mut heap).expect("test argument"))
        .collect::<Vec<Term>>();
    match vm.eval_exported("raise_stacktrace_differential", function, &args) {
        Ok(outcome) => CallResult::Ok(to_owned(outcome.term).expect("test result")),
        Err(error) => CallResult::TransportError(error.to_string()),
    }
}

/// Drops the harness frame under the evaluated call: `difftest_server` on the reference node,
/// `arinsal_eval_carrier` on the VM (both call the function from their own frame).
fn trim_harness_frame(result: CallResult) -> CallResult {
    let CallResult::Ok(mut result) = result else {
        return result;
    };
    let OwnedTerm::Tuple(fields) = &mut result else {
        return CallResult::Ok(result);
    };
    if let Some(OwnedTerm::List { elems, .. }) = fields.get_mut(2) {
        elems.retain(|frame| {
            !matches!(frame,
                OwnedTerm::Tuple(fields)
                    if matches!(fields.first(), Some(OwnedTerm::Atom(module))
                        if module == "difftest_server" || module == "arinsal_eval_carrier")
            )
        });
    }
    CallResult::Ok(result)
}

#[test]
fn legacy_raise_frames_and_depth_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping raise stacktrace differential test");
        return;
    };
    let beam = reference
        .compile_named("raise_stacktrace_differential", SOURCE, &[])
        .expect("compile raise_stacktrace_differential");
    reference
        .load("raise_stacktrace_differential", &beam)
        .expect("load raise_stacktrace_differential");
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load test module");

    for function in [
        "explicit",
        "explicit_classes",
        "explicit_fun_frames",
        "invalid_frame",
        "error_none",
        "clamped_depth",
    ] {
        let expected = reference.call("raise_stacktrace_differential", function, &[]);
        let actual = vm_call(&mut vm, function, &[]);
        similar_asserts::assert_eq!(actual, expected, "{function}");
    }
    // RefErl::call and the VM's eval carrier each add their own frame to the trace.
    let expected = trim_harness_frame(reference.call(
        "raise_stacktrace_differential",
        "reraise_after_bif_trap",
        &[],
    ));
    let actual = trim_harness_frame(
        vm.eval_scheduled(
            "raise_stacktrace_differential",
            "reraise_after_bif_trap",
            &[],
            1,
        )
        .map(|outcome| CallResult::Ok(outcome.term))
        .unwrap_or_else(|error| CallResult::TransportError(error.to_string())),
    );
    similar_asserts::assert_eq!(actual, expected, "reraise_after_bif_trap");
    for depth in [0, 1, 2, 8] {
        let args = [OwnedTerm::Int(depth)];
        let expected = reference.call("raise_stacktrace_differential", "limited", &args);
        let actual = vm_call(&mut vm, "limited", &args);
        similar_asserts::assert_eq!(actual, expected, "backtrace_depth={depth}");
    }
}

#[test]
fn error_three_argument_frames_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping error/3 stacktrace differential test");
        return;
    };
    let beam = reference
        .compile_named("raise_stacktrace_differential", SOURCE, &[])
        .expect("compile raise_stacktrace_differential");
    reference
        .load("raise_stacktrace_differential", &beam)
        .expect("load raise_stacktrace_differential");
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load test module");
    let args = [OwnedTerm::Int(11), OwnedTerm::Int(22)];

    for function in ["error3_none", "error3_list", "error3_empty"] {
        let expected = reference.call("raise_stacktrace_differential", function, &args);
        let actual = vm_call(&mut vm, function, &args);
        similar_asserts::assert_eq!(actual, expected, "{function}");
    }
}

#[test]
fn raise_to_catch_state_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping raise-to-catch state test");
        return;
    };
    let beam = reference
        .compile_named("raise_stacktrace_differential", SOURCE, &[])
        .expect("compile raise-to-catch state test");
    reference
        .load("raise_stacktrace_differential", &beam)
        .expect("load reference module");
    let expected = reference.call("raise_stacktrace_differential", "raise_catch_state", &[]);
    assert!(matches!(expected, CallResult::Ok(OwnedTerm::List { .. })));

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load test module");
    let actual = vm_call(&mut vm, "raise_catch_state", &[]);
    similar_asserts::assert_eq!(actual, expected);
}
