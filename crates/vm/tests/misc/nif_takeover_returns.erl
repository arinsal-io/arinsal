%% Callbacks of a resource type at the moments of a takeover: begun before the load, begun while the
%% load waits for the schedulers, and called without a pause.
-module(nif_takeover_returns).
-export([run/4, load/1]).
-export([shared/0, calls/1, stop/0, reset/1, hold/0, call_during/1, call_before/1, state/0,
         check/0, release/0]).
-nifs([shared/0, calls/1, stop/0, reset/1, hold/0, call_during/1, call_before/1, state/0,
       check/0, release/0]).

-define(T, nif_takeover_returns_target).

load(Path) -> erlang:load_nif(Path, 0).
shared() -> erlang:nif_error(not_loaded).
%% Dirty: calls the callback again and again until stop/0, which returns how many callbacks were
%% given the private data of another library.
calls(_) -> erlang:nif_error(not_loaded).
stop() -> erlang:nif_error(not_loaded).
%% Begins a round, in which this generation is loaded.
reset(_) -> erlang:nif_error(not_loaded).
%% `again` until the upgrade callback ran, which is a stop of the schedulers. Then it keeps its
%% scheduler until a callback of call_during/1 began or the load returned: a load that stops the
%% schedulers once more, to change the callbacks, has to wait.
hold() -> erlang:nif_error(not_loaded).
%% Dirty: calls the callback while the load waits for the scheduler of hold/0. The callback returns
%% after release/0: `true` if there was one, `released_by_nobody` after a minute without. It is
%% `missed` if the load did not wait.
call_during(_) -> erlang:nif_error(not_loaded).
%% Dirty: calls the callback now; it returns when a new function answered.
call_before(_) -> erlang:nif_error(not_loaded).
%% Whether call_during/1, or the callback of call_before/1, began.
state() -> erlang:nif_error(not_loaded).
%% After the load: whether a callback of call_during/1 still runs.
check() -> erlang:nif_error(not_loaded).
release() -> erlang:nif_error(not_loaded).

target() ->
    Forms = ["-module(nif_takeover_returns_target).", "-export([load/2, new/0, probe/0]).",
             "-nifs([new/0, probe/0]).", "load(Path, Info) -> erlang:load_nif(Path, Info).",
             "new() -> erlang:nif_error(not_loaded).", "probe() -> erlang:nif_error(not_loaded)."],
    {ok, ?T, Beam} = compile:forms([form(F) || F <- Forms], []),
    Beam.

form(Text) ->
    {ok, Toks, _} = erl_scan:string(Text),
    {ok, Form} = erl_parse:parse_form(Toks),
    Form.

%% `{During, Mixed, Before}`: what became of the callbacks that began while a load waited, how many
%% callbacks had the private data of another library, and what the callback that began before a load
%% saw. There are as many loads as `Paths`, and then as many as it takes until `Wanted` callbacks
%% began while a load waited. With 0 only the callback before a load is called.
run(Helper, [First | Paths], BeforePaths, Wanted) ->
    ok = load(Helper),
    Beam = target(),
    {module, ?T} = code:load_binary(?T, "target.erl", Beam),
    ok = ?T:load(First, {1, shared()}),
    {Resource, Address} = ?T:new(),
    Self = self(),
    spawn_opt(fun() ->
                      Self ! {done, rounds(Beam, Address, Paths, BeforePaths, Wanted)}
              end, [link, {scheduler, 1}]),
    Result = receive {done, Done} -> Done end,
    %% The callbacks had only its address.
    true = is_reference(Resource),
    Result.

rounds(Beam, Address, Paths, BeforePaths, 0) ->
    {[], 0, before(Beam, Address, lists:enumerate(length(Paths) + 2, BeforePaths))};
rounds(Beam, Address, Paths, BeforePaths, Wanted) ->
    {_, Calls} = spawn_monitor(fun() -> exit(calls(Address)) end),
    Libraries = lists:enumerate(2, Paths),
    {module, ?T} = code:load_binary(?T, "target.erl", Beam),
    During = loads(Beam, Address, Libraries, Libraries, Wanted, []),
    Mixed = stop(),
    true = ended(Calls),
    {During, Mixed, before(Beam, Address, lists:enumerate(length(Paths) + 2, BeforePaths))}.

loads(_, _, _, _, _, [{_, released_by_nobody} | _] = During) -> During;
loads(_, _, [], _, Wanted, During) when length(During) >= Wanted -> During;
loads(Beam, Address, [], All, Wanted, During) -> loads(Beam, Address, All, All, Wanted, During);
loads(Beam, Address, [{Generation, Path} | Rest], All, Wanted, During) ->
    loads(Beam, Address, Rest, All, Wanted, during(Beam, Address, Path, Generation) ++ During).

during(Beam, Address, Path, Generation) ->
    ok = reset(Generation),
    {_, Call} = spawn_monitor(fun() -> exit(call_during(Address)) end),
    Holds = [element(2, spawn_opt(fun() -> holds() end, [monitor, {scheduler, S}]))
             || S <- [2, 3, 4]],
    began(),
    ok = ?T:load(Path, {Generation, shared()}),
    Runs = check(),
    %% The callback waits for this process, which needs the code permission and purges the library
    %% that the callback runs in.
    {module, ?T} = code:load_binary(?T, "target.erl", Beam),
    ok = release(),
    [ok = ended(Hold) || Hold <- Holds],
    case ended(Call) of
        missed -> [];
        Released -> [{Runs, Released}]
    end.

%% Each load after the first purges the library before.
before(Beam, Address, Loads) ->
    {Last, _} = lists:last(Loads),
    ok = reset(Last),
    {_, Call} = spawn_monitor(fun() -> exit(call_before(Address)) end),
    began(),
    [begin
         {module, ?T} = code:load_binary(?T, "target.erl", Beam),
         ok = ?T:load(Path, {Generation, shared()})
     end || {Generation, Path} <- Loads],
    Last = ?T:probe(),
    ended(Call).

began() ->
    case state() of
        1 -> ok;
        0 -> erlang:yield(), began()
    end.

holds() ->
    case hold() of
        ok -> exit(ok);
        again -> erlang:yield(), holds()
    end.

ended(Monitor) -> receive {'DOWN', Monitor, process, _, Result} -> Result end.
