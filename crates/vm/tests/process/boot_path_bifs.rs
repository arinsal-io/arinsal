//! Differential tests for boot-path BIFs moved onto `bif_table`.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::Term;

const SOURCE: &str = r#"
-module(boot_path_bifs).
-export([run/1]).

err(F) ->
    try F() of
        Value -> {ok, Value}
    catch
        error:Reason -> {error, Reason}
    end.

rpc_result(Ref) when is_reference(Ref) ->
    receive {Ref, Result} -> Result end.

run(term2list) ->
    Pid = self(),
    PidText = pid_to_list(Pid),
    Ref = make_ref(),
    RefText = erlang:ref_to_list(Ref),
    FunText = erlang:fun_to_list(fun boot_path_bifs:run/1),
    {list_to_pid(PidText) =:= Pid,
     err(fun() -> pid_to_list(not_a_pid) end),
     err(fun() -> erlang:ref_to_list(not_a_ref) end),
     err(fun() -> erlang:fun_to_list(not_a_fun) end),
     err(fun() -> list_to_port("bad") end),
     err(fun() -> list_to_ref("bad") end),
     is_list(PidText), is_list(RefText), is_list(FunText)};
run(process_flag_3) ->
    {0 = erts_internal:process_flag(self(), save_calls, 4),
     4 = erts_internal:process_flag(self(), save_calls, 0),
     badarg = erts_internal:process_flag(self(), trap_exit, true),
     badtype = erts_internal:process_flag(not_a_pid, save_calls, 0)};
run(rpc_process_flag_3) ->
    {Pid, Mon} = spawn_monitor(fun() -> receive stop -> ok end end),
    Set = erts_internal:process_flag(Pid, save_calls, 4),
    Before = rpc_result(Set),
    Clear = erts_internal:process_flag(Pid, save_calls, 0),
    After = rpc_result(Clear),
    Pid ! stop,
    receive {'DOWN', Mon, process, Pid, normal} -> ok end,
    Duplicates = receive
                     {Ref, _} when Ref =:= Set; Ref =:= Clear -> duplicate
                 after 0 -> none
                 end,
    {Before, After, Duplicates, erts_internal:process_flag(Pid, save_calls, 4)};
run(group_leader_3) ->
    Ref = make_ref(),
    {erts_internal:group_leader(self(), self(), Ref),
     err(fun() -> erts_internal:group_leader(not_a_pid, self(), Ref) end)};
run(prepare_loading) ->
    {err(fun() -> erlang:has_prepared_code_on_load(not_prepared) end),
     erts_internal:prepare_loading(not_a_module, <<>>),
     err(fun() -> erts_internal:prepare_loading(boot_path_bifs, not_a_binary) end)}.
"#;

fn assert_case(reference: &RefErl, name: &str) {
    let beam = reference
        .compile_named("boot_path_bifs", SOURCE, &[])
        .expect("compile boot_path_bifs");
    reference
        .load("boot_path_bifs", &beam)
        .expect("load into erl");
    let expected = reference.call("boot_path_bifs", "run", &[OwnedTerm::Atom(name.into())]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load into arinsal");
    let actual = vm
        .eval_scheduled(
            "boot_path_bifs",
            "run",
            &[Term::atom(
                arinsal_term::global_atoms()
                    .intern(name)
                    .expect("intern case name"),
            )],
            1,
        )
        .unwrap_or_else(|error| panic!("{name}: {error}"));
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term), "{name}");
}

fn with_erl(test: &str, case: &str) {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping {test}");
        return;
    };
    assert_case(&reference, case);
}

#[test]
fn term2list_bifs_match_otp() {
    with_erl("term2list", "term2list");
}

#[test]
fn process_flag_3_matches_otp() {
    with_erl("process_flag/3", "process_flag_3");
}

#[test]
fn rpc_process_flag_3_matches_otp() {
    with_erl("remote process_flag/3", "rpc_process_flag_3");
}

#[test]
fn group_leader_3_matches_otp() {
    with_erl("group_leader/3", "group_leader_3");
}

#[test]
fn prepare_loading_table_matches_otp() {
    with_erl("prepare_loading", "prepare_loading");
}
