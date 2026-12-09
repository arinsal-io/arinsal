//! A local fun decoded from the external format keeps no creator pid: erts discards the
//! NEW_FUN_EXT pid and encodes the init process instead, also for a fun identity whose
//! first decode's heap is gone.
use arinsal_difftest::{CallResult, RefErl};

const MODULE: &str = "fun_creator_pid_differential";
const SOURCE: &str = r#"
-module(fun_creator_pid_differential).
-export([run/0]).

atom_ext(A) -> B = atom_to_binary(A), <<119, (byte_size(B)), B/binary>>.

%% NEW_FUN_EXT of a module that is not loaded, created on another node.
fun_ext(Index, Env) ->
    Creator = <<88, (atom_ext('creator@127.0.0.1'))/binary, 5:32, 0:32, 3:32>>,
    Free = << <<(element(2, split_binary(term_to_binary(X), 1)))/binary>> || X <- Env >>,
    Body = <<0, (binary:copy(<<7>>, 16))/binary, Index:32, (length(Env)):32,
             (atom_ext(fun_creator_pid_absent))/binary, 97, Index, 97, 9,
             Creator/binary, Free/binary>>,
    <<131, 112, (byte_size(Body) + 4):32, Body/binary>>.

run() ->
    First = binary_to_term(fun_ext(1, [a])),
    erlang:garbage_collect(),
    Again = [binary_to_term(fun_ext(1, [N])) || N <- lists:seq(1, 50)],
    erlang:garbage_collect(),
    Last = lists:last(Again),
    {term_to_binary(First), term_to_binary(Last),
     binary_to_term(term_to_binary(Last)) =:= Last,
     erlang:fun_info(Last, pid), erlang:fun_info(Last, env)}.
"#;

#[test]
fn decoded_fun_creator_pid_matches_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference");
    let beam = reference
        .compile_named(MODULE, SOURCE, &[])
        .expect("compile fixture");
    reference.load(MODULE, &beam).unwrap();
    let expected = reference.call(MODULE, "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = match vm.eval_scheduled(MODULE, "run", &[], 1) {
        Ok(result) => CallResult::Ok(result.term),
        Err(error) => CallResult::TransportError(error.to_string()),
    };
    similar_asserts::assert_eq!(actual, expected);
}
