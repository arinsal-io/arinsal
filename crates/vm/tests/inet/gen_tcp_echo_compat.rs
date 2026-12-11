use arinsal_difftest::{CallResult, RefErl};

const SOURCE: &str = r#"
-module(gen_tcp_echo_compat).
-export([read_ahead_packet_echo/0, accepted_socket_peers/0]).

read_ahead_packet_echo() ->
    catch ets:new(ac_tab, [named_table, public, set]),
    {ok, Listen} = gen_tcp:listen(0, [{tcp_module, inet_tcp},
                                     {ip, {127,0,0,1}}, binary,
                                     {active, false}]),
    {ok, Port} = inet:port(Listen),
    Echo = fun Loop(Socket) ->
        case gen_tcp:recv(Socket, 0) of
            {ok, Data} -> ok = gen_tcp:send(Socket, Data), Loop(Socket);
            {error, closed} -> ok
        end
    end,
    spawn_link(fun() -> {ok, Socket} = gen_tcp:accept(Listen), Echo(Socket) end),
    {ok, Client} = gen_tcp:connect({127,0,0,1}, Port,
                                  [{tcp_module, inet_tcp},
                                   {packet, 4}, {read_ahead, false}]),
    Options = inet:getopts(Client, [read_ahead]),
    ok = gen_tcp:send(Client, lists:duplicate(70000, $x)),
    Size = receive
        {tcp, Client, Packet} -> length(Packet)
    after 5000 -> timeout
    end,
    gen_tcp:close(Client),
    gen_tcp:close(Listen),
    {Options, Size}.

accepted_socket_peers() ->
    {ok, Listen} = gen_tcp:listen(0, [{tcp_module, inet_tcp}, {ip, {127,0,0,1}},
                                     binary, {active, false}]),
    {ok, Port} = inet:port(Listen),
    Connect = fun() ->
        {ok, Client} = gen_tcp:connect({127,0,0,1}, Port,
                                      [{tcp_module, inet_tcp}, {active, false}]),
        Client
    end,
    AlreadyConnected = Connect(),
    {ok, Immediate} = gen_tcp:accept(Listen, 5000),
    {ok, Ref1} = prim_inet:async_accept(Listen, 5000),
    {ok, Ref2} = prim_inet:async_accept(Listen, 5000),
    Client1 = Connect(),
    Client2 = Connect(),
    Retrieve = fun(Ref) ->
        receive {inet_async, Listen, Ref, {ok, Accepted}} -> Accepted
        after 5000 -> exit({accept_timeout, Ref})
        end
    end,
    Pairs = [{Immediate, AlreadyConnected}, {Retrieve(Ref1), Client1}, {Retrieve(Ref2), Client2}],
    Results = lists:map(fun({Accepted, Client}) ->
        {ok, Peer} = prim_inet:peername(Accepted),
        {ok, Peer} = inet:sockname(Client),
        Options = prim_inet:getopts(Accepted, [active, mode]),
        prim_inet:close(Accepted),
        gen_tcp:close(Client),
        Options
    end, Pairs),
    gen_tcp:close(Listen),
    Results.
"#;

#[test]
fn read_ahead_packet_echo_matches_erts() {
    assert_matches_erts("read_ahead_packet_echo");
}

#[test]
fn immediate_and_queued_accepts_match_erts() {
    assert_matches_erts("accepted_socket_peers");
}

fn assert_matches_erts(function: &str) {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping gen_tcp echo differential test");
        return;
    };
    let beam = reference
        .compile_named("gen_tcp_echo_compat", SOURCE, &[])
        .expect("compile gen_tcp_echo_compat");
    reference
        .load("gen_tcp_echo_compat", &beam)
        .expect("load gen_tcp_echo_compat");
    let expected = reference.call("gen_tcp_echo_compat", function, &[]);
    assert!(
        matches!(expected, CallResult::Ok(_)),
        "OTP returned {expected:?}"
    );
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &beam);
    let actual = vm
        .eval_scheduled("gen_tcp_echo_compat", function, &[], 2)
        .expect("Arinsal accepted socket");
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}
