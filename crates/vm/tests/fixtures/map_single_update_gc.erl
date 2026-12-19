-module(map_single_update_gc).
-export([run/0, trace_hamt/0]).

trace_hamt() ->
    Parent = self(),
    Pid = spawn(fun() ->
        receive go ->
            Map = count(25000, 42, #{}),
            Parent ! {done, map_size(Map), lists:sum(maps:values(Map))}
        end
    end),
    1 = erlang:trace(Pid, true, [garbage_collection, {tracer, Parent}]),
    Pid ! go,
    receive {done, Size, Sum} ->
        Ref = erlang:trace_delivered(Pid),
        {Size, Sum, gc_rows(Pid, Ref, [])}
    end.

count(0, _, Map) -> Map;
count(N, Seed, Map) ->
    Next = (Seed * 1103515245 + 12345) band 16#7fffffff,
    count(N - 1, Next, increment(Next rem 1000, Map)).

increment(Key, Map) ->
    case Map of
        #{Key := Value} -> Map#{Key := Value + 1};
        #{} -> Map#{Key => 1}
    end.

gc_rows(Pid, Ref, Acc) ->
    receive
        {trace, Pid, Tag, Info} ->
            Keys = [wordsize, heap_size, old_heap_size, heap_block_size,
                    old_heap_block_size, mbuf_size, stack_size],
            Row = {Tag, [proplists:get_value(Key, Info) || Key <- Keys]},
            gc_rows(Pid, Ref, [Row | Acc]);
        {trace_delivered, Pid, Ref} ->
            lists:reverse(Acc)
    end.

%% Updates on the default heap exercise fragments with operands live in registers.
run() ->
    Flat = maps:from_list([{K, 0} || K <- lists:seq(1, 32)]),
    Hamt = maps:from_list([{K, 0} || K <- lists:seq(1, 1000)]),
    {lists:sort(maps:to_list(assoc(0, 20000, 32, Flat))),
     lists:sort(maps:to_list(assoc(0, 20000, 1000, Hamt))),
     lists:sort(maps:to_list(exact(0, 20000, 32, Flat))),
     lists:sort(maps:to_list(exact(0, 20000, 1000, Hamt))),
     lists:sort(maps:to_list(boxed(0, 3000, #{}))),
     missing(0, 2000, Flat, []),
     missing(0, 2000, Hamt, []),
     vector(0, 20000, Hamt),
     guard(0, 20000, Flat, Hamt, 0),
     live(0, 20000, Hamt, {held, <<1:300>>}, []),
     owned_boxed(0, 20000, maps:from_list([{K, 0} || K <- lists:seq(1, 32)])),
     owned_safe(0, 20000, maps:from_list([{K, 0} || K <- lists:seq(1, 32)]), [])}.

%% Two literal keys exercise the HAMT branch of `put_map_assoc`/`put_map_exact`.
vector(N, N, M) -> lists:sort(maps:to_list(M));
vector(I, N, M0) ->
    M1 = M0#{1 => {I, [I]}, 2 => <<I:256>>},
    M = M1#{3 := [I | I], 4 := {I}},
    vector(I + 1, N, M).

%% Exact updates with a fail label (`update_map_exact_guard_shared`), one and two pairs,
%% including a missing boxed key that fails the guard.
guard(N, N, _, _, Acc) -> Acc;
guard(I, N, F, H, Acc) ->
    K = {miss, <<I:128>>},
    G = (g1(F, I) + g1(H, I) + g2(H, I) + g1(H#{K => 0}, I) +
             g3(H, K, I)),
    guard(I + 1, N, F, H, Acc + G).
g1(M, I) when map_get(1, M#{1 := {I}}) =:= {I} -> 1;
g1(_, _) -> 0.
g2(M, I) when map_get(2, M#{1 := [I], 2 := <<I:256>>}) =:= <<I:256>> -> 2;
g2(_, _) -> 0.
g3(M, K, I) when is_map(M#{K := I}) -> 100;
g3(_, _, _) -> 4.

%% Values live in X and Y registers across updates. The result aliases the source register.
live(N, N, M, Held, Acc) -> {lists:sort(maps:to_list(M)), Held, length(Acc)};
live(I, N, M0, Held, Acc) ->
    M = M0#{(I rem 1000) + 1 => {Held, I}},
    Acc1 = case I rem 1000 of 0 -> [erlang:phash2(M) | Acc]; _ -> Acc end,
    live(I + 1, N, M, Held, Acc1).

%% Loops the loader proves own their map (`map_ownership_marks_gc_differential_loops`). Boxed
%% values are stored in place only while the map lies above the high-water mark; collections
%% in the loop move it below.
owned_boxed(N, N, M) -> lists:sort(maps:to_list(M));
owned_boxed(I, N, M) ->
    owned_boxed(I + 1, N, M#{(I rem 32) + 1 := {I, [I, I], {I}}}).

%% Immediates and literals are stored in place wherever the map lies, also on the old heap
%% once the growing list has made two collections promote it.
owned_safe(N, N, M, Acc) -> {lists:sort(maps:to_list(M)), length(Acc)};
owned_safe(I, N, M, Acc) ->
    Value = case I rem 2 of 0 -> I; 1 -> {literal, [value]} end,
    owned_safe(I + 1, N, M#{(I rem 32) + 1 := Value}, [I | Acc]).

assoc(N, N, _, M) -> M;
assoc(I, N, S, M) -> assoc(I + 1, N, S, M#{(I rem S) + 1 => {I, [I]}}).

exact(N, N, _, M) -> M;
exact(I, N, S, M) -> exact(I + 1, N, S, M#{(I rem S) + 1 := <<I:64>>}).

boxed(N, N, M) -> M;
boxed(I, N, M) ->
    boxed(I + 1, N, M#{{key, I rem 500, <<(I rem 500):200>>} => I * 1000000000000000000000}).

missing(N, N, _, Acc) -> lists:reverse(Acc);
missing(I, N, M, Acc) ->
    K = {miss, I, <<I:128>>},
    R = try M#{K := I} catch error:{badkey, B} -> {badkey, B} end,
    missing(I + 1, N, M, [R | Acc]).
