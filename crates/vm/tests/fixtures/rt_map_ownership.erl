-module(rt_map_ownership).
-export([cases/0, run/1, server/1, id/1]).
-export([init/1, handle_call/3, handle_cast/2, terminate/2]).
-export([unchanged_put/0, retained_versions/0, alias_registers/0, captured_in_fun/0,
         stored_elsewhere/0, sent_mid_loop/0, exception_mid_chain/0, gc_mid_chain/0,
         hashmap_children/0, flat_to_hamt/0, hash_collisions/0, non_immediate_keys/0,
         float_vs_integer/0, literal_seed/0, struct_chain/0, update_with_acc/0,
         server_state/0, trace_mid_loop/0, reload_mid_loop/0, two_maps_one_loop/0,
         bignum_churn/0, deep_hamt_update/0, gen_server_state/0]).
-export([exact_miss_after_valid/0, source_as_key_value/0, joins/0, repeated_arguments/0,
         two_outside_callers/0, zero_trip/0, skipped_update_backedge/0, captured_self_loop/0,
         external_reentry/0, paused_loop_trace/0, paused_loop_reload/0,
         paused_loop_trace_reload/0, nif_reads_map/0, ext_fill/3,
         op_shapes/0]).
-export([own_assoc/0, own_exact/0, own_gc/0, own_bignum/0, own_old_heap/0, own_grow/0,
         own_float_keys/0, own_exception/0, own_traced/0, own_retained/0, own_alias/0,
         own_nif/0, own_sent/0, own_pdict/0, own_captured/0, own_one_kept_caller/0]).
-export([own_recv/0, own_recv_gs/0, own_recv_sent/0, own_recv_ets/0, own_recv_fun/0,
         own_recv_sys/0]).
-export([own_bif_put/0, own_bif_retained/0, own_bif_traced/0, own_bif_save_calls/0]).
-export([system_continue/3, system_terminate/4, system_get_state/1, system_replace_state/2]).

%% Map ownership soundness suite. Each case drives a code shape an in-place map update would
%% target (self-tail-recursive loops carrying a map in X registers, put chains in one function,
%% struct-style exact update chains, maps:update_with/4 accumulators, a server state loop) in a
%% situation where an older version of the map is still reachable, and returns the final value
%% together with every retained version. erl 29.1.1 decides every value; erts_debug:flat_size/1
%% pins the flatmap/HAMT layout and erts_debug:same/2 the identity erts keeps (erl_map.c
%% erts_maps_put/erts_maps_update return the input map when the value is unchanged).

cases() ->
    [unchanged_put, retained_versions, alias_registers, captured_in_fun, stored_elsewhere,
     sent_mid_loop, exception_mid_chain, gc_mid_chain, hashmap_children, flat_to_hamt,
     hash_collisions, non_immediate_keys, float_vs_integer, literal_seed, struct_chain,
     update_with_acc, server_state, trace_mid_loop, reload_mid_loop, two_maps_one_loop,
     bignum_churn, deep_hamt_update, gen_server_state, exact_miss_after_valid,
     source_as_key_value, joins, repeated_arguments, two_outside_callers, zero_trip,
     skipped_update_backedge, captured_self_loop, external_reentry, paused_loop_trace,
     paused_loop_reload, paused_loop_trace_reload, nif_reads_map, own_assoc, own_exact,
     own_gc, own_bignum, own_old_heap, own_grow, own_float_keys, own_exception, own_traced,
     own_retained, own_alias, own_nif, own_sent, own_pdict, own_captured,
     own_one_kept_caller, own_recv, own_recv_gs, own_recv_sent, own_recv_ets, own_recv_fun,
     own_recv_sys, own_bif_put, own_bif_retained, own_bif_traced, own_bif_save_calls].

run(Case) ->
    Parent = self(),
    {Pid, Mon} = spawn_monitor(fun() -> Parent ! {self(), result, ?MODULE:Case()} end),
    receive
        %% {Asserted, Observed}: this suite records no unasserted measurements.
        {Pid, result, R} -> receive {'DOWN', Mon, _, _, _} -> ok end, {R, []};
        {'DOWN', Mon, _, _, Reason} -> {crashed, Reason}
    after 60000 -> exit(Pid, kill), timeout
    end.

id(X) -> X.

flat(N) -> maps:from_list([{K, K * 10} || K <- lists:seq(1, N)]).

layout(M) -> {map_size(M), erts_debug:flat_size(M), lists:sort(maps:to_list(M))}.

%% Loop shapes ------------------------------------------------------------------------------

