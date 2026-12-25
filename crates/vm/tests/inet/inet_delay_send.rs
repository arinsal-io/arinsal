//! `delay_send` is turned off between a send and its delayed output. `erl` 29.1.1 then stops
//! writing at the first full socket buffer (inet_drv.c, tcp_inet_output): what is queued stays,
//! senders wait for ever and a close drops it. So what is expected is written down here.

const MODULE: &str = "inet_delay_send";

const SOURCE: &str = r#"-module(inet_delay_send).
-export([run/0]).

-define(SIZE, 3000000).

run() -> [all(End) || End <- [open, close]].

%% The bytes that arrive when the sender's end stays open, and when it is closed at once.
all(End) ->
    Ip = {ip, {127,0,0,1}},
    Opts = [{inet_backend, inet}, binary, {active, false}],
    {ok, L} = gen_tcp:listen(0, Opts ++ [Ip, {recbuf, 5000}]),
    {ok, Port} = inet:port(L),
    {ok, C} = gen_tcp:connect({127,0,0,1}, Port, Opts ++ [{sndbuf, 5000}, {delay_send, true},
                                                         {high_watermark, 2 * ?SIZE}]),
    {ok, S} = gen_tcp:accept(L),
    Ref = make_ref(),
    Bin = term_to_binary(Ref, [local]),
    %% With one scheduler and `+spp true` both are in the port's queue before it runs, and the
    %% output of the send comes behind them.
    C ! {self(), {command, [<<(byte_size(Bin)):16, Bin/binary>>, binary:copy(<<"x">>, ?SIZE)]}},
    ok = prim_inet:setopts(C, [{delay_send, false}]),
    receive {inet_reply, C, ok, Ref} -> ok end,
    Self = self(),
    Reader = spawn_link(fun() -> receive go -> Self ! {got, got(S, 0)} end end),
    ok = gen_tcp:controlling_process(S, Reader),
    Reader ! go,
    [ok = gen_tcp:close(C) || End =:= close],
    receive {got, N} -> {End, N} end.

got(_, ?SIZE) -> all;
got(S, N) ->
    case gen_tcp:recv(S, 0, 10000) of
        {ok, D} -> got(S, N + byte_size(D));
        {error, Why} -> {Why, N}
    end.
"#;

#[test]
fn turning_delay_send_off_loses_no_data() {
    let dir = std::env::temp_dir().join(format!("arinsal-delay-send-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("test directory");
    let beam = crate::common::erl_beam(MODULE, SOURCE).expect("erlc");
    std::fs::write(dir.join("inet_delay_send.beam"), beam).unwrap();
    let flags = ["+S", "1", "+spp", "true"];
    let result = crate::common::peer_eval_dir(&flags, &dir, "inet_delay_send:run()");
    drop(std::fs::remove_dir_all(&dir));
    let all = |end| {
        let atom = arinsal_etf::OwnedTerm::atom;
        arinsal_etf::OwnedTerm::Tuple(vec![atom(end), atom("all")])
    };
    assert_eq!(
        result,
        arinsal_etf::OwnedTerm::list(vec![all("open"), all("close")])
    );
}
