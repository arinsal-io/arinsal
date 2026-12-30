%% Processes that link, monitor, send, exit, name themselves and set timers, one step after the
%% other: a main process tells an actor what to do and goes on when the step and all it caused is
%% over. What an actor finds in its queue then does not depend on the scheduling. (Processes that
%% run at the same time, checked against rules, are sig_fuzz.)
%%
%% The order rests on what erts guarantees: a signal is in the queue of a local process when the
%% call that sent it returns, and a process that ends tells its links, then its monitors in the
%% order they were made. The main process renews its monitors after each step, so theirs come last.
-module(fuzz_procs).
-export([program/2, support/0, main/2]).
-import(fuzz_gen, [r/1, pick/1, chance/1, choose/1, commas/1, s/2]).

program(_Seed, Name) ->
    N = 1 + r(3),
    Actors = [["fz", integer_to_list(I)] || I <- lists:seq(1, N)],
    put(actors, Actors),
    put(refs, []),
    put(aliases, []),
    put(links, []),
    %% Some trap exits from the start, or few live long.
    Trap = [{["T", A], A, "process_flag(trap_exit, true)"} || A <- Actors, chance(60)],
    Steps = [step(I) || I <- lists:seq(1, 4 + r(20))],
    {fuzz_gen:module(Name, ["main"], [main(Actors, Trap ++ Steps)], support()), #{trace => full}}.

main(Actors, Steps) ->
    ["main() ->\n    start([", commas(Actors), "]),\n    ",
     fuzz_gen:lines([[V, " = do(", A, ", fun() -> ", E, " end)"] || {V, A, E} <- Steps]
                    ++ [["End = finish()"], ["[", commas([V || {V, _, _} <- Steps] ++ ["End"]), "]"]]), ".\n"].

step(I) ->
    V = ["V", integer_to_list(I)],
    put(actor, pick(get(actors))),
    E = op(V),
    {V, get(actor), E}.

%% What an actor made is mostly undone by itself: another one gets an error or nothing.
by(Actor) -> chance(75) andalso put(actor, Actor).

link_() ->
    P = pick(get(actors)),
    put(links, [{get(actor), P} | get(links)]),
    ["link(", bad(["p(", P, ")"]), ")"].
unlink_() ->
    case get(links) of
        [_ | _] = L -> {A, P} = pick(L), by(A), ["unlink(p(", P, "))"];
        [] -> ["unlink(", bad(other()), ")"]
    end.

other() -> ["p(", pick(get(actors)), ")"].
msg() -> pick(["k1", "{k2, 1}", "hello", "[1, 2, 3]", "<<\"msg\">>", ["{m, ", integer_to_list(r(9)), "}"], "binary:copy(<<\"x\">>, 100)"]).
reason() -> pick(["normal", "kill", "killed", "k1", "{shutdown, k2}", "shutdown", "{k3, [1]}", "noproc"]).
bad(X) -> case chance(4) of true -> fuzz_gen:term(1); false -> X end.

%% The value of a step that gave a reference or an alias; most programs have one soon.
ref() -> case {chance(12), get(refs)} of {true, _} -> "far()"; {_, []} -> "make_ref()"; {_, L} -> made(L) end.
alias_() -> case get(aliases) of [] -> "alias()"; L -> ["v(", element(1, pick(L)), ")"] end.
made(L) -> {V, A} = pick(L), by(A), ["v(", V, ")"].
new_ref(V, E) -> put(refs, [{V, get(actor)} | get(refs)]), E.
new_alias(V, E) -> put(aliases, [{V, get(actor)} | get(aliases)]), new_ref(V, E).

monitor_opts() ->
    pick(["[]", "[{tag, k5}]", "[{alias, explicit_unalias}]", "[{alias, demonitor}]", "[{alias, reply_demonitor}]",
          "[{alias, reply_demonitor}, {tag, {k5, 1}}]", "[priority]", "[{alias, reply_demonitor}, priority]", "[k1]"]).

name() -> pick(["fz_name1", "fz_name2"]).

op(V) ->
    choose([{8, fun() -> [bad(other()), " ! ", msg()] end},
            {10, fun() -> "q()" end},
            {6, fun link_/0},
            {5, fun unlink_/0},
            {6, fun() -> new_ref(V, ["monitor(process, ", bad(pick([other(), other(), name()])), ")"]) end},
            {6, fun() -> new_alias(V, ["monitor(process, ", other(), ", ", monitor_opts(), ")"]) end},
            {5, fun() -> ["demonitor(", bad(ref()), pick([")", ", [flush])", ", [info])", ", [flush, info])", ", [k1])"])] end},
            {4, fun() -> new_alias(V, ["alias(", pick(["", "[reply]", "[explicit_unalias]", "[priority]", "[reply, priority]"]), ")"]) end},
            {3, fun() -> ["unalias(", bad(case get(aliases) of [] -> "alias()"; L -> made(L) end), ")"] end},
            {7, fun() -> ["erlang:send(", alias_(), ", ", msg(), pick([")", ")", ", [])", ", [priority])", ", [noconnect])"])] end},
            {5, fun() -> ["exit(", bad(other()), ", ", reason(), ")"] end},
            {1, fun() -> ["exit(", other(), ", ", reason(), ", [priority])"] end},
            {3, fun() -> ["exit(self(), ", reason(), ")"] end},
            {1, fun() -> ["die(", reason(), ")"] end},
            {4, fun() -> ["process_flag(trap_exit, ", bad(pick(["true", "false"])), ")"] end},
            {1, fun() -> pick(["process_flag(priority, high)", "process_flag(message_queue_data, off_heap)", "process_flag(message_queue_data, on_heap)",
                               "process_flag(max_heap_size, 0)", "process_flag(save_calls, 5)", "process_flag(k1, 1)", "process_flag(fullsweep_after, 0)"]) end},
            {3, fun() -> ["register(", bad(name()), ", ", pick(["self()", other()]), ")"] end},
            {2, fun() -> ["unregister(", bad(name()), ")"] end},
            {2, fun() -> ["n(whereis(", name(), "))"] end},
            {3, fun() -> [name(), " ! ", msg()] end},
            {4, fun() -> ["n(process_info(", bad(other()), ", ", bad(pick(["links", "monitors", "monitored_by", "trap_exit", "message_queue_len", "messages",
                                "registered_name", "priority", "[links, monitors, monitored_by]", "message_queue_data", "dictionary", "error_handler"])), "))"] end},
            {2, fun() -> ["is_process_alive(", other(), ")"] end},
            {3, fun() -> ["timers([", commas([integer_to_list(X) || X <- pick([[3, 1, 2], [2, 2, 1], [5, 1, 9, 7], [1], [4, 3, 2, 1]])]), "])"] end},
            {3, fun() -> new_ref(V, ["erlang:", pick(["send_after", "start_timer"]), "(10000000, ", bad(pick(["self()", other(), name()])), ", ", msg(), ")"]) end},
            {2, fun() -> new_ref(V, ["fired(", pick(["0", "1"]), ")"]) end},
            {2, fun() -> ["named(", pick(["send_after", "start_timer"]), ", ", pick(["0", "1"]), ", ", name(), ", ", msg(), ")"] end},
            {4, fun() -> left(["erlang:", pick(["cancel_timer", "read_timer"]), "(", bad(ref()), ")"]) end},
            {5, fun() -> left(["erlang:", pick(["cancel_timer", "cancel_timer", "read_timer"]), "(", bad(ref()), ", ",
                          pick(["[]", "[{async, true}]", "[{info, false}]", "[{async, true}, {info, false}]", "[{async, false}]", "[k1]"]), ")"]) end},
            {2, fun() -> ["receive ", pick(["hello", "{k2, X}", "[_ | X]", "X"]), " -> ", "n(got) after ", pick(["0", "1"]), " -> none end"] end},
            {2, fun() -> ["child(fun() -> ", pick(["exit(k1)", "ok", "error(k2)", "exit(normal)", "exit(kill)", "throw(k3)", "exit(self(), kill), receive after infinity -> ok end"]), " end, ",
                          pick(["[monitor]", "[link, monitor]", "[{monitor, [{tag, k4}]}]", "[monitor, {priority, high}]", "[monitor, k1]"]), ")"] end},
            {1, fun() -> ["suspended(", other(), ")"] end},
            {1, fun() -> ["erlang:garbage_collect(", bad(other()), ")"] end},
            {1, fun() -> ["ets:new(t, [public, {heir, ", other(), ", ", msg(), "}])"] end},
            {1, fun() -> ["call(", other(), ")"] end}]).

%% The time left on a timer depends on the clock: no value, and no argument that a trace shows.
left(Call) -> ["(fun() -> case ", Call, " of T when is_integer(T), T > 0 -> some; T -> T end end)()"].

support() ->
"%% The processes `Names`, each waiting for what to do.
start(Names) ->
    Pids = #{N => element(1, spawn_monitor(fun() -> actor() end)) || N <- Names},
    put(names, Names), put(pids, Pids),
    [begin put(N, {P, monitor(process, P)}), P ! {'$names', Pids} end || N := P <- Pids],
    settle().

%% Its other messages stay in the queue. A step may go on in another function, which calls
%% `actor/0` again, until `leave`.
actor() ->
    receive
        {'$names', Pids} -> put(pids, Pids), actor();
        {'$do', From, F} -> From ! {'$done', self(), t(F)}, actor();
        {'$ping', From} -> From ! {'$pong', self()}, actor();
        {'$enter', From, F} -> From ! {'$done', self(), entered}, put(last, t(F)), actor();
        {'$leave', From} -> From ! {'$done', self(), left}, left
    end.

do(N, F) -> step(N, {'$do', self(), F}).
enter(N, F) -> step(N, {'$enter', self(), F}).
leave(N) -> step(N, {'$leave', self()}).

step(N, What) ->
    case get(N) of
        dead -> dead;
        {P, M} ->
            P ! What,
            R = receive
                {'$done', P, X} -> n(X, names());
                {'DOWN', M, _, _, Why} -> put(N, dead), {died, n(Why, names())}
            end,
            [R | settle()]
    end.

%% Until every signal of the step has done its work: who ended through it. Who answers in a round
%% in which nobody ended has nothing before it in its queue; only then the monitors are renewed.
settle() ->
    case [{N, Why} || N <- get(names), get(N) =/= dead, {down, Why} <- [ping(N)]] of
        [] -> [renew(N) || N <- get(names), get(N) =/= dead], [];
        Down -> Down ++ settle()
    end.

ping(N) ->
    {P, M} = get(N),
    P ! {'$ping', self()},
    receive
        {'$pong', P} -> alive;
        {'DOWN', M, _, _, Why} -> put(N, dead), {down, n(Why, names())}
    end.

renew(N) ->
    {P, M} = get(N),
    put(N, {P, monitor(process, P)}),
    demonitor(M, [flush]).

%% What is left in the queues, then the end of all.
finish() ->
    Left = [{N, do(N, fun() -> [get(last), q()] end)} || N <- get(names)],
    [begin exit(P, kill), settle() end || N <- get(names), {P, _} <- [get(N)]],
    Left.

names() -> case get(pids) of undefined -> #{}; Pids -> #{P => N || N := P <- Pids} end.
p(N) -> maps:get(N, get(pids)).

%% The names of the actors for their pids; other identifiers have none.
n(X) -> n(X, names()).
n(X, Names) when is_pid(X) -> maps:get(X, Names, pid);
n([H | T], Names) -> [n(H, Names) | n(T, Names)];
n(X, Names) when is_tuple(X) -> list_to_tuple(n(tuple_to_list(X), Names));
n(X, _) -> X.

%% The queue, taken out.
q() ->
    receive X when element(1, X) =/= '$do', element(1, X) =/= '$ping' -> [n(X) | q()]; X when not is_tuple(X); X =:= {} -> [n(X) | q()] after 0 -> [] end.

die(Reason) -> spawn(fun() -> ok end), exit(self(), k0), exit(Reason).

%% Timers that end in the order of their times, however long it took to set them.
%% (Their base is no argument of a function: a trace would show the clock.)
timers(Ts) ->
    put(base, erlang:monotonic_time(millisecond) + 20),
    Refs = [erlang:send_after(get(base) + T, self(), {timer, T}, [{abs, true}]) || T <- Ts],
    case erlang:monotonic_time(millisecond) < erase(base) of
        true -> [receive {timer, T} -> T end || _ <- Ts];
        false ->
            _ = [erlang:cancel_timer(R) =:= false andalso receive {timer, _} -> ok end || R <- Refs],
            timers(Ts)
    end.

%% A timer that is over.
fired(T) -> R = erlang:start_timer(T, self(), over), receive {timeout, R, over} -> R end.

%% A timer whose message goes to a name, waited for by the process that has it.
named(Set, T, Name, Msg) ->
    _ = try register(Name, self()) catch error:badarg -> taken end,
    case whereis(Name) =:= self() of
        true ->
            R = erlang:Set(T, Name, Msg),
            receive {timeout, R, X} -> {timeout, n(X)}; X when Set =:= send_after, X =:= Msg -> n(X) after 2000 -> lost end;
        false -> case erlang:cancel_timer(erlang:Set(10000000, Name, Msg)) of L when is_integer(L), L > 0 -> some; L -> L end
    end.

%% A reference of another node.
far() -> binary_to_term(<<131, 90, 3:16, 119, 3, \"n@h\", 1:32, 1:32, 2:32, 3:32>>).

child(F, Opts) ->
    {P, M} = spawn_opt(F, Opts),
    receive D when element(2, D) =:= M, element(4, D) =:= P -> setelement(4, D, child) end.

%% Suspended, a process gets signals and does nothing.
suspended(P) when P =:= self() -> self;
suspended(P) ->
    true = erlang:suspend_process(P),
    P ! {'$ping', self()},
    None = receive {'$pong', P} -> pong after 5 -> none end,
    true = erlang:resume_process(P),
    None =:= none andalso receive {'$pong', P} -> ok end,
    None.

%% A call as gen_server makes it.
call(P) when P =:= self() -> self;
call(P) ->
    M = monitor(process, P, [{alias, reply_demonitor}]),
    P ! {'$do', M, fun() -> replied end},
    receive {'$done', P, X} -> X; {'DOWN', M, _, _, Why} -> Why end.
\n".
