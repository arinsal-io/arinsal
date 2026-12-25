%% A receive that waits in the driver's queue while another process switches the socket's
%% mode, sends or closes: the receive ends, by data, its timeout or the close, and the
%% socket goes on in its mode. In erl 29.1.1 each case (but `quiet`) loses the receive or
%% the socket.
-module(inet_queued_recv).
-export([run/1, cases/0]).

cases() ->
    [udp_stale_timer, udp_stale_timer_active, udp_active, tcp_active, tcp_once, tcp_count,
     udp_once, tcp_on_off, udp_on_off, tcp_zero_timeout, tcp_buffered, tcp_length,
     tcp_packets, tcp_peer_closed, tcp_reset, send_timeout_close, send_timeout_close_active,
     quiet].

run(Case) ->
    {Pid, Mon} = spawn_monitor(fun() -> exit({result, c(Case)}) end),
    receive
        {'DOWN', Mon, _, _, {result, R}} -> R;
        {'DOWN', Mon, _, _, R} -> {failed, R}
    after 20000 -> exit(Pid, kill), stuck
    end.

%% A receive on a connected socket fails at once: its timer does not end the next one.
c(udp_stale_timer) ->
    {A, _} = refused(),
    First = gen_udp:recv(A, 0, 100),
    {First, wait(recv(A, 0, infinity), 500)};
c(udp_stale_timer_active) ->
    {A, Port} = refused(),
    First = gen_udp:recv(A, 0, 100),
    ok = gen_udp:connect(A, {127,0,0,1}, Port),
    {ok, B} = gen_udp:open(Port, opts()),
    ok = inet:setopts(A, [{active, true}]),
    {ok, To} = inet:port(A),
    ok = gen_udp:send(B, {127,0,0,1}, To, <<"one">>),
    One = message(),
    timer:sleep(200),
    ok = gen_udp:send(B, {127,0,0,1}, To, <<"two">>),
    {First, One, message()};
c(udp_active) ->
    {A, B, To} = udp(),
    R = recv(A, 0, 200),
    ok = inet:setopts(A, [{active, true}]),
    Timeout = wait(R, 2000),
    ok = gen_udp:send(B, {127,0,0,1}, To, <<"one">>),
    {Timeout, message()};
c(tcp_active) ->
    {A, B} = tcp([]),
    R = recv(A, 0, 200),
    ok = inet:setopts(A, [{active, true}]),
    Timeout = wait(R, 2000),
    ok = gen_tcp:send(B, <<"one">>),
    {Timeout, message()};
c(tcp_once) ->
    {A, B} = tcp([]),
    R = recv(A, 0, 300),
    ok = inet:setopts(A, [{active, once}]),
    ok = gen_tcp:send(B, <<"one">>),
    One = message(),
    Timeout = wait(R, 2000),
    R2 = recv(A, 0, infinity),
    ok = inet:setopts(A, [{active, once}]),
    ok = gen_tcp:send(B, <<"two">>),
    Two = message(),
    ok = gen_tcp:send(B, <<"three">>),
    {One, Timeout, Two, wait(R2, 2000), gen_tcp:recv(A, 0, 50)};
c(tcp_count) ->
    {A, B} = tcp([{packet, 1}]),
    R = recv(A, 0, infinity),
    ok = inet:setopts(A, [{active, 2}]),
    ok = gen_tcp:send(B, [<<1, "a">>, <<1, "b">>, <<1, "c">>, <<1, "d">>]),
    {message(), message(), message(), wait(R, 2000), gen_tcp:recv(A, 0, 1000)};
c(udp_once) ->
    {A, B, To} = udp(),
    R = recv(A, 0, 300),
    ok = inet:setopts(A, [{active, once}]),
    ok = gen_udp:send(B, {127,0,0,1}, To, <<"one">>),
    One = message(),
    Timeout = wait(R, 2000),
    R2 = recv(A, 0, infinity),
    ok = inet:setopts(A, [{active, once}]),
    ok = gen_udp:send(B, {127,0,0,1}, To, <<"two">>),
    Two = message(),
    ok = gen_udp:send(B, {127,0,0,1}, To, <<"three">>),
    {One, Timeout, Two, data(wait(R2, 2000)), gen_udp:recv(A, 0, 50)};
c(tcp_on_off) ->
    {A, B} = tcp([]),
    R = recv(A, 0, infinity),
    on_off(A),
    ok = gen_tcp:send(B, <<"one">>),
    One = wait(R, 2000),
    R2 = recv(A, 0, 200),
    on_off(A),
    {One, wait(R2, 2000)};
c(udp_on_off) ->
    {A, B, To} = udp(),
    R = recv(A, 0, infinity),
    on_off(A),
    ok = gen_udp:send(B, {127,0,0,1}, To, <<"one">>),
    One = data(wait(R, 2000)),
    R2 = recv(A, 0, 200),
    on_off(A),
    {One, wait(R2, 2000)};
%% The length of a receive ends with it.
c(tcp_zero_timeout) ->
    {A, B} = tcp([]),
    First = gen_tcp:recv(A, 100, 0),
    ok = gen_tcp:send(B, <<"0123456789">>),
    {First, wait(recv(A, 0, infinity), 2000)};
%% What a receive has collected belongs to the socket once it is active.
c(tcp_buffered) ->
    {A, B} = tcp([]),
    R = recv(A, 100, infinity),
    ok = gen_tcp:send(B, <<"0123456789">>),
    timer:sleep(50),
    ok = inet:setopts(A, [{active, true}]),
    Got = message(),
    ok = gen_tcp:send(B, <<"abc">>),
    Next = message(),
    ok = gen_tcp:close(A),
    {Got, Next, wait(R, 2000)};
