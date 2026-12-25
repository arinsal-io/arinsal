%% Random operations on sockets and ports, the same for the same seed on every runtime.
%%
%% A seed is one of three kinds of case:
%%   script    one operation after the other on a pair of connected stream sockets, by several
%%             processes, with observers (trace, profile, counters, limits) switched on and off. A
%%             model of the bytes under way says what each receive has to give.
%%   crowd     several processes at once on one pair: senders, a reader that changes how it
%%             receives, and disturbers. Checked against rules that hold for every legal order.
%%   other     datagram sockets, listeners and connects, programs behind `open_port/2`; many pairs
%%             whose readers go in and out of active mode; writes that meet a reset; sends while a
%%             file goes out; connects that are refused or time out; several acceptors; two ports
%%             on one descriptor; any operation in any state of a socket; callers that others
%%             lock, suspend and kill.
%% The result is a term. `{broken, _}` in it names a rule that did not hold, on whichever runtime.
%% `tools/port_fuzz/run.sh` compares the results of two runtimes for a long run, and
%% `crates/vm/tests/inet/port_fuzz.rs` does it for fixed seeds.
-module(port_fuzz).
-export([main/1, run/1, run/2, seeds/2, start_seeds/2, fetch/0, leaks/1, baseline/0]).

-compile(nowarn_deprecated_catch).


%% One end: `wire` are the bytes sent to it that it has not given out, `eof` that no more come,
%% `mode` how it receives, `head` that the driver parses HTTP headers, `asked` that a receive of
%% more bytes than there were had time 0: in erl 29.1.1 the driver keeps waiting for that many (a
%% later timeout resets it).
-record(e, {sock, owner, mode = false, wire = <<>>, eof = false, dead = false, exit = true, sndshut = false, head = false, asked = false}).
-record(st, {a, b, packet, actors, sink, watch = [], family}).

%% Functions, not macros: the test compiles this file from its forms.
long() -> 20000.
case_time() -> 180000.

%% ---- entry points -------------------------------------------------------------------------

%% `erl -run port_fuzz main From To`: one line for each seed, then what is left over.
main([From, To]) ->
    A = list_to_integer(From),
    B = list_to_integer(To),
    Base = baseline(),
    [io:format("~w ~0p~n", [Seed, run(Seed)]) || Seed <- lists:seq(A, B)],
    io:format("leaks ~0p~n", [leaks(Base)]),
    halt(0).

seeds(From, To) -> [{Seed, run(Seed)} || Seed <- lists:seq(From, To)].

%% `seeds/2` for a caller whose calls have a time limit: `fetch/0` until it gives the result.
start_seeds(From, To) ->
    register(port_fuzz, spawn(fun() -> answer_all(seeds(From, To)) end)),
    ok.

answer_all(R) -> receive {fetch, Pid, Ref} -> Pid ! {Ref, R}, answer_all(R) end.

fetch() ->
    Ref = make_ref(),
    port_fuzz ! {fetch, self(), Ref},
    receive {Ref, R} -> {ok, R} after 2000 -> running end.

run(Seed) ->
    Kind = case Seed rem 4 of 0 -> crowd; 3 -> other; _ -> script end,
    run(Kind, Seed).

