%% Common Test hook that aborts a test case after a per-case time limit.
%% The runner derives the limits from the reference erl run, so a hanging
%% case costs seconds instead of the suite's own (often 30 min) timetrap.
%% A case that the abort does not stop within the grace time halts the node
%% after printing ARINSAL_CASE_HANG and its name, which the runner reads.
-module(arinsal_case_timeout_cth).
-export([init/2, pre_init_per_testcase/4, post_end_per_testcase/5]).

init(_Id, Opts) ->
    {ok, #{limits => proplists:get_value(limits, Opts, #{}),
           default => proplists:get_value(default, Opts, 60000),
           grace => proplists:get_value(grace, Opts, 30000),
           watchdogs => #{}}}.

pre_init_per_testcase(_Suite, TC, Config, #{limits := L, default := D, grace := G, watchdogs := W} = S) ->
    Ms = maps:get(TC, L, D),
    Dog = spawn(fun() ->
                        receive stop -> ok
                        after Ms ->
                                ct:abort_current_testcase({arinsal_case_timeout, TC, Ms}),
                                receive stop -> ok
                                after G ->
                                        io:format(user, "~nARINSAL_CASE_HANG ~p~n", [TC]),
                                        erlang:halt(3, [{flush, false}])
                                end
                        end
                end),
    {Config, S#{watchdogs := W#{TC => Dog}}}.

post_end_per_testcase(_Suite, TC, _Config, Return, #{watchdogs := W} = S) ->
    case maps:take(TC, W) of
        {Dog, W1} -> Dog ! stop, {Return, S#{watchdogs := W1}};
        error -> {Return, S}
    end.
