%% A resource callback that waits for an Erlang process while a new version of its library takes
%% the resource type over.
-module(nif_takeover_wait).
-export([run/3, load/1, call/2, tick/0]).
-nifs([call/2, tick/0]).

-define(T, nif_takeover_wait_target).

load(Path) -> erlang:load_nif(Path, 0).
%% Calls the callback of the resource type from a dirty scheduler: `true` when it saw the ticks.
call(_, _) -> erlang:nif_error(not_loaded).
%% Runs for some milliseconds on its scheduler, so that a stop of all schedulers has to wait.
tick() -> erlang:nif_error(not_loaded).

target() ->
    Forms = ["-module(nif_takeover_wait_target).", "-export([load/1, new/0]).", "-nifs([new/0]).",
             "load(Path) -> erlang:load_nif(Path, 0).", "new() -> erlang:nif_error(not_loaded)."],
    {ok, ?T, Beam} = compile:forms([form(F) || F <- Forms], []),
    Beam.

form(Text) ->
    {ok, Toks, _} = erl_scan:string(Text),
    {ok, Form} = erl_parse:parse_form(Toks),
    Form.

run(Path, TargetPath, Rounds) ->
    ok = load(Path),
    Beam = target(),
    {module, ?T} = code:load_binary(?T, "target.erl", Beam),
    ok = ?T:load(TargetPath),
    Resource = ?T:new(),
    %% More callers than dirty schedulers: the next call begins as soon as one ends, also while
    %% the node loads, and only one that begins then takes the lock of the callbacks.
    Ticker = spawn_opt(fun ticks/0, [link, {scheduler, 2}]),
    Callers = [spawn_monitor(fun() -> calls(Resource, 0) end) || _ <- lists:seq(1, 8)],
    Self = self(),
    %% The other scheduler loads: this one runs the ticks.
    spawn_opt(fun() ->
                      Self ! {loaded, [upgrade(Beam, TargetPath) || _ <- lists:seq(1, Rounds)]}
              end, [link, {scheduler, 1}]),
    Loaded = receive {loaded, Results} -> lists:usort(Results) end,
    Seen = [begin
                Pid ! stop,
                receive {'DOWN', Ref, process, Pid, Reason} -> Reason end
            end || {Pid, Ref} <- Callers],
    unlink(Ticker),
    exit(Ticker, kill),
    {Loaded, lists:usort(Seen)}.

upgrade(Beam, Path) ->
    {module, ?T} = code:load_binary(?T, "target.erl", Beam),
    ?T:load(Path).

%% Each tick ends its time slice: loading code needs the progress of every scheduler.
ticks() -> tick(), erlang:yield(), ticks().

calls(Resource, N) ->
    case call(?T, Resource) of
        true -> receive stop -> exit(every_call_saw_the_ticks) after 0 -> calls(Resource, N + 1) end;
        Other -> exit({call, N, Other})
    end.