run(Kind, Seed) ->
    Self = self(),
    Opts = [monitor, {max_heap_size, #{size => 40000000, kill => true, error_logger => false}}],
    {Pid, Ref} = spawn_opt(fun() ->
        process_flag(trap_exit, true),
        rand:seed(exsss, {Seed, 77, 4711}),
        Result = try kind(Kind) catch C:R:St -> {broken, {C, R, St}} end,
        Self ! {self(), lists:reverse(get_log()), Result}
    end, Opts),
    receive
        {Pid, Log, Result} ->
            receive {'DOWN', Ref, _, _, _} -> ok end,
            {Kind, norm(Log), norm(Result)};
        {'DOWN', Ref, _, _, Reason} -> {Kind, {broken, {down, Reason}}}
    after case_time() ->
        Where = [process_info(Pid, I) || I <- [current_stacktrace, message_queue_len, messages]],
        Log = case process_info(Pid, dictionary) of
                  {_, D} -> proplists:get_value(log, D, []);
                  _ -> gone
              end,
        Ports = [{erlang:port_info(P), try inet:getstat(P) catch _:_ -> none end}
                 || P <- erlang:ports()],
        Procs = [{P, process_info(P, current_stacktrace), process_info(P, status)}
                 || P <- processes(), P > Self],
        exit(Pid, kill),
        receive {'DOWN', Ref, _, _, _} -> ok end,
        {Kind, {broken, {hang, Where, lists:reverse(Log), Ports, Procs}}}
    end.

kind(script) -> script();
kind(crowd) -> crowd();
kind(other) ->
    case pick([datagram, datagram, listener, program, program, descriptor, storm, storm, storm, reset, file_busy,
          connects, acceptors, shared, states, states, states, pestered, pestered]) of
        connects -> connects();
        acceptors -> acceptors();
        shared -> shared();
        states -> states();
        pestered -> pestered();
        storm -> storm();
        reset -> reset();
        file_busy -> file_busy();
        datagram -> datagram();
        listener -> listener();
        program -> program();
        descriptor -> descriptor()
    end.

%% ---- what is left over --------------------------------------------------------------------

fds() ->
    case file:list_dir("/proc/self/fd") of {ok, L} -> length(L); _ -> 0 end.

baseline() -> #{ports => length(erlang:ports()), procs => length(processes()), fds => fds()}.

%% Ports, processes and descriptors above `Base` once everything had time to end.
leaks(Base) -> leaks(Base, 50).

leaks(Base, N) ->
    Now = baseline(),
    case [{K, maps:get(K, Now) - V} || {K, V} <- maps:to_list(Base), maps:get(K, Now) > V] of
        [] -> none;
        Left when N =:= 0 -> {broken, {left, Left, [erlang:port_info(P) || P <- erlang:ports()]}};
        _ -> timer:sleep(100), leaks(Base, N - 1)
    end.

%% ---- small tools --------------------------------------------------------------------------

rnd(N) -> rand:uniform(N).
pick(L) -> lists:nth(rnd(length(L)), L).
chance(P) -> rnd(100) =< P.

log(X) -> put(log, [X | get_log()]), ok.
get_log() -> case get(log) of undefined -> []; L -> L end.

check(true, _) -> ok;
check(false, What) -> log({broken, What}).

norm(T) when is_tuple(T) -> list_to_tuple(norm(tuple_to_list(T)));
norm([H | T]) -> [norm(H) | norm(T)];
norm(M) when is_map(M) -> maps:map(fun(_, V) -> norm(V) end, M);
norm(R) when is_reference(R) -> ref;
norm(P) when is_pid(P) -> pid;
norm(P) when is_port(P) -> port;
norm(F) when is_function(F) -> function;
norm(B) when is_binary(B), byte_size(B) > 200 -> {bytes, byte_size(B), erlang:md5(B)};
norm(X) -> X.

%% ---- data ---------------------------------------------------------------------------------

leaf() ->
    case rnd(14) of
        1 -> <<>>;
        2 -> [];
        3 -> bytes(pick([1, 63, 64]));
        4 -> bytes(pick([65, 100, 255, 256, 257]));
        5 -> binary_to_list(bytes(rnd(40)));
        6 -> rnd(256) - 1;
        7 -> %% part of a large binary
            B = bytes(300 + rnd(300)),
            binary:part(B, rnd(100), rnd(200));
        8 -> %% bytes that do not start at a byte
            N = pick([1, 7, 63, 64, 65, 200]),
            Shift = rnd(7),
            <<_:Shift, B:N/binary, _/bitstring>> = <<(bytes(N))/binary, 1:16>>,
            B;
        9 -> bytes(rnd(3000));
        10 -> bytes(pick([1, 2, 3]));
        11 -> [bytes(rnd(10)) | bytes(rnd(100))];
        12 -> lists:duplicate(rnd(5), bytes(rnd(30)));
        13 -> binary_to_list(bytes(pick([126, 127, 128, 129, 130])));
        14 -> bytes(20000 + rnd(20000))
    end.

bytes(0) -> <<>>;
bytes(N) ->
    Seed = rnd(251),
    << <<(((I * Seed) bxor (I bsr 8)) band 255)>> || I <- lists:seq(1, N) >>.

iodata() ->
    case pick([0, 1, 1, 1, 2, 3, 5, 14, 15, 16, 17, 40]) of
        0 -> pick([[], <<>>]);
        1 -> case leaf() of N when is_integer(N) -> [N]; L -> L end;
        N when N > 10 -> [bytes(pick([3, 8, 65, 70])) || _ <- lists:seq(1, N)];
        N -> nest([leaf() || _ <- lists:seq(1, N)])
    end.

nest(L) when length(L) < 2 -> L;
nest(L) ->
    {A, B} = lists:split(rnd(length(L) - 1), L),
    case rnd(3) of 1 -> [nest(A) | nest(B)]; 2 -> [A, nest(B)]; 3 -> A ++ nest(B) end.

bad_iodata() ->
    pick([foo, [foo], [256], [-1], [<<1:3>>], <<1:7>>, [<<"ok">>, x], [a | b], {1},
          [bytes(500), 1.5], [bytes(100) | 3]]).

payload(raw) -> iodata();
payload(1) -> bytes(pick([0, 1, 60, 255]));
payload(N) when N =:= 2; N =:= 4 -> iodata();
payload(line) ->
    case rnd(4) of
        1 -> bytes_of("abc", rnd(300));
        _ -> [bytes_of("lorem ipsum", rnd(200) - 1), $\n, pick([[], "x\n", "tail"])]
    end;
payload(http) ->
    pick(["GET / HTTP/1.1\r\n", "Host: a.b\r\n", "\r\n", "X-Long: a\r\n b\r\n", "HTTP/1.0 200 OK\r\n",
          <<"POST http://h:8080/p?q HTTP/1.0\r\n">>, "Content-Length: 12\r\n", "junk\r\n",
          "OPTIONS * HTTP/1.1\r\n", ["Content-", <<"Type: x/y\r\n">>], "partial"]);
payload(asn1) ->
    N = pick([0, 5, 127, 128, 300]),
    Len = if N < 128 -> <<N>>; true -> <<130, N:16>> end,
    [48, Len, bytes(N)];
payload(tpkt) -> N = rnd(300), [<<3, 0, (N + 4):16>>, bytes(N)];
payload(sunrm) -> N = rnd(300), [<<1:1, N:31>>, bytes(N)];
payload(fcgi) -> N = rnd(300), [<<1, 5, 1:16, N:16, 3, 0>>, bytes(N), <<0, 0, 0>>];
payload(ssl_tls) -> N = rnd(300), [<<(pick([20, 21, 22, 23])), 3, 3, N:16>>, bytes(N)].

bytes_of(S, N) -> << <<(lists:nth(I rem length(S) + 1, S))>> || I <- lists:seq(1, N) >>.

%% What the driver puts on the wire for a packet type.
wire(P, D) ->
    B = iolist_to_binary(D),
    case P of
        N when is_integer(N) -> <<(byte_size(B)):N/unit:8, B/binary>>;
        _ -> B
    end.

%% `http` gives headers after a first line, until the end of the headers.
decode(http, #e{head = Head, wire = B}) ->
    decoded(erlang:decode_packet(if Head -> httph; true -> http end, B, []));
decode(P, #e{wire = B}) -> decoded(erlang:decode_packet(P, B, [])).

head_after({http_request, _, _, _}, _) -> true;
head_after({http_response, _, _, _}, _) -> true;
head_after(http_eoh, _) -> false;
head_after(_, Head) -> Head.

decoded({ok, P, Rest}) -> {ok, P, Rest};
decoded({more, _}) -> more;
decoded({error, _}) -> error.

%% ---- sockets ------------------------------------------------------------------------------

family() -> pick([inet, inet, local]).

local_name() ->
    N = erlang:unique_integer([positive]),
    list_to_binary("/tmp/port_fuzz." ++ os:getpid() ++ "." ++ integer_to_list(N)).

%% A connected pair; the options go to both ends.
pair(Opts) -> pair(family(), Opts).

pair(Family, Opts0) ->
    Opts = [{inet_backend, inet}, binary, {active, false} | Opts0],
    {L, Addr, Port, Path} = case Family of
        inet ->
            {ok, L0} = gen_tcp:listen(0, Opts ++ [{ip, {127,0,0,1}}]),
            {ok, Port0} = inet:port(L0),
            {L0, {127,0,0,1}, Port0, none};
        local ->
            Name = local_name(),
            {ok, L0} = gen_tcp:listen(0, Opts ++ [{ifaddr, {local, Name}}]),
            {L0, {local, Name}, 0, Name}
    end,
    {ok, C} = gen_tcp:connect(Addr, Port, Opts ++ [{nodelay, true} || Family =:= inet], long()),
    {ok, S} = gen_tcp:accept(L, long()),
    ok = gen_tcp:close(L),
    [file:delete(Path) || Path =/= none],
    {C, S}.

%% ---- processes that do as told ------------------------------------------------------------

actor() ->
    Opts = pick([[], [{min_heap_size, 233}, {fullsweep_after, 0}], [{message_queue_data, off_heap}],
                 [{min_heap_size, 20000}]]),
    Parent = self(),
    spawn_opt(fun() -> process_flag(trap_exit, true), actor_loop(Parent) end, [link | Opts]).

actor_loop(Parent) ->
    receive
        {do, From, Ref, Seed, Fun} ->
            rand:seed(exsss, Seed),
            From ! {Ref, try Fun() catch C:R -> {C, R} end},
            actor_loop(Parent);
        {'EXIT', Parent, _} -> ok;
        stop -> ok
    end.

start(Pid, Fun) -> Ref = make_ref(), Pid ! {do, self(), Ref, rnd(1 bsl 40), Fun}, Ref.

on(Pid, Fun) -> wait(start(Pid, Fun), long() * 3).

wait(Ref, Time) ->
    receive {Ref, R} -> R after Time -> {broken, no_answer} end.

%% ---- script -------------------------------------------------------------------------------

script() ->
    Packet = pick([raw, raw, raw, 1, 2, 4, 4, line, http, asn1, tpkt, sunrm, fcgi, ssl_tls]),
    Family = family(),
    Extra = [{exit_on_close, false} || chance(20)] ++ [{delay_send, true} || chance(15)]
        ++ [{show_econnreset, true} || chance(20)] ++ [{high_watermark, 100} || chance(10)]
        ++ [{read_ahead, false} || chance(15)] ++ [{buffer, pick([100, 1460, 70000])} || chance(30), Packet =/= line],
    %% (A line longer than the buffer comes in parts, and when depends on how the bytes arrive.)
    log({script, Packet, Family, Extra}),
    {C, S} = pair(Family, [{packet, Packet} | Extra]),
    Actors = [actor() || _ <- [1, 2, 3]],
    Owner = hd(Actors),
    [ok = gen_tcp:controlling_process(X, Owner) || X <- [C, S]],
    Exit = not lists:member({exit_on_close, false}, Extra),
    St0 = #st{a = #e{sock = C, owner = Owner, exit = Exit}, b = #e{sock = S, owner = Owner, exit = Exit},
              packet = Packet, actors = Actors, sink = spawn_link(fun sink/0), family = Family},
    St = steps(5 + rnd(40), St0),
    finish(St).

sink() -> receive stop -> ok; _ -> sink() end.

steps(0, St) -> St;
steps(_, #st{a = #e{dead = true}, b = #e{dead = true}} = St) -> St;
steps(N, St) -> steps(N - 1, settle(step(St))).

end_of(a, St) -> St#st.a;
end_of(b, St) -> St#st.b.
put_end(a, E, St) -> St#st{a = E};
put_end(b, E, St) -> St#st{b = E}.
other(a) -> b;
other(b) -> a.

any(St) -> pick(St#st.actors).

step(St) ->
    X = pick([a, b]),
    case rnd(100) of
        N when N =< 38 -> send(X, St);
        N when N =< 60 -> recv(X, St);
        N when N =< 70 -> mode(X, St);
        N when N =< 78 -> options(X, St);
        N when N =< 82 -> info(X, St);
        N when N =< 88 -> watch(St);
        N when N =< 91 -> seen(X, St);
        N when N =< 93 -> owner(X, St);
        N when N =< 94 -> shut(X, St);
        N when N =< 95 -> close(X, St);
        N when N =< 96 -> bad(X, St);
        N when N =< 98 -> congest(X, St);
        _ -> file(X, St)
    end.

%% The ways to send: one operation, the steps, and other clients of the driver's protocol.
send_by(S, D) ->
    case rnd(8) of
        N when N =< 3 -> {prim_send, fun() -> prim_inet:send(S, D) end};
        N when N =< 5 -> {tcp_send, fun() -> gen_tcp:send(S, D) end};
        6 -> {nosuspend, fun() -> prim_inet:send(S, D, [nosuspend]) end};
        7 -> {command, fun() -> command(S, D) end};
        8 -> {twice, fun() -> {prim_inet:send(S, D), prim_inet:send(S, [])} end}
    end.

%% Without a monitor, so that the timer of the receive is all that ends it when a port that ends
%% drops the command on its way.
command(S, D) ->
    Ref = make_ref(),
    B = term_to_binary(Ref, [local]),
    true = erlang:port_command(S, [<<(byte_size(B)):16, B/binary>>, D]),
    receive {inet_reply, S, R, Ref} -> R
    after long() ->
        case erlang:port_info(S) of undefined -> {error, closed}; _ -> {broken, no_reply} end
    end.

send(X, St) ->
    E = end_of(X, St),
    F = end_of(other(X), St),
    if
        E#e.dead; F#e.dead; E#e.sndshut -> late_send(X, St);
        true ->
            D = payload(St#st.packet),
            {Way, Fun} = send_by(E#e.sock, D),
            Noise = chance(10),
            Who = any(St),
            R = on(Who, fun() ->
                [self() ! {inet_reply, E#e.sock, {error, fake}, make_ref()} || Noise],
                [erlang:garbage_collect() || Noise],
                Res = Fun(),
                [receive {inet_reply, _, {error, fake}, _} -> ok after 0 -> self() ! fake_lost end
                 || Noise],
                Res
            end),
            log({send, X, Way, iolist_size(D), R}),
            Ws = case Way of
                     twice -> [wire(St#st.packet, D), wire(St#st.packet, [])];
                     _ -> [wire(St#st.packet, D)]
                 end,
            check(R =:= case Way of twice -> {ok, ok}; _ -> ok end, {send, Way, R}),
            W = iolist_to_binary(Ws),
            put_end(other(X), F#e{wire = <<(F#e.wire)/binary, W/binary>>}, St)
    end.

%% A send on an end that is closed, shut down or without a peer.
late_send(X, St) ->
    E = end_of(X, St),
    F = end_of(other(X), St),
    R = on(any(St), fun() -> until_error(E#e.sock, 200) end),
    log({late_send, X}),
    %% Which of them depends on whether the driver or the caller saw the end first.
    check(lists:member(R, [{error, E1} || E1 <- [closed, einval, epipe, enotconn, econnreset]]), {late_send, R}),
    %% A failed send ends the end, whatever it did not give out yet.
    case F#e.dead orelse E#e.sndshut of
        true when not E#e.dead -> ended(X, St);
        _ -> St
    end.

until_error(S, N) ->
    case prim_inet:send(S, <<"late">>) of
        ok when N > 0 -> receive after 5 -> until_error(S, N - 1) end;
        R -> R
    end.

%% The end `X` is no longer used: close it, and drop its messages.
ended(X, St) ->
    E = end_of(X, St),
    F = end_of(other(X), St),
    R = on(any(St), fun() -> gen_tcp:close(E#e.sock) end),
    check(R =:= ok, {close, R}),
    Lost = E#e.wire =/= <<>> orelse E#e.eof,
    drop(E),
    put_end(other(X), F#e{eof = true, wire = if Lost -> any_of(F#e.wire); true -> F#e.wire end},
            put_end(X, E#e{dead = true, wire = <<>>}, St)).

%% After a close with unread data the peer sees a reset, and may lose what was under way.
any_of(<<>>) -> <<>>;
any_of({any, W}) -> {any, W};
any_of(W) -> {any, W}.

drop(#e{sock = S, owner = O}) -> on(O, fun() -> drop_messages(S) end).

drop_messages(S) ->
    receive
        M when is_tuple(M), tuple_size(M) >= 2, element(2, M) =:= S, element(1, M) =/= do ->
            drop_messages(S)
    after 0 -> ok
    end.

recv(X, St) ->
    E = end_of(X, St),
    case E of
        #e{dead = true} ->
            R = on(any(St), fun() -> gen_tcp:recv(E#e.sock, 0, 50) end),
            check(element(1, R) =:= error, {recv_dead, R}),
            St;
        #e{mode = M} when M =/= false ->
            R = on(any(St), fun() -> gen_tcp:recv(E#e.sock, 0, 50) end),
            log({recv_active, X, R}),
            St;
        #e{wire = {any, _}} -> recv_reset(X, E, St);
        _ -> recv(X, E, St#st.packet, St)
    end.

%% All that a reset left: a prefix of what was sent, then an error.
recv_reset(X, #e{wire = {any, W}, sock = S}, St) ->
    check(is_binary(W), wire),
    {Got, R} = on(any(St), fun() -> read_all(S, []) end),
    case St#st.packet of
        raw ->
            N = byte_size(Got),
            check(N =< byte_size(W) andalso binary:part(W, 0, N) =:= Got, {reset, N, byte_size(W)});
        _ -> ok
    end,
    check(element(1, R) =:= error, {reset, R}),
    ended(X, St).

read_all(S, Acc) ->
    case gen_tcp:recv(S, 0, 2000) of
        {ok, D} when is_binary(D) -> read_all(S, [Acc, D]);
        {ok, _} -> read_all(S, Acc);
        E -> {iolist_to_binary(Acc), E}
    end.

recv(X, #e{sock = S, wire = W, eof = Eof} = E, raw, St) ->
    Size = byte_size(W),
    case rnd(4) of
        1 when not Eof -> %% more than there is
            N = Size + rnd(100),
            T = pick([0, 1, 10]),
            R = on(any(St), fun() -> gen_tcp:recv(S, N, T) end),
            log({recv, X, more, T, R}),
            check(R =:= {error, timeout}, {recv_more, R}),
            put_end(X, E#e{asked = T =:= 0}, St);
        2 when Size > 0, not E#e.asked -> %% whatever is there
            R = on(any(St), fun() -> gen_tcp:recv(S, 0, long()) end),
            case R of
                {ok, D} ->
                    N = byte_size(D),
                    check(N > 0 andalso N =< Size andalso binary:part(W, 0, N) =:= D, {recv_any, N, Size}),
                    %% The rest at once: the next steps must not depend on how the bytes came.
                    More = N < Size andalso on(any(St), fun() -> gen_tcp:recv(S, Size - N, long()) end),
                    check(N >= Size orelse More =:= {ok, binary:part(W, N, Size - N)}, {recv_rest, N, Size}),
                    put_end(X, E#e{wire = <<>>, asked = false}, St);
                _ -> check(false, {recv_any, R}), ended(X, St)
            end;
        3 when Size > 1 -> %% two receives, one waits behind the other
            N = rnd(Size - 1),
            {R1, R2} = on(any(St), fun() ->
                {gen_tcp:recv(S, N, long()), gen_tcp:recv(S, Size - N, long())}
            end),
            check({R1, R2} =:= {{ok, binary:part(W, 0, N)}, {ok, binary:part(W, N, Size - N)}},
                  {recv_two, N, Size}),
            log({recv, X, two, N}),
            put_end(X, E#e{wire = <<>>, asked = false}, St);
        _ when Size > 0 ->
            N = pick([Size, rnd(Size), 1]),
            R = on(any(St), fun() -> gen_tcp:recv(S, N, long()) end),
            check(R =:= {ok, binary:part(W, 0, N)}, {recv_exact, N, Size, short(R)}),
            log({recv, X, N}),
            put_end(X, E#e{wire = binary:part(W, N, Size - N), asked = false}, St);
        _ when Eof ->
            R = on(any(St), fun() -> gen_tcp:recv(S, 0, long()) end),
            log({recv_end, X, R}),
            check(lists:member(R, [{error, closed}, {error, econnreset}]), {recv_end, R}),
            ended(X, St);
        _ -> %% data that comes while the receive waits
            Ref = start(any(St), fun() -> gen_tcp:recv(S, 5, long()) end),
            Peer = end_of(other(X), St),
            case Peer#e.dead orelse Peer#e.sndshut of
                true -> wait(Ref, long() * 2), ended(X, St);
                false ->
                    [ok = prim_inet:send(Peer#e.sock, D) || D <- [<<"ab">>, [], ["c", <<"de">>]]],
                    R = wait(Ref, long() * 2),
                    check(R =:= {ok, <<"abcde">>}, {recv_wait, R}),
                    St
            end
    end;
recv(X, #e{sock = S, eof = Eof} = E, P, St) ->
    case decode(P, E) of
        {ok, D, Rest} ->
            R = on(any(St), fun() -> gen_tcp:recv(S, 0, long()) end),
            check(portless(R) =:= {ok, D} orelse P =:= line andalso part_of(R, D), {packet, P, short(R), short(D)}),
            log({recv, X, short(D)}),
            Rest1 = case R of
                {ok, D1} when P =:= line -> after_part(D1, E#e.wire);
                _ -> Rest
            end,
            put_end(X, E#e{wire = Rest1, head = head_after(D, E#e.head)}, St);
        more when Eof ->
            R = on(any(St), fun() -> gen_tcp:recv(S, 0, long()) end),
            log({recv_end, X, R}),
            check(lists:member(R, [{error, closed}, {error, econnreset}]), {recv_end, R}),
            ended(X, St);
        more ->
            T = pick([0, 1, 10]),
            R = on(any(St), fun() -> gen_tcp:recv(S, 0, T) end),
            [log({recv, X, more, T, R}) || P =/= line],
            case R of
                {ok, D} when P =:= line -> %% as many bytes as the buffer has
                    check(prefix(D, E#e.wire), {line_part, short(D)}),
                    put_end(X, E#e{wire = after_part(D, E#e.wire)}, St);
                _ -> check(R =:= {error, timeout}, {packet_more, P, R}), St
            end;
        error ->
            R = on(any(St), fun() -> gen_tcp:recv(S, 0, long()) end),
            log({recv_bad, X, R}),
            check(element(1, R) =:= error, {bad_packet, R}),
            ended(X, St)
    end.

portless({ok, {ssl_tls, _, C, V, D}}) -> {ok, {ssl_tls, [], C, V, D}};
portless(R) -> R.

short(B) when is_binary(B), byte_size(B) > 40 -> {byte_size(B), erlang:md5(B)};
short({ok, D}) -> {ok, short(D)};
short(X) -> X.

%% Another way to receive.
mode(X, St) ->
    E = end_of(X, St),
    M = pick([true, once, once, 1, 2, 5, false, false]),
    case E of
        #e{dead = true} ->
            R = on(any(St), fun() -> inet:setopts(E#e.sock, [{active, M}]) end),
            check(element(1, R) =:= error, {mode_dead, R}),
            St;
        #e{wire = {any, _}} -> recv_reset(X, E, St);
        #e{asked = true} when M =/= false -> St; %% what comes now depends on the moment
        _ ->
            R = on(any(St), fun() -> inet:setopts(E#e.sock, [{active, M}]) end),
            log({mode, X, M}),
            Count = case {E#e.mode, M} of
                        {Old, New} when is_integer(Old), is_integer(New) -> Old + New;
                        {_, New} -> New
                    end,
            case R of
                {error, einval} when E#e.eof, E#e.mode =/= false -> ended(X, St); %% closed by its peer
                _ -> check(R =:= ok, {mode, M, R}),
                     put_end(X, E#e{mode = Count}, St)
            end
    end.

%% The messages an active end has to give before the next operation.
settle(St) -> settle(b, settle(a, St)).

settle(X, St) ->
    case end_of(X, St) of
        #e{dead = true} -> St;
        #e{mode = false} -> St;
        #e{wire = {any, _}} = E ->
            on(any(St), fun() -> inet:setopts(E#e.sock, [{active, false}]) end),
            ended(X, St);
        #e{wire = <<>>, eof = false} -> St;
        #e{sock = S} = E ->
            Expected = case {St#st.packet, E#e.wire} of
                {_, <<>>} -> closed;
                {raw, _} -> raw;
                {P, _} -> case decode(P, E) of
                              more when E#e.eof -> closed;
                              more -> nothing;
                              Dec -> Dec
                          end
            end,
            settle(X, S, E, Expected, St)
    end.

settle(_, _, _, nothing, St) -> St;
settle(X, S, E, Expected, St) ->
    P = St#st.packet,
    M = on(E#e.owner, fun() ->
        receive
            {T, S, _} = Msg when T =:= tcp; T =:= http; T =:= tcp_error -> Msg;
            {tcp_closed, S} = Msg -> Msg;
            {ssl_tls, S, _, _, _} = Msg -> Msg
        after long() -> none
        end
    end),
    case {Expected, M} of
        {closed, {tcp_closed, S}} ->
            ended(X, St);
        {closed, {tcp_error, S, econnreset}} -> ended(X, St);
        {raw, {tcp, S, D}} ->
            W = E#e.wire,
            N = byte_size(D),
            check(N > 0 andalso N =< byte_size(W) andalso binary:part(W, 0, N) =:= D,
                  {active_raw, N, byte_size(W)}),
            E1 = E#e{wire = binary:part(W, min(N, byte_size(W)), max(0, byte_size(W) - N))},
            case E of
                #e{mode = true} -> settle(X, given(X, S, E1, St));
                #e{eof = true} -> settle(X, given(X, S, E1, St));
                _ -> settle(X, raw_rest(X, S, E1, St))
            end;
        {{ok, D, _}, {tcp, S, D1}} when P =:= line, D1 =/= D, D1 =/= <<>> ->
            check(prefix(D1, D), {active_line, short(D1), short(D)}), %% longer than the buffer
            settle(X, given(X, S, E#e{wire = after_part(D1, E#e.wire)}, St));
        {{ok, D, Rest}, {T, S, D}} when T =:= tcp, P =/= http; T =:= http, P =:= http ->
            log({active, X, short(D)}),
            settle(X, given(X, S, E#e{wire = Rest, head = head_after(D, E#e.head)}, St));
        {{ok, {ssl_tls, _, C, V, D}, Rest}, {ssl_tls, S, C, V, D}} ->
            settle(X, given(X, S, E#e{wire = Rest}, St));
        {error, {tcp_error, S, _}} -> log({active_error, X}), ended(X, St);
        _ ->
            check(false, {active, P, E#e.mode, short(Expected), short(M)}),
            ended(X, St)
    end.

%% How many messages raw bytes come in depends on the moment, and with it what a count leaves
%% over: the rest is taken at once and the socket is passive.
raw_rest(X, S, E, St) ->
    Left = byte_size(E#e.wire),
    Rest = on(E#e.owner, fun() ->
        ok = inet:setopts(S, [{active, false}]),
        Came = raw_came(S, <<>>),
        case Left - byte_size(Came) of
            More when More > 0 ->
                case gen_tcp:recv(S, More, long()) of {ok, D} -> <<Came/binary, D/binary>>; R -> R end;
            _ -> Came
        end
    end),
    check(Rest =:= E#e.wire, {raw_rest, Left, short(Rest)}),
    put_end(X, E#e{wire = <<>>, mode = false}, St).

raw_came(S, Acc) ->
    receive
        {tcp, S, D} -> raw_came(S, <<Acc/binary, D/binary>>);
        {tcp_passive, S} -> raw_came(S, Acc)
    after 0 -> Acc
    end.

%% One message was given out: `once` and a count run down.
given(X, S, #e{mode = M} = E, St) ->
    Mode = case M of
               true -> true;
               once -> false;
               1 ->
                   R = on(E#e.owner, fun() ->
                       receive {tcp_passive, S} = Msg -> Msg after long() -> none end end),
                   check(R =:= {tcp_passive, S}, {passive, R}),
                   false;
               N -> N - 1
           end,
    put_end(X, E#e{mode = Mode}, St).

options(X, St) ->
    #e{sock = S, dead = Dead} = E = end_of(X, St),
    case rnd(6) of
        1 when not Dead ->
            O = pick([{nodelay, chance(50)}, {delay_send, chance(50)}, {send_timeout, pick([infinity, 1000])},
                      {high_watermark, pick([1, 100, 8192, 100000])}, {low_watermark, pick([0, 1, 4096])},
                      {keepalive, chance(50)}, {high_msgq_watermark, pick([1, 8192])},
                      {low_msgq_watermark, 1}, {linger, {false, 0}}, {packet_size, 0},
                      {show_econnreset, false}, {recbuf, 20000}, {buffer, pick([1500, 3000, 65000])}]),
            Skip = St#st.family =:= local andalso element(1, O) =:= nodelay,
            R = on(any(St), fun() -> inet:setopts(S, [O]) end),
            log({setopts, X, O, R}),
            check(R =:= ok orelse Skip, {setopts, O, R}),
            St;
        2 ->
            Names = [active, packet, mode, header, exit_on_close, delay_send, send_timeout,
                     send_timeout_close, high_watermark, low_watermark, show_econnreset, linger,
                     packet_size, high_msgq_watermark, low_msgq_watermark, deliver],
            R = on(any(St), fun() -> inet:getopts(S, lists:sublist(Names, rnd(16))) end),
            [log({getopts, X, R}) || not Dead],
            St;
        3 when not Dead ->
            R = on(any(St), fun() -> inet:setopts(S, [pick([{active, foo}, {packet, 3}, foo, {foo, 1}])]) end),
            log({bad_option, X, R}),
            St;
        4 when St#st.packet =:= raw, not Dead, is_binary(E#e.wire) ->
            D = bytes(rnd(30)),
            R = on(any(St), fun() -> gen_tcp:unrecv(S, D) end),
            log({unrecv, X, R}),
            put_end(X, E#e{wire = <<D/binary, (E#e.wire)/binary>>}, St);
        5 when not Dead, is_binary(E#e.wire), St#st.packet =:= raw -> %% lists and back
            R = on(any(St), fun() ->
                ok = inet:setopts(S, [{mode, list}, {active, false}]), inet:setopts(S, [{mode, binary}]) end),
            check(R =:= ok, {list, R}),
            put_end(X, E#e{mode = false}, St);
        _ ->
            R = on(any(St), fun() ->
                [inet:F(S) || F <- [sockname, peername, getfd]] end),
            log({names, X, [element(1, Y) || Y <- R]}),
            St
    end.

info(X, St) ->
    #e{sock = S, dead = Dead} = end_of(X, St),
    R = on(any(St), fun() ->
        [{output, O1} | _] = case erlang:port_info(S) of
                                 undefined -> [{output, 0}];
                                 _ -> [erlang:port_info(S, output)]
                             end,
        {is_integer(O1), erlang:port_info(S, connected), erlang:port_info(S, name),
         erlang:port_info(S, queue_size), erlang:port_info(S, monitored_by), erlang:port_info(S, monitors),
         case inet:getstat(S, [send_cnt, send_oct, send_max, send_avg, send_pend]) of
             {ok, L} -> L;
             Error -> Error
         end, inet:info(S) =/= foo}
    end),
    [log({info, X, R}) || not Dead],
    St.

%% ---- observers ----------------------------------------------------------------------------

%% Switch one on or off. No result may depend on them.
watch(#st{watch = On} = St) ->
    case On =/= [] andalso chance(60) of
        true ->
            W = pick(On),
            unwatch(W, St),
            St#st{watch = lists:delete(W, On)};
        false ->
            E = end_of(pick([a, b]), St),
            A = any(St),
            W = pick([{trace, A, [pick([send, 'receive', procs, running, call, garbage_collection])]},
                      {trace, A, [send, 'receive', call, procs, running, ports]},
                      {trace, E#e.sock, [pick([send, 'receive', ports, running_ports])]},
                      {trace, E#e.sock, [send, 'receive', ports, running_ports, timestamp]},
                      {profile, [runnable_ports]}, {profile, [runnable_ports, runnable_procs, exclusive]},
                      {profile, [runnable_procs, scheduler]},
                      {count, {lists, seq, 2}}, {count, {erlang, monitor, 2}}, {count, {prim_inet, send, 4}},
                      {save_calls, A}, {seq, A}, {queue, A}, {queue, A}, {limit, 1}, {limit, 3}, {limit, 1000},
                      {mailbox, A}, {monitor, A, E#e.sock}, {link, A, E#e.sock}]),
            case lists:member(W, On) orelse not free(W, On) of
                true -> St;
                false -> watch_on(W, St), St#st{watch = [W | On]}
            end
    end.

free({trace, X, _}, On) -> not lists:any(fun({trace, Y, _}) -> X =:= Y; (_) -> false end, On);
free({profile, _}, On) -> not lists:keymember(profile, 1, On);
free({limit, _}, On) -> not lists:keymember(limit, 1, On);
free(_, _) -> true.

watch_on({trace, X, Flags}, St) -> catch erlang:trace(X, true, [{tracer, St#st.sink} | Flags]);
watch_on({profile, Flags}, St) -> erlang:system_profile(St#st.sink, Flags);
watch_on({count, MFA}, _) -> erlang:trace_pattern(MFA, true, [call_count]);
watch_on({save_calls, A}, _) -> on(A, fun() -> process_flag(save_calls, 10) end);
watch_on({seq, A}, _) -> on(A, fun() -> seq_trace:set_token(label, 5) end);
watch_on({queue, A}, _) -> on(A, fun() -> process_flag(message_queue_data, off_heap) end);
watch_on({limit, N}, St) -> erlang:system_monitor(St#st.sink, [{long_message_queue, {0, N}}, busy_port]);
watch_on({mailbox, A}, _) -> on(A, fun() -> [self() ! {waiting, I} || I <- [1, 2, 3]] end);
watch_on({monitor, A, S}, _) -> on(A, fun() -> put({mon, S}, monitor(port, S)) end);
watch_on({link, A, S}, _) -> on(A, fun() -> catch link(S) end).

unwatch({trace, X, _}, _) -> catch erlang:trace(X, false, [all]);
unwatch({profile, _}, _) -> erlang:system_profile(undefined, []);
unwatch({count, MFA}, _) -> erlang:trace_pattern(MFA, false, [call_count]);
unwatch({save_calls, A}, _) -> on(A, fun() -> process_flag(save_calls, 0) end);
unwatch({seq, A}, _) -> on(A, fun() -> seq_trace:set_token([]) end);
unwatch({queue, A}, _) -> on(A, fun() -> process_flag(message_queue_data, on_heap) end);
unwatch({limit, _}, _) -> erlang:system_monitor(undefined);
unwatch({mailbox, A}, _) ->
    R = on(A, fun() -> [receive {waiting, I} -> I after 0 -> lost end || I <- [1, 2, 3]] end),
    check(R =:= [1, 2, 3], {mailbox, R});
unwatch({monitor, A, S}, _) ->
    %% The monitor is there or has reported, never both, never twice.
    R = on(A, fun() ->
        Ref = erase({mon, S}),
        Down = receive {'DOWN', Ref, port, S, _} -> 1 after 0 -> 0 end,
        Was = demonitor(Ref, [info]),
        Late = receive {'DOWN', Ref, port, S, _} -> 1 after 0 -> 0 end,
        {Down, Was, Late}
    end),
    check(lists:member(R, [{0, true, 0}, {1, false, 0}, {0, false, 1}]), {monitor, R});
unwatch({link, A, S}, St) ->
    case lists:any(fun(E) -> E#e.sock =:= S andalso E#e.owner =:= A end, [St#st.a, St#st.b]) of
        true -> ok;
        false -> on(A, fun() -> unlink(S), receive {'EXIT', S, _} -> ok after 0 -> ok end end)
    end.

%% What one observer sees of a few sends. Nothing else runs in the node, so it is the same on every
%% runtime.
seen(X, #st{watch = []} = St) ->
    E = end_of(X, St),
    F = end_of(other(X), St),
    case E#e.dead orelse F#e.dead orelse E#e.sndshut orelse St#st.packet =:= line of
        true -> St;
        false ->
            How = pick([counts, times, calls, messages, port, saved, limit]),
            A = any(St),
            Ds = [payload(St#st.packet) || _ <- lists:seq(1, rnd(3))],
            Send = fun() -> [prim_inet:send(E#e.sock, D) || D <- Ds] end,
            R = seen(How, A, E#e.sock, Send),
            log({seen, X, How, [iolist_size(D) || D <- Ds], R}),
            W = iolist_to_binary([wire(St#st.packet, D) || D <- Ds]),
            put_end(other(X), F#e{wire = <<(F#e.wire)/binary, W/binary>>}, St)
    end;
seen(_, St) -> St.

seen(How, A, _, Send) when How =:= counts; How =:= times ->
    Item = case How of counts -> call_count; times -> call_time end,
    MFAs = [{prim_inet, send, 4}, {erlang, port_command, 3}, {erlang, monitor, 2}, {erlang, demonitor, 2}],
    [erlang:trace_pattern(M, true, [Item]) || M <- MFAs],
    [erlang:trace(A, true, [call]) || How =:= times],
    R = on(A, Send),
    [erlang:trace(A, false, [call]) || How =:= times],
    Seen = [case erlang:trace_info(M, Item) of
                {_, N} when is_integer(N) -> N;
                {_, L} when is_list(L) -> lists:sum([N || {_, N, _, _} <- L]);
                {_, Else} -> Else
            end || M <- MFAs],
    [erlang:trace_pattern(M, false, [Item]) || M <- MFAs],
    {R, Seen};
seen(calls, A, _, Send) ->
    MFA = {prim_inet, send, '_'},
    erlang:trace_pattern(MFA, [{'_', [], [{return_trace}]}], [local]),
    R = traced(A, [call], Send, A),
    erlang:trace_pattern(MFA, false, [local]),
    R;
seen(messages, A, _, Send) -> traced(A, [send, 'receive'], Send, A);
seen(port, A, S, Send) -> traced(S, [send, 'receive'], Send, A);
seen(saved, A, _, Send) ->
    on(A, fun() ->
        process_flag(save_calls, 20),
        R = Send(),
        {_, L} = process_info(self(), last_calls),
        process_flag(save_calls, 0),
        %% Whether the caller waits for the answer depends on the moment.
        {R, [C || C <- L, is_tuple(C), element(1, C) =/= port_fuzz,
                  C =/= {erlang, bif_handle_signals_return, 2}]}
    end);
seen(limit, A, _, Send) ->
    erlang:system_monitor(self(), [{long_message_queue, {0, 1}}]),
    R = on(A, Send),
    erlang:system_monitor(undefined),
    %% How often the limit is reported depends on when the messages are fetched.
    got_all(),
    R.

traced(What, Flags, Send, A) ->
    erlang:trace(What, true, [{tracer, self()} | Flags]),
    R = on(A, Send),
    catch erlang:trace(What, false, [all]),
    Ref = erlang:trace_delivered(all),
    receive {trace_delivered, all, Ref} -> ok end,
    {R, [{element(3, T), shape_of(element(4, T))} || T <- got_all(), element(1, T) =:= trace,
         tuple_size(T) >= 4, element(3, T) =/= link]}.

got_all() -> receive M when element(1, M) =/= 'EXIT' -> [M | got_all()] after 0 -> [] end.

%% The kind of a message or call: the harness's own have a reference or `do` first.
shape_of({inet_reply, _, R, _}) -> {inet_reply, R};
shape_of({inet_reply, _, R}) -> {inet_reply, R};
shape_of({prim_inet, F, As}) when is_list(As) -> {F, length(As)};
shape_of({prim_inet, F, N}) -> {F, N};
shape_of({_, {command, D}}) -> {command, iolist_size(D)};
shape_of(T) when is_tuple(T), is_atom(element(1, T)) -> element(1, T);
shape_of(_) -> other.

%% ---- rarer operations ---------------------------------------------------------------------

owner(X, St) ->
    #e{sock = S, owner = O, dead = Dead} = E = end_of(X, St),
    New = any(St),
    case Dead of
        true -> St;
        false when E#e.mode =:= false ->
            Wrong = [on(New, fun() -> gen_tcp:controlling_process(S, New) end) || New =/= O],
            R = on(O, fun() -> gen_tcp:controlling_process(S, New) end),
            log({owner, X, Wrong, R}),
            check(R =:= ok, {owner, R}),
            put_end(X, E#e{owner = New}, St);
        false -> St
    end.

shut(X, St) ->
    #e{sock = S, dead = Dead, sndshut = Was} = E = end_of(X, St),
    F = end_of(other(X), St),
    How = pick([write, write, read_write]),
    if
        Dead; Was; F#e.dead; How =:= read_write andalso E#e.mode =/= false -> St;
        How =:= read_write, E#e.wire =/= <<>> -> St;
        true ->
            R = on(any(St), fun() -> gen_tcp:shutdown(S, How) end),
            log({shutdown, X, How, R}),
            check(R =:= ok, {shutdown, R}),
            %% What the peer sends to an end that no longer reads is answered with a reset.
            F1 = F#e{eof = true, sndshut = F#e.sndshut orelse How =:= read_write},
            E1 = E#e{sndshut = true, eof = E#e.eof orelse How =:= read_write},
            put_end(other(X), F1, put_end(X, E1, St))
    end.

close(X, St) ->
    #e{sock = S, dead = Dead, wire = W} = E = end_of(X, St),
    F = end_of(other(X), St),
    case Dead of
        true -> St;
        false ->
            How = pick([close, close, port_close, abort, exit, bang, owner]),
            R = case How of
                close -> on(any(St), fun() -> gen_tcp:close(S) end);
                port_close -> on(any(St), fun() -> port_close(S) end);
                abort -> on(any(St), fun() -> inet:setopts(S, [{linger, {true, 0}}]), gen_tcp:close(S) end);
                exit -> on(any(St), fun() -> exit(S, die), gen_tcp:close(S) end);
                bang -> on(E#e.owner, fun() -> S ! {self(), close}, receive {S, closed} -> ok
                                                                    after long() -> {broken, not_closed} end end);
                owner -> on(E#e.owner, fun() -> gen_tcp:close(S) end)
            end,
            log({close, X, How, R}),
            check(R =:= ok orelse R =:= true, {close, How, R}),
            Info = on(any(St), fun() -> {erlang:port_info(S), prim_inet:send(S, <<"x">>)} end),
            check(element(1, Info) =:= undefined andalso element(1, element(2, Info)) =:= error,
                  {after_close, Info}),
            drop(E),
            Lost = W =/= <<>> orelse How =:= abort,
            put_end(other(X), F#e{eof = true, wire = if Lost -> any_of(F#e.wire); true -> F#e.wire end},
                    put_end(X, E#e{dead = true, wire = <<>>}, St))
    end.

%% Data that is no iodata ends the port; the bytes before it stay.
bad(X, St) ->
    #e{sock = S, dead = Dead} = E = end_of(X, St),
    D = bad_iodata(),
    case Dead of
        true -> St;
        false ->
            R = on(any(St), fun() ->
                [try prim_inet:send(S, D) catch C:Reason -> {C, Reason} end, erlang:port_info(S, id) =:= undefined]
            end),
            log({bad, X, D, R}),
            F = end_of(other(X), St),
            case lists:last(R) of
                true ->
                    drop(E),
                    Lost = E#e.wire =/= <<>>,
                    put_end(other(X), F#e{eof = true, wire = if Lost -> any_of(F#e.wire); true -> F#e.wire end},
                            put_end(X, E#e{dead = true, wire = <<>>}, St));
                false -> St
            end
    end.

%% Everything under way is read and compared, then both ends are closed.
finish(St) ->
    [unwatch(W, St) || W <- St#st.watch],
    St1 = lists:foldl(fun(X, S) -> drain(X, S, 200) end, St#st{watch = []}, [a, b]),
    [case end_of(X, St1) of
         #e{dead = false, sock = S} -> R = on(any(St1), fun() -> gen_tcp:close(S) end), check(R =:= ok, {last_close, R});
         _ -> ok
     end || X <- [a, b]],
    Left = [on(A, fun() -> {_, M} = process_info(self(), messages), [Y || Y <- M, not is_exit(Y)] end)
            || A <- St1#st.actors],
    log({left, [lists:sort(norm(L)) || L <- Left]}),
    [begin unlink(A), A ! stop end || A <- St1#st.actors],
    St1#st.sink ! stop,
    done.

%% The last two closes race: one end may see the other's.
is_exit({'EXIT', _, _}) -> true;
is_exit({tcp_closed, _}) -> true;
is_exit({tcp_error, _, econnreset}) -> true;
is_exit(_) -> false.

drain(_, St, 0) -> check(false, drain), St;
drain(X, St, N) ->
    case end_of(X, St) of
        #e{dead = true} -> St;
        #e{wire = <<>>} -> St;
        #e{mode = M, sock = S} = E when M =/= false ->
            on(any(St), fun() -> inet:setopts(S, [{active, false}]) end),
            drain(X, put_end(X, E#e{mode = false}, St), N);
        #e{wire = {any, _}} = E -> recv_reset(X, E, St);
        #e{wire = W, sock = S} when St#st.packet =:= raw ->
            R = on(any(St), fun() -> gen_tcp:recv(S, byte_size(W), long()) end),
            check(R =:= {ok, W}, {drain, byte_size(W), short(R)}),
            ended(X, St);
        E ->
            case decode(St#st.packet, E) of
                {ok, _, _} -> drain(X, recv(X, E, St#st.packet, St), N - 1);
                _ -> recv(X, E, St#st.packet, St)
            end
    end.

%% ---- more than the kernel takes -----------------------------------------------------------

%% A pair of its own: data far beyond the buffers, senders that wait, and what ends the wait.
congest(_, St) ->
    P = pick([raw, 4]),
    High = pick([1, 1000, 8192, 200000]),
    Timeout = pick([infinity, infinity, 0, 40]),
    TClose = Timeout =/= infinity andalso chance(30),
    {C, S} = pair([{sndbuf, 8192}, {recbuf, 8192}, {packet, P}, {high_watermark, High},
                   {low_watermark, pick([0, High div 2])}, {send_timeout, Timeout},
                   {send_timeout_close, TClose}] ++ [{delay_send, true} || chance(10)]),
    End = pick([drain, drain, drain, slow, slow_active, peer_close, own_close, abort, kill_sender,
                shutdown, bad]),
    log({congest, P, High, Timeout, TClose, End}),
    Big = bytes(1000),
    First = binary:copy(Big, 400 + rnd(300)),
    [A1, A2, A3] = [actor() || _ <- [1, 2, 3]],
    R0 = on(A1, fun() -> prim_inet:send(C, First) end),
    check(R0 =:= ok, {first, R0}),
    Second = iodata(),
    Third = [bytes(200), "third"],
    W2 = start(A2, fun() -> prim_inet:send(C, Second) end),
    timer:sleep(5),
    Info = {element(1, erlang:port_info(C, queue_size)), prim_inet:send(C, <<"no">>, [nosuspend])},
    W3 = start(A3, fun() -> gen_tcp:send(C, Third) end),
    timer:sleep(5),
    Stat = inet:getstat(C, [send_pend]),
    check(element(1, Stat) =:= ok orelse TClose, {getstat, Stat}),
    All = [First, Second, Third],
    Answers = fun() -> [wait(W, long() * 2) || W <- [W2, W3]] end,
    Read = fun(How) ->
        Body = case P of raw -> fun(D) -> D end; 4 -> fun(D) -> <<(byte_size(D)):32, D/binary>> end end,
        iolist_to_binary([Body(D) || D <- read_until(S, How, [])])
    end,
    R = case End of
        _ when End =:= drain; End =:= slow; End =:= slow_active; End =:= kill_sender; End =:= shutdown ->
            [begin unlink(A2), exit(A2, kill) end || End =:= kill_sender],
            Shut = [gen_tcp:shutdown(C, write) || End =:= shutdown],
            Got = start_reader(S, Read, End),
            As = case End of
                     kill_sender -> [killed, wait(W3, long() * 2)];
                     _ -> Answers()
                 end,
            Close = gen_tcp:close(C),
            Bytes = receive {Got, B} -> B after long() * 5 -> {broken, no_bytes} end,
            %% A send that comes while a shutdown waits for the queue ends the socket and drops the
            %% queue.
            legal(Bytes, P, All, As, TClose orelse End =:= shutdown andalso As =/= [ok, ok]),
            {Shut, Close, [answer(A) || A <- As]};
        peer_close -> gen_tcp:close(S), {[answer(A) || A <- Answers()], late(C)};
        own_close ->
            inet:setopts(C, [{linger, {true, 0}}]),
            {gen_tcp:close(C), [answer(A) || A <- Answers()], late(C)};
        abort ->
            inet:setopts(S, [{linger, {true, 0}}]), gen_tcp:close(S),
            {[answer(A) || A <- Answers()], late(C)};
        bad ->
            %% The port is busy: the data is checked before the caller is suspended.
            R1 = try prim_inet:send(C, bad_iodata(), [nosuspend]) catch Cl:Re -> {Cl, Re} end,
            gen_tcp:close(S),
            {element(1, R1), [answer(A) || A <- Answers()]}
    end,
    %% With an immediate or short timeout the answers depend on the moment.
    [log({congested, element(1, Info), R}) || Timeout =:= infinity, End =/= bad, End =/= shutdown],
    gen_tcp:close(C), gen_tcp:close(S),
    [begin unlink(A), exit(A, kill) end || A <- [A1, A2, A3]],
    flush(),
    St.

late(C) -> element(1, until_error(C, 400)).

%% `{error, _}` of any kind is legal once the socket is gone.
answer(ok) -> ok;
answer({error, _}) -> ended;
answer(killed) -> killed;
answer(X) -> {broken, X}.

start_reader(S, Read, How) ->
    Self = self(),
    Tag = make_ref(),
    Seed = rnd(1 bsl 40),
    P = spawn_link(fun() -> rand:seed(exsss, Seed), receive go -> ok end, Self ! {Tag, Read(How)} end),
    ok = gen_tcp:controlling_process(S, P),
    P ! go,
    Tag.

read_until(S, slow_active, Acc) ->
    ok = inet:setopts(S, [{active, pick([once, 1, 3])}]),
    receive
        {tcp, S, D} ->
            [timer:sleep(1) || chance(2)],
            read_active(S, [D | Acc]);
        {tcp_passive, S} -> read_until(S, slow_active, Acc);
        {tcp_closed, S} -> lists:reverse(Acc);
        {tcp_error, S, _} -> read_until(S, slow_active, Acc)
    after long() -> lists:reverse(Acc)
    end;
read_until(S, How, Acc) ->
    [timer:sleep(2) || How =:= slow, chance(5)],
    case gen_tcp:recv(S, 0, long() * 3) of
        {ok, D} -> read_until(S, How, [D | Acc]);
        {error, _} -> lists:reverse(Acc)
    end.

read_active(S, Acc) ->
    receive {tcp, S, D} -> read_active(S, [D | Acc]) after 0 -> read_until_again(S, Acc) end.

read_until_again(S, Acc) ->
    case inet:setopts(S, [{active, once}]) of
        ok -> receive
                  {tcp, S, D} -> read_active(S, [D | Acc]);
                  {tcp_passive, S} -> read_until_again(S, Acc);
                  {tcp_error, S, _} -> read_until_again(S, Acc);
                  {tcp_closed, S} -> lists:reverse(Acc)
              after long() -> lists:reverse(Acc)
              end;
        _ -> receive {tcp_closed, S} -> lists:reverse(Acc) after 100 -> lists:reverse(Acc) end
    end.

%% The bytes are the first send, then a part of the others in the order they were taken, whole.
%% A send that said ok is among them. `{error, timeout}` may have sent or not.
legal(Got, P, [First | Rest], As, TClose) ->
    W1 = wire(P, First),
    Ws = [wire(P, D) || D <- Rest] ++ [wire(P, <<"no">>)],
    [W2, W3, N] = Ws,
    Oks = [W || {W, ok} <- lists:zip([W2, W3], As)],
    Orders = [[W1 | O] || O <- arrangements([W2, W3, N])],
    Whole = [O || O <- Orders, iolist_to_binary(O) =:= Got, Oks -- O =:= []],
    Cut = TClose andalso lists:any(fun(O) -> prefix(Got, iolist_to_binary(O)) end, Orders),
    check(Whole =/= [] orelse Cut, {congested_bytes, size_of(Got), [byte_size(W) || W <- [W1 | Ws]], As}).

size_of(B) when is_binary(B) -> byte_size(B);
size_of(X) -> X.

%% A line longer than the buffer comes in parts.
part_of({ok, D}, Line) when is_binary(D), D =/= <<>> -> prefix(D, Line);
part_of(_, _) -> false.

after_part(D, Wire) -> binary:part(Wire, byte_size(D), byte_size(Wire) - byte_size(D)).

prefix(A, B) -> byte_size(A) =< byte_size(B) andalso binary:part(B, 0, byte_size(A)) =:= A.

arrangements(L) -> [[]] ++ [[X | A] || X <- L, A <- arrangements(L -- [X])].

flush() -> receive _ -> flush() after 0 -> ok end.

%% ---- sendfile -----------------------------------------------------------------------------

file(_, St) ->
    P = pick([raw, 4]),
    {C, S} = pair([{packet, raw} | [{sndbuf, 8192} || chance(50)] ++ [{recbuf, 8192} || chance(50)]]),
    Size = pick([0, 1, 5000, 700000]),
    Name = local_name(),
    Data = binary:copy(bytes(1000), 1 + Size div 1000),
    ok = file:write_file(Name, binary:part(Data, 0, Size)),
    {ok, F} = file:open(Name, [read, raw, binary]),
    Off = if Size > 10 -> rnd(10) - 1; true -> 0 end,
    Len = pick([0, 0, 100, Size, Size + 1000]),
    log({file, P, Size, Off, Len}),
    A = actor(),
    Before = iodata(),
    After = iodata(),
    Reader = start(A, fun() -> iolist_to_binary(read_until(S, pick([drain, slow]), [])) end),
    R1 = prim_inet:send(C, Before),
    R2 = file:sendfile(F, C, Off, Len, []),
    R3 = prim_inet:send(C, After),
    ok = gen_tcp:close(C),
    Got = wait(Reader, long() * 3),
    N = case Len of 0 -> Size - Off; _ -> min(Len, max(0, Size - Off)) end,
    Want = iolist_to_binary([Before, binary:part(Data, Off, max(0, N)), After]),
    log({file, R1, R2, R3}),
    check({R1, R2, R3} =:= {ok, {ok, max(0, N)}, ok}, {sendfile, R1, R2, R3}),
    check(Got =:= Want, {sendfile_bytes, size_of(Got), byte_size(Want)}),
    file:close(F),
    file:delete(Name),
    gen_tcp:close(S),
    unlink(A), A ! stop,
    St.

%% Others send while a file goes out: their data comes after it or before it, never inside.
file_busy() ->
    {C, S} = pair([{high_watermark, pick([1, 20, 100000000])}] ++ [{sndbuf, 8192} || chance(70)]),
    Name = local_name(),
    Size = 300000 + rnd(700000),
    ok = file:write_file(Name, binary:copy(<<1>>, Size)),
    [A, B, R] = [actor() || _ <- [1, 2, 3]],
    log({file_busy, Size}),
    Bytes = start(R, fun() -> iolist_to_binary(read_until(S, pick([drain, slow]), [])) end),
    ok = gen_tcp:controlling_process(C, A),
    File = start(A, fun() ->
        {ok, F} = file:open(Name, [read, raw, binary]),
        X = file:sendfile(F, C, 0, 0, []), file:close(F), X
    end),
    Sent = on(B, fun() ->
        [begin [erlang:yield() || chance(70)], prim_inet:send(C, <<2, I>>) end || I <- lists:seq(10, 109)]
    end),
    R1 = wait(File, long() * 2),
    ok = gen_tcp:close(C),
    Got = wait(Bytes, long() * 3),
    check({R1, lists:usort(Sent)} =:= {{ok, Size}, [ok]}, {file_busy, R1, lists:usort(Sent)}),
    check(marks(Got, 10) =:= {Size, 110}, {file_busy_bytes, marks(Got, 10)}),
    file:delete(Name), gen_tcp:close(S),
    [begin unlink(X), X ! stop end || X <- [A, B, R]],
    done.

%% `<<2, I>>` for each I, and one run of ones somewhere among them.
marks(B, I) -> marks(B, I, 0).
marks(<<2, I, B/binary>>, I, N) -> marks(B, I + 1, N);
marks(<<1, _/binary>> = B, I, 0) ->
    N = ones(B, 0),
    <<_:N/binary, Rest/binary>> = B,
    marks(Rest, I, N);
marks(<<>>, I, N) -> {N, I};
marks(B, I, N) -> {broken, N, I, byte_size(B)}.

ones(<<1, B/binary>>, N) -> ones(B, N + 1);
ones(_, N) -> N.

%% ---- reset --------------------------------------------------------------------------------

%% The owner of an active socket sends until the peer's reset ends it. When the driver has said
%% `closed` and the port is gone, the messages of its end came before that answer.
reset() ->
    Trap = chance(70),
    Show = chance(50),
    Watch = chance(70),
    Mode = pick([true, once, 5, false]),
    log({reset, Trap, Show, Watch, Mode}),
    Self = self(),
    [begin
        {C, S} = pair(inet, [{packet, pick([0, 4])}, {show_econnreset, Show}]),
        {P, M} = spawn_monitor(fun() ->
            process_flag(trap_exit, Trap),
            receive go -> ok end,
            inet:setopts(C, [{active, Mode}]),
            [monitor(port, C) || Watch],
            Self ! {self(), ready},
            R = send_on(C, 0),
            Gone = erlang:port_info(C) =:= undefined,
            {_, Ms} = process_info(self(), messages),
            exit({over, R, Gone, norm(Ms)})
        end),
        ok = gen_tcp:controlling_process(C, P),
        P ! go,
        receive {P, ready} -> ok end,
        [erlang:yield() || _ <- lists:seq(1, rnd(200))],
        inet:setopts(S, [{linger, {true, 0}}]),
        gen_tcp:close(S),
        receive
            {'DOWN', M, _, _, {over, R, Gone, Ms}} ->
                check(lists:member(R, [{error, closed}, {error, einval}, {error, econnreset}]), {reset, R}),
                Ended = [element(1, T) || T <- Ms, element(1, T) =/= tcp_error],
                Want = [tcp_closed] ++ ['DOWN' || Watch],
                check(Mode =:= false orelse not Gone orelse lists:sort(Ended) =:= lists:sort(Want), {reset_messages, R, Ms});
            {'DOWN', M, _, _, Why} -> check(false, {reset_owner, Why})
        after long() -> check(false, reset_hangs)
        end
    end || _ <- lists:seq(1, 10)],
    done.

send_on(C, N) ->
    case prim_inet:send(C, <<"0123456789">>) of
        ok when N < 100000 -> send_on(C, N + 1);
        R -> R
    end.

%% ---- storm --------------------------------------------------------------------------------

%% Many pairs, more running processes than schedulers. A reader takes its frames by messages and
%% by receives, in turns; another process may switch the mode too, or end the port or a process
%% at any time. No frame is lost, twice or damaged.
storm() ->
    N = pick([2, 5, 12]),
    Frames = pick([50, 200]),
    End = pick([all, all, close_reader, kill_reader, kill_writer, abort]),
    Other = chance(50),
    log({storm, N, Frames, End, Other}),
    Busy = [spawn_link(fun() -> spin() end)
            || _ <- lists:seq(1, pick([0, 1, 3]) * erlang:system_info(schedulers_online))],
    Rs = [storm_pair(Frames, End, Other) || _ <- lists:seq(1, N)],
    [storm_end(R, Frames, End, Other) || R <- Rs],
    [begin unlink(P), exit(P, kill) end || P <- Busy],
    done.

spin() -> lists:seq(1, 200), erlang:yield(), spin().

storm_pair(Frames, End, Other) ->
    {C, S} = pair([{packet, 4}] ++ [{delay_send, true} || chance(10)]),
    Self = self(),
    [Seed1, Seed2, Seed3] = [rnd(1 bsl 40) || _ <- [1, 2, 3]],
    {W, _} = Writer = spawn_monitor(fun() ->
        rand:seed(exsss, Seed1),
        receive go -> ok end,
        [begin
             [erlang:yield() || chance(30)],
             prim_inet:send(C, [<<I:32>>, binary:copy(<<I>>, pick([0, 1, 100, 1500]))])
         end || I <- lists:seq(1, Frames)],
        gen_tcp:close(C)
    end),
    {P, _} = Reader = spawn_monitor(fun() ->
        rand:seed(exsss, Seed2),
        receive go -> ok end,
        Self ! {self(), storm_read(S, [])}
    end),
    ok = gen_tcp:controlling_process(C, W),
    ok = gen_tcp:controlling_process(S, P),
    Third = [spawn_monitor(fun() -> rand:seed(exsss, Seed3), toggle(S) end) || Other],
    W ! go, P ! go,
    Ender = spawn_monitor(fun() ->
        rand:seed(exsss, Seed3),
        [erlang:yield() || _ <- lists:seq(1, rnd(500))],
        case End of
            all -> ok;
            close_reader -> catch port_close(S);
            kill_reader -> exit(P, kill);
            kill_writer -> exit(W, kill);
            abort -> inet:setopts(C, [{linger, {true, 0}}]), catch port_close(C)
        end
    end),
    {S, Reader, [Writer, Ender | Third]}.

toggle(S) ->
    case inet:setopts(S, [{active, pick([true, false, false, once])}]) of
        ok -> [erlang:yield() || _ <- lists:seq(1, rnd(5))], toggle(S);
        _ -> ok
    end.

storm_read(S, Acc) ->
    R = case rnd(3) of
            1 -> inet:setopts(S, [{active, pick([once, true, 3])}]);
            2 -> inet:setopts(S, [{active, false}]);
            3 -> gen_tcp:recv(S, 0, pick([0, 1, 5]))
        end,
    {Acc1, Over} = storm_messages(S, Acc, rnd(3) - 1),
    case R of
        {ok, D} -> storm_read(S, [D | Acc1]);
        _ when Over -> lists:reverse(Acc1);
        {error, closed} ->
            {Acc2, _} = storm_messages(S, Acc1, 20), lists:reverse(Acc2);
        {error, einval} when R =/= ok ->
            case erlang:port_info(S) of
                undefined -> {Acc2, _} = storm_messages(S, Acc1, 20), lists:reverse(Acc2);
                _ -> storm_read(S, Acc1)
            end;
        _ -> storm_read(S, Acc1)
    end.

storm_messages(S, Acc, T) ->
    receive
        {tcp, S, D} -> storm_messages(S, [D | Acc], T);
        {tcp_passive, S} -> storm_messages(S, Acc, T);
        {tcp_error, S, _} -> storm_messages(S, Acc, T);
        {tcp_closed, S} -> {Acc, true}
    after T -> {Acc, false}
    end.

storm_end({S, {P, M}, Others}, Frames, End, Other) ->
    Got = receive
              {P, G} -> G;
              {'DOWN', M, _, _, killed} -> killed;
              {'DOWN', M, _, _, Why} -> {broken, {storm_reader, Why}}
          after long() * 3 ->
              {broken, {storm_hangs, erlang:port_info(S), process_info(P, [messages, current_stacktrace])}}
          end,
    demonitor(M, [flush]), exit(P, kill),
    catch port_close(S),
    [receive {'DOWN', M1, _, _, _} -> ok
     after long() -> check(false, {storm_other_hangs, process_info(P1, current_stacktrace)}), exit(P1, kill) end
     || {P1, M1} <- Others],
    case Got of
        killed -> check(End =:= kill_reader, storm_killed);
        {broken, _} -> log(Got);
        _ ->
            Is = [begin
                      check(D =:= binary:copy(<<I>>, byte_size(D)), {storm_frame, I}), I
                  end || <<I:32, D/binary>> <- Got],
            %% With two that switch the mode a message can come between a receive and its answer.
            Order = case Other of true -> lists:sort(Is); false -> Is end,
            check(length(Is) =:= length(Got), storm_short),
            case End of
                all -> check(Order =:= lists:seq(1, Frames), {storm_all, Is});
                _ when Other, End =/= kill_writer -> check(Order =:= lists:usort(Order), {storm_twice, Is});
                _ -> check(Order =:= lists:seq(1, length(Order)), {storm_hole, Is})
            end
    end.

%% ---- crowd --------------------------------------------------------------------------------

%% Senders, one reader and disturbers at the same time. Each frame names its sender and number.
crowd() ->
    N = pick([1, 2, 4, 8]),
    Small = chance(60),
    Frames = pick([20, 60, case Small of true -> 100; false -> 400 end]),
    Timeout = pick([infinity, infinity, infinity, 5]),
    Opts = [{packet, 4}, {send_timeout, Timeout}] ++ [{delay_send, true} || chance(15)]
        ++ [{high_watermark, pick([1, 2000, 20000])} || chance(60)]
        ++ [{high_msgq_watermark, pick([1, 500])} || chance(30)]
        ++ [{sndbuf, 5000} || Small] ++ [{recbuf, 5000} || Small],
    {C, S} = pair(Opts),
    End = pick([all, all, all, close, abort, peer, kill_owner]),
    log({crowd, N, Frames, Opts, End}),
    Self = self(),
    Owner = actor(),
    ok = gen_tcp:controlling_process(C, Owner),
    Seeds = [rnd(1 bsl 30) || _ <- lists:seq(1, N + 3)],
    Senders = [begin
        {P, M} = spawn_opt(fun() ->
            rand:seed(exsss, lists:nth(Id, Seeds)),
            Self ! {self(), sent, sender(C, Id, 1, Frames, [])}
        end, [monitor | pick([[], [{min_heap_size, 233}], [{message_queue_data, off_heap}]])]),
        {Id, P, M}
    end || Id <- lists:seq(1, N)],
    {Reader, RM} = spawn_monitor(fun() ->
        rand:seed(exsss, lists:nth(N + 1, Seeds)),
        receive go -> ok end,
        Self ! {self(), got, reader(S, [])}
    end),
    ok = gen_tcp:controlling_process(S, Reader),
    Reader ! go,
    Sink = spawn(fun sink/0),
    Stop = make_ref(),
    Disturbers = [spawn_monitor(fun() ->
        rand:seed(exsss, lists:nth(N + K, Seeds)),
        disturb(C, S, Sink, [P || {_, P, _} <- Senders], Stop)
    end) || K <- [2, 3]],
    case End of
        all -> ok;
        _ ->
            timer:sleep(rnd(30)),
            case End of
                close -> gen_tcp:close(C);
                abort -> inet:setopts(C, [{linger, {true, 0}}]), gen_tcp:close(C);
                peer -> gen_tcp:close(S);
                kill_owner -> unlink(Owner), exit(Owner, kill)
            end
    end,
    Sent = [receive
                {P, sent, R} -> {Id, R};
                {'DOWN', M, _, _, Reason} -> {Id, {broken, {sender, Reason}}}
            after long() * 4 -> {Id, {broken, {sender_hangs, process_info(P, current_stacktrace), erlang:port_info(C)}}}
            end || {Id, P, M} <- Senders],
    [begin P ! Stop end || {P, _} <- Disturbers],
    [receive {'DOWN', M, _, _, Rs} -> check(Rs =:= normal, {disturber, Rs})
     after long() -> check(false, disturber_hangs) end || {_, M} <- Disturbers],
    quiet(),
    gen_tcp:close(C),
    Got = receive
              {Reader, got, G} -> G;
              {'DOWN', RM, _, _, Why} -> {broken, {reader, Why}}
          after long() * 2 -> {broken, {reader_hangs, process_info(Reader, current_stacktrace)}}
          end,
    gen_tcp:close(S),
    [demonitor(M, [flush]) || {_, _, M} <- Senders],
    demonitor(RM, [flush]),
    unlink(Owner), exit(Owner, kill), Sink ! stop,
    [crowd_rules(Id, R, Got, End, Timeout, Frames) || {Id, R} <- Sent],
    flush(),
    case End of
        all when Timeout =:= infinity -> [{Id, case R of {L, E} -> {length(L), E}; _ -> R end} || {Id, R} <- Sent];
        _ -> done
    end.

quiet() ->
    erlang:system_profile(undefined, []),
    erlang:system_monitor(undefined),
    erlang:trace_pattern({lists, seq, 2}, false, [call_count]).

%% The numbers of the frames that were taken, and the first error.
sender(_, _, I, Frames, Oks) when I > Frames -> {Oks, none};
sender(C, Id, I, Frames, Oks) ->
    Size = pick([0, 10, 60, 100, 1000, 5000]),
    D = shape(<<Id, I:32, (binary:copy(<<(Id + I)>>, Size))/binary>>),
    R = case rnd(20) of
            1 -> prim_inet:send(C, D, [nosuspend]);
            2 -> try command(C, D) catch _:_ -> {error, einval} end;
            3 -> gen_tcp:send(C, D);
            _ -> prim_inet:send(C, D)
        end,
    case R of
        ok -> sender(C, Id, I + 1, Frames, [I | Oks]);
        {error, busy} -> sender(C, Id, I + 1, Frames, [{busy, I} | Oks]);
        {error, timeout} -> sender(C, Id, I + 1, Frames, [{unsure, I} | Oks]);
        _ -> {[{unsure, I} | Oks], R}
    end.

shape(B) ->
    case rnd(5) of
        1 -> B;
        2 -> binary_to_list(B);
        3 -> K = rnd(byte_size(B)) - 1, <<X:K/binary, Y/binary>> = B, [X | Y];
        4 -> [<<P/binary>> || <<P:3/binary>> <= B] ++ [binary:part(B, byte_size(B), -(byte_size(B) rem 3))];
        5 -> <<X:5/binary, Y/binary>> = B, [[X], [], [Y]]
    end.

reader(S, Acc) ->
    [timer:sleep(1) || chance(3)],
    case rnd(4) of
        1 -> case gen_tcp:recv(S, 0, pick([0, 1, 20])) of
                 {ok, D} -> reader(S, [D | Acc]);
                 {error, timeout} -> reader(S, Acc);
                 E -> {lists:reverse(Acc), E}
             end;
        2 -> case gen_tcp:recv(S, 0) of
                 {ok, D} -> reader(S, [D | Acc]);
                 E -> {lists:reverse(Acc), E}
             end;
        3 -> active_reader(S, once, Acc);
        4 -> active_reader(S, pick([1, 2, 10, true]), Acc)
    end.

%% Receives messages for a while, then goes back to receives. Nothing may be left behind.
active_reader(S, M, Acc) ->
    case inet:setopts(S, [{active, M}]) of
        ok ->
            Acc1 = active_some(S, rnd(8), Acc),
            case inet:setopts(S, [{active, false}]) of
                ok -> reader(S, rest(S, Acc1));
                E -> {lists:reverse(rest(S, Acc1)), E}
            end;
        E -> {lists:reverse(rest(S, Acc)), E}
    end.

active_some(_, 0, Acc) -> Acc;
active_some(S, N, Acc) ->
    receive
        {tcp, S, D} -> active_some(S, N - 1, [D | Acc]);
        {tcp_passive, S} -> Acc
    after 5 -> Acc
    end.

rest(S, Acc) ->
    receive
        {tcp, S, D} -> rest(S, [D | Acc]);
        {tcp_passive, S} -> rest(S, Acc)
    after 0 -> Acc
    end.

disturb(C, S, Sink, Ps, Stop) ->
    receive Stop -> ok
    after rnd(4) - 1 ->
        X = pick([C, S]),
        P = pick(Ps),
        try case rnd(16) of
            1 -> inet:getstat(X);
            2 -> erlang:port_info(X);
            3 -> R = monitor(port, X), erlang:port_info(X, monitored_by), demonitor(R, [flush]);
            4 -> inet:setopts(C, [{high_watermark, pick([1, 1000, 100000])}, {low_watermark, 1}]);
            5 -> erlang:trace(P, true, [pick([send, 'receive', running, call, procs]), {tracer, Sink}]),
                 erlang:yield(), erlang:trace(P, false, [all]);
            6 -> erlang:trace(X, true, [pick([send, 'receive', running_ports, ports]), {tracer, Sink}]),
                 erlang:yield(), erlang:trace(X, false, [all]);
            %% Not runnable_ports: OTP 29.1.1 leaves the lock of the port's task queue locked when an
            %% immediate call meets a busy port then (io.c, try_imm_drv_call, locked_fail), and the
            %% node stops.
            7 -> erlang:system_profile(Sink, [runnable_procs]), erlang:yield(),
                 erlang:system_profile(undefined, []);
            8 -> erlang:trace_pattern({lists, seq, 2}, true, [call_count]), erlang:yield(),
                 erlang:trace_pattern({lists, seq, 2}, false, [call_count]);
            9 -> erlang:system_monitor(Sink, [{long_message_queue, {0, pick([1, 2, 50])}}, busy_port]),
                 erlang:yield(), erlang:system_monitor(undefined);
            10 -> P ! {noise, self()};
            11 -> erlang:garbage_collect(P);
            12 -> erlang:suspend_process(P), erlang:yield(), erlang:resume_process(P);
            13 -> inet:getopts(X, [active, packet]);
            14 -> link(X), unlink(X);
            15 -> process_info(P, [messages, monitors, current_function]);
            16 -> inet:setopts(C, [{nodelay, chance(50)}, {delay_send, chance(20)}])
        end catch _:_ -> ok end,
        flush_but(Stop),
        disturb(C, S, Sink, Ps, Stop)
    end.

flush_but(Stop) -> receive M when M =/= Stop -> flush_but(Stop) after 0 -> ok end.

%% Every frame arrives whole, once, in the order of its sender. Those that were taken arrive, all
%% of them if nothing was aborted, else those up to some point.
crowd_rules(Id, {Oks, Error}, {Frames, Last}, End, Timeout, Total) when is_list(Oks), is_list(Frames) ->
    Mine = [begin
                <<_, I:32, D/binary>> = F,
                check(D =:= binary:copy(<<(Id + I)>>, byte_size(D)), {frame, Id, I}),
                I
            end || F <- Frames, binary:first(F) =:= Id],
    check(Mine =:= lists:usort(Mine), {order, Id, Mine}),
    Taken = lists:sort([I || I <- Oks, is_integer(I)]),
    Unsure = [I || {unsure, I} <- Oks],
    check(Mine -- (Taken ++ Unsure) =:= [], {not_sent, Id, Mine -- (Taken ++ Unsure)}),
    case End of
        all ->
            check(Taken -- Mine =:= [], {lost, Id, Taken -- Mine, Last}),
            check(Error =:= none, {error, Id, Error, Total}),
            check(Unsure =:= [] orelse Timeout =/= infinity, {timeout, Id});
        _ ->
            Missing = Taken -- Mine,
            Top = lists:max([0 | Mine]),
            check([I || I <- Missing, I < Top] =:= [], {hole, Id, Missing, Top})
    end;
crowd_rules(Id, Sent, Got, _, _, _) ->
    check(false, {crowd, Id, case Sent of {broken, _} -> Sent; _ -> ok end,
                  case Got of {broken, _} -> Got; _ -> ok end}).

%% ---- datagrams ----------------------------------------------------------------------------

datagram() ->
    Family = family(),
    log({datagram, Family}),
    Open = fun() ->
        O = [{inet_backend, inet}, binary, {active, false}] ++ [{recbuf, 300000}, {buffer, 66000}],
        case Family of
            inet -> {ok, U} = gen_udp:open(0, O ++ [{ip, {127,0,0,1}}]), {ok, P} = inet:port(U), {U, {127,0,0,1}, P, none};
            local -> F = local_name(), {ok, U} = gen_udp:open(0, O ++ [{ifaddr, {local, F}}]),
                     {U, {local, F}, 0, F}
        end
    end,
    {A, AddrA, PortA, FA} = Open(),
    {B, AddrB, PortB, FB} = Open(),
    Connected = chance(30) andalso gen_udp:connect(A, AddrB, PortB) =:= ok,
    From = case Family of inet -> {AddrA, PortA}; local -> {AddrA, 0} end,
    datagrams(rnd(30), A, B, {AddrB, PortB}, From, Connected, false),
    gen_udp:close(A),
    R = {gen_udp:send(A, AddrB, PortB, <<"x">>), gen_udp:recv(A, 0, 10)},
    gen_udp:close(B),
    [file:delete(F) || F <- [FA, FB], F =/= none],
    flush(),
    R.

datagrams(0, _, _, _, _, _, _) -> ok;
datagrams(N, A, B, {Addr, Port} = To, From, Connected, Mode) ->
    Count = pick([1, 1, 2, 5]),
    %% A local socket takes a datagram larger than the receiver's buffer, and cuts it.
    Ds = [case iodata() of
              D when is_tuple(Addr), element(1, Addr) =:= local ->
                  case iolist_size(D) > 60000 of true -> bytes(60000); false -> D end;
              D -> D
          end || _ <- lists:seq(1, Count)],
    Rs = [case Connected andalso chance(50) of
              true -> gen_udp:send(A, D);
              false when Connected -> prim_inet:send(A, D);
              false -> gen_udp:send(A, Addr, Port, D)
          end || D <- Ds],
    Sent = [iolist_to_binary(D) || {D, ok} <- lists:zip(Ds, Rs)],
    log({sent, [iolist_size(D) || D <- Ds], Rs}),
    Mode1 = case rnd(3) of
        1 when Mode =:= false ->
            M = pick([true, once, 3]),
            ok = inet:setopts(B, [{active, M}]),
            M;
        _ -> Mode
    end,
    Left = udp_get(B, Sent, From, Mode1),
    Bad = case rnd(12) of
              1 when is_integer(element(1, Addr)) -> gen_udp:send(A, Addr, Port, binary:copy(<<"x">>, 70000));
              2 -> gen_udp:send(A, Addr, Port, bad_iodata());
              3 -> gen_udp:recv(B, 0, 0);
              4 -> {ok, L} = inet:getstat(A, [send_cnt, send_oct]), L;
              5 -> erlang:port_info(A, queue_size);
              _ -> none
          end,
    [log({datagram_other, Bad}) || Left =:= false],
    case Bad =:= {error, einval} andalso erlang:port_info(A) =:= undefined of
        true -> ok;
        false -> datagrams(N - 1, A, B, To, From, Connected, Left)
    end.

udp_get(_, [], _, Mode) -> Mode;
udp_get(B, [D | Ds], From, false) ->
    R = gen_udp:recv(B, 0, long()),
    check(udp_is(R, From, D), {datagram, byte_size(D), short(R)}),
    udp_get(B, Ds, From, false);
udp_get(B, [D | Ds], {Addr, Port} = From, Mode) ->
    receive
        {udp, B, X, Y, Got} -> check(Got =:= D andalso {X, Y} =:= {Addr, Port}, {datagram_active, byte_size(D), short(Got), short(D), {X, Y} =:= {Addr, Port}})
    after long() -> check(false, {no_datagram, byte_size(D), Mode})
    end,
    Next = case Mode of
               true -> true;
               once -> false;
               1 -> receive {udp_passive, B} -> false after long() -> check(false, udp_passive), false end;
               N -> N - 1
           end,
    udp_get(B, Ds, From, Next).

udp_is({ok, {Addr, Port, Data}}, {Addr, Port}, D) -> Data =:= D;
udp_is(_, _, _) -> false.

%% ---- listeners ----------------------------------------------------------------------------

listener() ->
    {ok, L} = gen_tcp:listen(0, [{inet_backend, inet}, binary, {ip, {127,0,0,1}}, {active, false}, {backlog, 50}]),
    {ok, Port} = inet:port(L),
    N = rnd(5),
    As = [actor() || _ <- lists:seq(1, N)],
    R0 = gen_tcp:accept(L, pick([0, 5])),
    Waits = [start(A, fun() ->
                 case gen_tcp:accept(L, long()) of
                     {ok, S} -> gen_tcp:recv(S, 2, long());
                     E -> E
                 end end) || A <- As],
    timer:sleep(rnd(5)),
    K = rnd(N + 1) - 1,
    %% An acceptor that ends waits no more.
    Dead = [begin unlink(A), exit(A, kill), W end || {A, W} <- lists:zip(As, Waits), chance(15)],
    timer:sleep(2),
    Cs = [begin {ok, C} = gen_tcp:connect({127,0,0,1}, Port, [{inet_backend, inet}, binary], long()),
                ok = gen_tcp:send(C, <<"hi">>), C end || _ <- lists:seq(1, K)],
    timer:sleep(300),
    Close = gen_tcp:close(L),
    Rs = lists:sort([wait(W, long() * 2) || W <- Waits -- Dead]),
    log({listener, N, K, length(Dead), R0, Close, Rs}),
    Refused = gen_tcp:connect({127,0,0,1}, Port, [{inet_backend, inet}], long()),
    [gen_tcp:close(C) || C <- Cs],
    [begin unlink(A), exit(A, kill) end || A <- As],
    flush(),
    {Refused, gen_tcp:accept(L, 0)}.

%% ---- connects and acceptors ---------------------------------------------------------------

tcp_opts() -> [{inet_backend, inet}, binary, {active, false}].

listen(Family, Opts) ->
    case Family of
        inet ->
            {ok, L} = gen_tcp:listen(0, tcp_opts() ++ [{ip, {127,0,0,1}} | Opts]),
            {ok, Port} = inet:port(L),
            {L, {127,0,0,1}, Port, none};
        local ->
            Name = local_name(),
            {ok, L} = gen_tcp:listen(0, tcp_opts() ++ [{ifaddr, {local, Name}} | Opts]),
            {L, {local, Name}, 0, Name}
    end.

%% Connects that nobody answers: refused, no such name, a full queue, a caller that ends.
connects() ->
    {L, Addr, Port, Name} = listen(inet, [{backlog, 1}]),
    Connect = fun(T) -> gen_tcp:connect(Addr, Port, tcp_opts(), T) end,
    Full = [Connect(150) || _ <- lists:seq(1, 3 + rnd(2))],
    Killed = [begin
                  {P, M} = spawn_monitor(fun() -> Connect(infinity) end),
                  timer:sleep(rnd(3) - 1),
                  exit(P, kill),
                  receive {'DOWN', M, _, _, _} -> ok end
              end || _ <- lists:seq(1, rnd(3))],
    %% A connect that waits succeeds once there is room.
    Waits = start(actor(), fun() ->
        case Connect(long()) of
            {ok, C} -> {gen_tcp:send(C, <<"late">>), gen_tcp:shutdown(C, write)};
            E -> E
        end
    end),
    Accepted = [gen_tcp:accept(L, long()) || {ok, _} <- Full],
    Late = accept_until(L, <<"late">>, 6),
    log({connects, [element(1, R) || R <- Full], [E || {error, E} <- Full], length(Killed),
         [element(1, R) || R <- Accepted], wait(Waits, long()), Late}),
    [gen_tcp:close(C) || {ok, C} <- Full ++ Accepted],
    ok = gen_tcp:close(L),
    none = Name,
    Refused = [Connect(pick([1000, 5000, infinity])) || _ <- lists:seq(1, rnd(4))],
    Zero = Connect(0),
    check(lists:member(Zero, [{error, timeout}, {error, econnrefused}]), {connect_zero, Zero}),
    None = [gen_tcp:connect({local, local_name()}, 0, tcp_opts(), T) || T <- [0, 100, infinity]],
    {L2, Addr2, _, Name2} = listen(local, []),
    gen_tcp:close(L2),
    Left = gen_tcp:connect(Addr2, 0, tcp_opts(), 1000),
    file:delete(Name2),
    log({refused, Refused, None, Left}),
    flush(),
    done.

%% Connections of callers that were killed come first, and are closed.
accept_until(_, _, 0) -> not_accepted;
accept_until(L, D, N) ->
    case gen_tcp:accept(L, long()) of
        {ok, S} ->
            R = gen_tcp:recv(S, byte_size(D), long()),
            gen_tcp:close(S),
            case R of {ok, D} -> accepted; _ -> accept_until(L, D, N - 1) end;
        E -> E
    end.

%% Acceptors with and without a timeout, some of which end; each connection goes to one of them.
acceptors() ->
    {L, Addr, Port, Name} = listen(family(), [{backlog, 50}]),
    Accept = fun(T) ->
        case gen_tcp:accept(L, T) of
            {ok, S} -> R = gen_tcp:recv(S, 4, long()), gen_tcp:close(S), R;
            E -> E
        end
    end,
    Short = [start(actor(), fun() -> Accept(T) end) || T <- [rnd(40) - 1 || _ <- lists:seq(1, rnd(6))]],
    As = [actor() || _ <- lists:seq(1, 1 + rnd(8))],
    Long = [{A, start(A, fun() -> Accept(pick([infinity, long()])) end)} || A <- As],
    timer:sleep(rnd(20)),
    Dead = [begin unlink(A), exit(A, kill), W end || {A, W} <- Long, chance(25)],
    Timeouts = [wait(W, long()) || W <- Short],
    Live = [W || {_, W} <- Long] -- Dead,
    K = rnd(length(Live) + 1) - 1,
    timer:sleep(20),
    Cs = [begin
              {ok, C} = gen_tcp:connect(Addr, Port, tcp_opts(), long()),
              ok = gen_tcp:send(C, <<I:32>>),
              C
          end || I <- lists:seq(1, K)],
    timer:sleep(300),
    Close = gen_tcp:close(L),
    Rs = lists:sort([wait(W, long()) || W <- Live]),
    check(Rs =:= [{error, closed} || _ <- lists:seq(1, length(Live) - K)] ++ [{ok, <<I:32>>} || I <- lists:seq(1, K)],
          {acceptors, K, Rs}),
    check([T || T <- Timeouts, T =/= {error, timeout}] =:= [], {accept_timeouts, Timeouts}),
    log({acceptors, length(Short), length(Live), length(Dead), K, Close}),
    [gen_tcp:close(C) || C <- Cs],
    [file:delete(Name) || Name =/= none],
    [begin unlink(A), exit(A, kill) end || A <- As],
    flush(),
    done.

%% ---- two ports on one descriptor ----------------------------------------------------------

shared() -> shared(pick([tcp, udp, listen])).

shared(tcp) ->
    {C, S} = pair(inet, []),
    log({shared, tcp, [shared_tcp(C, S) || _ <- lists:seq(1, rnd(3))]}),
    gen_tcp:close(C), gen_tcp:close(S),
    flush(),
    done;
shared(udp) ->
    {ok, A} = gen_udp:open(0, tcp_opts() ++ [{ip, {127,0,0,1}}]),
    {ok, Port} = inet:port(A),
    {ok, Fd} = inet:getfd(A),
    Echo = fun(S, D) ->
        ok = gen_udp:send(S, {127,0,0,1}, Port, D),
        gen_udp:recv(S, 0, long()) =:= {ok, {{127,0,0,1}, Port, D}}
    end,
    Rs = [begin
              {ok, B} = gen_udp:open(0, tcp_opts() ++ [{fd, Fd}]),
              R = {Echo(B, bytes(rnd(500))), inet:port(B) =:= {ok, Port}, gen_udp:recv(B, 0, rnd(3))},
              ok = gen_udp:close(B),
              gone(B),
              {R, Echo(A, bytes(rnd(500)))}
          end || _ <- lists:seq(1, rnd(4))],
    log({shared, udp, Rs}),
    gen_udp:close(A),
    flush(),
    done;
shared(listen) ->
    {L, Addr, Port, _} = listen(inet, []),
    {ok, Fd} = inet:getfd(L),
    Serve = fun(X) ->
        {ok, C} = gen_tcp:connect(Addr, Port, tcp_opts(), long()),
        {ok, S} = gen_tcp:accept(X, long()),
        ok = gen_tcp:send(C, <<"abc">>),
        R = gen_tcp:recv(S, 3, long()),
        gen_tcp:close(C), gen_tcp:close(S),
        R
    end,
    Rs = [begin
              {ok, M} = gen_tcp:listen(0, tcp_opts() ++ [{fd, Fd}]),
              R = {Serve(M), gen_tcp:accept(M, rnd(5)), gen_tcp:close(M)},
              gone(M),
              {R, Serve(L)}
          end || _ <- lists:seq(1, rnd(4))],
    log({shared, listen, Rs}),
    gen_tcp:close(L),
    flush(),
    done.

%% The descriptor goes to a second port and back while the first one ignores it.
shared_tcp(C, S) ->
    {ok, Fd} = inet:getfd(C),
    ok = prim_inet:ignorefd(C, true),
    {ok, B} = gen_tcp:fdopen(Fd, tcp_opts()),
    D = bytes(rnd(3000)),
    ok = gen_tcp:send(S, D),
    R1 = gen_tcp:recv(B, byte_size(D), long()) =:= {ok, D},
    ok = gen_tcp:send(B, D),
    R2 = gen_tcp:recv(S, byte_size(D), long()) =:= {ok, D},
    ok = gen_tcp:close(B),
    gone(B),
    ok = prim_inet:ignorefd(C, false),
    ok = gen_tcp:send(S, D),
    R3 = gen_tcp:recv(C, byte_size(D), long()) =:= {ok, D},
    ok = inet:setopts(C, [{active, once}]),
    ok = gen_tcp:send(S, <<"x">>),
    R4 = receive {tcp, C, <<"x">>} -> true after long() -> false end,
    check({R1, R2, R3, R4} =:= {true, true, true, true}, {shared_tcp, R1, R2, R3, R4}),
    byte_size(D).

%% The descriptor is free for others once the port has stopped.
gone(P) ->
    M = monitor(port, P),
    receive {'DOWN', M, _, _, _} -> ok end,
    timer:sleep(20).

%% ---- any operation in any state -----------------------------------------------------------

states() ->
    State = pick([new, bound, listening, connected, connected, half, ended, peer_closed, peer_closed,
                  peer_read, closed, udp, udp, udp_connected]),
    {S, Peer} = in_state(State),
    log({state, State}),
    [log(state_op(S, State)) || _ <- lists:seq(1, 4 + rnd(12))],
    timer:sleep(30),
    catch gen_tcp:close(S),
    [catch gen_tcp:close(Peer) || Peer =/= none],
    log({messages, lists:usort([case M of
                                    T when is_tuple(T) -> {element(1, T), tuple_size(T)};
                                    _ -> M
                                end || M <- mailbox(), not is_tuple(M) orelse element(1, M) =/= 'EXIT'])}),
    done.

mailbox() -> receive M -> [M | mailbox()] after 0 -> [] end.

in_state(new) -> {ok, S} = prim_inet:open(tcp, inet, stream), {S, none};
in_state(bound) ->
    {S, _} = in_state(new),
    {ok, _} = prim_inet:bind(S, {127,0,0,1}, 0),
    {S, none};
in_state(listening) -> {S, _} = in_state(bound), ok = prim_inet:listen(S, 5), {S, none};
in_state(connected) -> {_, _} = pair([{exit_on_close, chance(50)}]);
in_state(half) -> {S, P} = in_state(connected), ok = gen_tcp:shutdown(S, write), {S, P};
in_state(ended) -> {S, P} = pair([{exit_on_close, false}]), ok = gen_tcp:shutdown(P, write), {S, P};
in_state(peer_closed) ->
    {S, P} = in_state(connected),
    [ok = gen_tcp:send(P, <<"last words">>) || chance(50)],
    ok = gen_tcp:close(P),
    timer:sleep(5),
    {S, none};
in_state(peer_read) ->
    {S, P} = in_state(connected),
    ok = gen_tcp:close(P),
    {error, closed} = gen_tcp:recv(S, 0, long()),
    {S, none};
in_state(closed) -> {S, P} = in_state(connected), ok = gen_tcp:close(S), {S, P};
in_state(udp) ->
    {ok, S} = gen_udp:open(0, tcp_opts() ++ [{ip, {127,0,0,1}}]),
    {S, none};
in_state(udp_connected) ->
    {S, _} = in_state(udp),
    {P, _} = in_state(udp),
    {ok, Port} = inet:port(P),
    ok = gen_udp:connect(S, {127,0,0,1}, Port),
    {S, P}.

state_op(S, State) ->
    {Op, F} = case state_op(S) of
                  %% It would listen on every interface.
                  {listen, _} when State =:= new -> {none, fun() -> none end};
                  {connect, _} when State =:= udp; State =:= udp_connected -> {refused, fun() -> udp_refused(S) end};
                  X -> X
              end,
    R = try F() catch C:E -> {C, E} end,
    %% Messages and an end that follow from the call come before the next one.
    case Op of {setopts, _} -> timer:sleep(20); _ -> ok end,
    {State, Op, state_result(R)}.

state_op(S) ->
    T = pick([0, 1, 20]),
    case rnd(20) of
        N when N =< 5 ->
            O = pick([{active, true}, {active, once}, {active, 2}, {active, -3}, {active, false}, {active, false},
                      {active, false}, {packet, 4}, {packet, 0}, {packet, line}, {nodelay, true}, {keepalive, true},
                      {linger, {true, 1}}, {linger, {false, 0}}, {sndbuf, 9000}, {recbuf, 9000}, {buffer, 100},
                      {high_watermark, 10}, {low_watermark, 5}, {reuseaddr, true}, {tos, 16}, {priority, 3},
                      {send_timeout, 5}, {send_timeout_close, true}, {delay_send, true}, {header, 2}, {mode, list},
                      {show_econnreset, true}, {exit_on_close, false}, {read_packets, 2}, {broadcast, true},
                      {recvtos, true}, {recvttl, true}, {ttl, 9}, {packet_size, 5}, {deliver, term},
                      {bind_to_device, <<"nosuch">>}, {raw, 6, 1, <<1:32/native>>}, {raw, 77, 1, <<>>},
                      {multicast_ttl, 2}, {multicast_loop, false}, {multicast_if, {127,0,0,1}},
                      {add_membership, {{224,0,0,251}, {127,0,0,1}}},
                      {drop_membership, {{224,0,0,251}, {127,0,0,1}}}, {ipv6_v6only, true}, {reuseport, true}]),
            {{setopts, O}, fun() -> prim_inet:setopts(S, [O]) end};
        N when N =< 8 ->
            Os = [pick([active, packet, nodelay, keepalive, linger, sndbuf, recbuf, buffer, high_watermark,
                        low_watermark, reuseaddr, tos, tclass, priority, send_timeout, send_timeout_close, delay_send,
                        header, mode, show_econnreset, exit_on_close, read_packets, broadcast, recvtos, recvttl,
                        ttl, packet_size, deliver, {raw, 6, 1, 4}, {raw, 77, 1, 4}, multicast_ttl, multicast_loop,
                        ipv6_v6only, reuseport, bind_to_device, dontroute, pktoptions, nopush])
                  || _ <- lists:seq(1, rnd(4))],
            {{getopts, Os}, fun() -> prim_inet:getopts(S, Os) end};
        %% With time 0 and a length erl 29.1.1 keeps the length for whatever reads next.
        9 -> {{recv, T}, fun() -> prim_inet:recv(S, case T of 0 -> 0; _ -> pick([0, 0, 1, 3, 100]) end, T) end};
        10 -> {{recvfrom, T}, fun() -> prim_inet:recvfrom(S, 0, T) end};
        11 -> {{accept, T}, fun() -> prim_inet:accept(S, T) end};
        12 -> {send, fun() -> prim_inet:send(S, iodata()) end};
        13 -> H = pick([read, write, read_write]), {{shutdown, H}, fun() -> prim_inet:shutdown(S, H) end};
        14 -> {connect, fun() -> prim_inet:connect(S, {127,0,0,1}, 1, 50) end};
        15 -> {bind, fun() -> prim_inet:bind(S, {127,0,0,1}, 0) end};
        16 -> {listen, fun() -> prim_inet:listen(S, 3) end};
        17 -> W = pick([peername, sockname, getstatus, gettype, getfd, peernames, socknames]),
              {W, fun() -> prim_inet:W(S) end};
        18 -> {unrecv, fun() -> prim_inet:unrecv(S, bytes(rnd(20))) end};
        19 -> {getstat, fun() -> prim_inet:getstat(S, [recv_cnt, recv_oct, send_cnt, send_oct]) end};
        20 -> {sendto, fun() -> prim_inet:sendto(S, {{127,0,0,1}, 9}, [], bytes(rnd(50))) end}
    end.

%% The error of a refused datagram goes to the next call. An active socket may report it first, so
%% the socket is passive, and connected to a living one in the end.
udp_refused(S) ->
    Passive = prim_inet:setopts(S, [{active, false}]),
    Connect = prim_inet:connect(S, {127,0,0,1}, 1, 50),
    Rs = [begin
              Sent = prim_inet:sendto(S, {{127,0,0,1}, 1}, [], <<"x">>),
              timer:sleep(5),
              {Sent, case rnd(3) of
                         1 -> prim_inet:recvfrom(S, 0, 20);
                         2 -> prim_inet:sendto(S, {{127,0,0,1}, 1}, [], <<"y">>);
                         3 -> R1 = prim_inet:recvfrom(S, 0, 100), {R1, prim_inet:recvfrom(S, 0, 1)}
                     end}
          end || _ <- lists:seq(1, rnd(3))],
    Left = prim_inet:recvfrom(S, 0, 1),
    {P, _} = in_state(udp),
    {ok, Port} = inet:port(P),
    {Passive, Connect, Rs, Left, prim_inet:connect(S, {127,0,0,1}, Port, 50)}.

%% Addresses, ports and descriptors differ from run to run. `multicast_if` is not asked for: the
%% answer of erl 29.1.1 is what happened to be in memory.
state_result({ok, {{_,_,_,_}, P}}) when P > 1023 -> {ok, address};
state_result({ok, {local, _}}) -> {ok, local};
state_result({ok, [_ | _] = L}) -> {ok, [state_result({ok, X}) || X <- L]};
state_result({ok, N}) when is_integer(N) -> {ok, integer};
state_result(R) -> R.

%% ---- callers that others lock, suspend and kill -------------------------------------------

pestered() ->
    {C, S} = pair([]),
    Seed = {rnd(1 bsl 40), 5, 6},
    N = 200 + rnd(1500),
    Size = pick([1, 60, 200, 1500]),
    Killed = chance(40),
    {P, M} = spawn_monitor(fun() ->
        receive go -> ok end,
        rand:seed(exsss, Seed),
        exit({calls, pestered_calls(C, S, N, Size)})
    end),
    [ok = gen_tcp:controlling_process(X, P) || X <- [C, S]],
    Kinds = [pick([register, info, message, suspend, gc, links, register, message]) || _ <- lists:seq(1, 1 + rnd(3))],
    Ps = [spawn_monitor(fun() -> pester(K, P, 0) end) || K <- Kinds],
    P ! go,
    [begin [erlang:yield() || _ <- lists:seq(1, rnd(2000))], exit(P, kill) end || Killed],
    End = receive {'DOWN', M, _, _, R} -> R after long() * 2 -> exit(P, kill), {broken, pestered_silent, Kinds} end,
    [receive {'DOWN', W, _, _, normal} -> ok; {'DOWN', W, _, _, X} -> check(false, {pester, X})
     after long() -> check(false, pester_silent) end || {_, W} <- Ps],
    check(End =:= {calls, ok} orelse Killed andalso End =:= killed, {pestered, Kinds, End}),
    log({pestered, N, Size, Kinds, Killed}),
    [catch gen_tcp:close(X) || X <- [C, S]],
    flush(),
    done.

pestered_calls(_, _, 0, _) -> ok;
pestered_calls(C, S, N, Size) ->
    D = <<N:32, 0:(Size * 8)>>,
    ok = case rnd(3) of 1 -> gen_tcp:send(C, D); 2 -> prim_inet:send(C, D); 3 -> command(C, D) end,
    L = byte_size(D),
    R = case rnd(4) of
            1 -> ok = inet:setopts(S, [{active, once}]), pestered_message(S, L, <<>>);
            2 -> {ok, _} = inet:getstat(S, [recv_cnt]), gen_tcp:recv(S, L, long());
            _ -> gen_tcp:recv(S, L, infinity)
        end,
    case R of
        {ok, D} -> pestered_calls(C, S, N - 1, Size);
        _ -> {N, short(R)}
    end.

pestered_message(_, L, Acc) when byte_size(Acc) >= L -> {ok, Acc};
pestered_message(S, L, Acc) ->
    receive {tcp, S, D} -> [ok = inet:setopts(S, [{active, once}]) || byte_size(Acc) + byte_size(D) < L],
                           pestered_message(S, L, <<Acc/binary, D/binary>>)
    after long() -> {message_lost, byte_size(Acc)} end.

pester(K, P, N) ->
    Name = list_to_atom("port_fuzz_pestered_" ++ integer_to_list(erlang:phash2(self(), 8))),
    On = try
             case K of
                 register -> register(Name, P), unregister(Name);
                 info -> process_info(P, pick([messages, current_stacktrace, links, memory, status]));
                 message -> [P ! {pest, I} || N rem 50 =:= 0, I <- lists:seq(1, 3)];
                 suspend -> erlang:suspend_process(P), erlang:resume_process(P);
                 gc -> garbage_collect(P);
                 links -> link(P), unlink(P)
             end,
             is_process_alive(P)
         catch error:_ -> is_process_alive(P)
         end,
    case On of
        true -> [erlang:yield() || _ <- lists:seq(1, N rem 7)], pester(K, P, N + 1);
        false -> ok
    end.

%% ---- programs -----------------------------------------------------------------------------

program() ->
    P = pick([1, 2, 4, stream, line]),
    Bin = pick([[binary], []]),
    Opts = case P of stream -> [stream]; line -> [{line, 50}]; _ -> [{packet, P}] end ++ Bin
        ++ [exit_status || chance(60)] ++ [use_stdio],
    How = pick([{spawn, "cat"}, {spawn_executable, os:find_executable("cat")}]),
    log({program, P, Bin, Opts}),
    Port = open_port(How, Opts),
    Pid = proplists:get_value(os_pid, erlang:port_info(Port) ++ [erlang:port_info(Port, os_pid)]),
    check(is_integer(Pid), os_pid),
    Ds = [case P of
              1 -> bytes(rnd(200));
              line -> [bytes_of("some text", rnd(120)), $\n];
              _ -> iodata()
          end || _ <- lists:seq(1, rnd(15))],
    [case rnd(3) of
         1 -> catch port_command(Port, D);
         2 -> Port ! {self(), {command, D}};
         %% An earlier command that was too large may have ended the port.
         3 -> spawn_wait(fun() -> catch port_command(Port, D) end)
     end || D <- Ds],
    All = iolist_to_binary(Ds),
    Large = P =:= 2 andalso lists:any(fun(D) -> iolist_size(D) > 65535 end, Ds),
    program_read(P, Port, Pid, Bin, Opts, Ds, All, Large).

%% Data longer than the packet header can say ends the port.
program_read(_, Port, _, _, _, _, _, true) ->
    Exit = receive {'EXIT', Port, Why} -> Why after long() -> {broken, no_exit} end,
    log({program_too_large, Exit}),
    flush(),
    done;
program_read(P, Port, Pid, Bin, Opts, Ds, All, false) ->
    List = fun(B) -> if Bin =:= [] -> binary_to_list(B); true -> B end end,
    case P of
        stream -> check(stream(Port, byte_size(All)) =:= All, stream);
        line -> check(lines(Port, byte_size(All)) =:= All, lines);
        _ -> [receive {Port, {data, X}} -> check(X =:= List(iolist_to_binary(D)), {program_data, iolist_size(D)})
              after long() -> check(false, {program_silent, iolist_size(D)}) end || D <- Ds]
    end,
    R = case pick([close, kill, bang, bad]) of
        close -> [port_close(Port)];
        bang -> Port ! {self(), close}, [receive {Port, closed} -> closed after long() -> {broken, not_closed} end];
        bad -> [try port_command(Port, bad_iodata()) catch C:E -> {C, E} end, port_close(Port)];
        kill ->
            os:cmd("kill -9 " ++ integer_to_list(Pid)),
            [receive {Port, {exit_status, S}} -> S after long() -> {broken, no_status} end
             || lists:member(exit_status, Opts)]
    end,
    Exit = receive {'EXIT', Port, Why} -> Why after long() -> {broken, no_exit} end,
    log({program_end, R, Exit, erlang:port_info(Port)}),
    flush(),
    done.

spawn_wait(F) ->
    {_, M} = spawn_monitor(F),
    receive {'DOWN', M, _, _, R} -> check(R =:= normal, {command, R}) end.

stream(_, 0) -> <<>>;
stream(Port, N) ->
    receive {Port, {data, D}} -> B = iolist_to_binary(D), <<B/binary, (stream(Port, N - byte_size(B)))/binary>>
    after long() -> <<"silent">> end.

lines(_, N) when N =< 0 -> <<>>;
lines(Port, N) ->
    receive
        {Port, {data, {eol, D}}} -> B = iolist_to_binary([D, $\n]), <<B/binary, (lines(Port, N - byte_size(B)))/binary>>;
        {Port, {data, {noeol, D}}} -> B = iolist_to_binary(D), <<B/binary, (lines(Port, N - byte_size(B)))/binary>>
    after long() -> <<"silent">> end.

%% The `fd` driver on the descriptor of a socket that the inet driver does not select.
descriptor() ->
    {C, S} = pair([]),
    {ok, Fd} = inet:getfd(C),
    P = open_port({fd, Fd, Fd}, [binary, stream]),
    Ds = [iodata() || _ <- lists:seq(1, rnd(10))],
    [true = port_command(P, D) || D <- Ds],
    All = iolist_to_binary(Ds),
    N = byte_size(All),
    [begin R = gen_tcp:recv(S, N, long()), check(R =:= {ok, All}, {descriptor, N}) end || N > 0],
    ok = gen_tcp:send(S, <<"answer">>),
    check(stream(P, 6) =:= <<"answer">>, descriptor_input),
    true = port_close(P),
    receive {'EXIT', P, normal} -> ok after long() -> check(false, descriptor_exit) end,
    log({descriptor, N, length(Ds)}),
    %% The port's exit signal comes before the driver's stop, which makes the descriptor blocking
    %% again. If it were closed and given to another socket in between, a send on that socket would
    %% block its scheduler, and with it the node, on every runtime.
    timer:sleep(500),
    gen_tcp:close(C), gen_tcp:close(S),
    flush(),
    done.
