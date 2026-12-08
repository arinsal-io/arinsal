//! Differential TCP `inet_drv` coverage against OTP 29.1.1.

use crate::common::{EvalError, Vm};
use arinsal_difftest::child::CommandExt as _;
use arinsal_difftest::{CallOptions, CallResult, CompareMode, RefErl, compare};
use arinsal_etf::OwnedTerm;
use arinsal_term::{Term, VecHeap, from_owned};

fn source() -> &'static str {
    r#"
-module(inet_full_diff).
-export([run/1]).

run(Case) ->
    catch ets:new(ac_tab, [named_table, public, set]),
    case Case of
        opts -> opts();
        opts6 -> opts6();
        rawopt -> rawopt();
        active_n -> active_n();
        errors -> errors();
        packets -> packets();
        http -> http();
        http_full -> http_full();
        packet_trunc -> packet_trunc();
        ibuf -> ibuf();
        partial -> partial();
        stats -> stats();
        ifaces -> ifaces();
        local -> local();
        reset -> reset();
        send_timeout -> send_timeout();
        connect_timeout -> connect_timeout();
        refused -> refused();
        debug_on -> debug_on();
        sched -> sched();
        default_ifaces -> default_ifaces()
    end.

listen(Extra) ->
    gen_tcp:listen(0, [{tcp_module, inet_tcp}, {ip, {127,0,0,1}}, {active, false} | Extra]).

opts() ->
    {ok, S} = listen([]),
    Spec = [
        {reuseaddr, true},
        {keepalive, true},
        {linger, {true, 3}},
        {sndbuf, 8192},
        {recbuf, 8192},
        {priority, 1},
        {tos, 16},
        {nodelay, true},
        {nopush, true},
        {buffer, 4096},
        {header, 2},
        {packet, 2},
        {packet_size, 1000},
        {mode, binary},
        {deliver, port},
        {exit_on_close, false},
        {high_watermark, 10000},
        {low_watermark, 2000},
        {high_msgq_watermark, 9000},
        {low_msgq_watermark, 1000},
        {send_timeout, 1500},
        {send_timeout_close, true},
        {delay_send, true},
        {show_econnreset, true},
        {line_delimiter, $\r},
        {recvtos, true},
        {ttl, 7},
        {recvttl, true},
        {reuseport, true},
        {reuseport_lb, true},
        {debug, false}
    ],
    Got = [roundtrip(S, Item) || Item <- Spec],
    gen_tcp:close(S),
    Got.

opts6() ->
    {ok, S} = listen([inet6]),
    Got = [roundtrip(S, Item) || Item <- [{tclass, 16}, {ipv6_v6only, true}]],
    gen_tcp:close(S),
    Got.

rawopt() ->
    {ok, S} = listen([]),
    Set = inet:setopts(S, [{raw, 6, 1, <<1:32/native>>}]),
    Get = inet:getopts(S, [{raw, 6, 1, 4}]),
    gen_tcp:close(S),
    {Set, Get}.

active_n() ->
    {ok, S} = listen([]),
    A = inet:setopts(S, [{active, 3}]),
    B = inet:getopts(S, [active]),
    C = inet:setopts(S, [{active, 2}]),
    D = inet:getopts(S, [active]),
    E = inet:setopts(S, [{active, -1}]),
    F = inet:getopts(S, [active]),
    gen_tcp:close(S),
    {A, B, C, D, E, F}.

roundtrip(S, {Opt, Val}) ->
    {Opt, inet:setopts(S, [{Opt, Val}]), inet:getopts(S, [Opt])}.

errors() ->
    {ok, S} = listen([]),
    E1 = inet:setopts(S, [{netns, <<"/">>}]),
    E2 = inet:setopts(S, [{bind_to_device, <<"lo0">>}]),
    E3 = inet:getopts(S, [netns]),
    E4 = inet:getopts(S, [bind_to_device]),
    E5 = inet:setopts(S, [{high_msgq_watermark, 0}]),
    E6 = inet:setopts(S, [{active, 99}]),
    gen_tcp:close(S),
    {E1, E2, E3, E4, E5, E6}.

