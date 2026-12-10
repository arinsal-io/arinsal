
%% Keep successful connects open without accepting them. Once the loopback
%% listener's accept queue is full, an additional connect must time out.
connect_timeout() ->
    Ip = {127,0,0,1},
    Opts = [{tcp_module, inet_tcp}, {ip, Ip}, {active, false}],
    {ok, L} = gen_tcp:listen(0, [{backlog, 1} | Opts]),
    {ok, Port} = inet:port(L),
    try fill_accept_queue(Ip, Port, Opts, 16, []) of
        {error, timeout} = Timeout -> Timeout
    after
        ok = gen_tcp:close(L)
    end.

fill_accept_queue(_Ip, _Port, _Opts, 0, Clients) ->
    [ok = gen_tcp:close(C) || C <- Clients],
    error(accept_queue_did_not_fill);
fill_accept_queue(Ip, Port, Opts, Remaining, Clients) ->
    case gen_tcp:connect(Ip, Port, Opts, 200) of
        {ok, C} -> fill_accept_queue(Ip, Port, Opts, Remaining - 1, [C | Clients]);
        Error ->
            [ok = gen_tcp:close(C) || C <- Clients],
            Error
    end.
