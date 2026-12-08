//! A port that exits while operations are queued or its output is flushing, against
//! OTP 29.1.1: `ERTS_PTS_FLG_EXITING` makes every operation scheduled, scheduled
//! operations still run on a flushing port (io.c port_sig_control calls the driver,
//! port_sig_output answers badarg for an exiting port), and once the port is freed
//! `ERTS_PTS_FLG_EXIT` (erl_port_task.c erts_port_task_free_port) aborts the queued
//! tasks of suspended callers.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::{Term, global_atoms};

const MODULE: &str = "ptexit";
const CASES: &[&str] = &["close_while_flushing", "exit_with_queued_tasks"];
const SOURCE: &str = r#"
-module(ptexit).
-export([run/1]).

pair() ->
    {ok, L} = gen_tcp:listen(0, [binary, {ip, {127,0,0,1}}, {active, false}, {recbuf, 4096}]),
    {ok, Port} = inet:port(L),
    {ok, C} = gen_tcp:connect({127,0,0,1}, Port, [binary, {active, false}, {sndbuf, 4096}]),
    {ok, A} = gen_tcp:accept(L),
    gen_tcp:close(L),
    {C, A}.

fill(C, Data, N) ->
    case erlang:port_command(C, Data, [nosuspend]) of
        true -> fill(C, Data, N + 1);
        false -> N
    end.

drain(A, Acc) ->
    case gen_tcp:recv(A, 0, 2000) of
        {ok, B} -> drain(A, Acc + byte_size(B));
        {error, closed} -> {closed, Acc};
        {error, E} -> {E, Acc}
    end.

run(close_while_flushing) ->
    {C, A} = pair(),
    Data = binary:copy(<<"x">>, 65536),
    N = fill(C, Data, 0),
    true = erlang:port_close(C),
    Info = erlang:port_info(C),
    Ctl = try prim_inet:getopts(C, [active]) catch E1:R1 -> {E1, R1} end,
    Cmd = try erlang:port_command(C, <<"y">>) catch E2:R2 -> {E2, R2} end,
    Ns = try erlang:port_command(C, <<"y">>, [nosuspend]) catch E4:R4 -> {E4, R4} end,
    {closed, Total} = drain(A, 0),
    gen_tcp:close(A),
    timer:sleep(50),
    After = try prim_inet:getopts(C, [active]) catch E3:R3 -> {E3, R3} end,
    {N > 0, Total > 0, [K || {K, _} <- Info], Ctl, Cmd, Ns, After, erlang:port_info(C)};
run(exit_with_queued_tasks) ->
    {C, A} = pair(),
    Data = binary:copy(<<"z">>, 65536),
    N = fill(C, Data, 0),
    Self = self(),
    Ws = [spawn(fun() ->
                    R = try erlang:port_command(C, <<"w">>) catch E:Rs -> {E, Rs} end,
                    Self ! {self(), R}
                end) || _ <- lists:seq(1, 4)],
    timer:sleep(100),
    Busy = [erlang:process_info(W, status) || W <- Ws],
    process_flag(trap_exit, true),
    link(C),
    true = exit(C, kill),
    Rs = [receive {W, R} -> R after 5000 -> timeout end || W <- Ws],
    Down = receive {'EXIT', C, Why} -> Why after 5000 -> no_exit end,
    {Res, _} = drain(A, 0),
    gen_tcp:close(A),
    {N > 0, Busy, Rs, Down, Res, erlang:port_info(C),
     try prim_inet:getopts(C, [active]) catch E3:R3 -> {E3, R3} end}.
"#;

#[test]
fn port_exit_with_queued_tasks_matches_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1");
    let beam = reference
        .compile_named(MODULE, SOURCE, &[])
        .expect("compile differential");
    reference
        .load(MODULE, &beam)
        .expect("load reference module");
    let expected: Vec<(String, OwnedTerm)> = CASES
        .iter()
        .map(
            |case| match reference.call(MODULE, "run", &[OwnedTerm::Atom((*case).into())]) {
                CallResult::Ok(term) => ((*case).to_string(), term),
                other => panic!("{MODULE}:run({case}) on erl: {other:?}"),
            },
        )
        .collect();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load VM module");
    for (case, want) in &expected {
        let arg = Term::atom(global_atoms().intern(case).unwrap());
        let actual = vm
            .eval_scheduled(MODULE, "run", &[arg], 2)
            .unwrap_or_else(|error| panic!("{MODULE}:run({case}): {error}"));
        similar_asserts::assert_eq!(actual.term, *want, "{MODULE}:run({case})");
    }
}