packets() ->
    [echo(Mode) || Mode <- [raw, 0, 1, 2, 4, line, asn1, cdr, sunrm, fcgi, tpkt]].

echo(raw) -> {raw, split(<<"abcdef">>, 2, 4)};
echo(0) -> {0, split(<<"abcdef">>, 2, 4)};
echo(Mode) -> {Mode, two(Mode, <<"ab">>, <<"cd">>)}.

split(Payload, N, M) ->
    {ok, L} = listen([binary]),
    {ok, Port} = inet:port(L),
    spawn(fun() ->
        {ok, S} = gen_tcp:accept(L, 2000),
        ok = gen_tcp:send(S, Payload),
        receive after 300 -> gen_tcp:close(S) end
    end),
    {ok, C} = gen_tcp:connect({127,0,0,1}, Port, [{tcp_module, inet_tcp}, binary, {active, false}], 2000),
    A = gen_tcp:recv(C, N, 2000),
    B = gen_tcp:recv(C, M, 2000),
    gen_tcp:close(C),
    gen_tcp:close(L),
    {A, B}.

two(Mode, A, B) ->
    Opts = [binary, {active, false}, {packet, Mode}],
    {ok, L} = gen_tcp:listen(0, [{tcp_module, inet_tcp}, {ip, {127,0,0,1}} | Opts]),
    {ok, Port} = inet:port(L),
    Parent = self(),
    spawn(fun() ->
        {ok, S} = gen_tcp:accept(L, 2000),
        R1 = gen_tcp:recv(S, 0, 200),
        R2 = gen_tcp:recv(S, 0, 200),
        Parent ! {got, R1, R2}
    end),
    {ok, C} = gen_tcp:connect({127,0,0,1}, Port, [{tcp_module, inet_tcp} | Opts], 2000),
    ok = gen_tcp:send(C, A),
    ok = gen_tcp:send(C, B),
    Got = receive
        {got, R1, R2} -> {R1, R2}
    after 2000 ->
        timeout
    end,
    gen_tcp:close(C),
    gen_tcp:close(L),
    Got.

http() ->
    [http_mode(Mode) || Mode <- [http, http_bin, httph, httph_bin]].

http_mode(Mode) ->
    Opts = [binary, {active, false}, {packet, Mode}],
    {ok, L} = gen_tcp:listen(0, [{tcp_module, inet_tcp}, {ip, {127,0,0,1}} | Opts]),
    {ok, Port} = inet:port(L),
    Parent = self(),
    spawn(fun() ->
        {ok, S} = gen_tcp:accept(L, 2000),
        R1 = gen_tcp:recv(S, 0, 2000),
        R2 = gen_tcp:recv(S, 0, 2000),
        R3 = gen_tcp:recv(S, 0, 2000),
        Parent ! {http, R1, R2, R3}
    end),
    {ok, C} = gen_tcp:connect({127,0,0,1}, Port, [{tcp_module, inet_tcp}, binary, {active, false}], 2000),
    ok = gen_tcp:send(C, <<"GET /idx HTTP/1.0\r\nHost: h\r\n\r\n">>),
    Got = receive
        {http, R1, R2, R3} -> {Mode, R1, R2, R3}
    after 2000 ->
        {Mode, timeout}
    end,
    gen_tcp:close(C),
    gen_tcp:close(L),
    Got.

http_full() ->
    [http_stream(Mode, Active) || Mode <- [http, http_bin], Active <- [false, once]]
        ++ [ssl_tls_stream(Active) || Active <- [false, once]].

http_stream(Mode, Active) ->
    Long = binary:copy(<<"a">>, 80),
    Data = [<<"POST http://h.example:8080/p?q HTTP/1.1\r\n">>,
            <<"X-Custom-Thing: v1\r\n">>, <<"content-length: 3\r\n">>,
            <<"X-Long: ">>, Long, <<"\r\n">>, <<"Bad Header\r\n">>, <<"\r\n">>,
            <<"FOO * HTTP/1.1\r\n\r\n">>,
            <<"OPTIONS https://[::1]/x HTTP/1.1\r\n\r\n">>,
            <<"GET foo:bar HTTP/1.0\r\n\r\n">>,
            <<"HTTP/1.1 404 Not Found\r\n\r\n">>,
            <<"garbage line\r\n">>],
    packet_stream([{packet, Mode}], Data, 15, Active).

