%% The memory of the terms and tables each case of libbench works on, for run.py: cases with much
%% data do not run beside others. A module of its own, because the place of the measured funs in
%% libbench changes their time by up to 13 % on both runtimes.
-module(libbench_size).
-export([main/1]).

main(Cases) ->
    [io:format("SIZE ~s\t~w~n", [Case, bytes(list_to_atom(Case))]) || Case <- Cases],
    erlang:halt(0).

bytes(Id) ->
    {_, Ref} = spawn_monitor(fun() ->
        Before = ets:all(),
        In = libbench:setup(Id),
        Tables = lists:sum([ets:info(T, memory) || T <- ets:all() -- Before]),
        exit({words, erts_debug:flat_size(In) + Tables})
    end),
    receive {'DOWN', Ref, process, _, {words, Words}} -> Words * erlang:system_info(wordsize) end.
