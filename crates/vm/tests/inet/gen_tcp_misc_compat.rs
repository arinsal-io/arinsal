use arinsal_difftest::{CallResult, RefErl};

const SOURCE: &str = r#"
-module(gen_tcp_misc_compat).
-export([primitive_accept/0, several_accepts_waiting/0, accept_states/0, port_timers/0]).

primitive_accept() ->
    catch ets:new(ac_tab, [named_table, public, set]),
    {ok, Listen} = gen_tcp:listen(0, [{tcp_module, inet_tcp}, {ip, {127,0,0,1}}, binary,
                                      {active, false}, {reuseaddr, true}]),
    {ok, Port} = inet:port(Listen),
    Parent = self(),
    spawn(fun() -> Parent ! {accepted, gen_tcp:accept(Listen)} end),
    {ok, Client} = gen_tcp:connect({127,0,0,1}, Port,
                                   [{tcp_module, inet_tcp}, binary,
                                    {active, false}], 2000),
    Result = receive
        {accepted, {ok, Accepted}} ->
            gen_tcp:close(Accepted),
            ok;
        {accepted, Other} -> Other
    after 500 -> timeout
    end,
    gen_tcp:close(Client),
    gen_tcp:close(Listen),
    Result.

several_accepts_waiting() ->
    catch ets:new(ac_tab, [named_table, public, set]),
    N = 8,
    {ok, Listen} = gen_tcp:listen(0, [{tcp_module, inet_tcp}, {active, false},
                                     {reuseaddr, true}, {backlog, N}, {ip, {127,0,0,1}}]),
    {ok, Port} = inet:port(Listen),
    Parent = self(),
    [spawn(fun() -> Parent ! {accepted, gen_tcp:accept(Listen)} end)
     || _ <- lists:seq(1, N)],
    receive after 500 -> ok end,
    Clients = [begin
                   {ok, Client} = gen_tcp:connect({127,0,0,1}, Port,
                                                  [{tcp_module, inet_tcp},
                                                   {active, false}], 2000),
                   Client
               end || _ <- lists:seq(1, N)],
    Result = collect_accepts(N),
    [gen_tcp:close(Client) || Client <- Clients],
    gen_tcp:close(Listen),
    Result.

%% INET_STATE_ACCEPTING / INET_STATE_MULTI_ACCEPTING of tcp_inet: the status bits, a single
%% and a multi acceptor timing out, acceptors exiting and a close with acceptors waiting.
%% Each multi-acceptor is its own process: erts removes a timed-out multi-acceptor by caller.
accept_states() ->
    {ok, L} = gen_tcp:listen(0, [{tcp_module, inet_tcp}, {ip, {127,0,0,1}},
                                 {active, false}, {reuseaddr, true}]),
    {ok, Port} = inet:port(L),
    Self = self(),
    Acceptor = fun(Tag, Timeout) ->
                       spawn(fun() ->
                                     {ok, R} = prim_inet:async_accept(L, Timeout),
                                     Self ! {Tag, queued},
                                     receive
                                         {inet_async, L, R, {ok, A}} ->
                                             gen_tcp:close(A),
                                             Self ! {Tag, ok};
                                         {inet_async, L, R, Res} ->
                                             Self ! {Tag, Res}
                                     end,
                                     receive stop -> ok end
                             end)
               end,
    Queued = fun(Tag) -> receive {Tag, queued} -> ok end end,
    Result = fun(Tag) -> receive {Tag, Res} -> Res after 3000 -> none end end,
    Kill = fun(P) ->
                   M = monitor(process, P),
                   exit(P, kill),
                   receive {'DOWN', M, _, _, _} -> ok end,
                   timer:sleep(50)
           end,
    S0 = prim_inet:getstatus(L),
    {ok, R1} = prim_inet:async_accept(L, 200),
    S1 = prim_inet:getstatus(L),
    T1 = receive {inet_async, L, R1, Res1} -> Res1 after 3000 -> none end,
    S2 = prim_inet:getstatus(L),
    _ = Acceptor(a, -1),
    Queued(a),
    _ = Acceptor(b, 100),
    Queued(b),
    S3 = prim_inet:getstatus(L),
    T3 = Result(b),
    S4 = prim_inet:getstatus(L),
    {ok, C} = gen_tcp:connect({127,0,0,1}, Port, [{tcp_module, inet_tcp}, {active, false}],
                              2000),
    T2 = Result(a),
    gen_tcp:close(C),
    S5 = prim_inet:getstatus(L),
    P1 = Acceptor(c, -1),
    Queued(c),
    P2 = Acceptor(d, -1),
    Queued(d),
    S6 = prim_inet:getstatus(L),
    Kill(P1),
    S7 = prim_inet:getstatus(L),
    Kill(P2),
    S8 = prim_inet:getstatus(L),
    P3 = Acceptor(e, -1),
    Queued(e),
    Kill(P3),
    S9 = prim_inet:getstatus(L),
    _ = Acceptor(f, -1),
    Queued(f),
    _ = Acceptor(g, 5000),
    Queued(g),
    gen_tcp:close(L),
    T4 = Result(f),
    T5 = Result(g),
    {S0, S1, T1, S2, S3, T3, S4, T2, S5, S6, S7, S8, S9, T4, T5}.

