%% Compiles the Erlang sources of an installed OTP with the compiler of the running node.
%% usage: erl -noshell -pa <dir> -run compile_otp main <otp lib dir> <out dir>
%% For each source it writes the beam, or a `.failed` file with what the compiler reported, so a
%% source that only compiles inside OTP's own build must fail in the same words on both runtimes.
-module(compile_otp).
-export([main/1]).

main([Lib, Out]) ->
    Files = lists:sort(filelib:wildcard(Lib ++ "/*/src/**/*.erl")),
    Self = self(),
    Queue = spawn_link(fun() -> queue(Files) end),
    N = erlang:system_info(schedulers_online),
    Pids = [spawn_link(fun() -> worker(Queue, Self, Lib, Out) end) || _ <- lists:seq(1, N)],
    [receive {done, Pid} -> ok end || Pid <- Pids],
    io:format("~b sources~n", [length(Files)]),
    halt(0).

queue([]) ->
    receive {next, Pid} -> Pid ! stop, queue([]) end;
queue([File | Files]) ->
    receive {next, Pid} -> Pid ! {file, File}, queue(Files) end.

worker(Queue, Parent, Lib, Out) ->
    Queue ! {next, self()},
    receive
        {file, File} ->
            compile_one(File, Lib, Out),
            worker(Queue, Parent, Lib, Out);
        stop ->
            Parent ! {done, self()}
    end.

compile_one(File, Lib, Out) ->
    [App | _] = filename:split(string:prefix(File, Lib ++ "/")),
    Dir = filename:dirname(File),
    Target = filename:join([Out, App, filename:basename(File, ".erl")]),
    ok = filelib:ensure_dir(Target),
    %% deterministic: the headers of include_lib come from the tree of each runtime.
    Opts = [binary, debug_info, deterministic, return,
            {i, Dir}, {i, filename:join([Lib, App, "include"])},
            {i, filename:join([Lib, App, "src"])}
            | [{i, D} || D <- filelib:wildcard(Lib ++ "/{kernel,stdlib}-*/include")]],
    case compile:file(File, Opts) of
        {ok, _, Beam, Warnings} ->
            ok = file:write_file(Target ++ ".beam", Beam),
            ok = file:write_file(Target ++ ".warnings", io_lib:format("~tp.~n", [Warnings]));
        Failed ->
            ok = file:write_file(Target ++ ".failed",
                                 unicode:characters_to_binary(io_lib:format("~tp.~n", [Failed])))
    end.
