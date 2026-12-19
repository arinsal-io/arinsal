-module(empty_map_literal_probe).
-export([runtime/0, identity/3, diagnostics/0, purge/0, owned/4,
         zero_assoc_beam/0, zero_assoc/0, zero_assoc_identity/0]).

sizes() -> [0, 10, 32, 33, 100].

pairs(N) -> [{K, -K} || K <- lists:seq(1, N)].

maps_by_size() -> [maps:from_list(pairs(N)) || N <- sizes()].

mixed(Maps) ->
    {Maps, list_to_tuple(Maps), maps:from_list([{M, [M, {M}]} || M <- Maps])}.

runtime() ->
    Maps = maps_by_size(),
    true = sizes() =:= lists:map(fun map_size/1, Maps),
    {[{N, properties(M), constructors(N, M), map_results(M)}
      || {N, M} <- lists:zip(sizes(), Maps)],
     [compare(M, Other) || M <- Maps, Other <- Maps],
     properties(mixed(Maps))}.

constructors(N, Map) ->
    Pairs = pairs(N),
    Keys = [K || {K, _} <- Pairs],
    WithExtra = Map#{extra => 7},
    {7, Taken} = maps:take(extra, WithExtra),
    true = Taken =:= Map,
    FloatValues = maps:from_list([{K, float(V)} || {K, V} <- Pairs]),
    {Taken, maps:from_keys(Keys, value),
     compare(maps:from_list(lists:reverse(Pairs)), Map), compare(FloatValues, Map)}.

map_results(Map) ->
    Keys = maps:keys(Map),
    Extra = #{extra => 7},
    Empty = maps:from_list([]),
    {maps:merge(Empty, Empty), maps:merge(Map, Extra), maps:merge(Empty, Map),
     lists:foldl(fun maps:remove/2, Map, Keys), maps:remove(extra, maps:merge(Map, Extra)),
     maps:without(Keys, Map), maps:without([extra], maps:merge(Map, Extra)),
     maps:filter(fun(_, _) -> false end, Map), maps:filter(fun(_, _) -> true end, Map),
     maps:filter(fun(K, _) -> K =:= extra end, maps:merge(Map, Extra))}.

constructed(List, Key, Singleton) ->
    {7, Taken} = maps:take(Key, Singleton),
    [maps:from_list(List), maps:from_keys(List, value),
     maps:remove(Key, Singleton), maps:without([Key], Singleton),
     Taken, binary_to_term(<<131, 116, 0, 0, 0, 0>>)].

compare(A, B) -> {A =:= B, A == B, A < B, A > B}.

properties(Term) ->
    Encoded = [term_to_binary(Term), term_to_binary(Term, [deterministic]),
               term_to_binary(Term, [compressed])],
    RoundTrips = [begin
                      Decoded = binary_to_term(Bin),
                      true = Decoded =:= Term,
                      {Bin, compare(Term, Decoded), erlang:phash2(Decoded),
                       erts_debug:flat_size(Decoded)}
                  end || Bin <- Encoded],
    Table = ets:new(empty_map_literal, [set]),
    true = ets:insert(Table, {Term, Term}),
    [{EtsKey, EtsValue}] = ets:lookup(Table, Term),
    [[MatchKey, MatchValue]] = ets:match(Table, {'$1', '$2'}),
    true = EtsKey =:= Term andalso EtsValue =:= Term,
    true = MatchKey =:= Term andalso MatchValue =:= Term,
    true = ets:delete(Table),
    Parent = self(),
    Pid = spawn(fun() -> receive M -> Parent ! {self(), M} end end),
    Pid ! Term,
    Received = receive {Pid, Message} -> Message end,
    true = Received =:= Term,
    Key = {empty_map_literal, make_ref(), Term},
    ok = persistent_term:put(Key, Term),
    Stored = persistent_term:get(Key),
    true = persistent_term:erase(Key),
    true = Stored =:= Term,
    {snapshot(Term), RoundTrips, [snapshot(T) || T <- [Received, EtsValue, MatchValue, Stored]]}.

snapshot(Term) -> {erlang:phash2(Term), erts_debug:flat_size(Term)}.

