%% Random processes that send each other signals, checked against rules that hold for every legal
%% order of events. The same module runs on `erl` 29.1.1 and on Arinsal; a rule `erl` breaks is a
%% wrong rule.
%%
%% A round is made from a seed: 2 to 8 actors, each with its own random stream of operations, and
%% a chaos process that traces, suspends, inspects, collects and reloads code meanwhile and
%% takes schedulers offline. Actors that die are replaced. The scheduling is the runtime's, so a seed
%% names the operations and not the interleaving: run a seed again to look for a rare one.
%%
%% Rules (docs/runtime/direct-signals.md, process-locks.md, receive-timers.md):
%%  - messages and exit signals of a pair arrive in the order sent, each exactly once, unchanged;
%%  - a DOWN or EXIT comes behind all messages of its sender, once for each monitor and link, and
%%    never after a demonitor with flush or an unlink;
%%  - an alias takes what is sent while it is active and nothing after it ended; `reply` takes one;
%%  - `after T` is not early; `after 0` sees what was sent before; a canceled timer is silent;
%%  - no process sleeps while a message it waits for is in its queue (the watchdog);
%%  - links and monitors have both halves when all is quiet.
%%
%% usage: erl -noshell -pa EBIN -run sig_fuzz main FROM COUNT [SECONDS [erl]]
%% Runs COUNT seeds from FROM on, or as many as fit into SECONDS. Prints `violation` lines and a
%% summary, and halts with 0 only without a violation. `run.sh` beside this file runs it for long.
%%
%% `erl` leaves out what `erl` 29.1.1 does wrong and Arinsal does not:
%%  - a process suspended in a `receive ... after T` with less than a millisecond of T left never
%%    times out (erl_hl_timer.c, erts_resume_paused_proc_timer);
%%  - a send_after timer that has just sent its message is held by a suspend, and its message comes
%%    twice or as some other term (erl_hl_timer.c, erts_pause_bif_timers);
%%  - a dirty call made while dirty schedulers go offline may wait for the next dirty call
%%    (erl_process.c, wake_dirty_scheduler).
-module(sig_fuzz).
-compile([nowarn_deprecated_catch, {no_auto_import, [round/1]}]).
-export([main/1, setup/1, round/1, actor/4, hibernated/1, sink/0, dirty_hog/0]).

-define(MAXU, 96).
-define(CELLS, 4).
-define(SENT, 0).
-define(DONE, 1).
-define(RCV, 2).
-define(LINK, 3).
-define(HANG, 60000).
%% Suspends in this round, and an emulator on which they lose timeouts.
-define(SUSPENDS, (get(suspends) =:= true)).

-record(s, {u, slot, c, n, ops,
            rcv = #{},          % U => messages and exit signals taken from U
            mons = #{},         % Ref => {U, Pid, Priority}
            als = #{},          % Id => {Alias, Mode, Next}
            linked = #{},       % Pid => {U, Priority}: links this actor made
            exited = #{},       % Pid => number of EXIT of a link that came
            links = #{},        % Pid => number of link/1 calls since the last unlink
            tms = #{},          % Id => open
            down = #{},         % U => dead, seen by a DOWN or EXIT
            trap = true,
            susp = false,       % ?SUSPENDS
            quiet = false}).

main([From0, Count0 | Rest]) ->
    From = list_to_integer(From0),
    Count = list_to_integer(Count0),
    Until = case Rest of
                [S | _] -> erlang:monotonic_time(second) + list_to_integer(S);
                [] -> infinity
            end,
    setup(lists:member("erl", Rest)),
    {Done, Bad} = rounds(From, From + Count, Until, 0, 0),
    Cov = lists:sort(ets:tab2list(sf_cov)),
    io:format("coverage ~w~nrounds=~w violations=~w~n", [Cov, Done, Bad]),
    halt(case Bad of 0 -> 0; _ -> 1 end).

%% Before the first round of a node; `Avoid` leaves out what `erl` does wrong.
setup(Avoid) ->
    persistent_term:put(sf_avoid, Avoid),
    erts_debug:set_internal_state(available_internal_state, true),
    ets:new(sf_cov, [public, named_table, {write_concurrency, true}]).

rounds(Seed, End, _, Done, Bad) when Seed >= End -> {Done, Bad};
rounds(Seed, End, Until, Done, Bad) ->
    case Until =/= infinity andalso erlang:monotonic_time(second) >= Until of
        true -> {Done, Bad};
        false ->
            Vs = round(Seed),
            [io:format("violation seed=~w ~0p~n", [Seed, V]) || V <- lists:sublist(Vs, 12)],
            case Vs of
                [] -> rounds(Seed + 1, End, Until, Done + 1, Bad);
                _ ->
                    case lists:any(fun is_hang/1, Vs) of
                        true -> {Done + 1, Bad + length(Vs)};
                        false -> rounds(Seed + 1, End, Until, Done + 1, Bad + length(Vs))
                    end
            end
    end.

is_hang({hang, _}) -> true;
is_hang(_) -> false.

cov(What) -> ets:update_counter(sf_cov, What, 1, {What, 0}).

%%% One round

round(Seed) ->
    _ = rand:seed(exsss, {Seed, 17, 4711}),
    Me = self(),
    Ref = make_ref(),
    {P, M} = spawn_monitor(fun() -> process_flag(trap_exit, true), Me ! {Ref, director(Seed)} end),
    receive
        {Ref, Vs} -> receive {'DOWN', M, process, P, _} -> Vs end;
        {'DOWN', M, process, P, Why} -> [{director, Why}]
    after 4 * ?HANG ->
        Items = [status, current_stacktrace, message_queue_len],
        {links, Ls} = process_info(P, links),
        Stuck = {director, process_info(P, Items), [process_info(L, Items) || L <- Ls, is_pid(L)],
                 erlang:system_info(schedulers_state), erlang:system_info(multi_scheduling)},
        io:format("violation ~0p~n", [{hang, Stuck}]),
        halt(1)
    end.

