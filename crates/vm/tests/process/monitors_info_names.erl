%% What `process_info(P, monitors)` shows of monitors made by name, by pid, by port and of the time
%% offset, in the order of erl: one walk over all of them.
-module(monitors_info_names).
-export([run/0]).

run() ->
    _ = application:load(kernel),
    Pids = [{Name, spawn(fun wait/0)} || Name <- [min_a, min_b, min_c]],
    [register(Name, Pid) || {Name, Pid} <- Pids],
    Port = open_port({spawn_driver, "tcp_inet"}, [binary]),
    register(min_port, Port),
    Names = #{P => N || {N, P} <- [{port, Port} | [{{pid, N}, P} || {N, P} <- Pids]]},
    Targets = lists:append([[{process, N}, {process, {N, node()}}, {process, P}] || {N, P} <- Pids])
        ++ [{port, Port}, {port, min_port}, {port, {min_port, node()}}, {time_offset, clock_service}],
    R = [usual([on(Targets, Names, Seed) || _ <- lists:seq(1, 9)]) || Seed <- lists:seq(1, 20)],
    Each = [on([T], Names, 1) || T <- Targets],
    Gone = names_gone(Pids, Names),
    port_close(Port),
    [exit(P, kill) || {_, P} <- Pids],
    Down = [usual([after_down(Option) || _ <- lists:seq(1, 9)]) || Option <- [explicit_unalias, demonitor, reply_demonitor]],
    {Each, Gone, R, Down}.

%% The order in the tree is that of the references. In about one of 15 runs of erl itself they do
%% not grow all the time, so the answer that most of the runs gave is taken.
usual(L) ->
    Count = maps:groups_from_list(fun(X) -> X end, L),
    {_, X} = lists:max([{length(Same), X} || X := Same <- Count]),
    X.

wait() -> receive stop -> ok end.

%% A process on one scheduler, so its references grow; it makes and takes back monitors at random.
%% Shown are its own answer, that to another process, and its place among other items.
on(Targets, Names, Seed) ->
    watcher(fun() ->
        rand:seed(exsss, Seed),
        [step(Targets) || _ <- lists:seq(1, 3 * length(Targets))]
    end, Names).

step(Targets) ->
    {Type, What} = lists:nth(rand:uniform(length(Targets)), Targets),
    Options = lists:nth(rand:uniform(4), [[], [{tag, tagged}], [{alias, demonitor}], [{alias, explicit_unalias}, {tag, {t, 1}}]]),
    Ref = monitor(Type, What, Options),
    case rand:uniform(3) of
        1 -> put(refs, [Ref | refs()]);
        2 -> put(refs, refs());
        3 -> case refs() of [] -> ok; [R | Rest] -> demonitor(R, [flush]), put(refs, Rest) end
    end.
refs() -> case get(refs) of undefined -> []; L -> L end.

watcher(Make, Names) ->
    Me = self(),
    {P, M} = spawn_monitor(fun() ->
        process_flag(scheduler, 1),
        erlang:yield(),
        Make(),
        Me ! {self(), process_info(self(), monitors), process_info(self(), [links, monitors, trap_exit])},
        wait()
    end),
    receive
        {P, Own, List} ->
            Other = process_info(P, monitors),
            exit(P, kill),
            receive {'DOWN', M, process, P, killed} -> ok end,
            shown({Own, List, Other}, Names);
        {'DOWN', M, process, P, Why} -> {died, Why}
    end.

%% The name stays after the process has given it up, and after another has taken it.
names_gone(Pids, Names) ->
    watcher(fun() ->
        [monitor(process, N) || {N, _} <- Pids],
        [unregister(N) || {N, _} <- Pids],
        register(min_a, self()),
        put(shown, process_info(self(), monitors)),
        unregister(min_a),
        [register(N, P) || {N, P} <- Pids]
    end, Names).

%% Every third of 24 watched processes ends. An alias that stays behind keeps the place of its
%% monitor in the tree, so the others are shown in the order of erl.
after_down(Option) ->
    Pids = [spawn(fun wait/0) || _ <- lists:seq(1, 24)],
    Numbered = lists:zip(Pids, lists:seq(1, 24)),
    R = watcher(fun() ->
        Refs = [{I, monitor(process, P, [{alias, Option}])} || {P, I} <- Numbered],
        [begin
             exit(lists:nth(I, Pids), kill),
             receive {'DOWN', Ref, process, _, killed} -> ok end
         end || {I, Ref} <- Refs, I rem 3 =:= 0]
    end, maps:from_list(Numbered)),
    [exit(P, kill) || P <- Pids],
    R.

shown(T, Names) when is_map_key(T, Names) -> map_get(T, Names);
shown(T, Names) when is_tuple(T) -> list_to_tuple(shown(tuple_to_list(T), Names));
shown([H | T], Names) -> [shown(H, Names) | shown(T, Names)];
shown(T, _) -> T.