diagnostics() ->
    Maps = maps_by_size(),
    %% Decode both copies together to make identity independent of compiler literals.
    {A, B} = binary_to_term(term_to_binary({Maps, Maps})),
    MixedA = mixed(A),
    MixedB = mixed(B),
    Shared = {MixedA, MixedA},
    Separate = {MixedA, MixedB},
    Structural = {compare(MixedA, MixedB), Shared =:= Separate,
                  erts_debug:flat_size(Shared), erts_debug:flat_size(Separate)},
    Physical = {[erts_debug:same(X, Y) || {X, Y} <- lists:zip(A, B)],
                erts_debug:same(MixedA, MixedB),
                erts_debug:size(Shared), erts_debug:size(Separate)},
    {Structural, Physical}.

%% Per constructor: is the empty map it returns this module's `#{}`, and is a decoded copy
%% of it the same term.
identity(List, Key, Singleton) ->
    [{erts_debug:same(#{}, Map), erts_debug:same(Map, binary_to_term(term_to_binary(Map)))}
     || Map <- constructed(List, Key, Singleton)].

zero_assoc_beam() ->
    %% The source compiler rejects an empty field list. Assemble it directly to
    %% exercise the zero-operand loader and BeamAsm paths.
    Mod = empty_map_assoc,
    Code = [{label, 1}, {line, []}, {func_info, {atom, Mod}, {atom, empty}, 0},
            {label, 2},
            {put_map_assoc, {f, 0}, {literal, #{}}, {x, 0}, 0, {list, []}},
            return],
    Update = [{label, 3}, {line, []}, {func_info, {atom, Mod}, {atom, update}, 1},
              {label, 4},
              {test, is_map, {f, 3}, [{x, 0}]},
              {put_map_assoc, {f, 0}, {x, 0}, {x, 0}, 1, {list, []}},
              return],
    {ok, Beam} = beam_asm:module(
        {Mod, [{empty, 0}, {update, 1}], [], #{},
         [{function, empty, 0, 2, Code}, {function, update, 1, 4, Update}], 5},
        [], [], []),
    Beam.

zero_assoc() ->
    Empty = empty_map_assoc:empty(),
    Updated = empty_map_assoc:update(maps:from_list([])),
    {map_size(Empty), erts_debug:flat_size(Empty),
     map_size(Updated), erts_debug:flat_size(Updated), Empty =:= Updated}.

zero_assoc_identity() ->
    erts_debug:same(#{}, empty_map_assoc:empty()) andalso
    erts_debug:same(#{}, empty_map_assoc:update(#{})).

%% The caller supplies [] so the compiler preserves the constructor result as the loop seed.
owned(literal, 0, _, _) -> #{};
owned(literal, N, Key, _) -> grow(Key, N, #{Key => N});
owned(from_list, N, Key, List) -> grow(Key, N, maps:from_list(List)).

grow(I, N, Map) when I > N -> Map;
grow(I, N, Map) ->
    Next = I + 1,
    Value = -I,
    Added = Map#{I => I},
    grow(Next, N, Added#{I := Value}).

purge() ->
    Parent = self(),
    {Pid, Monitor} = spawn_opt(fun() -> hold(Parent) end, [monitor, {min_heap_size, 20000}]),
    receive {Pid, ready} -> ok end,
    true = code:delete(empty_map_literal_target),
    true = erlang:check_old_code(empty_map_literal_target),
    true = code:soft_purge(empty_map_literal_target),
    false = erlang:check_old_code(empty_map_literal_target),
    Pid ! check,
    Result = receive {Pid, Result0} -> Result0 end,
    receive {'DOWN', Monitor, process, Pid, normal} -> Result end.

hold(Parent) ->
    {owned_literal, Maps, Mixed} = empty_map_literal_target:held(),
    HeapMaps = maps_by_size(),
    HeapMixed = mixed(HeapMaps),
    Parent ! {self(), ready},
    receive check -> ok end,
    Before = live_maps(Maps, Mixed, HeapMaps, HeapMixed),
    Before = collect_live(minor, Maps, Mixed, HeapMaps, HeapMixed),
    Before = collect_live(major, Maps, Mixed, HeapMaps, HeapMixed),
    Parent ! {self(), Before}.

collect_live(Type, Maps, Mixed, HeapMaps, HeapMixed) ->
    true = erlang:garbage_collect(self(), [{type, Type}]),
    live_maps(Maps, Mixed, HeapMaps, HeapMixed).

live_maps(Maps, Mixed, HeapMaps, HeapMixed) ->
    true = Maps =:= HeapMaps,
    true = Mixed =:= HeapMixed,
    {[snapshot(M) || M <- Maps], snapshot(Mixed)}.