%% The driver timer of a socket: a zero timeout (the timeout task, no timer), a timer
%% cancelled by its event, and a lone timed acceptor joined by a second one, whose time left
%% (driver_read_timer) moves to a multi-timer.
port_timers() ->
    Opts = [{tcp_module, inet_tcp}, {ip, {127,0,0,1}}, {active, false}],
    {ok, L} = gen_tcp:listen(0, Opts),
    {ok, Port} = inet:port(L),
    Zero = [gen_tcp:accept(L, 0) || _ <- lists:seq(1, 20)],
    {ok, C} = gen_tcp:connect({127,0,0,1}, Port, [{tcp_module, inet_tcp}, {active, false}],
                              2000),
    {ok, S} = gen_tcp:accept(L, 2000),
    Empty = [gen_tcp:recv(S, 0, T) || T <- [0, 1, 30, 0]],
    ok = gen_tcp:send(C, "x"),
    Data = gen_tcp:recv(S, 1, 5000),
    After = gen_tcp:recv(S, 0, 10),
    Self = self(),
    Acceptor = fun(Tag, Timeout) ->
                       spawn(fun() ->
                                     {ok, R} = prim_inet:async_accept(L, Timeout),
                                     Self ! {Tag, queued},
                                     receive
                                         {inet_async, L, R, Res} ->
                                             Self ! {Tag, Res, erlang:monotonic_time(millisecond)}
                                     end
                             end),
                       receive {Tag, queued} -> ok end
               end,
    Start = erlang:monotonic_time(millisecond),
    Acceptor(first, 300),
    Acceptor(second, 900),
    Left = [receive
                {Tag, Res, At} -> {Tag, Res, At - Start >= Min}
            after 5000 -> none
            end || {Tag, Min} <- [{first, 300}, {second, 900}]],
    gen_tcp:close(C),
    gen_tcp:close(S),
    gen_tcp:close(L),
    {Zero, Empty, Data, After, Left}.

collect_accepts(0) -> ok;
collect_accepts(N) ->
    receive
        {accepted, {ok, Socket}} ->
            gen_tcp:close(Socket),
            collect_accepts(N - 1);
        {accepted, Error} -> Error
    after 15000 -> timeout
    end.
"#;

fn compare(function: &str) {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping gen_tcp_misc differential test");
        return;
    };
    let beam = reference
        .compile_named("gen_tcp_misc_compat", SOURCE, &[])
        .expect("compile gen_tcp_misc_compat");
    reference
        .load("gen_tcp_misc_compat", &beam)
        .expect("load gen_tcp_misc_compat");
    let expected = reference.call("gen_tcp_misc_compat", function, &[]);
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &beam);
    let actual = vm
        .eval_scheduled("gen_tcp_misc_compat", function, &[], 2)
        .unwrap_or_else(|error| panic!("Arinsal {function}: {error}"));
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term), "{function}");
}

#[test]
fn primitive_accept_matches_erts() {
    compare("primitive_accept");
}

#[test]
fn several_accepts_waiting_matches_erts() {
    compare("several_accepts_waiting");
}

#[test]
fn accept_states_match_erts() {
    compare("accept_states");
}

#[test]
fn port_timers_match_erts() {
    compare("port_timers");
}