%% Frameless self-tail-recursive update carried in an X register.
fill(N, N, M) -> M;
fill(I, N, M) -> fill(I + 1, N, M#{I rem 4 => I}).

%% Exact update of existing keys only.
bump(N, N, M) -> M;
bump(I, N, #{c := C} = M) -> bump(I + 1, N, M#{c := C + 1}).

%% Grows the map by one fresh key per iteration.
grow(N, N, M) -> M;
grow(I, N, M) -> grow(I + 1, N, M#{I => I * 2}).

%% The loop hands every version to Keep before the next update.
fill_keep(N, N, M, _Keep) -> M;
fill_keep(I, N, M, Keep) ->
    Keep(I, M),
    fill_keep(I + 1, N, M#{I rem 4 => I, I => I}, Keep).

%% Cases ------------------------------------------------------------------------------------

unchanged_put() ->
    F = flat(10),
    H = flat(40),
    Puts = [{erts_debug:same(maps:put(K, V, M), M), erts_debug:same(M#{K => V}, M),
             erts_debug:same(M#{K := V}, M), erts_debug:same(maps:update(K, V, M), M)}
            || M <- [F, H], {K, V} <- [{3, 30}, {7, 70}]],
    Changed = [erts_debug:same(M#{3 => 31}, M) || M <- [F, H]],
    %% A first put that does not change the value, followed by changing ones.
    F2 = F#{3 => 30},
    F3 = F2#{4 => 41, 5 => 51},
    H2 = H#{3 => 30},
    H3 = H2#{4 => 41},
    Same = [erts_debug:same(F2, F), erts_debug:same(H2, H)],
    %% erl_map.c shares the keys tuple of a flatmap between versions.
    Keys = [erts_debug:same(erts_internal:map_to_tuple_keys(F3),
                            erts_internal:map_to_tuple_keys(F)),
            erts_debug:same(erts_internal:map_to_tuple_keys(fill(0, 8, F)),
                            erts_internal:map_to_tuple_keys(F))],
    [{puts, Puts}, {changed, Changed}, {same, Same}, {keys_shared, Keys},
     {values, [layout(X) || X <- [F, F2, F3, H, H2, H3]]},
     {loop_same, [layout(same_loop(0, 6, F)), layout(F)]}].

same_loop(N, N, M) -> M;
same_loop(I, N, M) -> same_loop(I + 1, N, M#{1 => 10}).

retained_versions() ->
    Self = self(),
    Seed = flat(6),
    %% Each version is checked against an independently rebuilt one when it is handed out
    %% (during the loop) and again after every later update (after the loop).
    Keep = fun(I, M) ->
                   put({during, I}, M =:= expect_keep(Seed, I)),
                   I rem 3 =:= 0 andalso put({v, I}, M)
           end,
    R1 = fill_keep(0, 20, Seed, Keep),
    During = [get({during, I}) || I <- lists:seq(0, 19)],
    After = [get({v, I}) =:= expect_keep(Seed, I) || I <- lists:seq(0, 19, 3)],
    Kept = [{I, layout(get({v, I}))} || I <- lists:seq(0, 19, 3)],
    %% A version reused as the seed of a second run, the first result still live.
    R2 = fill(100, 110, R1),
    R3 = fill(200, 205, R2),
    Self ! done,
    receive done -> ok end,
    [{during, During}, {after_loop, After}, {seed, layout(Seed)}, {kept, Kept},
     {r1, layout(R1)}, {r2, layout(R2)},
     {r3, layout(R3)}, {r1_again, layout(R1)}].

alias_registers() ->
    M0 = flat(5),
    %% M0 lives in a Y register across calls while its successors flow in X registers.
    A = M0#{1 := a},
    B = id(A),
    C = B#{2 := b},
    D = fill(0, 6, C),
    {X, Y} = {D#{9 => x}, D},
    E = Y#{9 => y},
    %% The same map passed twice to one loop.
    {P, Q} = two_maps_same(0, 5, M0, M0),
    [{values, [layout(T) || T <- [M0, A, B, C, D, X, Y, E, P, Q]]},
     {same_ab, erts_debug:same(A, B)}, {same_dy, erts_debug:same(D, Y)}].

two_maps_same(N, N, A, B) -> {A, B};
two_maps_same(I, N, A, B) -> two_maps_same(I + 1, N, A#{I => a}, B#{I => b}).

captured_in_fun() ->
    M0 = flat(8),
    Funs = capture_loop(0, 6, M0, []),
    Final = fill(0, 4, M0),
    [{captured, [layout(F()) || F <- Funs]}, {final, layout(Final)}, {m0, layout(M0)},
     {env, [length(element(2, erlang:fun_info(F, env))) || F <- Funs]}].

capture_loop(N, N, _M, Acc) -> lists:reverse(Acc);
capture_loop(I, N, M, Acc) ->
    F = fun() -> M end,
    capture_loop(I + 1, N, M#{I => {cap, I}}, [F | Acc]).

stored_elsewhere() ->
    T = ets:new(rt_map_ownership, [set, private]),
    Key = {rt_map_ownership, stored},
    M0 = flat(5),
    store_loop(0, 8, M0, T, Key, []),
    {Tuples, Final} = receive {stored, Ts, F} -> {Ts, F} end,
    EtsVersions = [{I, layout(V)} || {I, V} <- lists:sort(ets:tab2list(T))],
    Pt = persistent_term:get(Key),
    persistent_term:erase(Key),
    ets:delete(T),
    Pd = [{I, layout(get({pd, I}))} || I <- lists:seq(0, 7)],
    [{tuples, [{I, layout(V), layout(W)} || {I, V, W} <- Tuples]}, {ets, EtsVersions},
     {pdict, Pd}, {persistent_term, layout(Pt)}, {final, layout(Final)}].

store_loop(N, N, M, _T, _Key, Acc) -> self() ! {stored, lists:reverse(Acc), M};
store_loop(I, N, M, T, Key, Acc) ->
    ets:insert(T, {I, M}),
    put({pd, I}, M),
    I =:= 3 andalso persistent_term:put(Key, M),
    M2 = M#{I rem 3 => {s, I}},
    store_loop(I + 1, N, M2, T, Key, [{I, M, M2} | Acc]).

sent_mid_loop() ->
    Parent = self(),
    Echo = spawn(fun() -> echo(Parent, []) end),
    M0 = flat(12),
    Final = send_loop(0, 10, M0, Echo),
    Echo ! {stop, self()},
    Remote = receive {echoed, Rs} -> Rs end,
    Selfs = [receive {self_copy, I, M} -> {I, layout(M)} end || I <- lists:seq(0, 9)],
    [{final, layout(Final)}, {remote, [{I, layout(M)} || {I, M} <- Remote]}, {self, Selfs}].

send_loop(N, N, M, _Echo) -> M;
send_loop(I, N, M, Echo) ->
    Echo ! {I, M},
    self() ! {self_copy, I, M},
    send_loop(I + 1, N, M#{I => sent, 0 => I}, Echo).

echo(Parent, Acc) ->
    receive
        {stop, P} -> P ! {echoed, lists:reverse(Acc)};
        {I, M} -> echo(Parent, [{I, M} | Acc])
    end.

exception_mid_chain() ->
    M0 = flat(6),
    H0 = flat(50),
    R1 = try
             M1 = M0#{1 := one},
             M2 = M1#{2 := two},
             put(m2, M2),
             M3 = M2#{missing := three},
             {no_error, M3}
         catch error:{badkey, K} -> {badkey, K, layout(get(m2))}
         end,
    R2 = try
             H1 = H0#{1 := one},
             put(h1, H1),
             maps:update(missing, x, H1)
         catch error:{badkey, K2} -> {badkey, K2, layout(get(h1))}
         end,
    R3 = try
             maps:put(k, v, id(not_a_map))
         catch error:{badmap, B} -> {badmap, B}
         end,
    %% An exception from inside a self-recursive loop after some updates.
    R4 = try boom(0, 10, M0) catch error:E4 -> {E4} end,
    R5 = try boom(0, 10, H0) catch error:badarith:_ -> {badarith, layout(H0)} end,
    R6 = catch_chain(M0),
    [{r1, R1}, {r2, R2}, {r3, R3}, {r4, element(1, R4)}, {r5, R5}, {r6, R6},
     {m0, layout(M0)}, {h0, layout(H0)}].

boom(N, N, M) -> M;
boom(I, N, M) when I < 5 -> boom(I + 1, N, M#{I rem 2 => I});
boom(I, N, M) -> boom(I + 1, N, M#{I rem 2 => I + id(a)}).

catch_chain(M) ->
    M1 = M#{a => 1},
    Caught = try M1#{nope := 2} catch error:E -> E end,
    M2 = M1#{b => 2},
    {Caught, layout(M1), layout(M2)}.

gc_mid_chain() ->
    M0 = flat(20),
    M1 = M0#{1 := lists:seq(1, 5)},
    erlang:garbage_collect(),
    M2 = M1#{2 := <<"bin">>},
    erlang:garbage_collect(self(), [{type, minor}]),
    M3 = M2#{3 := {t, 3}},
    G = gc_loop(0, 300, M3),
    H = gc_loop(0, 50, flat(60)),
    [{chain, [layout(X) || X <- [M0, M1, M2, M3]]}, {loop, layout(G)}, {hamt_loop, layout(H)}].

gc_loop(N, N, M) -> M;
gc_loop(I, N, M) ->
    I rem 50 =:= 7 andalso erlang:garbage_collect(),
    gc_loop(I + 1, N, M#{I rem 7 => lists:seq(1, I rem 5)}).

hashmap_children() ->
    H = flat(100),
    Children = erts_internal:map_hashmap_children(H),
    Before = [erts_debug:flat_size(C) || C <- Children],
    H2 = grow_update(0, 100, H),
    After = [erts_debug:flat_size(C) || C <- Children],
    Children2 = erts_internal:map_hashmap_children(H2),
    Nested = [erts_internal:map_hashmap_children(C) || C <- Children, is_map(C)],
    [{n_children, length(Children)}, {before, Before}, {after_update, After},
     {children_equal, Children =:= erts_internal:map_hashmap_children(H)},
     {children2, [erts_debug:flat_size(C) || C <- Children2]}, {h, layout(H)},
     {h2, layout(H2)}, {nested, length(Nested)}].

grow_update(N, N, M) -> M;
grow_update(I, N, M) -> grow_update(I + 1, N, M#{I + 1 := I * 3}).

flat_to_hamt() ->
    M30 = flat(30),
    Versions = transition(30, 36, M30, []),
    %% Back from a HAMT: removing keys keeps it a HAMT until rebuilt by from_list.
    M33 = flat(33),
    Shrunk = maps:remove(33, M33),
    Rebuilt = maps:from_list(maps:to_list(Shrunk)),
    [{versions, [layout(V) || V <- Versions]}, {m30, layout(M30)},
     {shrunk, layout(Shrunk)}, {rebuilt, layout(Rebuilt)},
     {grow, layout(grow(0, 40, #{}))}, {grow_from_31, layout(grow(31, 34, flat(31)))}].

transition(N, N, M, Acc) -> lists:reverse([M | Acc]);
transition(I, N, M, Acc) -> transition(I + 1, N, M#{I + 1 => I}, [M | Acc]).

hash_collisions() ->
    Ks = [764492191, 2361333849],
    Base = flat(40),
    C0 = maps:merge(Base, maps:from_list([{K, K} || K <- Ks])),
    C1 = C0#{764492191 := one},
    C2 = C1#{2361333849 := two},
    C3 = coll_loop(0, 10, C2),
    Small = maps:from_list([{K, K} || K <- Ks]),
    S1 = Small#{764492191 := x},
    [{values, [layout(X) || X <- [C0, C1, C2, C3, Small, S1]]},
     {gets, [{maps:get(K, X), maps:find(K, X)} || X <- [C0, C1, C2, C3], K <- Ks]}].

coll_loop(N, N, M) -> M;
coll_loop(I, N, M) ->
    K = case I rem 2 of 0 -> 764492191; 1 -> 2361333849 end,
    coll_loop(I + 1, N, M#{K := I}).

non_immediate_keys() ->
    M = keys_loop(0, 40, #{}),
    M2 = keys_loop(40, 60, M),
    Big = 1 bsl 80,
    K0 = #{Big => big, <<"bin">> => bin, {t, 1} => tuple, [1, 2] => list, 2.5 => float,
           #{inner => 1} => map},
    K1 = K0#{Big := big2, <<"bin">> := bin2, #{inner => 1} := map2},
    [{m, layout(M)}, {m2, layout(M2)}, {k0, layout(K0)}, {k1, layout(K1)},
     {same_key_new_term, erts_debug:same(K0#{(1 bsl 80) => big}, K0)}].

keys_loop(N, N, M) -> M;
keys_loop(I, N, M) ->
    K = case I rem 5 of
            0 -> <<I:16>>;
            1 -> float(I rem 7);
            2 -> {k, I rem 6};
            3 -> integer_to_list(I rem 4);
            4 -> 1 bsl (64 + I rem 3)
        end,
    keys_loop(I + 1, N, M#{K => #{I => I}}).

float_vs_integer() ->
    M0 = #{1 => int, 1.0 => float},
    M1 = M0#{1 := int2},
    M2 = M1#{1.0 := float2},
    M3 = M2#{0.0 => pos, -0.0 => neg},
    L = fi_loop(0, 40, #{}),
    [{values, [layout(X) || X <- [M0, M1, M2, M3, L]]},
     {gets, [maps:get(K, M3) || K <- [1, 1.0, 0.0, -0.0]]},
     {sizes, [map_size(X) || X <- [M0, M3, L]]}].

fi_loop(N, N, M) -> M;
fi_loop(I, N, M) ->
    K = case I rem 2 of 0 -> I rem 9; 1 -> float(I rem 9) end,
    fi_loop(I + 1, N, M#{K => I}).

literal_seed() ->
    Lit = #{a => 1, b => 2, c => 3},
    LitH = lit_hamt(),
    R1 = fill(0, 10, Lit),
    R2 = fill(0, 10, Lit),
    R3 = bump(0, 5, #{c => 0}),
    R4 = bump(0, 5, #{c => 0}),
    R5 = grow_update(0, 20, LitH),
    [{values, [layout(X) || X <- [R1, R2, R3, R4, R5]]},
     {literals, [layout(Lit), layout(lit_hamt()), layout(LitH)]}].

lit_hamt() ->
    #{1 => 1, 2 => 2, 3 => 3, 4 => 4, 5 => 5, 6 => 6, 7 => 7, 8 => 8, 9 => 9, 10 => 10,
      11 => 11, 12 => 12, 13 => 13, 14 => 14, 15 => 15, 16 => 16, 17 => 17, 18 => 18,
      19 => 19, 20 => 20, 21 => 21, 22 => 22, 23 => 23, 24 => 24, 25 => 25, 26 => 26,
      27 => 27, 28 => 28, 29 => 29, 30 => 30, 31 => 31, 32 => 32, 33 => 33, 34 => 34}.

%% Elixir struct updates compile to chains of exact updates on a map with '__struct__'.
struct_chain() ->
    S0 = #{'__struct__' => 'Elixir.User', name => <<"a">>, age => 1, tags => [], meta => #{}},
    S1 = S0#{name := <<"b">>},
    S2 = S1#{age := 2, tags := [x]},
    S3 = struct_loop(0, 10, S2),
    S4 = try S3#{nope := 1} catch error:{badkey, K} -> {badkey, K} end,
    [{values, [layout(X) || X <- [S0, S1, S2, S3]]}, {bad, S4}].

struct_loop(N, N, S) -> S;
struct_loop(I, N, #{age := A, tags := T} = S) ->
    struct_loop(I + 1, N, S#{age := A + 1, tags := [I | T], meta := #{i => I}}).

update_with_acc() ->
    Words = [lists:nth(I rem 7 + 1, [a, b, c, d, e, f, g]) || I <- lists:seq(1, 200)],
    Count = lists:foldl(fun(W, Acc) -> maps:update_with(W, fun(V) -> V + 1 end, 1, Acc) end,
                        #{}, Words),
    Big = lists:foldl(fun(I, Acc) -> maps:update_with(I rem 50, fun(V) -> [I | V] end, [I], Acc)
                      end, #{}, lists:seq(1, 400)),
    Mid = lists:foldl(fun(I, Acc) -> maps:update_with(I rem 50, fun(V) -> V + I end, I, Acc) end,
                      #{}, lists:seq(1, 25)),
    Mid2 = lists:foldl(fun(I, Acc) -> maps:update_with(I rem 50, fun(V) -> V * 2 end, 0, Acc) end,
                       Mid, lists:seq(1, 100)),
    Thrown = try
                 maps:update_with(a, fun(_) -> throw(inside) end, 0, Count)
             catch throw:inside -> {thrown, layout(Count)}
             end,
    [{count, layout(Count)}, {big, layout(Big)}, {mid, layout(Mid)}, {mid2, layout(Mid2)},
     {thrown, Thrown}].

server_state() ->
    S = spawn(?MODULE, server, [#{count => 0, items => #{}}]),
    Replies = [begin S ! {self(), {put, I rem 6, I}}, receive {S, St} -> St end end
               || I <- lists:seq(1, 40)],
    S ! {self(), history},
    History = receive {S, H} -> H end,
    S ! {self(), stop},
    receive {S, Final} -> ok end,
    [{replies, [layout(R) || R <- Replies]}, {history, [layout(H1) || H1 <- History]},
     {final, layout(Final)}].

server(State) -> server(State, []).

server(State, Hist) ->
    receive
        {From, {put, K, V}} ->
            #{count := C, items := Items} = State,
            New = State#{count := C + 1, items := Items#{K => V}},
            From ! {self(), New},
            Hist2 = case C rem 10 of 0 -> [State | Hist]; _ -> Hist end,
            server(New, Hist2);
        {From, history} ->
            From ! {self(), lists:reverse(Hist)},
            server(State, Hist);
        {From, stop} ->
            From ! {self(), State}
    end.

%% Negative control for loop ownership: tracing is enabled by the loop itself and the update
%% sits in a helper (tstep/2), so the loop carries no update of its own.
trace_mid_loop() ->
    Parent = self(),
    Tracer = spawn(fun() -> collect([]) end),
    erlang:trace_pattern({?MODULE, tstep, 2}, true, [local]),
    R = tloop(0, 10, flat(4), Tracer),
    erlang:trace(self(), false, [call, return_to]),
    erlang:trace_pattern({?MODULE, tstep, 2}, false, [local]),
    Tracer ! {collect, Parent},
    Events = receive {Tracer, Es} -> Es end,
    Norm = [case E of
                {trace, _, call, {Mod, F, [I, M]}} -> {call, Mod, F, I, layout(M)};
                {trace, _, return_to, MFA} -> {return_to, MFA};
                {trace, _, Kind, _} -> {other, Kind}
            end || E <- Events],
    [{result, layout(R)}, {events, Norm}].

tloop(N, N, M, _Tracer) -> M;
tloop(I, N, M, Tracer) ->
    I =:= 5 andalso erlang:trace(self(), true, [call, return_to, {tracer, Tracer}]),
    M2 = tstep(I, M),
    tloop(I + 1, N, M2, Tracer).

tstep(I, M) -> M#{I rem 3 => I, I => I}.

collect(Acc) ->
    receive
        {collect, P} -> P ! {self(), lists:reverse(Acc)};
        E -> collect([E | Acc])
    end.

%% Negative control: both reloaded loops are exported and call an opaque hook every iteration;
%% paused_loop_trace_reload/0 covers the unexported direct loop.
reload_mid_loop() ->
    Mod = rt_map_reload,
    load_reload(Mod, 1),
    Self = self(),
    Hook = fun(4) -> load_reload(Mod, 2), Self ! {soft_purge_in_old, code:soft_purge(Mod)};
              (7) -> Self ! {soft_purge_in_new, code:soft_purge(Mod)};
              (_) -> ok
           end,
    Ext = Mod:ext_loop(0, 10, Mod:seed(), Hook),
    P1 = receive {soft_purge_in_old, A} -> A end,
    P2 = receive {soft_purge_in_new, B} -> B end,
    load_reload(Mod, 3),
    %% A local loop keeps running the old code after the reload.
    Hook2 = fun(3) -> load_reload(Mod, 4), Self ! {soft_purge_local, code:soft_purge(Mod)};
               (_) -> ok
            end,
    Loc = Mod:loc_loop(0, 8, Mod:seed(), Hook2),
    P3 = receive {soft_purge_local, C} -> C end,
    P4 = code:soft_purge(Mod),
    code:delete(Mod),
    P5 = code:purge(Mod),
    [{ext, layout(Ext)}, {loc, layout(Loc)}, {purges, [P1, P2, P3, P4, P5]}].

load_reload(Mod, V) ->
    Src = "-module(rt_map_reload).\n"
          "-export([seed/0, version/0, ext_loop/4, loc_loop/4]).\n"
          "version() -> " ++ integer_to_list(V) ++ ".\n"
          "seed() -> #{lit => {v, " ++ integer_to_list(V) ++ "}, l => [1, 2, 3]}.\n"
          "ext_loop(N, N, M, _H) -> M;\n"
          "ext_loop(I, N, M, H) -> H(I),\n"
          "    rt_map_reload:ext_loop(I + 1, N, M#{I rem 3 => {version(), I}}, H).\n"
          "loc_loop(N, N, M, _H) -> M;\n"
          "loc_loop(I, N, M, H) -> H(I),\n"
          "    loc_loop(I + 1, N, M#{I rem 3 => {version(), I}}, H).\n",
    {ok, Toks, _} = erl_scan:string(Src),
    Forms = split_forms(Toks, [], []),
    {ok, Mod, Bin} = compile:forms(Forms, []),
    {module, Mod} = code:load_binary(Mod, "rt_map_reload.erl", Bin),
    ok.

split_forms([], [], Acc) -> lists:reverse(Acc);
split_forms([{dot, _} = Dot | Rest], Cur, Acc) ->
    {ok, Form} = erl_parse:parse_form(lists:reverse([Dot | Cur])),
    split_forms(Rest, [], [Form | Acc]);
split_forms([T | Rest], Cur, Acc) -> split_forms(Rest, [T | Cur], Acc).

two_maps_one_loop() ->
    A0 = flat(3),
    {A, B} = two(0, 20, A0, A0),
    {C, D} = two(0, 40, #{}, flat(33)),
    [{values, [layout(X) || X <- [A0, A, B, C, D]]}].

two(N, N, A, B) -> {A, B};
two(I, N, A, B) -> two(I + 1, N, A#{I rem 3 => I}, B#{I rem 5 => -I}).

bignum_churn() ->
    M = churn(0, 2000, 1, flat(4)),
    M2 = churn(0, 50, 7, M),
    [{m, layout(M)}, {m2, layout(M2)}].

churn(N, N, _, M) -> M;
churn(I, N, B, M) ->
    B2 = (B * 1000003 + I) rem (1 bsl 200),
    churn(I + 1, N, B2, M#{I rem 8 => B2}).

deep_hamt_update() ->
    Big = maps:from_list([{K, K} || K <- lists:seq(1, 1000)]),
    Kids = erts_internal:map_hashmap_children(Big),
    U1 = deep_loop(0, 500, Big),
    U2 = Big#{500 := changed},
    U3 = maps:put(1001, new, U2),
    [{big, erts_debug:flat_size(Big), lists:sum(maps:values(Big))},
     {u1, erts_debug:flat_size(U1), lists:sum(maps:values(U1))},
     {u2, layout(maps:with([499, 500, 501], U2))}, {u3, map_size(U3), erts_debug:flat_size(U3)},
     {kids_intact, Kids =:= erts_internal:map_hashmap_children(Big)},
     {kids, [erts_debug:flat_size(K) || K <- Kids]}].

deep_loop(N, N, M) -> M;
deep_loop(I, N, M) -> deep_loop(I + 1, N, M#{(I * 7) rem 1000 + 1 := I}).

%% gen_server keeps the previous state reachable while a callback runs (gen_server.erl
%% loop/try_handle_call): a callback that fails after updating its state must leave the
%% server with the state it had.
gen_server_state() ->
    process_flag(trap_exit, true),
    {ok, S} = gen_server:start_link(?MODULE, {self(), #{n => 0, log => []}}, []),
    Replies = [gen_server:call(S, {put, I rem 4, I}) || I <- lists:seq(1, 30)],
    ok = gen_server:cast(S, {put, cast, 1}),
    Bad = try gen_server:call(S, fail_after_update) catch exit:{{E, _}, _} -> E end,
    Status = receive {'EXIT', S, R} -> element(1, R) after 5000 -> no_exit end,
    Terminated = receive {terminated, T} -> layout(maps:remove(log, T)) after 5000 -> none end,
    {ok, S2} = gen_server:start_link(?MODULE, {self(), #{n => 0, log => []}}, []),
    Kept = gen_server:call(S2, {put, a, 1}),
    Same = gen_server:call(S2, {put, a, 1}),
    Final = gen_server:call(S2, state),
    gen_server:stop(S2),
    [{replies, [layout(maps:remove(log, R1)) || R1 <- Replies]}, {bad, Bad}, {exit, Status},
     {terminate_state, Terminated},
     {kept, layout(Kept)}, {same, layout(Same)}, {final, layout(Final)}].

init({Owner, State}) ->
    put(owner, Owner),
    {ok, State}.

terminate(_Reason, State) -> get(owner) ! {terminated, State}.

handle_call({put, K, V}, _From, #{n := N, log := L} = State) ->
    New = State#{K => V, n := N + 1, log := [K | L]},
    {reply, New, New};
handle_call(fail_after_update, _From, State) ->
    _New = State#{n := broken},
    error({badkey, still_old});
handle_call(state, _From, State) ->
    {reply, State, State}.

handle_cast({put, K, V}, State) -> {noreply, State#{K => V}}.

%% The version fill_keep/4 hands out at iteration I, rebuilt without the loop.
expect_keep(Seed, I) ->
    lists:foldl(fun(J, M) -> maps:put(J, J, maps:put(J rem 4, J, M)) end, Seed,
                lists:seq(0, I - 1)).

%% Exact update failing on its second pair after a valid first one: in a body (badkey) and
%% in a guard (the clause fails).
exact_miss_after_valid() ->
    M0 = flat(5),
    H0 = flat(40),
    Body = [try X#{1 := one, missing := two} catch error:E -> {error, E} end || X <- [M0, H0]],
    Guard = [guard_update(X) || X <- [M0, H0]],
    Loop = try miss_loop(0, 6, M0) catch error:E2 -> {error, E2} end,
    [{body, Body}, {guard, Guard}, {loop, Loop}, {m0, layout(M0)}, {h0, layout(H0)},
     {m0_same, erts_debug:same(M0, M0#{1 := 10})}].

guard_update(M) when map_size(M#{1 := one, missing := two}) > 0 -> matched;
guard_update(M) when map_size(M#{1 := one}) > 0 -> second_clause;
guard_update(_) -> no_clause.

miss_loop(N, N, M) -> M;
miss_loop(4, N, M) -> miss_loop(5, N, M#{2 := four, absent := x});
miss_loop(I, N, M) -> miss_loop(I + 1, N, M#{1 := I, 2 := I}).

%% The map itself as a key and as a value of its own update.
source_as_key_value() ->
    M0 = flat(4),
    K = M0#{M0 => as_key},
    V = M0#{v => M0},
    L = self_ref(0, 6, M0),
    [{key, layout(K)}, {value, layout(V)}, {loop, layout(L)}, {m0, layout(M0)},
     {nested_ok, maps:get(5, L) =:= self_ref(0, 5, M0)}].

self_ref(N, N, M) -> M;
self_ref(I, N, M) -> self_ref(I + 1, N, M#{I => M}).

%% Two paths join before the next update; the old map survives on one of them.
joins() ->
    M0 = flat(5),
    [{X, [layout(Y) || Y <- tuple_to_list(join(M0, X))]} || X <- [a, b, c]] ++
        [{loop, layout(join_loop(0, 12, M0))}, {m0, layout(M0)}].

join(M, X) ->
    M2 = case X of
             a -> M#{1 := a};
             b -> M;
             c -> M#{c => c}
         end,
    M3 = M2#{j => X},
    {M, M2, M3}.

join_loop(N, N, M) -> M;
join_loop(I, N, M) ->
    M2 = case I rem 3 of
             0 -> M#{I => zero};
             1 -> M;
             2 -> M#{1 := I}
         end,
    join_loop(I + 1, N, M2#{last => I}).

%% The same map in two argument registers of one loop; only one of them is updated.
repeated_arguments() ->
    M0 = flat(6),
    {A, B} = rep_loop(0, 8, M0, M0),
    {C, D} = two_maps_same(0, 4, M0, M0),
    [{a, layout(A)}, {b, layout(B)}, {b_same, erts_debug:same(B, M0)}, {c, layout(C)},
     {d, layout(D)}, {m0, layout(M0)}].

rep_loop(N, N, M, Orig) -> {M, Orig};
rep_loop(I, N, M, Orig) -> rep_loop(I + 1, N, M#{I => maps:get(1, Orig)}, Orig).

%% One loop entered from two callers with the same map.
two_outside_callers() ->
    M0 = flat(5),
    A = caller_a(M0),
    {B, Kept} = caller_b(M0),
    [{a, layout(A)}, {b, layout(B)}, {kept, layout(Kept)}, {m0, layout(M0)}].

caller_a(M) -> fill(0, 5, M).
caller_b(M) -> {fill(0, 3, M), M}.

%% A loop that runs no iteration returns its argument itself.
zero_trip() ->
    M0 = flat(5),
    H0 = flat(40),
    [{same, [erts_debug:same(fill(3, 3, M0), M0), erts_debug:same(grow(0, 0, H0), H0),
             erts_debug:same(bump(2, 2, #{c => 1}), #{c => 1})]},
     {values, [layout(fill(3, 3, M0)), layout(grow(0, 0, H0))]}].

%% Iterations that skip the update take the back edge with the map unchanged.
skipped_update_backedge() ->
    M0 = flat(5),
    R = skip(0, 12, M0),
    H = skip(0, 60, flat(30)),
    [{r, layout(R)}, {h, layout(H)}, {m0, layout(M0)}].

skip(N, N, M) -> M;
skip(I, N, M) when I rem 2 =:= 0 -> skip(I + 1, N, M);
skip(I, N, M) -> skip(I + 1, N, M#{I => I}).

%% A named fun loop whose environment holds the map it is seeded with.
captured_self_loop() ->
    Outer = flat(5),
    F = fun Loop(I, M) when I < 8 -> Loop(I + 1, M#{I => maps:get(1, Outer) + I});
            Loop(_, M) -> M
        end,
    R1 = F(0, Outer),
    R2 = F(3, R1),
    [{r1, layout(R1)}, {r2, layout(R2)}, {outer, layout(Outer)},
     {env, [layout(E) || E <- element(2, erlang:fun_info(F, env)), is_map(E)]}].

%% The loop re-enters itself through its export with the same map, then continues.
external_reentry() ->
    M0 = flat(4),
    R = ext_fill(0, 8, M0),
    [{r, layout(R)}, {inner, layout(maps:get(3, R))}, {m0, layout(M0)}].

ext_fill(N, N, M) -> M;
ext_fill(3, N, M) ->
    Inner = ?MODULE:ext_fill(5, 7, M),
    ext_fill(4, N, M#{3 => Inner});
ext_fill(I, N, M) -> ext_fill(I + 1, N, M#{I rem 2 => I}).

%% An unexported direct self-tail loop reached through an exported wrapper, paused in a
%% worker. While it is paused another process enables call/return_to tracing on it, loads a
%% fresh version of its module and runs that fresh code to completion; then the old code is
%% resumed. The worker saves its calls (save_calls). Trace arguments are copies that must
%% stay equal to the versions of that iteration after the loop wrote later versions. With
%% both, the reload makes the traced code old and erts drops its breakpoints: no call events.
paused_loop_trace() -> paused_loop(true, false).
paused_loop_reload() -> paused_loop(false, true).
paused_loop_trace_reload() -> paused_loop(true, true).

paused_loop(Trace, Reload) ->
    Mod = rt_map_paused,
    Shapes = load_paused(Mod, 1),
    Self = self(),
    Tracer = spawn(fun() -> collect([]) end),
    Seed = flat(4),
    Worker = spawn(fun() ->
                       process_flag(save_calls, 20),
                       R = Mod:run(10, Seed, Self),
                       {last_calls, Calls} = process_info(self(), last_calls),
                       Self ! {done, self(), R, Calls}
                   end),
    Paused = receive {paused, Worker, PM} -> PM end,
    Trace andalso begin
                      1 = erlang:trace(Worker, true, [call, return_to, {tracer, Tracer}]),
                      erlang:trace_pattern({Mod, loop, 4}, true, [local])
                  end,
    Reload andalso load_paused(Mod, 2),
    SoftWhilePaused = code:soft_purge(Mod),
    FreshV = case Reload of true -> 2; false -> 1 end,
    {_, FreshMon} = spawn_monitor(fun() -> exit({fresh, Mod:run(10, Seed, none)}) end),
    FreshResult = receive {'DOWN', FreshMon, _, _, {fresh, FR}} -> FR end,
    Worker ! resume,
    {Result, Calls} = receive {done, Worker, R0, C0} -> {R0, C0} end,
    Ref = erlang:trace_delivered(Worker),
    receive {trace_delivered, Worker, Ref} -> ok end,
    %% The worker has exited: its trace flags went with it.
    erlang:trace_pattern({Mod, loop, 4}, false, [local]),
    Tracer ! {collect, Self},
    Events = receive {Tracer, Es} -> Es end,
    Norm = [case E of
                {trace, Worker, call, {Mod, loop, [I, N, M, _]}} ->
                    {call, I, N, M =:= expect_paused(Seed, 1, I), layout(M)};
                {trace, Worker, return_to, MFA} -> {return_to, MFA};
                {trace, _, Kind, _} -> {other, Kind}
            end || E <- Events],
    SoftAfter = code:soft_purge(Mod),
    code:delete(Mod),
    Purged = code:purge(Mod),
    [{shapes, Shapes}, {paused, Paused =:= expect_paused(Seed, 1, 5), layout(Paused)},
     {fresh, FreshResult =:= expect_paused(Seed, FreshV, 10), layout(FreshResult)},
     {result, Result =:= expect_paused(Seed, 1, 10), layout(Result)},
     {events, Norm}, {last_calls, [norm_call(C) || C <- Calls]},
     {purges, [SoftWhilePaused, SoftAfter, Purged]}].

norm_call({M, F, A}) -> {M, F, A};
norm_call(Other) -> Other.

%% The version loop/4 of version V holds when it enters iteration I.
expect_paused(Seed, V, I) ->
    lists:foldl(fun(J, M) -> maps:put(J, J, maps:put(J rem 3, {V, J}, M)) end, Seed,
                lists:seq(0, I - 1)).

%% Loads version V of the paused-loop module and returns the instructions its loop body
%% compiles to, so a put the compiler removed cannot pass unnoticed.
load_paused(Mod, V) ->
    Vs = integer_to_list(V),
    Src = "-module(rt_map_paused).\n"
          "-export([run/3]).\n"
          "run(N, M, Ctl) -> loop(0, N, M, Ctl).\n"
          "loop(N, N, M, _Ctl) -> M;\n"
          "loop(5, N, M, Ctl) when is_pid(Ctl) ->\n"
          "    Ctl ! {paused, self(), M}, receive resume -> ok end,\n"
          "    loop(6, N, M#{2 => {" ++ Vs ++ ", 5}, 5 => 5}, Ctl);\n"
          "loop(I, N, M, Ctl) -> loop(I + 1, N, M#{I rem 3 => {" ++ Vs ++ ", I}, I => I}, Ctl).\n",
    {ok, Toks, _} = erl_scan:string(Src),
    Forms = split_forms(Toks, [], []),
    {ok, Mod, Asm} = compile:forms(Forms, [to_asm, binary]),
    {ok, Mod, Bin} = compile:forms(Forms, [binary]),
    {module, Mod} = code:load_binary(Mod, "rt_map_paused.erl", Bin),
    {Mod, _, _, _, Fns, _} = Asm,
    [Ops] = [lists:usort([element(1, I) || I <- Code, is_tuple(I),
                                             lists:member(element(1, I),
                                                          [put_map_assoc, put_map_exact,
                                                           call_only, call_last, call])])
             || {function, loop, 4, _, Code} <- Fns],
    Ops.

%% A NIF reads, iterates and extends versions of a map mid-loop; every version is unchanged.
nif_reads_map() ->
    M0 = flat(10),
    H0 = flat(40),
    {R, Seen} = nif_loop(0, 6, M0, []),
    {RH, SeenH} = nif_loop(0, 6, H0, []),
    Put = rt_corpus_nif:map_put(M0, new, 1),
    [{r, layout(R)}, {seen, Seen}, {rh, layout(RH)}, {seen_h, SeenH},
     {put, layout(Put)}, {m0, layout(M0)}, {put_same, erts_debug:same(Put, M0)},
     {missing, rt_corpus_nif:map_get(M0, absent)},
     {walks, [nif_walk(maps:from_list([{K, {K}} || K <- lists:seq(1, N)]))
              || N <- [0, 1, 2, 3, 31, 32, 33, 34, 100, 1000, 5000]]},
     {no_map, try rt_corpus_nif:map_walk([]) catch error:badarg -> badarg end},
     {walks_env, [nif_walk_env(maps:from_list([{K, {K}} || K <- lists:seq(1, N)]))
                  || N <- [0, 1, 32, 33, 1000]]},
     {no_map_env, try rt_corpus_nif:map_walk_env([]) catch error:badarg -> badarg end}].

%% The iterator over a map in an environment of the NIF's own, and the words beside the iterator.
nif_walk_env(M) ->
    {Pairs, Guards} = rt_corpus_nif:map_walk_env(M),
    {map_size(M), Pairs =:= maps:to_list(M), Guards}.

%% The iterator of a NIF in both directions. The order of a large map is the node's own, so the
%% walks are compared with maps:to_list/1.
nif_walk(M) ->
    {Up, Down, Last, Ends} = rt_corpus_nif:map_walk(M),
    L = case maps:to_list(M) of [] -> [none]; L0 -> L0 end,
    Again = [case length(L) of N when N >= I -> lists:nth(I, L); _ -> none end || I <- [2, 1]],
    {map_size(M), lists:reverse(Up) =:= L, Down =:= Again ++ L, Last =:= L, Ends}.

nif_loop(N, N, M, Acc) -> {M, lists:reverse(Acc)};
nif_loop(I, N, M, Acc) ->
    {ok, V} = rt_corpus_nif:map_get(M, 1),
    Pairs = lists:sort(rt_corpus_nif:map_pairs(M)),
    M2 = M#{1 => I, I + 100 => V},
    nif_loop(I + 1, N, M2, [{V, Pairs =:= lists:sort(maps:to_list(M))} | Acc]).

%% The loop functions whose compiled bodies must contain the named map update instruction
%% (checked against `erlc -S` by the test driver).
op_shapes() ->
    [{fill, 3, put_map_assoc}, {bump, 3, put_map_exact}, {grow, 3, put_map_assoc},
     {fill_keep, 4, put_map_assoc}, {miss_loop, 3, put_map_exact},
     {self_ref, 3, put_map_assoc}, {join_loop, 3, put_map_assoc}, {rep_loop, 4, put_map_assoc},
     {skip, 3, put_map_assoc}, {ext_fill, 3, put_map_assoc}, {tstep, 2, put_map_assoc},
     {struct_loop, 3, put_map_exact}, {coll_loop, 3, put_map_exact},
     {deep_loop, 3, put_map_exact}, {churn, 4, put_map_assoc}, {gc_loop, 3, put_map_assoc},
     {transition, 4, put_map_assoc}, {nif_loop, 4, put_map_assoc},
     {guard_update, 1, put_map_exact}, {oa_fill, 3, put_map_assoc}, {ox_loop, 3, put_map_exact},
     {og_loop, 3, put_map_assoc}, {ob_loop, 4, put_map_assoc}, {oo_loop, 3, put_map_exact},
     {oa_grow, 3, put_map_assoc}, {ofi_loop, 3, put_map_assoc}, {oexc_loop, 3, put_map_exact},
     {otr_loop, 3, put_map_assoc}, {ort_loop, 4, put_map_assoc},
     {oal_loop, 3, put_map_assoc}, {onif_loop, 3, put_map_assoc},
     {osend_loop, 3, put_map_assoc}, {opd_loop, 3, put_map_assoc},
     {ocap_loop, 4, put_map_assoc}, {okc_loop, 3, put_map_assoc},
     {orv_loop, 1, put_map_assoc}, {ogs_loop, 2, put_map_exact}, {ors_loop, 1, put_map_assoc},
     {ore_loop, 2, put_map_assoc}, {orf_loop, 1, put_map_assoc},
     {osy_loop, 2, put_map_assoc}].

%% Owned seeds ------------------------------------------------------------------------------
%% The loops below are entered only with a map their caller built (maps:from_list/1 or a put
%% on the empty literal map) and no longer uses: the loader's ownership proof
%% (crates/beamops/src/map_ownership/) marks the updates of the positive ones owned
%% (crates/vm/tests/beamasm/map_ownership_marks.rs checks the marks in the `+JDdump`
%% listing), and those write a young flatmap in place. The negative ones hand the map out
%% before updating it. erl decides every value.

pairs(N) -> [{K, K * 10} || K <- lists:seq(1, N)].

own_assoc() ->
    R = oa_fill(0, 2000, maps:from_list(pairs(8))),
    Z = oa_fill(5, 5, maps:from_list(pairs(3))),
    [{r, layout(R)}, {zero_trip, layout(Z)}].

oa_fill(N, N, M) -> M;
oa_fill(I, N, M) -> oa_fill(I + 1, N, M#{I rem 8 => I}).

%% Single and multi-pair exact updates of a map built from the empty literal.
own_exact() ->
    S = ox_loop(0, 500, #{a => id(0), b => id(0), c => id(0), d => id([])}),
    [{s, layout(S)}].

ox_loop(N, N, S) -> S;
ox_loop(I, N, #{a := A} = S) when I rem 3 =:= 0 ->
    ox_loop(I + 1, N, S#{a := A + 1});
ox_loop(I, N, #{a := A, b := B, c := C} = S) ->
    ox_loop(I + 1, N, S#{a := A + 1, b := B + I, c := C bxor I, d := [I rem 3]}).

%% Collections between writes move the map below the high-water mark or to the old heap.
own_gc() ->
    R = og_loop(0, 200, maps:from_list(pairs(5))),
    [{r, layout(R)}].

og_loop(N, N, M) -> M;
og_loop(I, N, M) ->
    M2 = M#{I rem 5 => {I}},
    case I rem 13 of
        3 -> erlang:garbage_collect();
        7 -> erlang:garbage_collect(self(), [{type, minor}]);
        _ -> ok
    end,
    og_loop(I + 1, N, M2#{x => lists:seq(1, I rem 4)}).

own_bignum() ->
    R = ob_loop(0, 3000, 1, maps:from_list(pairs(4))),
    [{r, layout(R)}].

ob_loop(N, N, _, M) -> M;
ob_loop(I, N, B, M) ->
    B2 = (B * 1000003 + I) rem (1 bsl 200),
    ob_loop(I + 1, N, B2, M#{I rem 8 => B2, big => -B2}).

%% A seed moved to the old heap, and a HAMT seed.
own_old_heap() ->
    M = maps:from_list(pairs(6)),
    erlang:garbage_collect(),
    erlang:garbage_collect(self(), [{type, minor}]),
    R = oo_loop(0, 50, M),
    H = oo_loop(0, 50, maps:from_list(pairs(40))),
    [{r, layout(R)}, {h, layout(H)}].

oo_loop(N, N, M) -> M;
oo_loop(I, N, #{1 := V} = M) -> oo_loop(I + 1, N, M#{1 := V + I, 2 := I}).

%% Flatmap to HAMT growth.
own_grow() ->
    R = oa_grow(0, 60, maps:from_list(pairs(2))),
    [{r, layout(R)}].

oa_grow(N, N, M) -> M;
oa_grow(I, N, M) -> oa_grow(I + 1, N, M#{I + 100 => I, 1 => I}).

own_float_keys() ->
    R = ofi_loop(0, 40, maps:from_list([{1, a}, {1.0, b}])),
    [{r, layout(R)}, {gets, [maps:get(K, R) || K <- [1, 1.0]]}].

ofi_loop(N, N, M) -> M;
ofi_loop(I, N, M) ->
    K = case I rem 2 of 0 -> I rem 4; 1 -> float(I rem 4) end,
    ofi_loop(I + 1, N, M#{K => I}).

%% Exceptions raised inside an owned loop after some in-place writes.
own_exception() ->
    Stop = try oexc_wrap(0, 10) catch error:{stop, M} -> {stop, layout(M)} end,
    Bad = try oexc_wrap(6, 10) catch error:{badkey, K} -> {badkey, K} end,
    Done = oexc_wrap(0, 4),
    [{stop, Stop}, {bad, Bad}, {done, Done}].

oexc_wrap(From, N) ->
    R = oexc_loop(From, N, maps:from_list(pairs(4))),
    {ok, layout(R)}.

oexc_loop(N, N, M) -> M;
oexc_loop(5, _N, M) -> error({stop, M});
oexc_loop(I, N, M) when I > 6 -> oexc_loop(I + 1, N, M#{absent := I});
oexc_loop(I, N, M) -> oexc_loop(I + 1, N, M#{I rem 3 + 1 := I}).

%% Call tracing of an owned loop: every call event holds the version of its iteration.
own_traced() ->
    Parent = self(),
    Tracer = spawn(fun() -> collect([]) end),
    {Pid, Mon} = spawn_monitor(fun() -> receive go -> ok end, exit({done, otr_run()}) end),
    1 = erlang:trace(Pid, true, [call, {tracer, Tracer}]),
    erlang:trace_pattern({?MODULE, otr_loop, 3}, true, [local]),
    Pid ! go,
    R = receive {'DOWN', Mon, _, _, {done, {ok, R0}}} -> R0 end,
    Ref = erlang:trace_delivered(Pid),
    receive {trace_delivered, Pid, Ref} -> ok end,
    erlang:trace_pattern({?MODULE, otr_loop, 3}, false, [local]),
    Tracer ! {collect, Parent},
    Events = receive {Tracer, Es} -> Es end,
    Norm = [case E of
                {trace, Pid, call, {?MODULE, otr_loop, [I, N, M]}} -> {call, I, N, layout(M)};
                {trace, _, Kind, _} -> {other, Kind}
            end || E <- Events],
    [{r, layout(R)}, {events, Norm}].

otr_run() -> {ok, otr_loop(0, 6, maps:from_list(pairs(3)))}.

otr_loop(N, N, M) -> M;
otr_loop(I, N, M) -> otr_loop(I + 1, N, M#{I rem 2 => I, I => I}).

%% Negative: every version is kept in a list.
own_retained() ->
    {M, Acc} = ort_loop(0, 12, maps:from_list(pairs(3)), []),
    [{m, layout(M)}, {versions, [layout(V) || V <- Acc]}].

ort_loop(N, N, M, Acc) -> {M, Acc};
ort_loop(I, N, M, Acc) -> ort_loop(I + 1, N, M#{I rem 4 => I}, [M | Acc]).

%% Negative: the map is a value of its own update.
own_alias() ->
    R = oal_loop(0, 6, maps:from_list(pairs(2))),
    [{r, layout(R)}, {inner, layout(maps:get(5, R))}].

oal_loop(N, N, M) -> M;
oal_loop(I, N, M) -> oal_loop(I + 1, N, M#{I => M, 1 => I}).

%% Negative: a NIF reads every version before the update.
own_nif() ->
    {R, Seen} = onif_loop(0, 6, maps:from_list(pairs(5))),
    [{r, layout(R)}, {seen, Seen}].

onif_loop(N, N, M) -> {M, []};
onif_loop(I, N, M) ->
    {ok, V} = rt_corpus_nif:map_get(M, 1),
    {R, Seen} = onif_loop(I + 1, N, M#{1 => I, I + 100 => V}),
    {R, [V | Seen]}.

%% Negative: every version is sent to the process itself.
own_sent() ->
    R = osend_loop(0, 8, maps:from_list(pairs(3))),
    Got = [receive {osent, I, M} -> {I, layout(M)} end || I <- lists:seq(0, 7)],
    [{r, layout(R)}, {got, Got}].

osend_loop(N, N, M) -> M;
osend_loop(I, N, M) ->
    self() ! {osent, I, M},
    osend_loop(I + 1, N, M#{I rem 3 => I}).

%% Negative: every version is stored in the process dictionary.
own_pdict() ->
    R = opd_loop(0, 8, maps:from_list(pairs(3))),
    [{r, layout(R)}, {pd, [{I, layout(get({opd, I}))} || I <- lists:seq(0, 7)]}].

opd_loop(N, N, M) -> M;
opd_loop(I, N, M) ->
    put({opd, I}, M),
    opd_loop(I + 1, N, M#{I rem 3 => I}).

%% Negative: every version is captured by a fun.
own_captured() ->
    {R, Funs} = ocap_loop(0, 6, maps:from_list(pairs(3)), []),
    [{r, layout(R)}, {captured, [layout(F()) || F <- Funs]}].

ocap_loop(N, N, M, Acc) -> {M, Acc};
ocap_loop(I, N, M, Acc) -> ocap_loop(I + 1, N, M#{I rem 2 => I}, [fun() -> M end | Acc]).

%% Negative: one of two callers keeps the map it passes.
own_one_kept_caller() ->
    A = okc_loop(0, 5, maps:from_list(pairs(3))),
    M = maps:from_list(pairs(4)),
    B = okc_loop(0, 5, M),
    [{a, layout(A)}, {b, layout(B)}, {m, layout(M)}].

okc_loop(N, N, M) -> M;
okc_loop(I, N, M) -> okc_loop(I + 1, N, M#{I rem 3 => I}).

%% Receive loops ----------------------------------------------------------------------------
%% A server process threads its state map through a self-recursive receive loop; messages are
%% fresh terms. The positive loops are entered only from the fun that built the state; the
%% negative ones hand the state out (send, ETS, a fun, sys) before updating it again.

recv_server(Loop) ->
    Parent = self(),
    S = spawn_link(fun() -> Loop(Parent) end),
    Acks = [begin S ! {put, self(), I rem 6, I}, receive {S, ack, A} -> A end end
            || I <- lists:seq(1, 40)],
    {S, Acks}.

recv_stop(S) ->
    S ! {stop, self()},
    receive {S, final, M} -> layout(M) end.

%% Plain receive loop.
own_recv() ->
    {S, Acks} = recv_server(fun(_) -> orv_loop(maps:from_list(pairs(4))) end),
    S ! {size, self()},
    Size = receive {S, size, N} -> N end,
    [{acks, Acks}, {size, Size}, {final, recv_stop(S)}].

orv_loop(State) ->
    receive
        {put, From, K, V} ->
            From ! {self(), ack, map_size(State)},
            orv_loop(State#{K => V});
        {size, From} ->
            From ! {self(), size, map_size(State)},
            orv_loop(State);
        {stop, From} ->
            From ! {self(), final, State}
    end.

%% gen_server-shaped: calls and casts handled inline, replies sent with `!`, an idle timeout
%% and the parent's exit signal.
own_recv_gs() ->
    Parent = self(),
    S = spawn_link(fun() -> ogs_loop(Parent, #{n => id(0)}) end),
    Replies = [begin S ! {'$call', self(), I, {put, I rem 5, I}},
                     receive {I, R} -> R end
               end || I <- lists:seq(1, 30)],
    [S ! {'$cast', {put, cast, I}} || I <- lists:seq(1, 10)],
    S ! {'$call', self(), get, {get, cast}},
    Got = receive {get, G} -> G end,
    S ! {stop, self()},
    Final = receive {S, final, M} -> layout(M) end,
    [{replies, Replies}, {got, Got}, {final, Final}].

ogs_loop(Parent, State) ->
    receive
        {'$call', From, Ref, {put, K, V}} ->
            #{n := N} = State,
            New = State#{K => V, n := N + 1},
            From ! {Ref, N + 1},
            ogs_loop(Parent, New);
        {'$call', From, Ref, {get, K}} ->
            From ! {Ref, map_get(K, State)},
            ogs_loop(Parent, State);
        {'$cast', {put, K, V}} ->
            ogs_loop(Parent, State#{K => V});
        {'EXIT', Parent, Reason} ->
            exit(Reason);
        {stop, From} ->
            From ! {self(), final, State}
    after 10000 ->
        exit(idle)
    end.

%% Negative: every version is sent out before the update.
own_recv_sent() ->
    {S, Acks} = recv_server(fun(_) -> ors_loop(maps:from_list(pairs(3))) end),
    [{acks, [layout(A) || A <- Acks]}, {final, recv_stop(S)}].

ors_loop(State) ->
    receive
        {put, From, K, V} ->
            From ! {self(), ack, State},
            ors_loop(State#{K => V});
        {stop, From} ->
            From ! {self(), final, State}
    end.

%% Negative: every version is stored in an ETS table before the update.
own_recv_ets() ->
    T = ets:new(ore, [public, ordered_set]),
    {S, Acks} = recv_server(fun(_) -> ore_loop(T, maps:from_list(pairs(3))) end),
    Final = recv_stop(S),
    [{acks, Acks}, {final, Final}, {ets, [{I, layout(M)} || {I, M} <- ets:tab2list(T)]}].

ore_loop(T, State) ->
    receive
        {put, From, K, V} ->
            true = ets:insert(T, {V, State}),
            From ! {self(), ack, V},
            ore_loop(T, State#{K => V});
        {stop, From} ->
            From ! {self(), final, State}
    end.

%% Negative: every version is captured by a fun handed out before the update.
own_recv_fun() ->
    {S, Acks} = recv_server(fun(_) -> orf_loop(maps:from_list(pairs(3))) end),
    [{acks, [layout(F()) || F <- Acks]}, {final, recv_stop(S)}].

orf_loop(State) ->
    receive
        {put, From, K, V} ->
            From ! {self(), ack, fun() -> State end},
            orf_loop(State#{K => V});
        {stop, From} ->
            From ! {self(), final, State}
    end.

%% Negative: a sys handler reads the state between updates (sys:get_state/1,
%% sys:replace_state/2) and resumes the loop through the exported system_continue/3.
own_recv_sys() ->
    Parent = self(),
    S = proc_lib:spawn_link(fun() -> osy_loop(Parent, maps:from_list(pairs(3))) end),
    Steps = [begin
                 S ! {put, self(), I rem 4, I},
                 receive {S, ack, _} -> ok end,
                 case I rem 3 of
                     0 -> {I, layout(sys:get_state(S))};
                     1 -> {I, layout(sys:replace_state(S, fun(M) -> M#{sys => I} end))};
                     2 -> {I, skip}
                 end
             end || I <- lists:seq(1, 12)],
    [{steps, Steps}, {final, recv_stop(S)}].

osy_loop(Parent, State) ->
    receive
        {put, From, K, V} ->
            From ! {self(), ack, V},
            osy_loop(Parent, State#{K => V});
        {system, From, Req} ->
            sys:handle_system_msg(Req, From, Parent, ?MODULE, [], State);
        {stop, From} ->
            From ! {self(), final, State}
    end.

system_continue(Parent, _Debug, State) -> osy_loop(Parent, State).
system_terminate(Reason, _Parent, _Debug, _State) -> exit(Reason).
system_get_state(State) -> {ok, State}.
system_replace_state(F, State) -> New = F(State), {ok, New, New}.

%% Direct maps:put/3 and maps:update/3 calls ------------------------------------------------
%% `call_ext` of these BIFs is `call_light_bif`; on an owned map its direct call may write in
%% place. A traced export and save_calls take the export, so the stock BIF. The type pass
%% rewrites maps:put/3 on a known map into put_map_assoc (obp_loop); maps:update/3 stays a
%% call (rt_map_ownership_bif.erl covers maps:put/3 compiled without type optimisation).

own_bif_put() ->
    R = obp_run(),
    U = obu_run([{K, K} || K <- lists:seq(1, 6)]),
    Bad = try obu_run([{1, a}]) catch error:E -> E end,
    [{r, layout(R)}, {u, layout(U)}, {bad, Bad}].

%% The seeds are built where no try is: a function with one passes no proof.
obp_run() -> obp_loop(0, 300, maps:from_list(pairs(6))).

obu_run(Pairs) -> obu_loop(0, 300, maps:from_list(Pairs)).

obp_loop(N, N, M) -> M;
obp_loop(I, N, M) -> obp_loop(I + 1, N, maps:put(I rem 8, I, M)).

obu_loop(N, N, M) -> M;
obu_loop(I, N, M) -> obu_loop(I + 1, N, maps:update(I rem 6 + 1, I, M)).

%% Negative: every version is kept in a list.
own_bif_retained() ->
    {M, Acc} = obk_loop(0, 10, maps:from_list(pairs(3)), []),
    [{m, layout(M)}, {versions, [layout(V) || V <- Acc]}].

obk_loop(N, N, M, Acc) -> {M, Acc};
obk_loop(I, N, M, Acc) -> obk_loop(I + 1, N, maps:put(I rem 4, I, M), [M | Acc]).

%% Call tracing of maps:update/3: every call event holds the version the call received.
own_bif_traced() ->
    Parent = self(),
    Tracer = spawn(fun() -> collect([]) end),
    {Pid, Mon} = spawn_monitor(fun() ->
                                       receive go -> ok end,
                                       exit({done, obt_loop(0, 6, maps:from_list(pairs(3)))})
                               end),
    1 = erlang:trace(Pid, true, [call, {tracer, Tracer}]),
    erlang:trace_pattern({maps, update, 3}, true, []),
    Pid ! go,
    R = receive {'DOWN', Mon, _, _, {done, R0}} -> R0 end,
    Ref = erlang:trace_delivered(Pid),
    receive {trace_delivered, Pid, Ref} -> ok end,
    erlang:trace_pattern({maps, update, 3}, false, []),
    Tracer ! {collect, Parent},
    Events = receive {Tracer, Es} -> Es end,
    Norm = [case E of
                {trace, Pid, call, {maps, update, [K, V, M]}} -> {call, K, V, layout(M)};
                {trace, _, Kind, _} -> {other, Kind}
            end || E <- Events],
    [{r, layout(R)}, {events, Norm}].

obt_loop(N, N, M) -> M;
obt_loop(I, N, M) -> obt_loop(I + 1, N, maps:update(I rem 2 + 1, I, M)).

%% save_calls: the calls run through their exports and are recorded.
own_bif_save_calls() ->
    {_, Mon} = spawn_monitor(fun() ->
                                       process_flag(save_calls, 20),
                                       R = obs_loop(0, 8, maps:from_list(pairs(3))),
                                       {last_calls, L} = process_info(self(), last_calls),
                                       exit({done, R, L})
                               end),
    receive
        {'DOWN', Mon, _, _, {done, R, Calls}} ->
            [{r, layout(R)}, {calls, [C || {maps, _, _} = C <- Calls]}]
    end.

obs_loop(N, N, M) -> M;
obs_loop(I, N, M) -> obs_loop(I + 1, N, maps:update(I rem 3 + 1, I, M)).
