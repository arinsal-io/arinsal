%% Hot code loading while processes loop in the module, and soft and hard purge with processes
%% in old code.
-module(t2_reload).
-export([reload/0, soft_purge/0, hard_purge/0, many/0]).

-define(M, t2_reload_target).

beam(V) ->
    Path = filename:join([filename:dirname(code:which(?MODULE)), V, "t2_reload_target.beam"]),
    {ok, Bin} = file:read_file(Path),
    {Path, Bin}.

%% On Arinsal each version runs spin/2, the loops' work, in a region (install returns `none` on
%% erl), so the loads and purges below replace and remove code with regions running in it.
load(V) ->
    {Path, Bin} = beam(V),
    case tier2_sync:install(fun() -> {module, ?M} = code:load_binary(?M, Path, Bin) end, [?M]) of
        none -> ok;
        [{?M, spin, 2}] -> ok
    end.

start(F) ->
    {P, Mon} = spawn_monitor(fun() -> exit({result, ?M:F(self(), 0)}) end),
    {P, Mon}.

probe({P, _}) ->
    P ! {self(), probe},
    receive {P, Code, Vsn} -> {Code, Vsn} after 5000 -> no_reply end.

finish({P, Mon}) ->
    P ! stop,
    down({P, Mon}).

down({P, Mon}) ->
    receive {'DOWN', Mon, process, P, Reason} -> Reason after 5000 -> still_alive end.

reload() ->
    ok = load("v1"),
    L = start(local_loop),
    R = start(remote_loop),
    B = start(body_loop),
    Held = ?M:held_fun(),
    P1 = [probe(X) || X <- [L, R, B]],
    false = erlang:check_old_code(?M),
    %% The remote loop leaves the old code with its first step after the load, which may come before
    %% the check below.
    {RP, _} = R,
    true = erlang:suspend_process(RP),
    ok = load("v2"),
    Old = erlang:check_old_code(?M),
    InOld = [erlang:check_process_code(P, ?M) || {P, _} <- [L, R, B]],
    true = erlang:resume_process(RP),
    %% The first probe after the load may still be served by the old loop; the second shows
    %% where each loop is.
    _ = [probe(X) || X <- [L, R, B]],
    P2 = [probe(X) || X <- [L, R, B]],
    Calls = {?M:vsn(), Held(x), ?M:call_held(Held), (?M:held_fun())(y)},
    %% Leave the old local loop through a fully qualified call.
    {LP, _} = L,
    LP ! {self(), leave},
    receive {LP, 1, left} -> ok end,
    P3 = probe(L),
    {P1, Old, InOld, P2, Calls, P3, [finish(X) || X <- [L, R, B]], code:purge(?M)}.

soft_purge() ->
    ok = load("v1"),
    L = start(local_loop),
    B = start(body_loop),
    R = start(remote_loop),
    _ = [probe(X) || X <- [L, B, R]],
    ok = load("v2"),
    _ = [probe(X) || X <- [L, B, R]],
    Refused = code:soft_purge(?M),
    StillThere = [probe(X) || X <- [L, B, R]],
    FinL = finish(L),
    Refused2 = code:soft_purge(?M),
    FinB = finish(B),
    Accepted = code:soft_purge(?M),
    After = {erlang:check_old_code(?M), probe(R), ?M:vsn()},
    {Refused, StillThere, FinL, Refused2, FinB, Accepted, After, finish(R),
     code:delete(?M), code:purge(?M)}.

hard_purge() ->
    ok = load("v1"),
    L = start(local_loop),
    B = start(body_loop),
    R = start(remote_loop),
    Held = ?M:held_fun(),
    _ = [probe(X) || X <- [L, B, R]],
    ok = load("v2"),
    _ = [probe(X) || X <- [L, B, R]],
    Purged = code:purge(?M),
    Downs = [down(X) || X <- [L, B]],
    Alive = probe(R),
    Held1 = try Held(x) of V -> V catch C:E -> {C, element(1, E)} end,
    Again = {code:purge(?M), code:delete(?M), code:purge(?M)},
    Undef = try ?M:vsn() of V2 -> V2 catch C2:E2 -> {C2, E2} end,
    {Purged, Downs, Alive, Held1, Again, Undef, undef_exit(finish(R))}.

%% The remote loop left without code exits with its loop counter in the trace.
undef_exit({undef, [{M, F, Args, Info} | _]}) -> {undef, {M, F, length(Args), Info}};
undef_exit(Other) -> Other.

%% Repeated reloads under running loops; every loop must end in the newest code.
many() ->
    ok = load("v1"),
    Rs = [start(remote_loop) || _ <- lists:seq(1, 4)],
    Seen = [begin
                V = "v" ++ integer_to_list(1 + I rem 2),
                _ = code:purge(?M),
                ok = load(V),
                _ = [probe(X) || X <- Rs],
                {[probe(X) || X <- Rs], ?M:vsn()}
            end || I <- lists:seq(1, 10)],
    {Seen, [finish(X) || X <- Rs], code:purge(?M)}.