ssl_tls_stream(Active) ->
    Data = [<<22, 3, 3, 0, 3, "abc">>,
            <<16#80, 8, 1, 3, 1, 1, 2, 3, 4, 5>>,
            <<23, 3, 3, 0, 100>>, binary:copy(<<7>>, 100)],
    packet_stream([{packet, ssl_tls}], Data, 3, Active).

packet_stream(Packet, Data, N, Active) ->
    Opts = [binary, {active, false} | Packet],
    {ok, L} = gen_tcp:listen(0, [{tcp_module, inet_tcp}, {ip, {127,0,0,1}} | Opts]),
    {ok, Port} = inet:port(L),
    {ok, C} = gen_tcp:connect({127,0,0,1}, Port,
                              [{tcp_module, inet_tcp}, binary, {active, false}], 2000),
    {ok, S} = gen_tcp:accept(L, 2000),
    ok = gen_tcp:send(C, Data),
    Got = [recv_one(S, Active) || _ <- lists:seq(1, N)],
    gen_tcp:close(C),
    gen_tcp:close(S),
    gen_tcp:close(L),
    {Packet, Active, Got}.

%% Lines longer than the input buffer (`i_bufsz`): `{packet, line}` truncates them, HTTP
%% fails with emsgsize unless packet_size allows them.
packet_trunc() ->
    [packet_trunc(P, B) || P <- [http, line, httph], B <- [default, 100]].

packet_trunc(P, B) ->
    BO = case B of default -> []; _ -> [{buffer, B}] end,
    {ok, L} = gen_tcp:listen(0, [{tcp_module, inet_tcp}, binary, {ip, {127,0,0,1}},
                                 {active, false}, {packet, P} | BO]),
    {ok, Port} = inet:port(L),
    {ok, C} = gen_tcp:connect({127,0,0,1}, Port,
                              [{tcp_module, inet_tcp}, binary, {active, false}], 2000),
    {ok, S} = gen_tcp:accept(L, 2000),
    Long = binary:copy(<<"a">>, 300),
    ok = gen_tcp:send(C, [<<"GET /">>, Long, <<" HTTP/1.1\r\nX: ">>, Long, <<"\r\n\r\n">>]),
    R = [case gen_tcp:recv(S, 0, 500) of
             {ok, X} when is_binary(X) -> {bin, byte_size(X)};
             {ok, X} when is_tuple(X) -> {ok, element(1, X)};
             Other -> Other
         end || _ <- lists:seq(1, 4)],
    gen_tcp:close(C), gen_tcp:close(S), gen_tcp:close(L),
    {P, B, R}.

%% The input buffer `i_buf`: a packet of at least 75% of it is a sub-binary of it (its
%% referenced size), a smaller one a copy; `unrecv` puts bytes back in front of it; a raw
%% receive of known length; a zero timeout with nothing buffered.
ibuf() ->
    [ibuf(Opts, Sends) || {Opts, Sends} <-
        [{[{buffer, 1000}], [900]},
         {[{buffer, 1000}], [2000]},
         {[{buffer, 1000}], [100]},
         {[{buffer, 1000}, {packet, 4}], [5000]},
         {[{buffer, 1000}, {packet, 4}], [700]},
         {[{buffer, 1000}, {packet, 2}], [800, 100]},
         {[{buffer, 100}, {packet, line}], [250]},
         {[{buffer, 1000}, {header, 3}], [900]},
         {[{recbuf, 4096}], [5000]}]]
    ++ [ibuf_passive()].

ibuf(Opts, Sends) ->
    {ok, L} = listen([binary]),
    {ok, Port} = inet:port(L),
    {ok, C} = gen_tcp:connect({127,0,0,1}, Port,
                              [{tcp_module, inet_tcp}, binary, {active, false}], 2000),
    {ok, S} = gen_tcp:accept(L, 2000),
    ok = inet:setopts(S, Opts),
    [ok = gen_tcp:send(C, ibuf_frame(Opts, N)) || N <- Sends],
    timer:sleep(100),
    ok = inet:setopts(S, [{active, true}]),
    M = ibuf_flush(S),
    {ok, B} = inet:getopts(S, [buffer]),
    gen_tcp:close(C), gen_tcp:close(S), gen_tcp:close(L),
    {Opts, B, M}.

