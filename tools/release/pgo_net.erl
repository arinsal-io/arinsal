%% Network training run of build_pgo.sh: clients, a server and a store, all on 127.0.0.1 in one
%% node. The parity ops cover single operations; this covers what a server node does between
%% them: sockets, calls between processes, timeouts, monitors, binaries and process turnover.
-module(pgo_net).
-export([run/1]).
-export([init/1, handle_call/3, handle_cast/2, handle_info/2]).

-define(ADDR, {127, 0, 0, 1}).

%% pgo_net:run([Requests]): so many requests by each of 64 clients.
run([Requests]) ->
    N = list_to_integer(Requests),
    ets:new(pgo_store, [named_table, public, set, {read_concurrency, true}]),
    {ok, Store} = gen_server:start_link(?MODULE, store, []),
    [client_group(Mode, Store, N) || Mode <- [once, count, true, passive, line]],
    halt(0).

client_group(Mode, Store, N) ->
    Packet = case Mode of line -> line; passive -> 4; _ -> 2 end,
    Opts = [binary, {ip, ?ADDR}, {active, false}, {packet, Packet}, {nodelay, true},
            {backlog, 256}],
    {ok, L} = gen_tcp:listen(0, Opts),
    {ok, Port} = inet:port(L),
    Acceptor = spawn_link(fun() -> accept(L, Mode, Store) end),
    Clients = [spawn_monitor(fun() -> client(Port, Packet, C, N) end) || C <- lists:seq(1, 64)],
    [receive {'DOWN', M, process, P, normal} -> ok end || {P, M} <- Clients],
    unlink(Acceptor),
    exit(Acceptor, kill),
    gen_tcp:close(L).

accept(L, Mode, Store) ->
    {ok, S} = gen_tcp:accept(L),
    {ok, H} = gen_server:start(?MODULE, {session, Mode, Store}, []),
    ok = gen_tcp:controlling_process(S, H),
    gen_server:cast(H, {socket, S}),
    accept(L, Mode, Store).

client(Port, Packet, C, N) ->
    {ok, S} = gen_tcp:connect(?ADDR, Port, [binary, {active, false}, {packet, Packet},
                                            {nodelay, true}]),
    client_loop(S, C, N),
    gen_tcp:close(S).

client_loop(_, _, 0) -> ok;
client_loop(S, C, N) ->
    %% Mostly short requests, some of a few kB.
    Size = case N rem 16 of 0 -> 4000; R -> 20 + 15 * R end,
    ok = gen_tcp:send(S, [integer_to_binary(C * 1000 + N rem 50), $\s,
                          binary:copy(<<"x">>, Size), $\n]),
    {ok, Reply} = gen_tcp:recv(S, 0, 60000),
    true = byte_size(Reply) > 0,
    client_loop(S, C, N - 1).

init(store) -> {ok, #{idle => [], puts => 0}};
init({session, Mode, Store}) -> {ok, #{mode => Mode, store => Store, socket => undefined}}.

handle_call(worker, _From, #{idle := [W | Idle]} = St) ->
    {reply, W, St#{idle := Idle}};
handle_call(worker, _From, #{idle := []} = St) ->
    {reply, spawn_link(fun worker/0), St}.

handle_cast({done, W}, #{idle := Idle, puts := Puts} = St) ->
    {noreply, St#{idle := [W | Idle], puts := Puts + 1}};
handle_cast({socket, S}, #{mode := passive} = St) ->
    self() ! {serve, S},
    {noreply, St#{socket := S}};
handle_cast({socket, S}, #{mode := Mode} = St) ->
    ok = inet:setopts(S, [{active, active(Mode)}]),
    {noreply, St#{socket := S}, 60000}.

handle_info({tcp, S, Request}, #{mode := Mode, store := Store} = St) ->
    ok = gen_tcp:send(S, reply(Request, Store)),
    if Mode =:= once; Mode =:= line -> ok = inet:setopts(S, [{active, once}]); true -> ok end,
    {noreply, St, 60000};
handle_info({tcp_passive, S}, St) ->
    ok = inet:setopts(S, [{active, 100}]),
    {noreply, St, 60000};
handle_info({serve, S}, #{store := Store} = St) ->
    case gen_tcp:recv(S, 0, 60000) of
        {ok, Request} ->
            ok = gen_tcp:send(S, reply(Request, Store)),
            self() ! {serve, S},
            {noreply, St};
        {error, closed} -> {stop, normal, St}
    end;
handle_info({tcp_closed, _}, St) -> {stop, normal, St}.

active(count) -> 100;
active(line) -> once;
active(Mode) -> Mode.

reply(Request, Store) ->
    [Key, Value] = binary:split(Request, <<" ">>),
    W = gen_server:call(Store, worker),
    Ref = monitor(process, W),
    W ! {self(), Ref, binary_to_integer(Key), Value},
    receive
        {Ref, Result} ->
            demonitor(Ref, [flush]),
            gen_server:cast(Store, {done, W}),
            [Key, $\s, Result, $\n];
        {'DOWN', Ref, process, W, Reason} -> exit(Reason)
    after 60000 -> exit(timeout)
    end.

worker() ->
    receive
        {From, Ref, Key, Value} ->
            Old = case ets:lookup(pgo_store, Key) of
                      [{_, Size, _}] -> Size;
                      [] -> 0
                  end,
            ets:insert(pgo_store, {Key, byte_size(Value), #{from => From, at => Ref}}),
            From ! {Ref, integer_to_binary(Old)},
            worker()
    end.
