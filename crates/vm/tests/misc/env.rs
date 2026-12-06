use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;

const SOURCE: &str = r#"
-module(env_diff).
-export([initial_env/0, set_get/0, unset_get/0, list_has/0, invalid/0, child/0, child_spawn/0, child_opts/0,
         order/0, unicode/0, empty_key/0, getenv_badarg_info/0, signal_badopt_info/0, signal/0]).
initial_env() -> os:getenv("HOME").
set_get() -> true = os:putenv("ARINSAL_ENV_TEST", "changed"), os:getenv("ARINSAL_ENV_TEST").
unset_get() -> true = os:unsetenv("ARINSAL_ENV_TEST"), os:getenv("ARINSAL_ENV_TEST").
list_has() -> true = os:putenv("ARINSAL_ENV_TEST", "listed"),
    lists:member("ARINSAL_ENV_TEST=listed", os:getenv()).
invalid() ->
    {(try os:putenv(not_a_string,"v") catch error:R1 -> {error,R1} end),
     (try os:putenv("=bad","v") catch error:R2 -> {error,R2} end),
     (try os:putenv("","v") catch error:R3 -> {error,R3} end),
     (try os:unsetenv("bad=name") catch error:R4 -> {error,R4} end),
     (try os:putenv([16#110000], "v") catch error:R5 -> {error,R5} end),
     (try os:putenv(<<255>>, <<255>>) catch error:R6 -> {error,R6} end)}.
child() ->
    true = os:putenv("ARINSAL_ENV_TEST", "child-value"),
    P = open_port({spawn_executable, "/usr/bin/printenv"}, [{args, ["ARINSAL_ENV_TEST"]}, binary]),
    receive {P,{data,<<"child-value\n">>}} -> catch port_close(P), ok after 5000 -> timeout end.
child_spawn() ->
    true = os:putenv("ARINSAL_ENV_SPAWN", "spawn-value"),
    P = open_port({spawn, "test \"$ARINSAL_ENV_SPAWN\" = spawn-value"}, [exit_status]),
    receive {P, {exit_status, 0}} -> ok; {P, {exit_status, S}} -> {status, S}
    after 5000 -> timeout end.
child_opts() ->
    true = os:putenv("ARINSAL_ENV_OPT_BASE", "base"),
    true = os:putenv("ARINSAL_ENV_OPT_UNSET", "remove"),
    P = open_port({spawn, "test \\\"${ARINSAL_ENV_OPT_UNSET+x}\\\" = \\\"\\\" && test \\\"$ARINSAL_ENV_OPT_BASE\\\" = overridden"},
                  [{env, [{"ARINSAL_ENV_OPT_BASE", "overridden"},
                          {"ARINSAL_ENV_OPT_UNSET", false}]}, exit_status]),
    receive {P, {exit_status, 0}} -> ok; {P, {exit_status, S}} -> {status, S}
    after 5000 -> timeout end.
order() ->
    true = os:putenv("ARINSAL_ENV_ORDER_A", "a"),
    true = os:putenv("ARINSAL_ENV_ORDER_Z", "z"),
    lists:filter(fun(S) -> lists:prefix("ARINSAL_ENV_ORDER_", S) end, os:getenv()).
%% Names go to the environment in the native file name encoding: UTF-8, or latin1 under a
%% non-UTF-8 locale, where a code point above 255 is badarg.
unicode() ->
    Cases = [{"ARINSAL_λ", "café"},
             {"ARINSAL_ЦВІРКУН", "цвіркун"},
             {"ARINSAL_KÖLN", "Straße über Köln"},
             {"ARINSAL_PLAÇA", "año, plaça i col·lecció"},
             {"ARINSAL_こおろぎ", "こおろぎ"}],
    {[unicode_case(Key, Value) || {Key, Value} <- Cases],
     [unicode_child(Value) || {_, Value} <- Cases],
     os:getenv("ARINSAL_MISSING", "défaut")}.
unicode_case(Key, Value) ->
    try os:putenv(Key, Value) of
        true -> {os:getenv(Key), lists:member(Key ++ "=" ++ Value, os:getenv())}
    catch error:Reason -> {error, Reason}
    end.
%% The bytes a child process finds in its environment.
unicode_child(Value) ->
    try os:putenv("ARINSAL_ENV_BYTES", Value) of
        true ->
            P = open_port({spawn, "printf %s \"$ARINSAL_ENV_BYTES\""}, [binary, exit_status]),
            child_bytes(P, <<>>)
    catch error:Reason -> {error, Reason}
    end.
child_bytes(P, Acc) ->
    receive
        {P, {data, Data}} -> child_bytes(P, <<Acc/binary, Data/binary>>);
        {P, {exit_status, Status}} -> {Status, Acc}
    after 5000 -> timeout
    end.
empty_key() ->
    true = os:putenv("", "empty-key"),
    true = os:unsetenv(""),
    os:getenv("", "missing").
getenv_badarg_info() ->
    try os:getenv(not_a_string, "default")
    catch error:badarg:Stack ->
        {os, getenv, _, Info} = hd(Stack),
        proplists:get_value(error_info, Info)
    end.
signal_badopt_info() ->
    try os:set_signal(sigusr1, invalid)
    catch error:badarg:Stack ->
        {os, set_signal, _, Info} = hd(Stack),
        proplists:get_value(error_info, Info)
    end.
signal() ->
    %% The node runs the kernel's erl_signal_server, whose handler halts on sigusr1 (as in
    %% erl); the notification is taken over by this process for the duration of the check.
    Original = whereis(erl_signal_server),
    case Original of
        undefined -> ok;
        _ -> true = unregister(erl_signal_server)
    end,
    true = register(erl_signal_server, self()),
    ok = os:set_signal(sigusr1, handle),
    P = open_port({spawn_executable, "/bin/kill"}, [{args, ["-USR1", os:getpid()]}, exit_status]),
    Result = receive {notify, sigusr1} -> ok after 5000 -> timeout end,
    catch port_close(P),
    true = unregister(erl_signal_server),
    case Original of
        undefined -> ok;
        _ -> true = register(erl_signal_server, Original)
    end,
    Result.
"#;

fn compare_call(reference: &RefErl, beam: &[u8], function: &str, args: &[OwnedTerm]) {
    let expected = reference.call("env_diff", function, args);
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, beam);
    let args = args
        .iter()
        .map(|arg| {
            let mut heap = arinsal_term::VecHeap::new();
            arinsal_term::from_owned(arg, &mut heap).unwrap()
        })
        .collect::<Vec<_>>();
    let actual = vm
        .eval_scheduled("env_diff", function, &args, 1)
        .map(|result| result.term)
        .unwrap_or_else(|error| panic!("{function}: VM error {error:?}"));
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual), "{function}");
}

#[test]
fn getenv_environment_and_signal_bifs_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping environment differential test");
        return;
    };
    let beam = reference.compile_named("env_diff", SOURCE, &[]).unwrap();
    reference.load("env_diff", &beam).unwrap();
    reference.call("os", "unsetenv", &[OwnedTerm::charlist("ARINSAL_ENV_TEST")]);
    for function in [
        "initial_env",
        "set_get",
        "list_has",
        "unset_get",
        "invalid",
        "child",
        "child_spawn",
        "child_opts",
        "order",
        "unicode",
        "empty_key",
        "getenv_badarg_info",
        "signal_badopt_info",
    ] {
        compare_call(&reference, &beam, function, &[]);
    }
    let signal_expected = reference.call(
        "os",
        "set_signal",
        &[OwnedTerm::atom("sigusr1"), OwnedTerm::atom("handle")],
    );
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &beam);
    let actual = vm.eval_scheduled("env_diff", "signal", &[], 1).unwrap();
    similar_asserts::assert_eq!(signal_expected, CallResult::Ok(actual.term));
}