ibuf_passive() ->
    {ok, L} = listen([binary]),
    {ok, Port} = inet:port(L),
    {ok, C} = gen_tcp:connect({127,0,0,1}, Port,
                              [{tcp_module, inet_tcp}, binary, {active, false}], 2000),
    {ok, S} = gen_tcp:accept(L, 2000),
    ok = gen_tcp:send(C, <<"hello world">>),
    R1 = gen_tcp:recv(S, 5, 1000),
    R2 = gen_tcp:recv(S, 0, 1000),
    R3 = gen_tcp:recv(S, 0, 0),
    ok = gen_tcp:unrecv(S, <<"pre">>),
    ok = gen_tcp:send(C, <<"fix">>),
    R4 = gen_tcp:recv(S, 6, 1000),
    ok = inet:setopts(S, [{packet, line}]),
    ok = gen_tcp:send(C, <<"a\nb">>),
    R5 = gen_tcp:recv(S, 0, 1000),
    R6 = gen_tcp:recv(S, 0, 100),
    ok = gen_tcp:unrecv(S, <<"x\n">>),
    R7 = gen_tcp:recv(S, 0, 1000),
    gen_tcp:close(C),
    R8 = gen_tcp:recv(S, 0, 1000),
    gen_tcp:close(S), gen_tcp:close(L),
    [R1, R2, R3, R4, R5, R6, R7, R8].

ibuf_frame(Opts, N) ->
    D = binary:copy(<<"y">>, N),
    case proplists:get_value(packet, Opts) of
        4 -> <<N:32, D/binary>>;
        2 -> <<N:16, D/binary>>;
        line -> <<D/binary, "\n">>;
        _ -> D
    end.

ibuf_flush(S) ->
    receive {tcp, S, D} -> [ibuf_shape(D) | ibuf_flush(S)] after 200 -> [] end.

ibuf_shape(D) when is_binary(D) -> {byte_size(D), binary:referenced_byte_size(D)};
ibuf_shape([H | T]) when is_integer(H) -> [H | ibuf_shape(T)];
ibuf_shape(X) -> X.

recv_one(S, false) ->
    case gen_tcp:recv(S, 0, 2000) of
        {ok, {ssl_tls, S, T, V, B}} -> {ok, {ssl_tls, T, V, B}};
        Other -> Other
    end;
recv_one(S, once) ->
    ok = inet:setopts(S, [{active, once}]),
    receive
        {http, S, V} -> {http, V};
        {ssl_tls, S, T, V, B} -> {ssl_tls, T, V, B};
        {tcp, S, D} -> {tcp, D}
    after 2000 ->
        timeout
    end.

partial() ->
    Opts = [binary, {active, false}, {packet, 2}],
    {ok, L} = gen_tcp:listen(0, [{tcp_module, inet_tcp}, {ip, {127,0,0,1}} | Opts]),
    {ok, Port} = inet:port(L),
    Peer = spawn(fun() ->
        {ok, S} = gen_tcp:accept(L, 2000),
        ok = gen_tcp:send(S, <<0>>),
        receive
            more -> ok = gen_tcp:send(S, <<0, 3, "xyz">>)
        after 2000 ->
            ok
        end,
        receive after 200 -> gen_tcp:close(S) end
    end),
    {ok, C} = gen_tcp:connect({127,0,0,1}, Port, [{tcp_module, inet_tcp} | Opts], 2000),
    receive after 80 -> ok end,
    R1 = gen_tcp:recv(C, 0, 0),
    Peer ! more,
    R2 = gen_tcp:recv(C, 0, 2000),
    gen_tcp:close(C),
    gen_tcp:close(L),
    {R1, R2}.

