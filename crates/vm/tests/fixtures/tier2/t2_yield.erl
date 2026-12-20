%% Long loops that are preempted mid-loop, observed from another process while they run. On
%% Arinsal count/1, walk/3, body/1, spin/1 and sum_to/2 run in regions (the install rule admits
%% their shapes); the mutual recursions (ping/pong, even_/odd_) and the loops with calls stay
%% baseline, as the rule admits neither.
-module(t2_yield).
-export([observe/0, reductions/0, inc_exported/1]).

observe() ->
    [observe(Name, Fun) || {Name, Fun} <- [{count, fun() -> count(0) end},
                                           {pair, fun() -> ping(0, []) end},
                                           {walk, fun() -> L = lists:seq(1, 1000), walk(L, 0, L) end},
                                           {body, fun() -> body_forever() end}]].

count(N) -> count(N + 1).

ping(N, L) when length(L) < 50 -> pong(N, [N | L]);
ping(N, _) -> pong(N, []).

pong(N, L) -> ping(N + 1, L).

walk([], S, All) -> walk(All, S, All);
walk([H | T], S, All) -> walk(T, S + H, All).

body_forever() ->
    _ = body(20000),
    body_forever().

body(0) -> [];
body(N) -> [N | body(N - 1)].

%% Samples are timing dependent; only what holds for every sample is returned.
observe(Name, Fun) ->
    {P, Mon} = spawn_monitor(Fun),
    Samples = sample(P, 200, []),
    exit(P, kill),
    receive {'DOWN', Mon, process, P, Reason} -> ok end,
    Currents = [C || {C, _, _} <- Samples],
    Stacks = [S || {_, S, _} <- Samples],
    Reds = [R || {_, _, R} <- Samples],
    {Name, Reason,
     %% current_function is always a function of the loop.
     lists:usort([ok(in_loop(Name, C)) || C <- Currents]),
     %% the stack trace starts in the loop and holds only its frames and erlang's.
     lists:usort([ok(stack_ok(Name, S)) || S <- Stacks]),
     %% reductions never go back, and grow from the first to the last sample.
     lists:sort(Reds) =:= Reds,
     lists:last(Reds) > hd(Reds)}.

sample(_, 0, Acc) -> lists:reverse(Acc);
sample(P, N, Acc) ->
    [{current_function, C}, {current_stacktrace, S}, {reductions, R}] =
        process_info(P, [current_function, current_stacktrace, reductions]),
    case R > 4000 of
        true ->
            erlang:yield(),
            sample(P, N - 1, [{C, S, R} | Acc]);
        false ->
            erlang:yield(),
            sample(P, N, Acc)
    end.

ok(true) -> ok;
ok(Other) -> Other.

functions(count) -> [{?MODULE, count, 1}];
functions(pair) -> [{?MODULE, ping, 2}, {?MODULE, pong, 2}];
functions(walk) -> [{?MODULE, walk, 3}];
functions(body) -> [{?MODULE, body, 1}, {?MODULE, body_forever, 0}].

in_loop(Name, MFA) ->
    case lists:member(MFA, functions(Name)) of
        true -> true;
        false -> MFA
    end.

stack_ok(Name, [{M, F, A, _} | _] = Stack) ->
    Frames = [{Mod, Fn, Ar} || {Mod, Fn, Ar, _} <- Stack],
    Allowed = functions(Name),
    Bad = [X || {Mod, Fn, _} = X <- Frames, not lists:member(X, Allowed),
                not (Mod =:= ?MODULE andalso hd(atom_to_list(Fn)) =:= $-)],
    case lists:member({M, F, A}, Allowed) andalso Bad =:= [] of
        true -> true;
        false -> Frames
    end.

%% A loop without allocation costs the same reductions however often it is preempted.
reductions() ->
    [measure(Fun) || Fun <- [fun() -> spin(1000000) end,
                             fun() -> even_(1000000) end,
                             fun() -> sum_to(1000000, 0) end,
                             fun() -> spin(3999) end,
                             fun() -> spin(4000) end,
                             fun() -> spin(4001) end,
                             fun() -> local_calls(100000, 0) end,
                             fun() -> remote_calls(100000, 0) end]].

measure(Fun) ->
    Self = self(),
    {P, Mon} = spawn_monitor(fun() ->
        {reductions, R0} = process_info(self(), reductions),
        V = Fun(),
        {reductions, R1} = process_info(self(), reductions),
        Self ! {self(), V, R1 - R0}
    end),
    receive
        {P, V, D} ->
            receive {'DOWN', Mon, process, P, normal} -> ok end,
            {V, {reductions, D}}
    end.

spin(0) -> done;
spin(N) -> spin(N - 1).

sum_to(0, S) -> S;
sum_to(N, S) -> sum_to(N - 1, S + N).

even_(0) -> true;
even_(N) -> odd_(N - 1).

odd_(0) -> false;
odd_(N) -> even_(N - 1).

local_calls(0, A) -> A;
local_calls(N, A) ->
    B = inc(A),
    local_calls(N - 1, B).

remote_calls(0, A) -> A;
remote_calls(N, A) ->
    B = ?MODULE:inc_exported(A),
    remote_calls(N - 1, B).

inc(X) -> X + 1.

inc_exported(X) -> X + 1.
