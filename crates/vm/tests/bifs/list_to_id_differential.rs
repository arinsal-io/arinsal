use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

/// bif.c list_to_pid_1 / list_to_port_1 / list_to_ref_1: the C-string walk (a NUL ends the
/// text), the buffer sizes, 32-bit wrapping of the port channel, the reference number limits and
/// the pid / magic reference markers.
#[test]
fn list_to_pid_port_ref_match_otp() {
    let reference = RefErl::start().expect("OTP 29 reference");
    let source = r##"
-module(list_to_id_differential).
-export([run/0]).
f(F) -> try F() catch C:R -> {C, R} end.
run() ->
    Pids = ["<0.1.2>", "<0.1.0>", "<0.0.0>", "<1.1.2>", "<0.1>", "<0.1.2.3>", "<0.1.2", "0.1.2>", "<0.1.2>x",
            "<0.-1.0>", "<0.+1.0>", "<0.4294967295.0>", "<0.4294967296.0>", "<0.1.4294967295>",
            "<0.1.4294967296>", "<4294967295.1.2>", "<4294967296.1.2>", "<00.1.2>", "<>", "<0.1.2>\0",
            "<0.1.2>\0xyz", "<0.1.2\0>", [60 | a], "<0.268435456.0>", "<0.268435455.0>",
            "<0.268435455.4294967295>", "<0.1.268435455>", "<0.1.268435456>",
            "<18446744073709551616.1.2>", "<0.18446744073709551616.2>", "<0.1.18446744073709551617>",
            lists:duplicate(64, $<), "<0." ++ lists:duplicate(61, $1), "<0.1.2>" ++ lists:duplicate(57, 0),
            "<0.1.2>" ++ lists:duplicate(58, 0), [], a, [256], [-1], "<0.1.2>" ++ [a]],
    Ports = ["#Port<0.1>", "#Port<0.0>", "#Port<1.1>", "#Port<0.18446744073709551615>", "#Port<0.4294967295>",
             "#Port<0.4294967296>", "#Port<4294967296.1>", "#Port<4294967297.1>", "#Port<0.1", "Port<0.1>",
             "#Port<0.1>x", "#Port<0.a>", "#Port<0.1.2>", "#Port<0>", [$# | a], "#Port<0.1152921504606846975>",
             "#Port<0.1152921504606846976>", "#Port<0.-1>", "#Port<0.+1>", "#Port<0.1>\0", "#Port<0.1>\0zz",
             "#Port<0." ++ lists:duplicate(21, $1) ++ ">", "#Port<0." ++ lists:duplicate(20, $1) ++ ">",
             "#Port<4294967296." ++ lists:duplicate(19, $1) ++ ">", "#Port<" ++ lists:duplicate(11, $1) ++ ".1>",
             "#Port<" ++ lists:duplicate(10, $1) ++ ".1>", [], b],
    Refs = ["#Ref<0.1.2.3>", "#Ref<0.1.2>", "#Ref<0.1>", "#Ref<0>", "#Ref<0.1.2.3.4>", "#Ref<0.1.2.3.4.5>",
            "#Ref<0.1.2.3.4.5.6>", "#Ref<0.4294967295.4294967295.4294967295>", "#Ref<0.4294967296.1.2>",
            "#Ref<1.1.2.3>", "#Ref<4294967295.1.2.3>", "#Ref<0.1.2.3", "Ref<0.1.2.3>", "#Ref<0.1.2.3>x",
            "#Ref<00.1.2.3>", "#Ref<0.1.2.3.>", "#Ref<0.0.0.0>", "#Ref<0.a.b.c>", "#Ref<.1.2.3>",
            "#Ref<0..2.3>", [$# | a], "#Ref<0.-1.2.3>", "#Ref<0.1.2.3>\0", "#Ref<0.1.2.3>\0zz",
            "#Ref<0.1.4294967296.3>", "#Ref<0.1.2.4294967296>", "#Ref<0.1.2.262143>", "#Ref<0.1.2.262144>",
            "#Ref<0.1.2.262145>", "#Ref<0.65536.2.3>", "#Ref<0.131072.2.3>", "#Ref<0.196608.2.3>",
            "#Ref<0.65536.2.3.4.5>", "#Ref<0.65537.2.3.4>", "#Ref<0.65537.2.3.1.1>", "#Ref<0.65537.2.3.4.0>",
            "#Ref<0.1.2.3.4>", "#Ref<0.65535.2.3.4.5>", "#Ref<0.1.2." ++ lists:duplicate(10, $1) ++ ">",
            "#Ref<" ++ lists:duplicate(70, $1), [], c],
    [{pid, S, f(fun() -> list_to_pid(S) end)} || S <- Pids] ++
    [{port, S, f(fun() -> list_to_port(S) end)} || S <- Ports] ++
    [{ref, S, f(fun() -> list_to_ref(S) end)} || S <- Refs] ++
    [{rt, f(fun() -> list_to_pid(pid_to_list(self())) =:= self() end)},
     {rt, f(fun() -> R = make_ref(), list_to_ref(ref_to_list(R)) =:= R end)},
     {rt, f(fun() -> [P | _] = erlang:ports(), list_to_port(erlang:port_to_list(P)) =:= P end)}].
"##;
    let beam = reference
        .compile_named("list_to_id_differential", source, &[])
        .unwrap();
    reference.load("list_to_id_differential", &beam).unwrap();
    let expected = reference.call("list_to_id_differential", "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("list_to_id_differential", "run", &[], 1)
        .unwrap();
    assert_eq!(expected, CallResult::Ok(actual.term));
}

/// erl_printf_term.c prints `ref_no_numbers` numbers of a reference: the five of a pid reference
/// too, without which the text of an alias does not name the alias.
#[test]
fn printed_references_name_the_reference_as_otp() {
    let reference = RefErl::start().expect("OTP 29 reference");
    let source = r##"
-module(ref_to_list_differential).
-export([run/0]).
numbers(Text) -> length(string:split(lists:flatten(Text), ".", all)).
run() ->
    {_, Monitor} = spawn_opt(fun() -> receive stop -> ok end end, [{monitor, [{alias, explicit_unalias}]}]),
    Alias = alias(),
    Refs = [{plain, make_ref()}, {alias, Alias}, {priority, alias([priority])}, {monitor, Monitor},
            {table, ets:new(t, [])}, {atomics, atomics:new(1, [])}],
    list_to_ref(ref_to_list(Alias)) ! hello,
    [receive hello -> received after 5000 -> lost end |
     [{Kind, numbers(ref_to_list(Ref)), numbers(io_lib:format("~p", [Ref])),
       numbers(io_lib:format("~w", [[Ref]])), list_to_ref(ref_to_list(Ref)) =:= Ref,
       ref_to_list(list_to_ref(ref_to_list(Ref))) =:= ref_to_list(Ref)} || {Kind, Ref} <- Refs]]
    ++ printed().
%% The term printer keeps a magic reference that it prints resolvable (erl_printf_term.c, REF_DEF,
%% erts_magic_ref_save_bin): list_to_ref/1 of its text is the reference, not only its numbers.
printed() ->
    Counters = atomics:new(1, []),
    ok = atomics:put(Counters, 1, 42),
    Table = ets:new(t, []),
    true = ets:insert(Table, {key, value}),
    Text = fun(Ref) -> lists:flatten(erts_internal:term_to_string(Ref, undefined)) end,
    Printed = [{printed, try atomics:get(list_to_ref(Text(Counters)), 1) catch error:A -> A end,
                try ets:lookup(list_to_ref(Text(Table)), key) catch error:B -> B end}],
    %% The text holds no reference: a garbage collection frees counters that nobody uses any more.
    42 = atomics:get(Counters, 1),
    Printed.
"##;
    let beam = reference
        .compile_named("ref_to_list_differential", source, &[])
        .unwrap();
    reference.load("ref_to_list_differential", &beam).unwrap();
    let expected = reference.call("ref_to_list_differential", "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("ref_to_list_differential", "run", &[], 1)
        .unwrap();
    assert_eq!(expected, CallResult::Ok(actual.term));
}