stats() ->
    {ok, L} = listen([binary]),
    {ok, Port} = inet:port(L),
    Parent = self(),
    spawn(fun() ->
        {ok, S} = gen_tcp:accept(L, 2000),
        {ok, Bin} = gen_tcp:recv(S, 4, 2000),
        ok = gen_tcp:send(S, Bin),
        Parent ! sent,
        receive after 300 -> gen_tcp:close(S) end
    end),
    {ok, C} = gen_tcp:connect({127,0,0,1}, Port, [{tcp_module, inet_tcp}, binary, {active, false}], 2000),
    {ok, Before} = inet:getstat(C),
    ok = gen_tcp:send(C, <<"ping">>),
    {ok, <<"ping">>} = gen_tcp:recv(C, 4, 2000),
    receive sent -> ok after 2000 -> ok end,
    {ok, After} = inet:getstat(C),
    {ok, Sub} = inet:getstat(C, [recv_cnt, send_cnt, send_pend]),
    gen_tcp:close(C),
    gen_tcp:close(L),
    {Before, After, Sub, mono(Before, After)}.

mono(Before, After) ->
    [cmp(Key, Before, After) || Key <- [recv_cnt, recv_oct, send_cnt, send_oct]].

cmp(Key, Before, After) ->
    {Key, proplists:get_value(Key, After) >= proplists:get_value(Key, Before)}.

ifaces() ->
    {ok, S} = listen([]),
    Addrs = inet:getifaddrs(S),
    Ifs = inet:getif(S),
    List = inet:getiflist(S) ,
    gen_tcp:close(S),
    {shape(Addrs), Ifs, List}.

default_ifaces() ->
    {shape(inet:getifaddrs()), inet:getiflist(), inet:getif()}.

shape({ok, Addrs}) ->
    {ok, [iface(A) || A <- Addrs]};
shape(Other) ->
    Other.

iface({Name, Opts}) ->
    {is_list(Name), [optkey(O) || O <- Opts]}.

optkey({flags, _}) -> flags;
optkey({addr, _}) -> addr;
optkey({netmask, _}) -> netmask;
optkey({broadaddr, _}) -> broadaddr;
optkey({dstaddr, _}) -> dstaddr;
optkey({hwaddr, _}) -> hwaddr;
optkey({K, _}) -> K.

local() ->
    Path = "/tmp/arinsal-inet-" ++ os:getpid(),
    case gen_tcp:listen(0, [{tcp_module, local_tcp}, local, binary, {ifaddr, {local, Path}}, {active, false}]) of
        {ok, L} ->
            spawn(fun() ->
                {ok, S} = gen_tcp:accept(L, 2000),
                {ok, Bin} = gen_tcp:recv(S, 4, 2000),
                ok = gen_tcp:send(S, Bin),
                receive after 200 -> gen_tcp:close(S) end
            end),
            Conn = gen_tcp:connect({local, Path}, 0, [{tcp_module, local_tcp}, local, binary, {active, false}], 2000),
            Got = case Conn of
                {ok, C} ->
                    ok = gen_tcp:send(C, <<"unix">>),
                    R = gen_tcp:recv(C, 4, 2000),
                    gen_tcp:close(C),
                    R;
                Err ->
                    Err
            end,
            gen_tcp:close(L),
            Got;
        Err ->
            Err
    end.

reset() ->
    %% gen_tcp_misc_SUITE:do_show_econnreset_passive connects and accepts
    %% before the peer aborts. Closing from a concurrent acceptor before
    %% SO_ERROR is read makes Darwin report the handshake as ECONNRESET.
    {ok, L} = listen([binary, {show_econnreset, true}]),
    {ok, Port} = inet:port(L),
    Parent = self(),
    Pid = spawn(fun() ->
        {ok, S} = gen_tcp:accept(L, 2000),
        Parent ! accepted,
        receive close ->
            ok = inet:setopts(S, [{linger, {true, 0}}]),
            gen_tcp:close(S),
            Parent ! closed
        end
    end),
    {ok, C} = gen_tcp:connect({127,0,0,1}, Port, [{tcp_module, inet_tcp}, binary, {active, false}, {show_econnreset, true}], 2000),
    receive accepted -> ok after 2000 -> timeout end,
    Pid ! close,
    receive closed -> ok after 2000 -> timeout end,
    R = gen_tcp:recv(C, 1, 2000),
    gen_tcp:close(C),
    gen_tcp:close(L),
    R.

