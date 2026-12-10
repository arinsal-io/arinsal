//! Differential `gen_udp` over the `udp_inet` port driver against OTP 29.1.1.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::{VecHeap, from_owned};
use socket2::SockRef;
use std::net::{Ipv4Addr, UdpSocket};
use std::time::Duration;

fn multicast_probe() -> Result<(), String> {
    let group = Ipv4Addr::new(224, 0, 0, 1);
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .map_err(|error| format!("could not bind probe socket: {error}"))?;
    socket
        .join_multicast_v4(&group, &Ipv4Addr::LOCALHOST)
        .map_err(|error| format!("could not join 224.0.0.1: {error}"))?;
    SockRef::from(&socket)
        .set_multicast_if_v4(&Ipv4Addr::LOCALHOST)
        .map_err(|error| format!("could not select loopback multicast interface: {error}"))?;
    socket
        .set_read_timeout(Some(Duration::from_millis(800)))
        .map_err(|error| format!("could not set probe timeout: {error}"))?;

    let payload = b"arinsal multicast probe";
    let port = socket
        .local_addr()
        .map_err(|error| format!("could not read probe socket address: {error}"))?
        .port();
    socket
        .send_to(payload, (group, port))
        .map_err(|error| format!("could not send multicast probe: {error}"))?;
    let mut received = [0; 64];
    match socket.recv_from(&mut received) {
        Ok((length, _)) if &received[..length] == payload => Ok(()),
        Ok(_) => Err("received a different packet instead of the probe".into()),
        Err(error) => Err(format!("no multicast packet arrived: {error}")),
    }
}

fn source() -> &'static str {
    r#"
-module(inet_udp_diff).
-export([run/1]).

run(Case) ->
    catch ets:new(ac_tab, [named_table, public, set]),
    case Case of
        open -> open();
        passive -> passive();
        active -> active();
        once -> once();
        connected -> connected();
        broadcast -> broadcast();
        options -> options();
        options6 -> options6();
        mifraw -> mifraw();
        stat -> stat();
        anc -> anc();
        header -> header();
        mcast -> mcast();
        mcast6 -> mcast6();
        fakeaddr -> fakeaddr();
        faddr -> faddr();
        addrs -> addrs();
        ignorefd -> ignorefd();
        ifctl -> ifctl();
        getifaddrs -> getifaddrs();
        udpsend -> udpsend();
        udpcaller -> udpcaller();
        local -> local();
        inet6 -> inet6();
        errors -> errors();
        ctl -> ctl();
        host -> host();
        sctp -> sctp();
        udp6drv -> udp6drv();
        subbin -> subbin();
        ibuf -> ibuf();
        reconnect -> reconnect();
        deliver_port -> deliver_port();
        rtimeout -> rtimeout();
        stress -> stress()
    end.

%% `inet` selects inet_udp without inet_db (same reason tcp tests pass tcp_module).
udp(Extra) ->
    [inet, {ip, {127,0,0,1}} | Extra].

subbin() ->
    Block = list_to_binary([<<N:32>> || N <- lists:seq(1, 65)]),
    <<_:100/binary, Tail/binary>> = Block,
    <<_:3, Unaligned/binary>> = <<0:3, Block/binary>>,
    <<_:8/binary, Mid:20/binary, _/binary>> = Block,
    Inputs = [Tail, [Tail], [<<"x">>, Tail, <<"y">>, [Mid]], Unaligned, [7, Unaligned], Mid],
    [subbin_send(Input) || Input <- Inputs].

subbin_send(Data) ->
    {ok, R} = gen_udp:open(0, udp([binary, {active, false}])),
    {ok, Port} = inet:port(R),
    {ok, S} = gen_udp:open(0, udp([binary])),
    Sent = gen_udp:send(S, {127,0,0,1}, Port, Data),
    Got = gen_udp:recv(R, 0, 2000),
    gen_udp:close(S),
    gen_udp:close(R),
    Packet = case Got of {ok, {_, _, Bin}} -> Bin; Other -> Other end,
    {iolist_size(Data), Sent, Packet =:= iolist_to_binary(Data)}.

open() ->
    {ok, S} = gen_udp:open(0, udp([binary, {active, false}])),
    {ok, P} = inet:port(S),
    {ok, {IP, P2}} = inet:sockname(S),
    ok = gen_udp:close(S),
    {is_integer(P) andalso P > 0, P =:= P2, IP =:= {0,0,0,0}}.

passive() ->
    exchange([{active, false}, binary], <<"ping">>).

active() ->
    {ok, A} = gen_udp:open(0, udp([binary, {active, true}, {ip, {127,0,0,1}}])),
    {ok, Port} = inet:port(A),
    {ok, B} = gen_udp:open(0, udp([binary, {active, false}])),
    ok = gen_udp:send(B, {127,0,0,1}, Port, <<"act">>),
    Got = receive
        {udp, A, IP, _P, Data} -> {IP, Data}
    after 1000 ->
        timeout
    end,
    gen_udp:close(A),
    gen_udp:close(B),
    Got.

