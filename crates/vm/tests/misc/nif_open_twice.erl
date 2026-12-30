%% A library that opens one resource type twice, with other callbacks, in its load and its upgrade.
-module(nif_open_twice).
-export([run/1, loads/4, load/1, new/0, call/1]).
-nifs([new/0, call/1]).

load(Path) -> erlang:load_nif(Path, 0).
new() -> erlang:nif_error(not_loaded).
call(_) -> erlang:nif_error(not_loaded).

%% Which callback a resource has after each load.
run(Paths) ->
    {ok, Beam} = file:read_file(code:which(?MODULE)),
    %% No frame of old code stays: the load after the next purges it.
    ?MODULE:loads(Beam, Paths, [], []).

loads(_, [], _, Seen) -> lists:reverse(Seen);
loads(Beam, [Path | Paths], Resources, Seen) ->
    {module, ?MODULE} = code:load_binary(?MODULE, "nif_open_twice.erl", Beam),
    ok = ?MODULE:load(Path),
    All = [?MODULE:new() | Resources],
    Calls = [?MODULE:call(Resource) || Resource <- All],
    ?MODULE:loads(Beam, Paths, All, [Calls | Seen]).
