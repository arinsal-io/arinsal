-module(rt_map_ownership_bif).
%% The type pass rewrites maps:put/3 on a known map into put_map_assoc; without it, as in code
%% compiled with no_type_opt or by an older compiler, the call stays a call_ext of the BIF,
%% which the loader lowers to call_light_bif. Owned maps reach maps:put/3 and maps:update/3
%% directly here, with call tracing and save_calls on the BIF exports. erl decides every
%% value.
-compile([no_type_opt]).
-export([cases/0, run/1, op_shapes/0]).
-export([bif_put/0, bif_put_retained/0, bif_put_traced/0, bif_put_save_calls/0]).

cases() -> [bif_put, bif_put_retained, bif_put_traced, bif_put_save_calls].

run(Case) ->
    Parent = self(),
    {Pid, Mon} = spawn_monitor(fun() -> Parent ! {self(), result, ?MODULE:Case()} end),
    receive
        {Pid, result, R} -> receive {'DOWN', Mon, _, _, _} -> ok end, {R, []};
        {'DOWN', Mon, _, _, Reason} -> {crashed, Reason}
    after 60000 -> exit(Pid, kill), timeout
    end.

op_shapes() ->
    [{bp_loop, 3, call_ext}, {bk_loop, 4, call_ext}, {bt_loop, 3, call_ext},
     {bs_loop, 3, call_ext}].

pairs(N) -> [{K, K * 10} || K <- lists:seq(1, N)].

layout(M) -> {map_size(M), erts_debug:flat_size(M), lists:sort(maps:to_list(M))}.

collect(Acc) ->
    receive
        {collect, P} -> P ! {self(), lists:reverse(Acc)};
        E -> collect([E | Acc])
    end.

bif_put() ->
    R = bp_run(8),
    Grown = bp_run(40),
    [{r, layout(R)}, {grown, layout(Grown)}].

bp_run(Keys) -> bp_loop(0, 300, maps:from_list(pairs(Keys))).

bp_loop(N, N, M) -> M;
bp_loop(I, N, M) -> bp_loop(I + 1, N, maps:put(I rem 12, I, M)).

%% Negative: every version is kept in a list.
bif_put_retained() ->
    {M, Acc} = bk_loop(0, 10, maps:from_list(pairs(3)), []),
    [{m, layout(M)}, {versions, [layout(V) || V <- Acc]}].

bk_loop(N, N, M, Acc) -> {M, Acc};
bk_loop(I, N, M, Acc) -> bk_loop(I + 1, N, maps:put(I rem 4, I, M), [M | Acc]).

%% Call tracing of maps:put/3: every call event holds the version the call received.
bif_put_traced() ->
    Parent = self(),
    Tracer = spawn(fun() -> collect([]) end),
    {Pid, Mon} = spawn_monitor(fun() ->
                                       receive go -> ok end,
                                       exit({done, bt_loop(0, 6, maps:from_list(pairs(3)))})
                               end),
    1 = erlang:trace(Pid, true, [call, {tracer, Tracer}]),
    erlang:trace_pattern({maps, put, 3}, true, []),
    Pid ! go,
    R = receive {'DOWN', Mon, _, _, {done, R0}} -> R0 end,
    Ref = erlang:trace_delivered(Pid),
    receive {trace_delivered, Pid, Ref} -> ok end,
    erlang:trace_pattern({maps, put, 3}, false, []),
    Tracer ! {collect, Parent},
    Events = receive {Tracer, Es} -> Es end,
    Norm = [case E of
                {trace, Pid, call, {maps, put, [K, V, M]}} -> {call, K, V, layout(M)};
                {trace, _, Kind, _} -> {other, Kind}
            end || E <- Events],
    [{r, layout(R)}, {events, Norm}].

bt_loop(N, N, M) -> M;
bt_loop(I, N, M) -> bt_loop(I + 1, N, maps:put(I rem 2, I, M)).

%% save_calls: the calls run through their exports and are recorded.
bif_put_save_calls() ->
    {_, Mon} = spawn_monitor(fun() ->
                                     process_flag(save_calls, 20),
                                     R = bs_loop(0, 8, maps:from_list(pairs(3))),
                                     {last_calls, L} = process_info(self(), last_calls),
                                     exit({done, R, L})
                             end),
    receive
        {'DOWN', Mon, _, _, {done, R, Calls}} ->
            [{r, layout(R)}, {calls, [C || {maps, _, _} = C <- Calls]}]
    end.

bs_loop(N, N, M) -> M;
bs_loop(I, N, M) -> bs_loop(I + 1, N, maps:put(I rem 3, I, M)).