once() ->
    {ok, A} = gen_udp:open(0, udp([binary, {active, once}, {ip, {127,0,0,1}}])),
    {ok, Port} = inet:port(A),
    {ok, B} = gen_udp:open(0, udp([binary, {active, false}])),
    ok = gen_udp:send(B, {127,0,0,1}, Port, <<"once">>),
    Got = receive
        {udp, A, _IP, _P, Data} -> Data
    after 1000 ->
        timeout
    end,
    {ok, [{active, Active}]} = inet:getopts(A, [active]),
    gen_udp:close(A),
    gen_udp:close(B),
    {Got, Active}.

exchange(Opts, Payload) ->
    {ok, A} = gen_udp:open(0, udp([{ip, {127,0,0,1}} | Opts])),
    {ok, Port} = inet:port(A),
    {ok, B} = gen_udp:open(0, udp([binary, {active, false}])),
    ok = gen_udp:send(B, {127,0,0,1}, Port, Payload),
    {ok, {IP, _P, Data}} = gen_udp:recv(A, 0, 1000),
    gen_udp:close(A),
    gen_udp:close(B),
    {IP, Data}.

connected() ->
    {ok, A} = gen_udp:open(0, udp([binary, {active, false}, {ip, {127,0,0,1}}])),
    {ok, Port} = inet:port(A),
    {ok, B} = gen_udp:open(0, udp([binary, {active, false}, {ip, {127,0,0,1}}])),
    ok = gen_udp:connect(B, {127,0,0,1}, Port),
    {ok, {{127,0,0,1}, Peer}} = inet:peername(B),
    ok = gen_udp:send(B, <<"con">>),
    {ok, {IP, _P, Data}} = gen_udp:recv(A, 0, 1000),
    gen_udp:close(A),
    gen_udp:close(B),
    {Peer =:= Port, IP, Data}.

broadcast() ->
    {ok, S} = gen_udp:open(0, udp([binary, {active, false}])),
    ok = inet:setopts(S, [{broadcast, true}]),
    {ok, [{broadcast, On}]} = inet:getopts(S, [broadcast]),
    ok = inet:setopts(S, [{broadcast, false}]),
    {ok, [{broadcast, Off}]} = inet:getopts(S, [broadcast]),
    gen_udp:close(S),
    {On, Off}.

options() ->
    {ok, S} = gen_udp:open(0, udp([binary, {active, false}])),
    Pairs = [
        {multicast_ttl, 2},
        {multicast_loop, false},
        {reuseaddr, true},
        {reuseport, true},
        {dontroute, true},
        {tos, 16},
        {ttl, 8},
        {recvtos, true},
        {recvttl, true},
        {buffer, 4096},
        {read_packets, 3},
        {header, 2},
        {mode, list},
        {deliver, port},
        {sndbuf, 16384},
        {recbuf, 32768}
    ],
    Set = [{K, inet:setopts(S, [{K, V}])} || {K, V} <- Pairs],
    {ok, Got} = inet:getopts(S, [K || {K, _} <- Pairs] ++ [active]),
    MifSet = inet:setopts(S, [{multicast_if, {127,0,0,1}}]),
    {ok, [{multicast_if, _}]} = inet:getopts(S, [multicast_if]),
    gen_udp:close(S),
    {Set, norm_mif(Got), MifSet}.

options6() ->
    {ok, S} = gen_udp:open(0, [inet6, {ip, {0,0,0,0,0,0,0,1}}, binary, {active, false}]),
    Set = inet:setopts(S, [{ipv6_v6only, true}, {buffer, 2048}, {read_packets, 4}]),
    {ok, Got} = inet:getopts(S, [ipv6_v6only, buffer, read_packets, mode]),
    Mif = inet:setopts(S, [{multicast_if, 1}]),
    GetMif = case inet:getopts(S, [multicast_if]) of
        {ok, [{multicast_if, _}]} -> got;
        Other -> Other
    end,
    gen_udp:close(S),
    {Set, Got, Mif, GetMif}.

