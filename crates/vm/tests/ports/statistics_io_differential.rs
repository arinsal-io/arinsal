//! `statistics(io)` vs erl 29.1.1: the bytes `erts_request_io_bytes` gathers from every
//! scheduler's `esdp->io` grow by exactly what erts counts for a spawn port write and read
//! (`call_driver_output(v)`, `driver_output2`) and a loopback `gen_tcp` send and receive
//! (`erl_drv_output_term` binaries).

use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

const SOURCE: &str = r#"
-module(statistics_io_diff).
-export([run/0]).

run() ->
    {{input, I0}, {output, O0}} = statistics(io),
    Shape = is_integer(I0) andalso is_integer(O0) andalso I0 >= 0 andalso O0 >= 0,
    {Shape, spawn_cat(<<"hello world">>), spawn_cat([<<"abc">>, "defg", <<1,2,3>>]),
     spawn_cat_list(), tcp(binary:copy(<<"x">>, 1000)), tcp(<<"ping">>)}.

delta(Fun) ->
    {{input, I0}, {output, O0}} = statistics(io),
    Res = Fun(),
    {{input, I1}, {output, O1}} = statistics(io),
    {Res, I1 - I0, O1 - O0}.

spawn_cat(Data) ->
    Size = iolist_size(Data),
    delta(fun() ->
        P = open_port({spawn, "cat"}, [binary]),
        true = port_command(P, Data),
        Got = recv_port(P, Size, <<>>),
        true = port_close(P),
        Got
    end).

spawn_cat_list() ->
    delta(fun() ->
        P = open_port({spawn, "cat"}, []),
        P ! {self(), {command, "list data"}},
        Got = recv_port_list(P, 9, []),
        true = port_close(P),
        Got
    end).

recv_port(_P, 0, Acc) -> Acc;
recv_port(P, Left, Acc) ->
    receive {P, {data, D}} -> recv_port(P, Left - byte_size(D), <<Acc/binary, D/binary>>)
    after 5000 -> {timeout, Acc}
    end.

recv_port_list(_P, 0, Acc) -> Acc;
recv_port_list(P, Left, Acc) ->
    receive {P, {data, D}} -> recv_port_list(P, Left - length(D), Acc ++ D)
    after 5000 -> {timeout, Acc}
    end.

tcp(Data) ->
    Size = byte_size(Data),
    {ok, L} = gen_tcp:listen(0, [binary, {active, false}, {ip, {127,0,0,1}}, {reuseaddr, true}]),
    {ok, Port} = inet:port(L),
    {ok, C} = gen_tcp:connect({127,0,0,1}, Port, [binary, {active, false}]),
    {ok, S} = gen_tcp:accept(L),
    R = delta(fun() ->
        ok = gen_tcp:send(C, Data),
        {ok, Got} = gen_tcp:recv(S, Size, 5000),
        byte_size(Got)
    end),
    ok = gen_tcp:close(C), ok = gen_tcp:close(S), ok = gen_tcp:close(L),
    R.
"#;

#[test]
fn statistics_io_counts_port_bytes_as_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping statistics(io) differential test");
        return;
    };
    let beam = reference
        .compile_named("statistics_io_diff", SOURCE, &[])
        .unwrap();
    reference.load("statistics_io_diff", &beam).unwrap();
    let expected = reference.call("statistics_io_diff", "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("statistics_io_diff", "run", &[], 2)
        .unwrap_or_else(|error| panic!("run: {error}"));
    assert_eq!(CallResult::Ok(actual.term), expected);
}
