%% A process that receives in a random but reproducible way from a queue that others fill:
%% what it got, and what was left in which order, is the same on every runtime.
-module(selective_receive_random).
-export([run/2, traced/2]).

run(Seed, Steps) ->
    {_, M} = spawn_monitor(fun() -> exit({log, script(Seed, Steps)}) end),
    receive {'DOWN', M, process, _, {log, L}} -> erlang:phash2(L); {'DOWN', M, process, _, R} -> R end.

%% The same with a tracer: the messages in the order in which they were taken in.
traced(Seed, Steps) ->
    Self = self(),
    Tracer = spawn_link(fun() -> collect(Self, 0, 0) end),
    {P, M} = spawn_monitor(fun() -> receive go -> ok end, exit({log, script(Seed, Steps)}) end),
    1 = erlang:trace(P, true, ['receive', {tracer, Tracer}]),
    P ! go,
    L = receive {'DOWN', M, process, _, {log, X}} -> X; {'DOWN', M, process, _, R} -> R end,
    D = erlang:trace_delivered(P),
    receive {trace_delivered, P, D} -> ok end,
    Tracer ! stop,
    receive {Tracer, N, H} -> {erlang:phash2(L), N, H} end.
collect(To, N, H) ->
    receive {trace, _, 'receive', T} -> collect(To, N + 1, erlang:phash2({H, plain(T)})); stop -> To ! {self(), N, H} end.

script(Seed, Steps) ->
    rand:seed(exsss, Seed),
    put(n, 0),
    put(prio, erlang:alias([priority])),
    put(helper, spawn_link(fun helper/0)),
    %% In one expression, `[step(..) || ..] ++ [left()]`, the compiler has left() run first.
    Done = [step(rand:uniform(14)) || _ <- lists:seq(1, Steps)],
    Done ++ [left()].

n() -> put(n, get(n) + 1).
key() -> pick([1, 1.0, a, {x, rand:uniform(3)}, {b_var, rand:uniform(3)}, <<"abc">>, [1, 2], #{k => 1}, "abc", 1 bsl 70]).
pick(L) -> lists:nth(rand:uniform(length(L)), L).
copy(X) -> binary_to_term(term_to_binary(X)).

step(1) -> [self() ! {msg, key(), n()} || _ <- lists:seq(1, rand:uniform(30))], sent;
%% They are taken in at once: until then a receive finds what stood in the queue before them, or
%% them, if the process was scheduled out in between.
step(2) -> [erlang:send(get(prio), {msg, key(), {prio, n()}}, [priority]) || _ <- lists:seq(1, rand:uniform(4))],
           receive never -> never after 0 -> prio end;
step(3) -> K = key(), take(K);
step(4) -> K = copy(key()), [take(K), take(K)];
step(5) -> receive {msg, _, N} when is_integer(N), N rem 7 =:= 3 -> {seven, N} after 0 -> none end;
step(6) -> receive X -> plain(X) after 0 -> empty end;
%% The reply comes behind messages of others, and is waited for with a marker.
step(7) -> call(rand:uniform(40), 0);
step(8) -> call(rand:uniform(5), 5);
step(9) ->
    %% Two references are waited for in the order in which they were not made.
    A = monitor(process, get(helper)), B = make_ref(),
    self() ! {msg, z, n()}, self() ! {B, second}, get(helper) ! {self(), A, 3, 0, n()},
    X = receive {B, Y} -> Y end,
    Z = receive {A, V} -> V; {'DOWN', A, _, _, R} -> R end,
    demonitor(A, [flush]), {X, Z};
step(10) -> R = make_ref(), receive {R, _} -> wrong after 0 -> none end;
step(11) -> R = make_ref(), receive {R, _} -> wrong after 1 -> timeout end;
step(12) -> {_, L} = process_info(self(), message_queue_len), L;
step(13) -> {_, L} = process_info(self(), messages), [plain(X) || X <- L];
step(14) ->
    %% A receive inside of the guardless loop of another one, and a collection between.
    F = fun F(0) -> []; F(N) -> receive {msg, {x, I}, M} -> garbage_collect(), [{I, M} | F(N - 1)] after 0 -> [] end end,
    F(4).

take(K) -> receive {msg, K, N} -> {K, N} after 0 -> {no, K} end.

call(Noise, Prio) ->
    R = monitor(process, get(helper), [{alias, reply_demonitor}]),
    [self() ! {msg, own, n()} || _ <- lists:seq(1, 3)],
    get(helper) ! {self(), R, Noise, Prio, get(n)},
    put(n, get(n) + Noise + Prio),
    receive {R, X} -> X; {'DOWN', R, _, _, W} -> W end.

%% The queue at the end, taken out one by one.
left() -> receive X -> [plain(X) | left()] after 0 -> [] end.
plain({R, X}) when is_reference(R) -> {ref, X};
plain({'DOWN', _, _, _, X}) -> {down, X};
plain({P, R, N, X, Y}) when is_pid(P), is_reference(R) -> {request, N, X, Y};
plain(X) -> X.

helper() ->
    receive
        {From, Ref, Noise, Prio, N} ->
            [From ! {msg, pick_key(I), N + I} || I <- lists:seq(1, Noise)],
            [From ! {msg, prio, N + Noise + I} || I <- lists:seq(1, Prio)],
            From ! {Ref, {reply, N}},
            helper()
    end.
pick_key(I) -> element(1 + I rem 4, {1, {x, 2}, {b_var, 1}, <<"abc">>}).
