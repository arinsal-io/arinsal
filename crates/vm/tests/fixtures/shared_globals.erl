-module(shared_globals).
-export([run/0]).

%% Every kind of work that writes a global of the runtime, on all schedulers at once. Prints
%% `ready` when it begins and `done` when every kind was done 3 times, and goes on until the
%% node is killed. `shared_globals.rs` looks at the globals meanwhile.
run() ->
    process_flag(trap_exit, true),
    Kinds = [exchange, tcp, udp, socket, ets, named_table, timer, spawn, port, dirty, unique,
             binary, atom, name, persistent, monitor, signal, time, link, large, code, trace,
             breakpoint, count, env, online, wall_time],
    io:format("ready~n"),
    Me = self(),
    Workers = [spawn_link(fun() -> process_flag(trap_exit, true), loop(K, 3, Me) end)
               || K <- Kinds],
    [receive {rounds, P} -> ok; {'EXIT', _, Reason} -> exit(Reason) end || P <- Workers],
    io:format("done~n"),
    receive {'EXIT', _, Reason} -> exit(Reason) end.

loop(Kind, 0, Parent) -> Parent ! {rounds, self()}, loop(Kind, -1, Parent);
loop(Kind, N, Parent) -> work(Kind), loop(Kind, N - 1, Parent).

echo() -> receive {From, X} -> From ! X, echo() end.

trips(_, 0) -> ok;
trips(P, N) -> P ! {self(), N}, receive N -> trips(P, N - 1) end.

down(Ps) -> [receive {'DOWN', M, process, P, _} -> ok end || {P, M} <- Ps].

stop(P) -> M = monitor(process, P), exit(P, kill), down([{P, M}]).

work(exchange) -> P = spawn(fun echo/0), trips(P, 500), stop(P), receive after 1 -> ok end;
work(tcp) ->
    O = [binary, {active, false}, {nodelay, true}, {ip, {127, 0, 0, 1}}],
    {ok, L} = gen_tcp:listen(0, O),
    {ok, Port} = inet:port(L),
    {ok, C} = gen_tcp:connect({127, 0, 0, 1}, Port, O),
    {ok, S} = gen_tcp:accept(L),
    [begin
         ok = gen_tcp:send(C, <<0:800>>), {ok, B} = gen_tcp:recv(S, 100),
         ok = gen_tcp:send(S, B), {ok, B} = gen_tcp:recv(C, 100)
     end || _ <- lists:seq(1, 50)],
    [ok = gen_tcp:close(X) || X <- [C, S, L]];
work(udp) ->
    {ok, S} = gen_udp:open(0, [binary, {active, false}, {ip, {127, 0, 0, 1}}]),
    {ok, Port} = inet:port(S),
    [begin ok = gen_udp:send(S, {127, 0, 0, 1}, Port, <<"a">>), {ok, _} = gen_udp:recv(S, 0) end
     || _ <- lists:seq(1, 20)],
    gen_udp:close(S);
work(socket) ->
    {ok, S} = socket:open(inet, dgram, udp),
    ok = socket:bind(S, #{family => inet, addr => {127, 0, 0, 1}, port => 0}),
    {ok, A} = socket:sockname(S),
    ok = socket:sendto(S, <<"x">>, A),
    {ok, _} = socket:recvfrom(S),
    ok = socket:close(S);
work(ets) ->
    T = ets:new(t, [public, {write_concurrency, true}, {read_concurrency, true}]),
    down([spawn_monitor(fun() -> [ets:insert(T, {X, Y}) || X <- lists:seq(1, 200)] end)
          || Y <- [1, 2, 3]]),
    ets:delete(T);
work(named_table) ->
    ets:new(shared_globals, [named_table]), ets:insert(shared_globals, {1, 1}), ets:delete(shared_globals);
work(timer) ->
    R = erlang:send_after(1000, self(), x), erlang:start_timer(0, self(), y), erlang:cancel_timer(R),
    receive {timeout, _, _} -> ok end;
work(spawn) -> down([spawn_monitor(fun() -> ok end) || _ <- lists:seq(1, 100)]);
work(port) ->
    P = open_port({spawn, "cat"}, [binary, stream]),
    [begin port_command(P, <<"abc">>), receive {P, {data, _}} -> ok end end
     || _ <- lists:seq(1, 20)],
    port_close(P);
work(dirty) -> erts_debug:dirty_cpu(wait, 0), erts_debug:dirty_io(wait, 0);
work(unique) -> erlang:unique_integer([monotonic]), make_ref(), erlang:unique_integer();
work(binary) -> P = spawn(fun echo/0), P ! {self(), binary:copy(<<1>>, 1000)}, receive _ -> stop(P) end;
work(atom) ->
    A = list_to_atom("shared_globals_" ++ integer_to_list(erlang:unique_integer([positive]) rem 50000)),
    {A, _} = binary_to_term(term_to_binary({A, make_ref()}));
work(name) ->
    register(shared_globals_name, self()), shared_globals_name ! a, receive a -> ok end,
    unregister(shared_globals_name);
work(persistent) -> persistent_term:put(shared_globals, erlang:unique_integer());
work(monitor) -> P = spawn(fun echo/0), demonitor(monitor(process, P), [flush]), stop(P);
work(signal) ->
    P = spawn(fun echo/0), process_info(P, messages), is_process_alive(P),
    erlang:garbage_collect(P), stop(P);
work(time) ->
    os:timestamp(), erlang:timestamp(), erlang:apply(erlang, now, []), erlang:statistics(runtime),
    erlang:statistics(wall_clock);
work(link) -> P = spawn_link(fun() -> ok end), receive {'EXIT', P, _} -> ok end;
work(large) -> _ = lists:seq(1, 60000), _ = binary:copy(<<1>>, 3000000), erlang:memory();
work(code) ->
    Forms = [{attribute, 1, module, shared_globals_code}, {attribute, 1, export, [{f, 0}]},
             {function, 1, f, 0, [{clause, 1, [], [], [{atom, 1, ok}]}]}],
    {ok, M, B} = compile:forms(Forms, []),
    {module, M} = code:load_binary(M, "", B), ok = M:f(),
    code:delete(M), code:purge(M);
work(trace) ->
    P = spawn(fun echo/0), erlang:trace(P, true, [send, {tracer, self()}]), trips(P, 100),
    erlang:trace(P, false, [send]), stop(P), traced();
work(breakpoint) ->
    erlang:trace_pattern({lists, seq, 2}, true, [local]),
    erlang:trace_pattern({lists, seq, 2}, false, [local]);
work(count) ->
    erlang:processes(), erlang:ports(), erlang:statistics(reductions), erlang:statistics(io),
    erlang:statistics(run_queue), erlang:statistics(exact_reductions);
work(env) -> os:putenv("SHARED_GLOBALS", "1"), os:getenv(), os:unsetenv("SHARED_GLOBALS");
work(online) ->
    N = erlang:system_info(schedulers),
    erlang:system_flag(schedulers_online, N - 1), erlang:system_flag(schedulers_online, N),
    receive after 20 -> ok end;
work(wall_time) ->
    erlang:system_flag(scheduler_wall_time, true), erlang:statistics(scheduler_wall_time),
    erlang:system_flag(scheduler_wall_time, false).

traced() -> receive {trace, _, _, _, _} -> traced() after 0 -> ok end.