send_timeout() ->
    {ok, L} = listen([binary]),
    {ok, Port} = inet:port(L),
    spawn(fun() ->
        {ok, S} = gen_tcp:accept(L, 2000),
        receive after 800 -> gen_tcp:close(S) end
    end),
    {ok, C} = gen_tcp:connect({127,0,0,1}, Port, [{tcp_module, inet_tcp}, binary, {active, false}], 2000),
    ok = inet:setopts(C, [{send_timeout, 0}, {high_watermark, 1}, {sndbuf, 1024}]),
    Big = binary:copy(<<1>>, 262144),
    R1 = gen_tcp:send(C, Big),
    R2 = gen_tcp:send(C, Big),
    gen_tcp:close(C),
    gen_tcp:close(L),
    {R1, R2}.

connect_timeout() ->
    gen_tcp:connect({192,0,2,1}, 1, [{tcp_module, inet_tcp}, {ip, {127,0,0,1}}, {active, false}], 200).

refused() ->
    gen_tcp:connect({127,0,0,1}, 1, [{tcp_module, inet_tcp}, {active, false}], 400).

sched() ->
    {ok, L} = listen([]),
    gen_tcp:close(L),
    ok.

%% `{debug, true}` makes inet_drv erts_printf on every later op, which would
%% corrupt the difftest port. This case only sets and gets that flag.
debug_on() ->
    {ok, S} = listen([]),
    Set = inet:setopts(S, [{debug, true}]),
    Get = inet:getopts(S, [debug]),
    gen_tcp:close(S),
    {Set, Get}.
"#
}

/// The TCP registry is process-global and keyed by port id. Two `Vm`s in one
/// test process allocate the same ids, so these tests must not overlap.
fn ports_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn run_case(reference: &RefErl, vm: &mut Vm, case_name: &str) {
    let input = OwnedTerm::Atom(case_name.into());
    let expected = reference
        .call_opts(
            "inet_full_diff",
            "run",
            std::slice::from_ref(&input),
            &CallOptions {
                timeout_ms: Some(60_000),
                ..CallOptions::default()
            },
        )
        .result;
    let mut heap = VecHeap::new();
    let arg = from_owned(&input, &mut heap).unwrap();
    let actual = scheduled_result(vm, "inet_full_diff", "run", arg);
    compare(&expected, &actual, CompareMode::Exact)
        .unwrap_or_else(|diff| panic!("{case_name}: {diff}"));
}

fn scheduled_result(vm: &mut Vm, module: &str, function: &str, arg: Term) -> CallResult {
    match vm.eval_scheduled(module, function, &[arg], 2) {
        Ok(outcome) => CallResult::Ok(outcome.term),
        Err(EvalError::Raised(raised)) => CallResult::Exception {
            class: format!("{:?}", raised.class).to_lowercase(),
            reason: raised.reason,
            stack_top: Some(raised.stack),
        },
        Err(error) => CallResult::TransportError(error.to_string()),
    }
}

/// One-shot `erl` for `debug_on`, before the in-process node ignores SIGCHLD.
fn debug_on_oneshot_expected(beam: &[u8]) -> String {
    let id = std::process::id();
    let beam_path = std::env::temp_dir().join(format!("arinsal_inet_full_diff_{id}.beam"));
    let term_path = std::env::temp_dir().join(format!("arinsal_inet_full_debug_on_{id}.term"));
    std::fs::write(&beam_path, beam).unwrap();
    let eval = format!(
        r#"{{ok,B}}=file:read_file("{}"), {{module,_}}=code:load_binary(inet_full_diff,"x.beam",B), file:write_file("{}", io_lib:format("~p", [inet_full_diff:run(debug_on)])), halt()."#,
        beam_path.display(),
        term_path.display()
    );
    let status = std::process::Command::new("erl")
        .args(["-noshell", "-eval", &eval])
        .status_polled()
        .unwrap_or_else(|error| panic!("erl debug_on: {error}"));
    assert!(status.success(), "erl debug_on {status}");
    let expected = std::fs::read_to_string(&term_path)
        .unwrap_or_else(|error| panic!("debug_on term {}: {error}", term_path.display()));
    let _ = std::fs::remove_file(&beam_path);
    let _ = std::fs::remove_file(&term_path);
    expected
}