director(Seed) ->
    _ = rand:seed(exsss, {Seed, 1, 2}),
    N = 1 + rand:uniform(7),
    Ops = pick([30, 100, 300, 800]),
    Suspends = rand:uniform(3) =:= 1,
    Offline = rand:uniform(2) =:= 1,
    Reg = ets:new(sf_reg, [public, named_table, {read_concurrency, true}]),
    register(sf_report, self()),
    _ = Offline andalso erlang:system_flag(schedulers_online, pick_online()),
    C = counters:new(?MAXU * ?MAXU * ?CELLS + 2 * ?MAXU, [atomics]),
    ets:insert(Reg, [{next, 0}, {suspends, Suspends}, {offline, Offline}]),
    case rand:uniform(8) of 1 -> storm(); 2 -> link_pairs(); 3 -> buffer_bursts(); _ -> ok end,
    Slots = lists:seq(1, N),
    Hogs = [spawn_link(fun() -> hog(rand:uniform(3)) end) || _ <- lists:seq(1, pick([0, 0, 0, 1, 1, 4]))],
    Sink = spawn_link(?MODULE, sink, []),
    Actors = maps:from_list([start_actor(Slot, C, N, Ops, Seed) || Slot <- Slots]),
    Chaos = [spawn_link(fun() -> chaos_start(Seed + K * 1000003, N, Sink) end)
             || K <- lists:seq(1, pick([0, 1, 1, 2]))],
    Dog = spawn_link(fun() -> watchdog(C, #{}) end),
    {Live, Vs0} = supervise(Actors, C, N, Ops, Seed, 0, []),
    [begin Ch ! stop, receive {chaos_done, Ch} -> ok after ?HANG -> report({hang, {chaos, process_info(Ch, [status, current_stacktrace, message_queue_len])}, system_states(), states()}) end end || Ch <- Chaos],
    [begin unlink(H), exit(H, kill) end || H <- Hogs],
    _ = erlang:system_flag(schedulers_online, erlang:system_info(schedulers)),
    Vs1 = finish(Live, C, Vs0),
    unlink(Dog), exit(Dog, kill),
    unlink(Sink), exit(Sink, kill),
    unregister(sf_report),
    ets:delete(Reg),
    lists:reverse(more_reports(Vs1)).

more_reports(Vs) ->
    receive {report, V} -> more_reports([V | Vs]) after 0 -> Vs end.

pick_online() ->
    Max = erlang:system_info(schedulers),
    case rand:uniform(3) of 1 -> 1; 2 -> Max; 3 -> rand:uniform(Max) end.

start_actor(Slot, C, N, Ops, Seed) ->
    U = ets:update_counter(sf_reg, next, 1),
    Opts = [monitor, {max_heap_size, #{size => 4000000, kill => true, error_logger => false}}]
        ++ pick([[], [], [{message_queue_data, off_heap}]])
        ++ pick([[], [], [], [{priority, high}], [{priority, low}]])
        ++ pick([[], [{fullsweep_after, 0}], [{min_heap_size, 5000}]]),
    {Pid, Ref} = spawn_opt(?MODULE, actor, [{Slot, U}, C, N, {Ops, Seed}], Opts),
    ets:insert(sf_reg, [{{slot, Slot}, Pid, U}, {{pid, Pid}, U}, {{u, U}, Pid, Slot}]),
    Pid ! registered,
    {Ref, {Slot, U, Pid}}.

%% Until every live actor has done its operations.
supervise(Actors, C, N, Ops, Seed, Quiet, Vs) when Quiet =:= map_size(Actors) ->
    _ = {C, N, Ops, Seed},
    {Actors, Vs};
supervise(Actors, C, N, Ops, Seed, Quiet, Vs) ->
    receive
        {report, {hang, _} = V} -> {Actors, [V | Vs]};
        {report, V} -> supervise(Actors, C, N, Ops, Seed, Quiet, [V | Vs]);
        {quiet, _} -> supervise(Actors, C, N, Ops, Seed, Quiet + 1, Vs);
        {'EXIT', _, Why} when Why =/= normal ->
            supervise(Actors, C, N, Ops, Seed, Quiet, [{helper, Why} | Vs]);
        {'DOWN', Ref, process, _, Why} ->
            #{Ref := {Slot, U, _}} = Actors,
            Rest = maps:remove(Ref, Actors),
            Vs1 = case legal_death(Why) of true -> Vs; false -> [{died, U, Why} | Vs] end,
            %% A quiet one that dies was counted.
            Quiet1 = case counters:get(C, state_ix(U)) of 1 -> Quiet - 1; _ -> Quiet end,
            case ets:lookup_element(sf_reg, next, 2) < ?MAXU - 1 of
                true ->
                    {Ref1, A} = start_actor(Slot, C, N, Ops, Seed),
                    supervise(Rest#{Ref1 => A}, C, N, Ops, Seed, Quiet1, Vs1);
                false ->
                    supervise(Rest, C, N, Ops, Seed, Quiet1, Vs1)
            end
    after ?HANG * 4 -> {Actors, [{hang, supervise} | Vs]}
    end.

legal_death(killed) -> true;
legal_death(noproc) -> true;
legal_death({dead, _}) -> true;
legal_death({x, _, _, _}) -> true;
legal_death(normal) -> true;
legal_death(_) -> false.

%% All operations are done: the live actors check what they got against what was sent, then
%% leave one after the other, checked by the rest.
finish(Actors, C, Vs) ->
    case lists:any(fun is_hang/1, Vs) of
        true ->
            [exit(P, kill) || {_, _, P} <- maps:values(Actors)],
            Vs;
        false -> finish1([{R, A} || {R, A} <- maps:to_list(Actors)], C, verify(Actors, Vs))
    end.

finish1([], _, Vs) -> Vs;
finish1([{Ref, {_, U, Pid}} | Rest], C, Vs) ->
    Pid ! {leave, U},
    Vs1 = receive
              {'DOWN', Ref, process, Pid, {dead, U}} -> Vs;
              {'DOWN', Ref, process, Pid, killed} -> Vs;
              {'DOWN', Ref, process, Pid, Why} -> [{left, U, Why} | Vs]
          after ?HANG -> [{hang, {leave, U}} | Vs]
          end,
    finish1(Rest, C, verify(maps:from_list(Rest), Vs1)).

verify(Actors, Vs) ->
    L = [{P, U} || {_, U, P} <- maps:values(Actors)],
    [P ! {verify, self()} || {P, _} <- L],
    Vs1 = lists:foldl(fun({P, U}, A) ->
                              case verified(P, erlang:monotonic_time(millisecond) + ?HANG * 2) of
                                  [] -> A;
                                  hang -> [{hang, {verify, U}} | A];
                                  V -> [{unverified, U, V} | A]
                              end
                      end, Vs, L),
    halves([P || {P, _} <- L]) ++ Vs1.

%% One may still be killed by a signal sent before all was quiet.
verified(P, Until) ->
    receive {verified, P, V} -> V
    after 200 ->
            case {is_process_alive(P), erlang:monotonic_time(millisecond) > Until} of
                {false, _} -> receive {verified, P, V} -> V after 0 -> [] end;
                {true, true} -> hang;
                _ -> verified(P, Until)
            end
    end.

%% Both halves of each link and monitor between live processes.
halves(Ps) ->
    Info = maps:from_list([{P, maps:from_list(I)}
                           || P <- Ps, I <- [process_info(P, [links, monitors, monitored_by])],
                              is_list(I)]),
    [{half_link, P, Q} || {P, #{links := Ls}} <- maps:to_list(Info), Q <- Ls,
                          is_map_key(Q, Info), not lists:member(P, maps:get(links, maps:get(Q, Info)))]
    ++ [{half_monitor, P, Q}
        || P <- Ps, Q <- Ps, is_map_key(P, Info), is_map_key(Q, Info),
           length([x || {process, X} <- maps:get(monitors, maps:get(P, Info)), X =:= Q])
               =/= length([x || X <- maps:get(monitored_by, maps:get(Q, Info)), X =:= P])].

report(V) -> catch sf_report ! {report, V}.

%% An actor that made no step for long, although it was sent more than it took.
watchdog(C, Seen) ->
    timer:sleep(1000),
    Seen1 = lists:foldl(
              fun(U, Acc) ->
                      Beat = counters:get(C, beat_ix(U)),
                      Due = lists:sum([counters:get(C, ix(F, U, ?DONE)) - counters:get(C, ix(F, U, ?RCV))
                                       || F <- lists:seq(1, ?MAXU - 1)]),
                      case Seen of
                          #{U := {Beat, K}} when Due > 0, K >= 30 ->
                              [{_, P, _}] = ets:lookup(sf_reg, {u, U}),
                              case process_info(P, status) of
                                  {status, waiting} -> report({hang, {asleep, U, P, Due, states()}});
                                  _ -> ok
                              end,
                              Acc;
                          #{U := {Beat, K}} when Due > 0 -> Acc#{U => {Beat, K + 1}};
                          _ -> Acc#{U => {Beat, 0}}
                      end
              end, #{}, lists:seq(1, min(?MAXU - 1, ets:lookup_element(sf_reg, next, 2)))),
    watchdog(C, Seen1).

states() ->
    [{U, P, process_info(P, [status, message_queue_len, current_function, suspending])}
     || {{slot, _}, P, U} <- ets:tab2list(sf_reg)].

%% The processes that code loading waits for.
system_states() ->
    [{N, process_info(whereis(N), [status, current_stacktrace, message_queue_len, messages])}
     || N <- [code_server, erts_code_purger]]
        ++ [{P, I} || P <- processes(), {initial_call, {M, _, _}} <- [process_info(P, initial_call)],
                      M =:= erts_literal_area_collector orelse M =:= erts_dirty_process_signal_handler,
                      I <- [process_info(P, [status, current_stacktrace, message_queue_len, messages])]].

hog(1) -> hog_loop(0);
hog(2) -> timer:sleep(1), hog_loop1(20000), hog(2);
hog(3) -> _ = [spawn(fun() -> hog_loop1(rand:uniform(3000)) end) || _ <- lists:seq(1, 20)],
          timer:sleep(rand:uniform(3)), hog(3).
hog_loop(N) -> hog_loop(N + 1).
hog_loop1(0) -> ok;
hog_loop1(N) -> hog_loop1(N - 1).

avoid() -> persistent_term:get(sf_avoid, false).

dirty_cpu(Ms) ->
    case avoid() andalso ets:lookup_element(sf_reg, offline, 2) of
        true -> ok;
        false -> erts_debug:dirty_cpu(wait, Ms), cov(dirty)
    end.

dirty_hog() -> dirty_cpu(1).

sink() -> receive _ -> sink() end.

%%% Shared counters

ix(From, To, What) -> (From * ?MAXU + To) * ?CELLS + What + 1.
beat_ix(U) -> ?MAXU * ?MAXU * ?CELLS + U + 1.
state_ix(U) -> ?MAXU * ?MAXU * ?CELLS + ?MAXU + U.

bump(#s{c = C, u = U}, To, What) -> counters:add(C, ix(U, To, What), 1).
get_c(C, From, To, What) -> counters:get(C, ix(From, To, What)).

%%% An actor

actor({Slot, U}, C, N, {Ops, Seed}) ->
    _ = rand:seed(exsss, {Seed, Slot, U}),
    process_flag(trap_exit, true),
    receive registered -> ok end,
    put(suspends, avoid() andalso ets:lookup_element(sf_reg, suspends, 2)),
    case process_info(self(), message_queue_data) of
        {_, off_heap} -> force_buffers();
        _ -> ok
    end,
    loop(#s{u = U, slot = Slot, c = C, n = N, ops = Ops, susp = get(suspends)}).

%% The parallel signal buffers contention would install.
force_buffers() ->
    case rand:uniform(2) of
        1 -> _ = (catch erts_debug:set_internal_state(proc_sig_buffers, true)), cov(buffers);
        2 -> ok
    end.

beat(#s{c = C, u = U}) -> counters:add(C, beat_ix(U), 1).

loop(#s{ops = 0, quiet = false} = S0) ->
    process_flag(trap_exit, true),
    S = S0#s{trap = true},
    counters:put(S#s.c, state_ix(S#s.u), 1),
    sf_report ! {quiet, S#s.u},
    loop(S#s{quiet = true});
loop(#s{quiet = true} = S) ->
    beat(S),
    receive M -> loop(handle(M, S)) end;
loop(#s{ops = Ops} = S) ->
    beat(S),
    loop(op(rand:uniform(46), S#s{ops = Ops - 1})).

op(I, S) when I =< 8 -> with_peer(S, fun send_run/3);
op(I, S) when I =< 14 -> take(S, pick([0, 0, 1, 1, 2, 3, 5, 10]), pick([1, 1, 3, 20]));
op(I, S) when I =< 16 -> drain(S);
op(17, S) -> with_peer(S, fun do_monitor/3);
op(18, S) -> with_peer(S, fun do_monitor/3);
op(19, S) -> do_demonitor(S);
op(20, S) -> do_demonitor(S);
op(21, S) -> with_peer(S, fun do_link/3);
op(22, S) -> with_peer(S, fun do_link/3);
op(23, S) -> do_unlink(S);
op(I, S) when I =< 28 -> with_peer(S, fun do_call/3);
op(I, S) when I =< 31 -> with_peer(S, fun do_alias/3);
op(32, S) -> do_unalias(S);
op(33, S) -> with_peer(S, fun do_exit2/3);
op(34, S) -> do_timer(S);
op(35, S) -> do_cancel(S);
op(36, S) -> busy(rand:uniform(6000)), S;
op(37, S) -> erlang:yield(), S;
op(38, S) -> bare_wait(S, pick([0, 1, 1, 2, 4]));
op(39, S) -> odd(rand:uniform(14), S);
op(40, S) -> self_op(rand:uniform(4), S);
op(41, S) -> seen_before_wait(S);
op(42, S) -> from_one(S);
op(43, S) -> with_peer(S, fun spawn_sender/3);
op(44, S) -> with_peer(S, fun do_call/3);
op(45, S) -> with_peer(S, fun ping_pong/3);
op(46, S) -> odd(rand:uniform(14), S).

with_peer(#s{slot = Slot, n = N} = S, F) ->
    case rand:uniform(N) of
        Slot -> S;
        Other ->
            case ets:lookup(sf_reg, {slot, Other}) of
                [{_, Pid, U}] -> F(Pid, U, S);
                [] -> S
            end
    end.

%% No more than some hundred messages wait for one receiver.
room(#s{c = C, u = U}, To) ->
    get_c(C, U, To, ?SENT) - get_c(C, U, To, ?RCV) < 150.

send_run(Pid, To, S) ->
    [send1(Pid, To, S) || _ <- lists:seq(1, pick([1, 1, 1, 2, 5, 40])), room(S, To)],
    S.

send1(Pid, To, S) -> send1(Pid, To, S, payload()).
send1(Pid, To, #s{c = C, u = U} = S, Payload) ->
    bump(S, To, ?SENT),
    Seq = get_c(C, U, To, ?SENT),
    M = {m, U, Seq, erlang:phash2(Payload), Payload},
    case rand:uniform(4) of
        1 -> ok = erlang:send(Pid, M, [nosuspend]);
        2 -> ok = erlang:send(Pid, M, [noconnect]);
        _ -> Pid ! M
    end,
    bump(S, To, ?DONE).

%% One receive at a time that takes whatever comes first, with a timeout.
take(S, _, 0) -> S;
take(S, T, K) ->
    T0 = erlang:monotonic_time(),
    receive
        M -> take(handle(M, S), T, K - 1)
    after timed(T) ->
            not_early(T0, T, S),
            cov(timeout),
            S
    end.

%% The timeout of a receive that a `wake` ends when it must not have one.
timed(T) when T =:= 0; T =:= infinity -> T;
timed(T) ->
    case ?SUSPENDS of
        true -> Me = self(), _ = spawn(fun() -> receive after T -> Me ! {wake, timed} end end), infinity;
        false -> T
    end.

not_early(T0, T, #s{u = U}) ->
    Took = erlang:monotonic_time() - T0,
    case Took >= erlang:convert_time_unit(T, millisecond, native) of
        true -> ok;
        false -> report({early, U, T, Took})
    end.

bare_wait(S, T) ->
    case T > 0 andalso ?SUSPENDS of
        true -> _ = timed(T), receive {wake, timed} -> S end;
        false -> bare_wait1(S, T)
    end.
bare_wait1(S, T) ->
    T0 = erlang:monotonic_time(),
    receive after T -> ok end,
    not_early(T0, T, S),
    S.

%% Timeouts that may fire at the moment their receiver goes to wait again after a message that does
%% not match. The messages of a wait come in one burst and then no more, so that a process whose
%% timeout was lost stays asleep.
storm() ->
    Ps = [spawn_monitor(fun() ->
                            Me = self(),
                            storm_waits(spawn_link(fun() -> storm_noise(Me) end), 200)
                        end) || _ <- lists:seq(1, 2 + erlang:system_info(schedulers_online))],
    await(Ps, storm).

await(Ps, What) ->
    End = erlang:monotonic_time(millisecond) + ?HANG,
    [receive {'DOWN', M, process, P, normal} -> ok;
             {'DOWN', M, process, P, Why} -> report({What, Why})
     after max(0, End - erlang:monotonic_time(millisecond)) ->
         report({hang, {What, process_info(P, [status, message_queue_len, current_function])}}),
         exit(P, kill)
     end || {P, M} <- Ps],
    cov(What).

storm_waits(Noise, 0) -> unlink(Noise), exit(Noise, kill);
storm_waits(Noise, N) ->
    Noise ! go,
    receive never -> ok after 1 -> ok end,
    storm_drain(),
    storm_waits(Noise, N - 1).

storm_drain() -> receive noise -> storm_drain() after 0 -> ok end.

storm_noise(Pid) ->
    receive go -> ok end,
    storm_until(erlang:monotonic_time(microsecond) + rand:uniform(1800)),
    [begin Pid ! noise, busy(rand:uniform(100)) end || _ <- lists:seq(1, rand:uniform(30))],
    storm_noise(Pid).

storm_until(T) ->
    case erlang:monotonic_time(microsecond) < T of true -> storm_until(T); false -> ok end.

%% Bursts of several senders into the parallel buffers of one receiver, and then no more: the last
%% message of a burst may reach a buffer the receiver has just emptied, and has to wake it.
buffer_bursts() ->
    await([spawn_monitor(fun buffer_receiver/0) || _ <- lists:seq(1, 2)], buffer_bursts).

buffer_receiver() ->
    process_flag(message_queue_data, off_heap),
    _ = (catch erts_debug:set_internal_state(proc_sig_buffers, true)),
    Me = self(),
    Ps = [spawn_link(fun() -> buffer_sender(Me) end) || _ <- lists:seq(1, 4)],
    buffer_rounds(Ps, 400),
    [begin unlink(P), exit(P, kill) end || P <- Ps].

buffer_rounds(_, 0) -> ok;
buffer_rounds(Ps, N) ->
    K = pick([1, 3, 10]),
    [P ! {burst, N, K} || P <- Ps],
    %% In order from each sender.
    [[receive {P, N, I} -> ok end || I <- lists:seq(1, K)] || P <- Ps],
    buffer_rounds(Ps, N - 1).

buffer_sender(To) ->
    receive {burst, N, K} -> [begin To ! {self(), N, I}, busy(rand:uniform(60)) end || I <- lists:seq(1, K)] end,
    buffer_sender(To).

%% Two processes that both link and unlink each other. Who wins is open, but when all signals are
%% handled the link has both halves or none.
link_pairs() ->
    Ps = [spawn_monitor(fun link_pair/0) || _ <- lists:seq(1, 3)],
    await(Ps, link_pairs).

link_pair() ->
    Me = self(),
    process_flag(trap_exit, true),
    P = spawn(fun() ->
                  process_flag(trap_exit, true),
                  receive {go, Q} -> link_rounds(Q, 60), Me ! done, receive stop -> ok end end
              end),
    P ! {go, Me},
    link_rounds(P, 60),
    receive done -> ok end,
    P ! stop.

link_rounds(_, 0) -> ok;
link_rounds(P, N) ->
    %% The quick one waits already, its signals unhandled, while the slow one goes on.
    Slow = pick([1, 1, 1000, 5000]),
    [case rand:uniform(6) of
         1 -> P ! noise;
         2 -> erlang:yield();
         I -> busy(rand:uniform(Slow)), case I =< 4 of true -> unlink(P); false -> link(P) end
     end || _ <- lists:seq(1, pick([1, 2, 3, 6, 20]))],
    %% Both have handled what the other sent before.
    P ! {ready, N},
    receive {ready, N} -> ok end,
    P ! {settled, N},
    receive {settled, N} -> ok end,
    {links, Ls} = process_info(self(), links),
    P ! {linked, N, lists:member(P, Ls)},
    receive {linked, N, Theirs} -> Theirs =:= lists:member(P, Ls) orelse exit({one_half, N, Theirs}) end,
    storm_drain(),
    link_rounds(P, N - 1).

%% Short timeouts while messages that do not match keep coming: the timeout fires while the process
%% looks through its queue, on this scheduler or, after the process moved, on another.
noisy_wait(S, Ref, K) ->
    Me = self(),
    _ = spawn(fun() -> noise(Me, Ref, K * 400) end),
    [begin
         T = pick([1, 1, 2]),
         T0 = erlang:monotonic_time(),
         receive {never, Ref} -> ok after T -> not_early(T0, T, S) end,
         beat(S)
     end || _ <- lists:seq(1, K)],
    cov(noisy_wait),
    noise_end(Ref),
    S.

noise(Pid, Ref, 0) -> Pid ! {noise_end, Ref};
noise(Pid, Ref, N) -> Pid ! {noise, Ref}, busy(rand:uniform(30)), noise(Pid, Ref, N - 1).

noise_end(Ref) -> receive {noise, Ref} -> noise_end(Ref); {noise_end, Ref} -> ok end.

%% Long timeouts that never end: each receive arms the timer of the one before, and a suspend finds
%% it armed a moment ago. The message has to come.
woken_wait(S, _, 0) -> cov(woken_wait), S;
woken_wait(S, Ref, K) ->
    Me = self(),
    N = pick([0, 100, 3000]),
    _ = spawn(fun() -> busy(N), Me ! {woken, Ref, K} end),
    receive {woken, Ref, K} -> ok after ?HANG -> report({not_woken, S#s.u}) end,
    beat(S),
    woken_wait(S, Ref, K - 1).

drain(S) -> receive M -> drain(handle(M, S)) after 0 -> S end.

%% `after 0` takes everything that was sent before it.
seen_before_wait(#s{c = C, u = U} = S) ->
    Us = lists:seq(1, ?MAXU - 1),
    Before = [get_c(C, F, U, ?DONE) || F <- Us],
    S1 = drain(S),
    [report({unseen, U, F, B, taken(F, S1)}) || {F, B} <- lists:zip(Us, Before), taken(F, S1) < B],
    cov(seen_before_wait),
    S1.

taken(U, #s{rcv = R}) -> maps:get(U, R, 0).

%% A selective receive behind what others sent.
from_one(#s{rcv = R} = S) when map_size(R) > 0 ->
    U = pick(maps:keys(R)),
    receive
        {m, U, _, _, _} = M -> handle(M, S);
        {'EXIT', _, {x, U, _, Me}} = M when Me =:= S#s.u -> handle(M, S);
        {am, _, _, _, _} = M -> handle(M, S)
    after pick(case ?SUSPENDS of true -> [0]; false -> [0, 1, 2] end) -> S
    end;
from_one(S) -> S.

%% Monitors

do_monitor(Pid, To, #s{mons = Ms} = S) ->
    New = [{erlang:monitor(process, Pid, Opts), {To, Pid, Opts =:= [priority]}}
           || Opts <- pick([[[]], [[{tag, 'DOWN'}]], [[priority]], [[], [priority], []]])],
    S#s{mons = maps:merge(Ms, maps:from_list(New))}.

do_demonitor(#s{mons = Ms} = S) when map_size(Ms) > 0 ->
    Ref = pick(maps:keys(Ms)),
    S1 = S#s{mons = maps:remove(Ref, Ms)},
    case rand:uniform(4) of
        1 -> true = demonitor(Ref),
             receive {'DOWN', Ref, _, _, _} -> ok after 0 -> ok end,
             S1;
        2 -> true = demonitor(Ref, [flush]), S1;
        3 -> case demonitor(Ref, [info]) of
                 true -> S1;
                 false -> S                     % its DOWN is on the way
             end;
        4 -> _ = demonitor(Ref, [flush, info]), S1
    end;
do_demonitor(S) -> S.

%% Links: made and removed by the actor of the lower slot only.

do_link(Pid, To, #s{slot = Slot, c = C, u = U, linked = L, trap = true} = S) ->
    case lower(Slot, Pid) of
        true ->
            Prio = rand:uniform(4) =:= 1,
            true = case Prio of true -> link(Pid, [priority]); false -> link(Pid) end,
            counters:put(C, ix(U, To, ?LINK), 1),
            %% Each may bring an EXIT of its own, from a process that has ended or is ending.
            Was = case L of #{Pid := {_, P}} -> P; _ -> false end,
            S#s{linked = L#{Pid => {To, Prio or Was}}, links = (S#s.links)#{Pid => maps:get(Pid, S#s.links, 0) + 1}};
        false -> S
    end;
do_link(_, _, S) -> S.

lower(Slot, Pid) ->
    lists:any(fun(Other) -> case ets:lookup(sf_reg, {slot, Other}) of
                                [{_, Pid, _}] -> true;
                                _ -> false
                            end end, lists:seq(Slot + 1, 8)).

do_unlink(#s{linked = L, c = C, u = U} = S) when map_size(L) > 0 ->
    Pid = pick(maps:keys(L)),
    #{Pid := {To, _}} = L,
    counters:put(C, ix(U, To, ?LINK), 0),
    true = unlink(Pid),
    flush_exit(Pid, S#s{linked = maps:remove(Pid, L), links = maps:remove(Pid, S#s.links),
                        exited = maps:remove(Pid, S#s.exited)});
do_unlink(S) -> S.

%% The EXIT that was in the queue before the unlink returned.
flush_exit(Pid, #s{u = U} = S) ->
    receive
        {'EXIT', Pid, R} when R =:= noproc; R =:= killed; element(1, R) =/= x; element(4, R) =/= U ->
            flush_exit(Pid, S)
    after 0 -> S
    end.

%% A call as gen:call/4 makes it. Calls of others are answered meanwhile, so none waits for ever.

do_call(Pid, _To, S) ->
    Mode = pick([none, demonitor, reply_demonitor, reply_demonitor, explicit_unalias]),
    Ref = case Mode of
              none -> monitor(process, Pid);
              _ -> monitor(process, Pid, [{alias, Mode}])
          end,
    Via = case Mode of none -> self(); _ -> Ref end,
    Pid ! {call, Via, Ref, pick([1, 1, 2]), pick([0, 0, 0, 1, 2])},
    T = pick(case ?SUSPENDS of true -> [infinity, 0]; false -> [infinity, infinity, ?HANG, 0, 1, 2] end),
    call_wait(Pid, Ref, Mode, T, erlang:monotonic_time(), S).

call_wait(Pid, Ref, Mode, T, T0, S) ->
    beat(S),
    receive
        {r, Ref, V} ->
            true = is_list(V),
            case Mode of
                reply_demonitor -> cov(reply_demonitor);
                _ -> end_call(Ref, Mode)
            end,
            S;
        {'DOWN', Ref, process, Pid, _} ->
            cov(call_down),
            _ = [unalias(Ref) || Mode =:= explicit_unalias],
            flush_replies(Ref),
            S;
        {call, _, _, _, _} = M ->
            call_wait(Pid, Ref, Mode, T, T0, handle(M, S))
    after T ->
            not_early(T0, T, S),
            case T of
                ?HANG -> report({hang, {call, S#s.u, Mode, process_info(Pid, [status, message_queue_len])}});
                _ -> ok
            end,
            end_call(Ref, Mode),
            S
    end.

end_call(Ref, Mode) ->
    true = demonitor(Ref, [flush]),
    _ = [unalias(Ref) || Mode =:= explicit_unalias],
    %% Without an alias a late reply is a legal message.
    case Mode of
        none -> put(late, [Ref | lists:sublist(get_late(), 50)]);
        _ -> ok
    end,
    flush_replies(Ref).

get_late() -> case get(late) of undefined -> []; L -> L end.

flush_replies(Ref) -> receive {r, Ref, _} -> flush_replies(Ref) after 0 -> ok end.

%% A chain of hand-overs: every message finds a receiver about to wait.
ping_pong(Pid, _, S) ->
    Ref = monitor(process, Pid, [{alias, explicit_unalias}]),
    S1 = ping_pong1(pick([10, 50, 200]), Pid, Ref, S),
    end_call(Ref, explicit_unalias),
    S1.
ping_pong1(0, _, _, S) -> S;
ping_pong1(N, Pid, Ref, S) ->
    beat(S),
    Pid ! {call, Ref, {Ref, N}, 1, 0},
    case pong(Pid, Ref, N, S) of
        {ok, S1} -> ping_pong1(N - 1, Pid, Ref, S1);
        {down, S1} -> S1
    end.
pong(Pid, Ref, N, S) ->
    receive
        {r, {Ref, N}, _} -> {ok, S};
        {'DOWN', Ref, _, _, _} -> {down, S};
        {call, _, _, _, _} = M -> pong(Pid, Ref, N, handle(M, S))
    end.

%% Aliases given to a peer that sends through them.

do_alias(Pid, _, #s{als = As} = S) when map_size(As) < 6 ->
    Id = make_ref(),
    {Alias, Mode} = case rand:uniform(5) of
                        1 -> {alias([reply]), reply};
                        2 -> {alias(), explicit};
                        3 -> {alias([explicit_unalias]), explicit};
                        4 -> {alias([explicit_unalias, priority]), prio};
                        5 -> {alias([reply, priority]), reply}
                    end,
    Pid ! {alias_job, self(), S#s.u, Id, Alias, Mode, pick([1, 2, 5, 30])},
    S#s{als = As#{Id => {Alias, Mode, 1}}};
do_alias(_, _, S) -> S.

do_unalias(#s{als = As} = S) when map_size(As) > 0 ->
    Id = pick(maps:keys(As)),
    #{Id := {Alias, _, _}} = As,
    _ = [true = is_boolean(unalias(Alias)) || Alias =/= ended],
    flush_alias(Id),
    S#s{als = maps:remove(Id, As)};
do_unalias(S) -> S.

flush_alias(Id) -> receive {am, Id, _, _, _} -> flush_alias(Id) after 0 -> ok end.

%% Exit signals

do_exit2(Pid, To, S) ->
    case rand:uniform(24) of
        1 -> exit(Pid, kill);
        2 -> exit(Pid, normal);
        3 when S#s.trap -> exit(self(), normal);   % a message; else the end
        3 -> ok;
        4 -> leave(S);
        _ ->
            case room(S, To) of
                true ->
                    bump(S, To, ?SENT),
                    exit(Pid, {x, S#s.u, get_c(S#s.c, S#s.u, To, ?SENT), To}),
                    bump(S, To, ?DONE);
                false -> ok
            end
    end,
    S.

leave(#s{u = U}) -> cov(leave), exit({dead, U}).

%% A short-lived process that sends and ends: its DOWN comes behind its messages.
spawn_sender(Pid, To, S) ->
    K = pick([1, 3, 20]),
    Payload = payload(),
    Me = self(),
    Tag = make_ref(),
    F = fun() -> [Me ! {Tag, I, Payload} || I <- lists:seq(1, K)],
                 case K of 3 -> link(Me); _ -> ok end,
                 exit({short, K}) end,
    process_flag(trap_exit, true),
    {P, Ref} = case rand:uniform(3) of
                   1 -> spawn_monitor(F);
                   2 -> spawn_opt(F, [monitor, {priority, high}]);
                   3 -> spawn_opt(F, [link, monitor])
               end,
    short(P, Ref, Tag, 1, K, Payload, S),
    receive {'EXIT', P, {short, K}} -> ok after 0 -> ok end,
    unlink(P),
    receive {'EXIT', P, _} -> ok after 0 -> ok end,
    process_flag(trap_exit, S#s.trap),
    send_run(Pid, To, S).

short(P, Ref, Tag, I, K, Payload, S) ->
    beat(S),
    receive
        {Tag, I, Payload} -> short(P, Ref, Tag, I + 1, K, Payload, S);
        {Tag, J, _} -> report({short_order, S#s.u, I, J});
        {'DOWN', Ref, process, P, {short, K}} when I =:= K + 1 ->
            receive {Tag, _, _} -> report({short_late, S#s.u}) after 0 -> ok end;
        {'DOWN', Ref, process, P, R} -> report({short_lost, S#s.u, I, K, R})
    end.

%% Timers

do_timer(S) when S#s.susp -> S;
do_timer(#s{tms = Ts} = S) ->
    Id = make_ref(),
    R = erlang:send_after(pick([0, 1, 2, 10]), self(), {tm, Id}),
    S#s{tms = Ts#{Id => R}}.

do_cancel(#s{tms = Ts} = S) when map_size(Ts) > 0 ->
    Id = pick(maps:keys(Ts)),
    #{Id := R} = Ts,
    case erlang:cancel_timer(R) of
        false -> S;
        Left when is_integer(Left) -> S#s{tms = maps:remove(Id, Ts)}
    end;
do_cancel(S) -> S.

%% What the receiver is while others send to it.

odd(1, S) -> process_flag(message_queue_data, off_heap), force_buffers(), S;
odd(2, S) -> process_flag(message_queue_data, on_heap), S;
odd(3, S) -> dirty_cpu(pick([0, 1, 3])), S;
odd(4, S) -> _ = (catch erts_debug:dirty_io(wait, pick([0, 1, 3]))), cov(dirty), S;
odd(5, S) -> erlang:garbage_collect(), S;
odd(6, S) ->
    self() ! {wake, make_ref()},
    cov(hibernate),
    erlang:hibernate(?MODULE, hibernated, [S]);
odd(7, #s{trap = T} = S) -> process_flag(trap_exit, not T), S#s{trap = not T};
odd(13, S) when not S#s.susp -> noisy_wait(S, make_ref(), rand:uniform(6));
odd(13, S) -> S;
odd(14, S) -> woken_wait(S, make_ref(), rand:uniform(4));
odd(8, S) -> process_flag(priority, pick([low, normal, high, normal])), S;
odd(9, S) ->
    _ = erlang:send_after(pick([1, 2, 3]), self(), {wake, hib}),
    cov(hibernate),
    erlang:hibernate(?MODULE, hibernated, [S]);
odd(10, S) -> _ = binary:copy(<<1>>, 100000), S;
odd(11, #s{mons = Ms} = S) ->
    %% What a process sees of itself.
    {monitors, L} = process_info(self(), monitors),
    Live = [P || {_, P, _} <- maps:values(Ms), is_process_alive(P)],
    _ = [report({own_monitor, S#s.u, P}) || P <- Live, not lists:member({process, P}, L),
                                            is_process_alive(P)],
    S;
odd(12, S) ->
    {messages, L} = process_info(self(), messages),
    {message_queue_len, K} = process_info(self(), message_queue_len),
    _ = [report({queue_len, S#s.u, length(L), K}) || K < length(L)],
    S.

hibernated(S) -> beat(S), loop(S).

self_op(1, S) -> self() ! {wake, self}, S;
self_op(2, S) -> A = alias([reply]), A ! {wake, a}, S;
self_op(3, S) -> link(self()), unlink(self()), S;
self_op(4, S) -> Ref = monitor(process, self()), demonitor(Ref, [flush]), S.

busy(0) -> ok;
busy(N) -> busy(N - 1).

%%% What comes in

handle({m, U, Seq, Hash, Payload}, S) ->
    erlang:phash2(Payload) =:= Hash orelse report({corrupt, S#s.u, U, Seq, Payload}),
    case Payload of
        {alias_done, Id, Cnt} -> alias_done(Id, Cnt, U, took(U, Seq, S));
        _ -> took(U, Seq, S)
    end;
handle({'EXIT', Pid, Reason} = M, S) ->
    case ets:lookup(sf_reg, {pid, Pid}) of
        [{_, U}] -> exit_msg(U, Pid, Reason, S);
        [] -> report({stray, S#s.u, M}), S
    end;
handle({'DOWN', Ref, process, Pid, Reason} = M, #s{mons = Ms} = S) ->
    case Ms of
        #{Ref := {U, Pid, Prio}} ->
            cov(down),
            S1 = S#s{mons = maps:remove(Ref, Ms), down = (S#s.down)#{U => true}},
            all_before(U, Reason, Prio, S1);
        _ -> report({stray, S#s.u, M}), S
    end;
handle({call, Via, Ref, K, Delay}, S) ->
    case Delay of 0 -> ok; 1 -> busy(500); 2 -> erlang:yield() end,
    [Via ! {r, Ref, [I, S#s.u]} || I <- lists:seq(1, K)],
    S;
handle({r, Ref, _} = M, S) ->
    Late = is_reference(Ref) andalso lists:member(Ref, get_late()),
    Late orelse report({stray, S#s.u, M}),
    S;
handle({alias_job, Pid, To, Id, Alias, Mode, Cnt}, S) ->
    P = payload(),
    H = erlang:phash2(P),
    [case Mode of
         prio -> erlang:send(Alias, {am, Id, I, H, P}, [priority]);
         _ -> Alias ! {am, Id, I, H, P}
     end || I <- lists:seq(1, Cnt)],
    send1(Pid, To, S, {alias_done, Id, Cnt}),
    S;
handle({am, Id, K, H, P} = M, #s{als = As} = S) ->
    erlang:phash2(P) =:= H orelse report({corrupt_alias, S#s.u, M}),
    case As of
        #{Id := {_, reply, 1}} when K =:= 1 -> cov(alias_reply), S#s{als = As#{Id := {ended, reply, 2}}};
        #{Id := {A, Mode, K}} when Mode =/= reply -> S#s{als = As#{Id := {A, Mode, K + 1}}};
        #{Id := Was} -> report({alias_order, S#s.u, K, Was}), S;
        _ -> report({alias_ended, S#s.u, K}), S
    end;
handle({tm, Id} = M, #s{tms = Ts} = S) ->
    is_map_key(Id, Ts) orelse report({stray, S#s.u, M}),
    S#s{tms = maps:remove(Id, Ts)};
handle({wake, _}, S) -> S;
handle({leave, U}, #s{u = U}) -> exit({dead, U});
handle({verify, From}, S) ->
    {Left, S1} = settle(erlang:monotonic_time(millisecond) + ?HANG div 2, S),
    From ! {verified, self(), Left},
    S1;
handle(M, S) -> report({stray, S#s.u, M}), S.

took(U, Seq, #s{rcv = R, c = C, u = Me} = S) ->
    Seq =:= taken(U, S) + 1 orelse report({order, Me, U, taken(U, S), Seq}),
    counters:put(C, ix(U, Me, ?RCV), Seq),
    S#s{rcv = R#{U => Seq}}.

%% The sender sent the alias `Cnt` messages before this one.
alias_done(Id, Cnt, U, #s{als = As} = S) ->
    case As of
        #{Id := {_, reply, 2}} -> S#s{als = maps:remove(Id, As)};
        #{Id := {A, Mode, Next}} when Mode =/= reply, Next =:= Cnt + 1 ->
            unalias(A), cov(alias_all), S#s{als = maps:remove(Id, As)};
        #{Id := {_, Mode, Next}} ->
            report({alias_lost, S#s.u, U, Mode, Next, Cnt}), S#s{als = maps:remove(Id, As)};
        _ -> S
    end.

exit_msg(U, _, {x, U, Seq, Me}, #s{u = Me} = S) -> cov(exit_signal), took(U, Seq, S);
exit_msg(_, _, normal, S) -> S;
exit_msg(U, Pid, Reason, #s{linked = L, exited = E, links = Made, slot = Slot} = S) ->
    cov(exit_link),
    Prio = case L of #{Pid := {_, P}} -> P; _ -> false end,
    %% The lower slot makes and removes the links; the other one sees its peer end once.
    Most = case ets:lookup_element(sf_reg, {u, U}, 3) of
               Higher when Higher > Slot -> maps:get(Pid, Made, 0);
               _ -> 1
           end,
    Came = maps:get(Pid, E, 0) + 1,
    Came =< Most orelse report({too_many_exits, S#s.u, U, Reason, Came, Most}),
    all_before(U, Reason, Prio,
               S#s{linked = maps:remove(Pid, L), exited = E#{Pid => Came},
                   down = (S#s.down)#{U => true}}).

%% The end of `U` is behind everything it sent, if it has no priority.
all_before(_, noproc, _, S) -> S;
all_before(_, _, true, S) -> S;
all_before(U, Reason, false, #s{c = C, u = Me} = S) ->
    Got = taken(U, S),
    {Done, Sent} = {get_c(C, U, Me, ?DONE), get_c(C, U, Me, ?SENT)},
    Done =< Got andalso Got =< Sent orelse report({end_before, Me, U, Reason, Got, Done, Sent}),
    S.

%% All is quiet: takes what is due, or tells what is missing.
settle(Until, S0) ->
    S = drain(S0),
    beat(S),
    case missing(S) of
        [] -> {[], S};
        Left ->
            case erlang:monotonic_time(millisecond) > Until of
                true -> {Left, S};
                false -> settle(Until, receive M -> handle(M, S) after 5 -> S end)
            end
    end.

missing(#s{c = C, u = Me, mons = Ms, linked = L, exited = E, tms = Ts} = S) ->
    Us = lists:seq(1, min(?MAXU - 1, ets:lookup_element(sf_reg, next, 2))),
    Pids = #{U => P || U <- Us, [{_, P, _}] <- [ets:lookup(sf_reg, {u, U})]},
    Dead = [U || U := P <- Pids, not is_process_alive(P)],
    [{messages, U, taken(U, S), get_c(C, U, Me, ?DONE), get_c(C, U, Me, ?SENT)}
     || U <- Us, taken(U, S) < get_c(C, U, Me, ?DONE) orelse taken(U, S) > get_c(C, U, Me, ?SENT)]
        ++ [{no_down, U} || {U, _, _} <- maps:values(Ms), lists:member(U, Dead)]
        ++ [{no_exit, U} || {U, _} <- maps:values(L), lists:member(U, Dead)]
        ++ [{no_exit_from, U} || U <- Dead, get_c(C, U, Me, ?LINK) =:= 1,
                                 not is_map_key(maps:get(U, Pids), E)]
        ++ [{no_timer, Id} || Id <- maps:keys(Ts)].

%%% Chaos

chaos_start(Seed, N, Sink) ->
    _ = rand:seed(exsss, {Seed, 5, 6}),
    process_flag(priority, pick([normal, high])),
    chaos(N, Sink, []).

chaos(N, Sink, Suspended) ->
    receive
        stop ->
            [resume(P) || P <- Suspended],
            [catch erlang:trace(P, false, [all]) || {{slot, _}, P, _} <- ets:tab2list(sf_reg)],
            _ = erlang:system_monitor(undefined),
            _ = (catch erlang:system_profile(undefined, [])),
            [Dir ! {chaos_done, self()} || Dir <- [whereis(sf_report)]]
    after pick([0, 0, 0, 1, 2]) ->
            S1 = case ets:lookup(sf_reg, {slot, rand:uniform(N)}) of
                     [{_, P, _}] -> chaos_op(case ets:lookup_element(sf_reg, suspends, 2) of true -> rand:uniform(26); false -> 3 + rand:uniform(23) end, P, Sink, Suspended);
                     [] -> Suspended
                 end,
            chaos(N, Sink, S1)
    end.

resume(P) -> catch erlang:resume_process(P).

chaos_op(I, P, _, Sus) when I =< 3 ->
    case lists:member(P, Sus) of
        true -> resume(P), lists:delete(P, Sus);
        false ->
            case catch erlang:suspend_process(P, pick([[], [asynchronous], [unless_suspending]])) of
                true ->
                    cov(suspend),
                    case rand:uniform(3) of
                        1 -> [P | Sus];
                        _ -> busy(rand:uniform(20000)), resume(P), Sus
                    end;
                _ -> Sus
            end
    end;
chaos_op(4, _, _, [P | Sus]) -> resume(P), Sus;
chaos_op(I, P, Sink, Sus) when I =< 8 ->
    Fl = pick([['receive'], [send], ['receive', send], [procs], [running], ['receive', procs, running],
               [garbage_collection], [set_on_link, send], [set_on_first_link, 'receive'], [exiting]]),
    case catch erlang:trace(P, true, [{tracer, Sink} | Fl]) of
        1 -> cov(trace);
        _ -> ok
    end,
    Sus;
chaos_op(I, P, _, Sus) when I =< 11 -> _ = (catch erlang:trace(P, false, [all])), Sus;
chaos_op(12, _, Sink, Sus) ->
    erlang:system_monitor(Sink, pick([[{long_message_queue, {2, 5}}], [{long_message_queue, {0, 1}}],
                                      [busy_port, {large_heap, 100000}]])),
    cov(system_monitor), Sus;
chaos_op(13, _, _, Sus) -> _ = erlang:system_monitor(undefined), Sus;
chaos_op(14, P, _, Sus) -> _ = is_process_alive(P), Sus;
chaos_op(I, P, _, Sus) when I =< 17 ->
    Items = pick([[status], [message_queue_len], [messages], [links, monitors, monitored_by],
                  [message_queue_len, status, heap_size, reductions], [memory], [current_function],
                  [backtrace], [binary], [suspending], [registered_name, dictionary]]),
    _ = process_info(P, Items), Sus;
chaos_op(18, P, _, Sus) ->
    case lists:member(P, Sus) of
        true -> ok;
        false -> _ = erlang:garbage_collect(P, [{type, pick([minor, major])}])
    end,
    Sus;
chaos_op(19, P, _, Sus) ->
    R = make_ref(),
    _ = erlang:garbage_collect(P, [{async, R}]),
    Sus;
chaos_op(20, _, _, Sus) ->
    case ets:lookup_element(sf_reg, offline, 2) of
        true -> _ = erlang:system_flag(schedulers_online, rand:uniform(erlang:system_info(schedulers))),
                cov(online);
        false -> ok
    end,
    Sus;
chaos_op(21, _, _, Sus) ->
    case rand:uniform(4) of
        1 -> {Block, Unblock} = pick([{block_normal, unblock_normal}, {block, unblock}]),
             _ = erlang:system_flag(multi_scheduling, Block), busy(3000),
             _ = erlang:system_flag(multi_scheduling, Unblock), cov(Block);
        _ -> ok
    end,
    Sus;
chaos_op(22, _, _, Sus) -> reload(), Sus;
chaos_op(23, P, Sink, Sus) ->
    case rand:uniform(2) of
        1 -> _ = (catch erlang:system_profile(Sink, [runnable_procs]));
        2 -> _ = (catch erlang:system_profile(undefined, []))
    end,
    _ = P, Sus;
chaos_op(24, P, _, Sus) ->
    _ = (catch erlang:check_process_code(P, sig_fuzz_dummy, [{async, make_ref()}])), Sus;
chaos_op(25, _, _, Sus) -> spawn(?MODULE, dirty_hog, []), Sus;
chaos_op(26, P, _, Sus) ->
    _ = (catch group_leader(whereis(user), P)), Sus;
chaos_op(_, _, _, Sus) -> Sus.

%% Code loading: barriers on every scheduler, and a check of every process at the purge.
reload() ->
    Forms = [{attribute, 1, module, sig_fuzz_dummy}, {attribute, 2, export, [{f, 0}]},
             {function, 3, f, 0, [{clause, 3, [], [], [{integer, 3, rand:uniform(100)}]}]}],
    case global:whereis_name(none) of
        undefined ->
            case catch ets:insert_new(sf_reg, {loading, self()}) of
                true ->
                    {ok, M, B} = compile:forms(Forms, []),
                    _ = code:purge(M),
                    {module, M} = code:load_binary(M, "x", B),
                    ets:delete(sf_reg, loading),
                    cov(load);
                _ -> ok
            end
    end.

%%% Terms

payload() ->
    case rand:uniform(12) of
        I when I =< 5 -> rand:uniform(1000);
        I when I =< 8 -> term(3);
        9 -> lists:seq(1, pick([30, 63, 64, 100, 127, 128, 129, 200]));
        10 -> lists:seq(1, pick([100, 125, 126, 127, 128])) ++ [term(1)];
        11 -> list_to_tuple([term(1) || _ <- lists:seq(1, pick([5, 60, 70, 120]))]);
        12 -> [term(4), term(4)]
    end.

term(0) ->
    case rand:uniform(14) of
        1 -> [];
        2 -> atom;
        3 -> -rand:uniform(1 bsl 40);
        4 -> 1 bsl (59 + rand:uniform(80));
        5 -> -(1 bsl (59 + rand:uniform(80)));
        6 -> rand:uniform();
        7 -> self();
        8 -> make_ref();
        9 -> <<"heap binary">>;
        10 -> binary:copy(<<"r">>, 65 + rand:uniform(100));
        11 -> <<_:3, R/bits>> = binary:copy(<<"s">>, 40 + rand:uniform(100)), R;
        12 -> {};
        13 -> #{};
        14 -> "a literal list"
    end;
term(D) ->
    case rand:uniform(9) of
        1 -> term(0);
        2 -> [term(D - 1) || _ <- lists:seq(1, rand:uniform(6))];
        3 -> list_to_tuple([term(D - 1) || _ <- lists:seq(1, rand:uniform(5))]);
        4 -> maps:from_list([{I, term(D - 1)} || I <- lists:seq(1, rand:uniform(5))]);
        5 -> [term(D - 1) | term(0)];
        6 -> X = term(D - 1), {X, [X, X], X};
        7 -> X = term(D - 1), fun() -> X end;
        8 -> maps:from_list([{I, I * 3} || I <- lists:seq(1, pick([31, 32, 33, 80]))]);
        9 -> {term(D - 1), fun lists:map/2, {shared, "literal", [1, 2, 3]}}
    end.

pick(L) -> lists:nth(rand:uniform(length(L)), L).