%% inet_fill_opts' raw reply of multicast_if: opt, 4 value places (indeterminate in erts),
%% family, and the next option right behind the family (the interface value is not kept).
mifraw() ->
    {ok, S} = gen_udp:open(0, [{ip, {127,0,0,1}}, binary, {active, false}]),
    {ok, S6} = gen_udp:open(0, [inet6, {ip, {0,0,0,0,0,0,0,1}}, binary, {active, false}]),
    R = [raw_mif(erlang:port_control(P, 8 + 16#03f1a300, [11, 12, 13])) || P <- [S, S6]],
    gen_udp:close(S),
    gen_udp:close(S6),
    R.

raw_mif([1, 11, _, _, _, _ | Rest]) -> [1, 11 | Rest].

norm_mif(Opts) ->
    [case Opt of
        {multicast_if, _} -> {multicast_if, got};
        Other -> Other
     end || Opt <- Opts].

stat() ->
    {ok, A} = gen_udp:open(0, udp([binary, {active, false}, {ip, {127,0,0,1}}])),
    {ok, Port} = inet:port(A),
    {ok, B} = gen_udp:open(0, udp([binary, {active, false}])),
    ok = gen_udp:send(B, {127,0,0,1}, Port, <<"stat">>),
    {ok, {_, _, <<"stat">>}} = gen_udp:recv(A, 0, 1000),
    {ok, Recv} = inet:getstat(A),
    {ok, Send} = inet:getstat(B),
    gen_udp:close(A),
    gen_udp:close(B),
    {Recv, Send}.

anc() ->
    {ok, A} = gen_udp:open(0, udp([binary, {active, false}, {recvtos, true}, {recvttl, true}, {ip, {127,0,0,1}}])),
    {ok, Port} = inet:port(A),
    {ok, B} = gen_udp:open(0, udp([binary, {active, false}])),
    Send = gen_udp:send(B, {127,0,0,1}, Port, [{tos, 16}, {ttl, 8}], <<"anc">>),
    Recv = gen_udp:recv(A, 0, 1000),
    gen_udp:close(A),
    gen_udp:close(B),
    case Recv of
        {ok, {IP, _, Anc, Data}} -> {Send, IP, lists:sort(Anc), Data};
        Other -> {Send, Other}
    end.

header() ->
    {ok, A} = gen_udp:open(0, udp([binary, {active, false}, {header, 2}, {ip, {127,0,0,1}}])),
    {ok, Port} = inet:port(A),
    {ok, B} = gen_udp:open(0, udp([binary, {active, false}])),
    ok = gen_udp:send(B, {127,0,0,1}, Port, <<1,2,3,4>>),
    {ok, {_IP, _P, Data}} = gen_udp:recv(A, 0, 1000),
    gen_udp:close(A),
    gen_udp:close(B),
    Data.

mcast() ->
    case gen_udp:open(0, [inet, {ip, {224,0,0,1}}, binary, {active, false}, {reuseaddr, true},
                          {add_membership, {{224,0,0,1}, {127,0,0,1}}}]) of
        {ok, M} ->
            {ok, Port} = inet:port(M),
            {ok, N} = gen_udp:open(0, udp([binary, {active, false}, {multicast_if, {127,0,0,1}}, {multicast_ttl, 1}, {multicast_loop, true}])),
            Send = gen_udp:send(N, {224,0,0,1}, Port, <<"mc">>),
            Recv = case gen_udp:recv(M, 0, 800) of
                {ok, {_IP, _P, Bin}} -> Bin;
                Other -> Other
            end,
            Drop = inet:setopts(M, [{drop_membership, {{224,0,0,1}, {127,0,0,1}}}]),
            gen_udp:close(M),
            gen_udp:close(N),
            {Send, Recv, Drop};
        Err ->
            Err
    end.

mcast6() ->
    %% Loopback only: lo0 (interface index 1 on macOS) for the membership and the sends.
    case gen_udp:open(0, [inet6, {ip, {0,0,0,0,0,0,0,1}}, binary, {active, false}, {ipv6_v6only, true},
                          {add_membership, {{16#ff02,0,0,0,0,0,0,1}, 1}}]) of
        {ok, M} ->
            {ok, Port} = inet:port(M),
            {ok, N} = gen_udp:open(0, [inet6, {ip, {0,0,0,0,0,0,0,1}}, binary, {active, false}, {multicast_if, 1}, {multicast_loop, true}]),
            Send = gen_udp:send(N, {16#ff02,0,0,0,0,0,0,1}, Port, <<"mc6">>),
            Recv = case gen_udp:recv(M, 0, 800) of
                {ok, {_IP, _P, Bin}} -> Bin;
                Other -> Other
            end,
            gen_udp:close(M),
            gen_udp:close(N),
            {joined, Send, Recv};
        Err ->
            Err
    end.

local() ->
    Name = "arinsal-udp-" ++ integer_to_list(erlang:unique_integer([positive])),
    Path = filename:join(["/tmp", Name]),
    _ = prim_file:delete(Path),
    {ok, A} = gen_udp:open(0, [local, binary, {active, false}, {ifaddr, {local, Path}}]),
    {ok, B} = gen_udp:open(0, [local, binary, {active, false}]),
    ok = gen_udp:send(B, {local, Path}, 0, <<"loc">>),
    {ok, {_Addr, _Port, Data}} = gen_udp:recv(A, 0, 1000),
    gen_udp:close(A),
    gen_udp:close(B),
    _ = prim_file:delete(Path),
    Data.

inet6() ->
    {ok, A} = gen_udp:open(0, [inet6, {ip, {0,0,0,0,0,0,0,1}}, binary, {active, false}, {ipv6_v6only, true}]),
    {ok, {_, Port}} = inet:sockname(A),
    {ok, B} = gen_udp:open(0, [inet6, {ip, {0,0,0,0,0,0,0,1}}, binary, {active, false}]),
    ok = gen_udp:send(B, {0,0,0,0,0,0,0,1}, Port, <<"v6">>),
    {ok, {IP, _P, Data}} = gen_udp:recv(A, 0, 1000),
    gen_udp:close(A),
    gen_udp:close(B),
    {IP, Data}.

errors() ->
    {ok, S} = gen_udp:open(0, udp([binary, {active, false}])),
    Timeout = gen_udp:recv(S, 0, 40),
    Active = inet:setopts(S, [{active, true}]),
    WhileActive = gen_udp:recv(S, 0, 40),
    BadPackets = inet:setopts(S, [{read_packets, 0}]),
    ok = gen_udp:close(S),
    Closed = gen_udp:send(S, {127,0,0,1}, 9, <<"z">>),
    {Timeout, Active, WhileActive, BadPackets, Closed}.

ctl() ->
    {ok, S} = gen_udp:open(0, udp([binary, {active, false}])),
    Parent = self(),
    Pid = spawn(fun() ->
        receive
            go -> Parent ! {ctl, gen_udp:controlling_process(S, self())}
        end
    end),
    First = gen_udp:controlling_process(S, Pid),
    Pid ! go,
    Second = receive
        {ctl, V} -> V
    after 1000 ->
        timeout
    end,
    gen_udp:close(S),
    {First, Second}.

host() ->
    {ok, S} = gen_udp:open(0, udp([binary, {active, false}])),
    Host = inet:gethostname(S),
    gen_udp:close(S),
    Host.

sctp() ->
    gen_sctp:open([{sctp_module, inet_sctp}]).

udp6drv() ->
    case catch open_port({spawn_driver, "udp_inet6"}, [binary]) of
        {'EXIT', {badarg, _}} -> badarg;
        Other -> {unexpected, Other}
    end.

%% packet_inet_input reads each datagram into a buffer of the thread's buffer stack, behind
%% room for the source address: a large body is a sub-binary of that buffer, shrunk when the
%% datagram fills it poorly (its referenced size); a small one a copy; `buffer` truncates.
ibuf() ->
    [ibuf(Mode, Extra, N) || Mode <- [active, passive],
                             Extra <- [[], [{header, 2}], [{buffer, 2000}], [list]],
                             N <- [10, 64, 65, 200, 1000, 8000]].

ibuf(Mode, Extra, N) ->
    {ok, R} = gen_udp:open(0, udp([binary, {active, false}, {recbuf, 65536} | Extra])),
    {ok, Port} = inet:port(R),
    {ok, S} = gen_udp:open(0, udp([binary])),
    Data = list_to_binary([I rem 251 || I <- lists:seq(1, N)]),
    ok = gen_udp:send(S, {127,0,0,1}, Port, Data),
    Got = case Mode of
              active ->
                  ok = inet:setopts(R, [{active, once}]),
                  receive {udp, R, _, _, D} -> D after 2000 -> timeout end;
              passive ->
                  case gen_udp:recv(R, 0, 2000) of
                      {ok, {_, _, D}} -> D;
                      Other -> Other
                  end
          end,
    gen_udp:close(S), gen_udp:close(R),
    {Mode, Extra, N, ibuf_shape(Got), iolist_size(ibuf_flat(Got))}.

ibuf_flat(D) when is_binary(D) -> D;
ibuf_flat(L) when is_list(L) -> L;
ibuf_flat(_) -> [].

ibuf_shape(D) when is_binary(D) -> {byte_size(D), binary:referenced_byte_size(D)};
ibuf_shape([H | T]) when is_integer(H), is_binary(T) -> [H | ibuf_shape(T)];
ibuf_shape([H1, H2 | T]) when is_integer(H1), is_integer(H2), is_binary(T) ->
    [H1, H2 | ibuf_shape(T)];
ibuf_shape(L) when is_list(L) -> {list, length(L), erlang:phash2(L)};
ibuf_shape(X) -> X.

%% packet_inet_ctl INET_REQ_CONNECT: a connected socket reads with recv() and reports its
%% peer as the source; connecting again re-associates (Linux dissolves the association
%% first, which also gives up an autobound port); an empty address unconnects.
reconnect() ->
    {ok, A} = gen_udp:open(0, udp([binary, {active, false}])),
    {ok, PA} = inet:port(A),
    {ok, C} = gen_udp:open(0, udp([binary, {active, false}])),
    {ok, PC} = inet:port(C),
    {ok, B} = gen_udp:open(0, udp([binary, {active, false}])),
    {ok, PB} = inet:port(B),
    ok = gen_udp:connect(B, {127,0,0,1}, PA),
    Peer1 = inet:peername(B),
    ok = gen_udp:send(A, {127,0,0,1}, PB, <<"from a">>),
    {ok, {IP1, P1, D1}} = gen_udp:recv(B, 0, 2000),
    ok = gen_udp:connect(B, {127,0,0,1}, PC),
    Peer2 = inet:peername(B),
    ok = gen_udp:send(B, <<"to c">>),
    {ok, {_, PB2, D2}} = gen_udp:recv(C, 0, 2000),
    ok = gen_udp:send(C, {127,0,0,1}, PB2, <<"from c">>),
    {ok, {IP3, P3, D3}} = gen_udp:recv(B, 0, 2000),
    Magic = 16#03f1a300,
    Unconnect = erlang:port_control(B, 3 + Magic, []),
    Peer3 = inet:peername(B),
    Port3 = inet:port(B),
    ok = gen_udp:send(B, {127,0,0,1}, PA, <<"after">>),
    {ok, {_, PB4, D4}} = gen_udp:recv(A, 0, 2000),
    ok = gen_udp:send(A, {127,0,0,1}, PB4, <<"back">>),
    {ok, {IP5, P5, D5}} = gen_udp:recv(B, 0, 2000),
    BadAddr = erlang:port_control(B, 3 + Magic, [0,0,0,0,1]),
    [gen_udp:close(X) || X <- [A, B, C]],
    {Peer1 =:= {ok, {{127,0,0,1}, PA}}, {IP1, P1 =:= PA, D1},
     Peer2 =:= {ok, {{127,0,0,1}, PC}}, PB2 =:= PB, D2, {IP3, P3 =:= PC, D3},
     Unconnect, Peer3, Port3, D4, {IP5, P5 =:= PA, D5}, BadAddr}.

%% packet_reply_binary_data with {deliver, port}: inet_port_binary_data hands the formatted
%% address and the datagram to the owner as port data, the first `header` bytes a list.
deliver_port() ->
    [deliver_port(Extra) || Extra <- [[binary], [binary, {header, 3}], [list],
                                      [binary, {header, 64}]]].

deliver_port(Extra) ->
    {ok, R} = gen_udp:open(0, udp([{active, once}, {deliver, port} | Extra])),
    {ok, Port} = inet:port(R),
    {ok, S} = gen_udp:open(0, udp([binary])),
    {ok, SP} = inet:port(S),
    ok = gen_udp:send(S, {127,0,0,1}, Port, <<"port data">>),
    Got = receive {R, {data, D}} -> D after 2000 -> timeout end,
    Again = receive {R, _} = M -> M after 100 -> none end,
    gen_udp:close(S), gen_udp:close(R),
    {Extra, deliver_port_shape(Got, SP), Again}.

deliver_port_shape(Got, SP) when is_list(Got); is_binary(Got) ->
    case iolist_to_binary(Got) of
        <<1, SP:16, 127, 0, 0, 1, Rest/binary>> -> {heads(Got, 0), Rest};
        Other -> Other
    end;
deliver_port_shape(Other, _) -> Other.

heads([H | T], N) when is_integer(H) -> heads(T, N + 1);
heads(T, N) -> {N, is_binary(T)}.

%% packet_inet_timeout drops the read selection; the next receive selects it again.
rtimeout() ->
    {ok, R} = gen_udp:open(0, udp([binary, {active, false}])),
    {ok, Port} = inet:port(R),
    {ok, S} = gen_udp:open(0, udp([binary])),
    T1 = gen_udp:recv(R, 0, 30),
    ok = gen_udp:send(S, {127,0,0,1}, Port, <<"one">>),
    {ok, {_, _, D1}} = gen_udp:recv(R, 0, 2000),
    T2 = gen_udp:recv(R, 0, 0),
    ok = inet:setopts(R, [{active, true}]),
    ok = gen_udp:send(S, {127,0,0,1}, Port, <<"two">>),
    D2 = receive {udp, R, _, _, X} -> X after 2000 -> timeout end,
    ok = inet:setopts(R, [{active, false}]),
    ok = gen_udp:send(S, {127,0,0,1}, Port, <<"three">>),
    Quiet = receive {udp, R, _, _, _} -> leaked after 100 -> quiet end,
    {ok, {_, _, D3}} = gen_udp:recv(R, 0, 2000),
    gen_udp:close(S), gen_udp:close(R),
    {T1, D1, T2, D2, Quiet, D3}.

stress() ->
    Workers = [spawn_monitor(fun() -> stress_worker(20) end) || _ <- lists:seq(1, 6)],
    wait_workers(Workers, 15000).

stress_worker(0) -> ok;
stress_worker(N) ->
    {ok, A} = gen_udp:open(0, [inet, binary, {active, true}, {ip, {127,0,0,1}}]),
    {ok, Port} = inet:port(A),
    {ok, B} = gen_udp:open(0, [inet, {ip, {127,0,0,1}}, binary, {active, false}]),
    {Sender, SenderRef} = spawn_monitor(fun() -> gen_udp:send(B, {127,0,0,1}, Port, <<N:32>>) end),
    ok = gen_udp:close(A),
    ok = gen_udp:close(B),
    receive {'DOWN', SenderRef, process, Sender, _} -> ok after 1000 -> exit(sender_timeout) end,
    stress_worker(N - 1).

wait_workers([], _) -> true;
wait_workers(Workers, Timeout) ->
    receive
        {'DOWN', Ref, process, _Pid, normal} -> wait_workers(lists:keydelete(Ref, 2, Workers), Timeout);
        {'DOWN', Ref, process, _Pid, Reason} -> {worker_failed, Reason}
    after Timeout -> timeout
    end.

%% inet_ctl INET_REQ_SETPEER / SETNAME (fake addresses), PEER / NAME, the options
%% inet_set_opts / inet_fill_opts take for one protocol on the other, and LISTEN on UDP.
fakeaddr() ->
    {ok, L} = gen_tcp:listen(0, [{ip, {127,0,0,1}}]),
    {ok, P} = inet:port(L),
    {ok, C} = gen_tcp:connect({127,0,0,1}, P, []),
    {ok, U} = gen_udp:open(0, [{ip, {127,0,0,1}}]),
    R = [prim_inet:setpeername(C, {{127,0,0,9}, 4242}),
         inet:peername(C),
         prim_inet:setsockname(C, {{127,0,0,8}, 4343}),
         inet:sockname(C),
         prim_inet:setpeername(C, undefined),
         element(1, inet:peername(C)),
         prim_inet:setsockname(U, {{127,0,0,7}, 1}),
         inet:sockname(U),
         inet:peername(U),
         prim_inet:setpeername(U, {{127,0,0,6}, 2}),
         inet:peername(U),
         inet:getopts(C, [high_watermark, read_packets, show_econnreset, nodelay]),
         inet:getopts(C, [line_delimiter]),
         element(1, inet:getopts(U, [high_watermark, read_packets, show_econnreset, recbuf])),
         inet:setopts(U, [{nodelay, true}, {high_watermark, 5}]),
         inet:setopts(C, [{read_packets, 3}]),
         %% packet_inet_ctl INET_REQ_LISTEN: SCTP only.
         ctl(U, 27, [0, 5])],
    [gen_tcp:close(S) || S <- [C, L]],
    gen_udp:close(U),
    R.

%% inet_set_faddress / inet_set_address: the INET_AF_ANY / INET_AF_LOOPBACK tags on IPv4
%% and IPv6 (bind, connect, setpeer, send) and AF_UNIX path limits.
faddr() ->
    {ok, R} = gen_udp:open(0, [{ip, {127,0,0,1}}, {active, false}]),
    {ok, RP} = inet:port(R),
    {ok, R6} = gen_udp:open(0, [inet6, {ip, {0,0,0,0,0,0,0,1}}, {active, false}]),
    {ok, RP6} = inet:port(R6),
    {ok, B4} = prim_inet:open(udp, inet, dgram),
    {ok, B6} = prim_inet:open(udp, inet6, dgram),
    {ok, L} = prim_inet:open(udp, local, dgram),
    Abstract = [0 | lists:duplicate(107, $q)],
    Res = [ctl(B4, 6, [4, 0, 0]) =/= error, element(1, inet:sockname(B4)),
           element(1, element(2, inet:sockname(B4))),
           ctl(B6, 6, [4, 0, 0]) =/= error, element(1, element(2, inet:sockname(B6))),
           ctl(B4, 3, [0, 0, 0, 0, 4, RP bsr 8, RP band 255]),
           inet:peername(B4) =:= {ok, {{127,0,0,1}, RP}},
           ctl(B6, 3, [0, 0, 0, 0, 4, RP6 bsr 8, RP6 band 255]),
           element(1, element(2, inet:peername(B6))),
           udp_send_raw(B4, [4, RP bsr 8, RP band 255, 0, 0, 0, 0, $x]),
           udp_send_raw(B6, [4, RP6 bsr 8, RP6 band 255, 0, 0, 0, 0, $y]),
           element(3, element(2, gen_udp:recv(R, 0, 1000))),
           element(3, element(2, gen_udp:recv(R6, 0, 1000))),
           ctl(B4, 20, [3, 0, 7]), inet:peername(B4),
           ctl(B6, 20, [3, 0, 8]), inet:peername(B6),
           ctl(B4, 20, [4, 0, 9]), inet:peername(B4),
           ctl(B4, 20, [9, 0, 9]), ctl(B4, 20, [1, 0]), ctl(B6, 20, [2, 0, 1 | lists:duplicate(16, 0)]),
           ctl(L, 20, [4, 0, 9]), ctl(L, 20, [5]), ctl(L, 20, [5, 3, $a]),
           ctl(L, 6, [5, 200 | lists:duplicate(200, $a)]),
           ctl(L, 6, [5, 108 | lists:duplicate(108, $a)]),
           ctl(L, 6, [5, 108 | Abstract]), inet:sockname(L)],
    [gen_udp:close(S) || S <- [R, R6, B4, B6, L]],
    Res.

%% inet_ctl INET_REQ_GETLADDRS / GETPADDRS (reply_inet_addrs over sock_name / sock_peer).
addrs() ->
    Magic = 16#03f1a300,
    {ok, L} = gen_tcp:listen(0, [{ip, {127,0,0,1}}]),
    {ok, P} = inet:port(L),
    {ok, C} = gen_tcp:connect({127,0,0,1}, P, []),
    {ok, A} = gen_tcp:accept(L),
    {ok, U} = gen_udp:open(0, [{ip, {127,0,0,1}}]),
    {ok, U6} = gen_udp:open(0, [inet6, {ip, {0,0,0,0,0,0,0,1}}]),
    R = [inet:socknames(C) =:= {ok, [element(2, inet:sockname(C))]},
         inet:peernames(C) =:= {ok, [{{127,0,0,1}, P}]},
         inet:socknames(L) =:= {ok, [{{127,0,0,1}, P}]},
         inet:socknames(A) =:= inet:peernames(C),
         inet:peernames(L),
         inet:peernames(U),
         element(1, inet:socknames(U)),
         [Port6 || {ok, [{{0,0,0,0,0,0,0,1}, Port6}]} <- [inet:socknames(U6)]] =/= [],
         erlang:port_control(C, 29 + Magic, []),
         erlang:port_control(C, 30 + Magic, [1,2,3]),
         prim_inet:setsockname(C, {{127,0,0,8}, 4343}),
         inet:socknames(C) =:= {ok, [element(2, inet:peername(A))]},
         prim_inet:setsockname(C, {local, <<>>}),
         inet:sockname(C)],
    gen_tcp:close(C),
    Closed = [inet:socknames(C), inet:peernames(C)],
    [gen_tcp:close(S) || S <- [A, L]],
    gen_udp:close(U),
    gen_udp:close(U6),
    R ++ Closed.

%% inet_ctl INET_REQ_IGNOREFD: INET_IGNORE_* in tcp recv / send / desc_close.
ignorefd() ->
    Magic = 16#03f1a300,
    {ok, L} = gen_tcp:listen(0, [{ip, {127,0,0,1}}, binary, {active, false}]),
    {ok, P} = inet:port(L),
    {ok, C} = gen_tcp:connect({127,0,0,1}, P, [binary, {active, false}]),
    {ok, A} = gen_tcp:accept(L),
    {ok, U} = gen_udp:open(0, [{ip, {127,0,0,1}}]),
    R1 = [prim_inet:ignorefd(L, true), prim_inet:ignorefd(U, true),
          prim_inet:ignorefd(C, false), erlang:port_control(C, 28 + Magic, [7]),
          prim_inet:ignorefd(C, true), prim_inet:ignorefd(C, true)],
    %% Ignored: a send queues, a passive recv waits.
    ok = gen_tcp:send(A, <<"ping">>),
    timer:sleep(50),
    R2 = [gen_tcp:send(C, <<"pong">>), gen_tcp:recv(C, 0, 100), gen_tcp:recv(A, 0, 100)],
    Self = self(),
    spawn(fun() -> Self ! {got, gen_tcp:recv(C, 0, 2000)} end),
    timer:sleep(50),
    R3 = [prim_inet:ignorefd(C, false), receive {got, G} -> G after 3000 -> none end,
          gen_tcp:recv(A, 0, 1000), prim_inet:ignorefd(C, false)],
    %% Active socket ignored, then resumed: the data arrives as a message.
    ok = inet:setopts(C, [{active, true}]),
    ok = prim_inet:ignorefd(C, true),
    ok = gen_tcp:send(A, <<"act">>),
    R4 = [receive {tcp, C, D} -> D after 200 -> none end],
    ok = prim_inet:ignorefd(C, false),
    R5 = [receive {tcp, C, D2} -> D2 after 2000 -> none end],
    %% Close while ignored: inet_stop_select closes the socket at once.
    ok = prim_inet:ignorefd(C, true),
    R6 = [gen_tcp:close(C), gen_tcp:recv(A, 0, 1000)],
    [gen_tcp:close(S) || S <- [A, L]],
    gen_udp:close(U),
    R1 ++ R2 ++ R3 ++ R4 ++ R5 ++ R6.

ctl(S, Cmd, Args) -> erlang:port_control(S, Cmd + 16#03f1a300, Args).

%% inet_ctl INET_REQ_IFGET / IFSET / GETIFLIST: ioctls on the port's socket.
ifctl() ->
    {ok, U} = gen_udp:open(0, [{ip, {127,0,0,1}}]),
    Opts = [addr, broadaddr, dstaddr, mtu, netmask, flags, hwaddr],
    R = [[prim_inet:ifget(U, N, Opts) || N <- ["lo", "nosuchif0"]],
         prim_inet:getiflist(U) =:= inet:getiflist(),
         ctl(U, 22, []), ctl(U, 22, [5, $l]), ctl(U, 22, [2, $l, $o, 99]),
         ctl(U, 22, [2, $l, $o, 4]), ctl(U, 22, [2, $l, $o, 6]),
         %% ioctl results are ignored: an unknown interface is ok.
         prim_inet:ifset(U, "nosuchif0", [{addr, {10,9,8,7}}, {flags, [up, broadcast]},
                                          {mtu, 1400}, {netmask, {255,0,0,0}},
                                          {broadaddr, {10,255,255,255}},
                                          {dstaddr, {10,1,1,1}},
                                          {hwaddr, [1,2,3,4,5,6]}]),
         prim_inet:ifset(U, "lo", [{flags, [up]}]),
         ctl(U, 23, []), ctl(U, 23, [5, $l]), ctl(U, 23, [2, $l, $o, 1, 9]),
         ctl(U, 23, [2, $l, $o, 99]), ctl(U, 23, [2, $l, $o, 1, 1, 10]),
         ctl(U, 23, [2, $l, $o, 4, 0]), ctl(U, 23, [2, $l, $o, 7, 0, 9, 1]),
         ctl(U, 23, [2, $l, $o, 6, 0, 0])],
    gen_udp:close(U),
    R.

%% inet_ctl_getifaddrs: the raw reply (names, flags, addresses, link addresses) on a
%% udp and a tcp port, and prim_inet's decoding of it.
getifaddrs() ->
    {ok, U} = gen_udp:open(0, [{ip, {127,0,0,1}}]),
    {ok, L} = gen_tcp:listen(0, [{ip, {127,0,0,1}}]),
    R = [ctl(U, 25, []) =:= ctl(L, 25, []),
         ctl(U, 25, []),
         prim_inet:getifaddrs(U),
         ctl(U, 25, [1, 2, 3]) =:= ctl(U, 25, [])],
    gen_udp:close(U),
    gen_tcp:close(L),
    R.

udp_send_raw(U, Bytes) ->
    Ref = make_ref(),
    Tag = term_to_binary(Ref, [local]),
    true = erlang:port_command(U, [<<(byte_size(Tag)):16>>, Tag | Bytes]),
    receive {inet_reply, U, R, Ref} -> R after 2000 -> timeout end.

%% packet_inet_command: inet_set_faddress's reason, the ancillary data checks and
%% compile_ancillary_data's SIZEOF_ANCILLARY_DATA room.
udpsend() ->
    {ok, U} = gen_udp:open(0, [{ip, {127,0,0,1}}, {active, false}]),
    {ok, R} = gen_udp:open(0, [{ip, {127,0,0,1}}, {active, false}]),
    {ok, RP} = inet:port(R),
    Addr = [1, RP bsr 8, RP band 255, 127, 0, 0, 1],
    Res = [udp_send_raw(U, []), udp_send_raw(U, [9, 0, 0]), udp_send_raw(U, [1, 0, 1, 127]),
           udp_send_raw(U, [5, 3, $a]),
           udp_send_raw(U, Addr ++ [0, 0, 0]),
           udp_send_raw(U, Addr ++ [0, 0, 0, 9]),
           udp_send_raw(U, Addr ++ [0, 0, 0, 0, $a]),
           udp_send_raw(U, Addr ++ [0, 0, 0, 5, 9, 0, 0, 0, 64, $b]),
           udp_send_raw(U, Addr ++ [0, 0, 0, 10, 9, 0, 0, 0, 64, 46, 0, 0, 0, 9, $c]),
           udp_send_raw(U, Addr ++ [0, 0, 0, 15, 9, 0, 0, 0, 64, 46, 0, 0, 0, 9,
                                    9, 0, 0, 0, 1, $d]),
           udp_send_raw(U, Addr ++ [0, 0, 0, 5, 99, 0, 0, 0, 0, $e]),
           udp_send_raw(U, Addr ++ [0, 0, 0, 3, 46, 0, 0, $f]),
           [Data || {ok, {_, _, Data}} <- [gen_udp:recv(R, 0, 500) || _ <- [1, 2, 3]]],
           gen_udp:recv(R, 0, 100)],
    gen_udp:close(U),
    gen_udp:close(R),
    Res.

%% packet_inet_command's init_caller: a caller tag longer than the data fails the port
%% (driver_failure_posix EINVAL); a well-formed one gets its reply tagged.
udpcaller() ->
    Self = self(),
    Pid = spawn(fun() ->
        process_flag(trap_exit, true),
        {ok, V} = gen_udp:open(0, [{ip, {127,0,0,1}}]),
        Ok = udp_send_raw(V, [1, 0, 9, 127, 0, 0, 1, 0, 0, 0, 0, $z]),
        true = erlang:port_command(V, [0, 5, 1]),
        Exit = receive {'EXIT', V, Reason} -> Reason after 2000 -> timeout end,
        Short = (catch erlang:port_command(V, [0])),
        Self ! {self(), [Ok, Exit, element(1, Short)]}
    end),
    receive {Pid, R} -> R after 5000 -> timeout end.
"#
}

#[test]
fn gen_udp_matches_erts() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping inet_udp differential test");
        return;
    };
    let beam = reference
        .compile_named("inet_udp_diff", source(), &[])
        .expect("compile inet_udp_diff");
    reference
        .load("inet_udp_diff", &beam)
        .expect("load reference module");
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &beam);
    let multicast_available = match multicast_probe() {
        Ok(()) => true,
        Err(reason) => {
            eprintln!("skipping inet_udp mcast differential case: {reason}");
            false
        }
    };
    for case in [
        "open",
        "passive",
        "active",
        "once",
        "connected",
        "broadcast",
        "options",
        "options6",
        "mifraw",
        "stat",
        "anc",
        "header",
        "mcast",
        "mcast6",
        "fakeaddr",
        "faddr",
        "addrs",
        "ignorefd",
        "ifctl",
        "getifaddrs",
        "udpsend",
        "udpcaller",
        "local",
        "inet6",
        "errors",
        "ctl",
        "host",
        "sctp",
        "udp6drv",
        "subbin",
        "ibuf",
        "rtimeout",
        "deliver_port",
        "reconnect",
        "stress",
    ] {
        if case == "mcast" && !multicast_available {
            continue;
        }
        let input = OwnedTerm::Atom(case.into());
        let expected = reference.call("inet_udp_diff", "run", std::slice::from_ref(&input));
        let mut heap = VecHeap::new();
        let arg = from_owned(&input, &mut heap).unwrap();
        let actual = vm
            .eval_scheduled("inet_udp_diff", "run", &[arg], 2)
            .unwrap_or_else(|error| panic!("{case}: {error}"));
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term), "{case}");
    }
}