%% The receive starts again with its length.
c(tcp_length) ->
    {A, B} = tcp([]),
    R = {Pid, _} = recv(A, 5, infinity),
    ok = gen_tcp:send(B, <<"ab">>),
    timer:sleep(50),
    ok = inet:setopts(A, [{active, once}]),
    Got = message(),
    ok = gen_tcp:send(B, <<"cde">>),
    timer:sleep(50),
    Waits = is_process_alive(Pid),
    ok = gen_tcp:send(B, <<"fghijk">>),
    {Got, Waits, wait(R, 2000), gen_tcp:recv(A, 0, 1000)};
%% One message completes the active mode, the rest of the same read is the receive's.
c(tcp_packets) ->
    {A, B} = tcp([{packet, line}]),
    R = recv(A, 0, infinity),
    ok = inet:setopts(A, [{active, once}]),
    ok = gen_tcp:send(B, <<"one\ntwo\nthree\n">>),
    {message(), wait(R, 2000), gen_tcp:recv(A, 0, 1000)};
c(tcp_peer_closed) ->
    [begin
         {A, B} = tcp([{exit_on_close, false}]),
         R = recv(A, 0, Timeout),
         ok = inet:setopts(A, [{active, true}]),
         ok = gen_tcp:close(B),
         {message(), wait(R, 2000)}
     end || Timeout <- [infinity, 1000]];
c(tcp_reset) ->
    {A, B} = tcp([{exit_on_close, false}, {show_econnreset, true}]),
    R = recv(A, 0, infinity),
    ok = inet:setopts(A, [{active, true}]),
    ok = inet:setopts(B, [{linger, {true, 0}}]),
    ok = gen_tcp:close(B),
    {message(), message(), wait(R, 2000)};
%% A reader waits while the writer's timeout closes the socket.
c(send_timeout_close) ->
    [send_timeout_close(Timeout, [], false) || Timeout <- [infinity, 3000]];
c(send_timeout_close_active) ->
    send_timeout_close(infinity, [{exit_on_close, false}], true);
%% No receive is queued: the modes as in erl.
c(quiet) ->
    {A, B} = tcp([]),
    on_off(A),
    ok = gen_tcp:send(B, <<"one">>),
    One = gen_tcp:recv(A, 0, 1000),
    ok = inet:setopts(A, [{active, once}]),
    ok = gen_tcp:send(B, <<"two">>),
    Two = message(),
    ok = gen_tcp:send(B, <<"three">>),
    {One, Two, gen_tcp:recv(A, 5, 1000)}.

send_timeout_close(Timeout, Opts, Active) ->
    {A, _B} = tcp([{send_timeout, 100}, {send_timeout_close, true}, {sndbuf, 4096},
                   {high_watermark, 4096}, {low_watermark, 1024} | Opts]),
    R = recv(A, 0, Timeout),
    ok = inet:setopts(A, [{active, Active}]),
    Sent = fill(A, binary:copy(<<0>>, 1 bsl 20)),
    {Sent, wait(R, 2000)}.

fill(A, Data) ->
    case gen_tcp:send(A, Data) of
        ok -> fill(A, Data);
        Error -> Error
    end.

on_off(S) ->
    ok = inet:setopts(S, [{active, true}]),
    ok = inet:setopts(S, [{active, false}]).

opts() -> [{inet_backend, inet}, binary, {active, false}, {ip, {127,0,0,1}}].

tcp(Opts) ->
    {ok, L} = gen_tcp:listen(0, opts()),
    {ok, Port} = inet:port(L),
    {ok, A} = gen_tcp:connect({127,0,0,1}, Port, opts() ++ Opts),
    {ok, B} = gen_tcp:accept(L),
    ok = gen_tcp:close(L),
    {A, B}.

udp() ->
    {ok, A} = gen_udp:open(0, opts()),
    {ok, B} = gen_udp:open(0, opts()),
    {ok, To} = inet:port(A),
    {A, B, To}.

%% A connected socket with a refused datagram behind it.
refused() ->
    {ok, X} = gen_udp:open(0, opts()),
    {ok, Port} = inet:port(X),
    ok = gen_udp:close(X),
    {ok, A} = gen_udp:open(0, opts()),
    ok = gen_udp:connect(A, {127,0,0,1}, Port),
    ok = gen_udp:send(A, <<"x">>),
    timer:sleep(50),
    {A, Port}.

%% A process whose receive is in the driver's queue when this returns.
recv(S, Length, Timeout) ->
    {ok, Module} = inet_db:lookup_socket(S),
    Receive = case Module of
                  inet_udp -> fun() -> gen_udp:recv(S, Length, Timeout) end;
                  inet_tcp -> fun() -> gen_tcp:recv(S, Length, Timeout) end
              end,
    R = {Pid, _} = spawn_monitor(fun() -> exit({recv, Receive()}) end),
    queued(Pid),
    R.

queued(Pid) ->
    case process_info(Pid, [current_function, status]) of
        [{current_function, {prim_inet, _, _}}, {status, waiting}] -> ok;
        undefined -> ok;
        _ -> timer:sleep(1), queued(Pid)
    end.

wait({Pid, Mon}, Time) ->
    receive
        {'DOWN', Mon, _, _, {recv, Result}} -> Result
    after Time ->
            exit(Pid, kill),
            waits
    end.

data({ok, {_, _, Data}}) -> Data;
data(Other) -> Other.

message() ->
    receive
        {udp, _, _, _, Data} -> {udp, Data};
        {tcp_error, _, Reason} -> {tcp_error, Reason};
        {Tag, _, Data} -> {Tag, Data};
        {Tag, _} -> Tag
    after 1000 -> none
    end.