#[test]
fn tcp_inet_matches_erts() {
    let _ports = ports_lock();
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping inet_full differential test");
        return;
    };
    let beam = reference
        .compile_named("inet_full_diff", source(), &[])
        .expect("compile inet_full_diff");
    reference
        .load("inet_full_diff", &beam)
        .expect("load reference module");
    // `{debug, true}` erts_printf's on later ops and would corrupt the RefErl
    // port. The one-shot `erl` runs before `node()`: `erts_sys_unix_later_init`
    // sets SIGCHLD to SIG_IGN, after which waitpid of a new child returns ECHILD.
    let debug_on_expected = debug_on_oneshot_expected(&beam);
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &beam);
    for case in [
        "opts",
        "opts6",
        "rawopt",
        "active_n",
        "errors",
        "packets",
        "http",
        "http_full",
        "packet_trunc",
        "ibuf",
        "partial",
        "stats",
        "ifaces",
        "default_ifaces",
        "local",
        "reset",
        "send_timeout",
        "connect_timeout",
        "refused",
    ] {
        run_case(&reference, &mut vm, case);
    }
    similar_asserts::assert_eq!(debug_on_expected.trim(), "{ok,{ok,[{debug,true}]}}");
    let input = OwnedTerm::Atom("debug_on".into());
    let mut heap = VecHeap::new();
    let arg = from_owned(&input, &mut heap).unwrap();
    let actual = vm
        .eval_scheduled("inet_full_diff", "run", &[arg], 2)
        .expect("debug_on");
    similar_asserts::assert_eq!(
        actual.term,
        OwnedTerm::Tuple(vec![
            OwnedTerm::Atom("ok".into()),
            OwnedTerm::Tuple(vec![
                OwnedTerm::Atom("ok".into()),
                OwnedTerm::List {
                    elems: vec![OwnedTerm::Tuple(vec![
                        OwnedTerm::Atom("debug".into()),
                        OwnedTerm::Atom("true".into()),
                    ])],
                    tail: Box::new(OwnedTerm::Nil),
                },
            ]),
        ])
    );
}

// Asks the kernel directly; `ps` is unavailable in sandboxed agent runs.
#[cfg(not(target_os = "macos"))]
fn thread_count() -> usize {
    std::fs::read_dir("/proc/self/task")
        .expect("/proc/self/task")
        .count()
}

#[cfg(target_os = "macos")]
fn thread_count() -> usize {
    // SAFETY: proc_taskinfo is plain integers; all-zero is a valid value.
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    // SAFETY: `info` is a writable buffer of exactly `size` bytes for PROC_PIDTASKINFO.
    let written = unsafe {
        libc::proc_pidinfo(
            std::process::id() as libc::c_int,
            libc::PROC_PIDTASKINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    similar_asserts::assert_eq!(written, size, "proc_pidinfo");
    info.pti_threadnum as usize
}

#[test]
fn scheduler_exits_after_tcp_port() {
    let _ports = ports_lock();
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping scheduler-exit test");
        return;
    };
    let beam = reference
        .compile_named("inet_full_diff", source(), &[])
        .expect("compile");
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &beam);
    let mut once = || {
        let input = OwnedTerm::Atom("sched".into());
        let mut heap = VecHeap::new();
        let arg = from_owned(&input, &mut heap).unwrap();
        vm.eval_scheduled("inet_full_diff", "run", &[arg], 2)
            .expect("sched");
    };
    once();
    std::thread::sleep(std::time::Duration::from_millis(150));
    let after_first = thread_count();
    once();
    std::thread::sleep(std::time::Duration::from_millis(150));
    let after_second = thread_count();
    assert!(
        after_second <= after_first + 1,
        "scheduler threads leaked: {after_first} then {after_second}"
    );
}
