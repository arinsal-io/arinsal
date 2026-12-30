%% A new version of a library takes a resource type over: its callbacks and its functions come
%% into effect in one step (erl_nif.c, erts_load_nif: "The call table lock will make sure all
%% NIFs and callbacks in module are made accessible atomically").
-module(nif_takeover_atomic).
-export([run/3, load/1, call/1]).
-nifs([call/1]).

-define(T, nif_takeover_atomic_target).

load(Path) -> erlang:load_nif(Path, 0).
%% Calls the callback of the resource type on this scheduler: the number of the library it
%% belongs to.
call(_) -> erlang:nif_error(not_loaded).

target() ->
    Forms = ["-module(nif_takeover_atomic_target).", "-export([load/1, new/0, probe/0]).",
             "-nifs([new/0, probe/0]).", "load(Path) -> erlang:load_nif(Path, 0).",
             "new() -> erlang:nif_error(not_loaded).", "probe() -> erlang_body."],
    {ok, ?T, Beam} = compile:forms([form(F) || F <- Forms], []),
    Beam.

form(Text) ->
    {ok, Toks, _} = erl_scan:string(Text),
    {ok, Form} = erl_parse:parse_form(Toks),
    Form.

%% A process on another scheduler asks, again and again, which library the callback belongs to,
%% what probe/0 of the current code answers, and the callback once more. The callback of the new
%% library must not come before the native probe/0 of the new library, nor that before the
%% callback. The libraries are loaded outside -on_load, so the new code is current, and every
%% process can call it, before its library is loaded.
run(Path, Libs, Rounds) ->
    ok = load(Path),
    Beam = target(),
    {module, ?T} = code:load_binary(?T, "target.erl", Beam),
    ok = ?T:load(element(1, Libs)),
    Resource = ?T:new(),
    Watcher = spawn_opt(fun() -> watcher(Resource) end, [link, {scheduler, 2}]),
    Wrong = [round(Watcher, Beam, element(1 + N rem 2, Libs), 1 + N rem 2)
             || N <- lists:seq(1, Rounds)],
    {lists:usort(lists:append(Wrong)), Rounds}.

round(Watcher, Beam, Lib, New) ->
    Watcher ! {round, self(), New},
    receive {watching, Watcher} -> ok end,
    {module, ?T} = code:load_binary(?T, "target.erl", Beam),
    ok = ?T:load(Lib),
    receive {seen, Watcher, Wrong} -> Wrong end.

watcher(Resource) ->
    receive
        {round, From, New} ->
            %% One look before the new code is loaded.
            Wrong = look(Resource, New, []),
            From ! {watching, self()},
            From ! {seen, self(), watch(Resource, New, Wrong)},
            watcher(Resource)
    end.

watch(Resource, New, Wrong0) ->
    %% A new time slice for every look: this process is never scheduled out at the entry of
    %% probe/0, which the load replaces (erl continues such a process inside the replaced code).
    erlang:yield(),
    case look(Resource, New, Wrong0) of
        {done, Wrong} -> Wrong;
        Wrong -> watch(Resource, New, Wrong)
    end.

look(Resource, New, Wrong) ->
    Before = call(Resource),
    Probe = ?T:probe(),
    After = call(Resource),
    if
        Before =:= New, Probe =/= New -> [{callback_before_function, Before, Probe, After} | Wrong];
        Probe =:= New, After =/= New -> [{function_before_callback, Before, Probe, After} | Wrong];
        Probe =:= New -> {done, Wrong};
        true -> Wrong
    end.
