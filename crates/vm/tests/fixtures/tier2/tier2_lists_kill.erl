%% Beyond erts: the driver of `tier2_lists.rs`'s `max_heap_size` kills: the collection that kills
%% the process starts from the baseline `test_heap` the region exited to, so the reason and the
%% error_logger stack trace equal erl's.
-module(tier2_lists_kill).
-export([log/2, run/0]).

log(Event, #{config := #{pid := Pid}}) -> Pid ! {log, Event}.

kill(F, Args) ->
    {P, R} = spawn_opt(tier2_lists_mhs, F, Args,
                       [monitor, {max_heap_size, #{size => 30000, kill => true,
                                                   error_logger => true}}]),
    killed = receive {'DOWN', R, process, P, Rsn} -> Rsn end,
    %% The max_heap_size report: eight format arguments, the last is the stacktrace.
    receive
        {log, #{msg := {_, [_, _, _, _, _, _, _ | _] = Args1}}} ->
            St = lists:last(Args1),
            {F, [{M, Fn, A, proplists:get_value(line, Loc)} || {M, Fn, A, Loc} <- St]}
    after 10000 -> {F, no_report}
    end.

run() ->
    ok = logger:add_handler(?MODULE, ?MODULE, #{config => #{pid => self()}}),
    L = lists:seq(1, 20000),
    Res = [kill(dup, [L, []]), kill(tup, [40000, []]), kill(body, [L])],
    ok = logger:remove_handler(?MODULE),
    Res.
