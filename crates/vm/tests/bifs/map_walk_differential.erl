-module(map_walk_differential).
-export([sizes/0, prefixes/0, collisions/0, levels/0, updates/0, roots/0, projections/0, places/0, membership/0,
         batches/0, paths/0, full_heaps/0, list_batches/0, lists_on_full_heaps/0, list_paths/0, merges/0,
         slices/0, removals/0, small_lookups/0]).
-export([in_body/2, in_guard/2]).

%% Large maps of every shape the walk down the tree treats in its own way, compared with erl by
%% the answers of every kind of lookup, by the nodes, and by the order of the pairs after updates.
sizes() ->
    Sizes = [33, 34, 40, 47, 48, 49, 64, 127, 128, 129, 160, 300, 767, 768, 769, 1000, 2047, 2048,
             2049, 5000, 12287, 12288, 33000],
    [{Kind, N, keys(Kind, N)} || Kind <- kinds(), N <- Sizes, N < 3000 orelse Kind =:= small].

prefixes() ->
    [{D, N, prefix(D, N)} || D <- [1, 2, 3, 4, 7, 11, 14, 15], N <- [1, 9, 40, 150]].

collisions() -> [{N, collision(N)} || N <- [0, 1, 10, 40, 300]].

levels() -> levels(530000).

updates() -> [{W, word(W)} || W <- lists:seq(1, 40)].

kinds() -> [small, negative, atom, binary, tuple, float, mixed].

key(small, I) -> I * 7919;
key(negative, I) -> -I;
key(atom, I) -> list_to_atom("walk_" ++ integer_to_list(I));
key(binary, I) -> <<"key:", (integer_to_binary(I))/binary>>;
key(tuple, I) -> {user, I};
key(float, I) -> I * 0.5;
key(mixed, I) -> key(element(I rem 6 + 1, {small, negative, atom, binary, tuple, float}), I).

keys(Kind, N) ->
    Present = [key(Kind, I) || I <- lists:seq(1, N)],
    Absent = [key(Kind, I) || I <- lists:seq(N + 1, N + 600)],
    check(maps:from_list([{K, {K}} || K <- Present]), Present, Absent).

%% N keys whose hashes begin with the same D digits, alone and among 200 other keys. Nodes that
%% a map of this size would fill have one child.
prefix(D, N) ->
    [begin
         Prefix = Seed * 16#9E3779B97F4A7C15 band (1 bsl (4 * D) - 1),
         All = with_prefix(4 * D, Prefix, N + 40, 1, []),
         {Keys, Absent} = lists:split(min(N, (length(All) + 1) div 2), All),
         Alone = maps:from_list([{K, {K}} || K <- Keys]),
         Others = maps:from_list([{K, {K}} || K <- lists:seq(1, 200)]),
         [check(M, maps:keys(M), Absent ++ lists:seq(201, 240))
          || M <- [maps:merge(maps:from_list([{{K}, {K}} || K <- lists:seq(1, 33)]), Alone),
                   maps:merge(Others, Alone)]]
     end || Seed <- [1, 2]].

roots() ->
    [{First, N, first(First, N)} || First <- [1, 4, 15], N <- [33, 126, 127, 128, 129, 770] ++ lists:seq(47, 52)].

%% N keys whose hashes begin with First or a higher digit. For a lower one the root has neither a
%% child nor one before it.
first(First, N) ->
    Digit = fun(K) -> hash(K bsl 4 bor 15) band 15 end,
    All = lists:seq(1, 40 * N),
    Present = lists:sublist([K || K <- All, Digit(K) >= First], N),
    N = length(Present),
    Absent = [K || K <- All, Digit(K) < First],
    check(maps:from_list([{K, {K}} || K <- Present]), Present, lists:sublist(Absent, 200)).

%% What the BIFs that list a map make of nodes for keys with one hash, among N other keys.
projections() ->
    [begin
         Hash = hash(3 bsl 4 bor 15),
         Same = [3, {colliding(Hash, [{alpha, 6}, {beta, 1}], 1)} | [colliding(Hash, [], S) || S <- [1, 2]]],
         M = maps:from_list([{K, {K}} || K <- Same ++ lists:seq(1000, 999 + N)]),
         {collisions, 1, _} = lists:keyfind(collisions, 1, erts_debug:map_info(M)),
         Next = fun Next(I) -> case maps:next(I) of none -> []; {K, V, I1} -> [{K, V} | Next(I1)] end end,
         {N, maps:keys(M), maps:values(M), maps:to_list(M), Next(maps:iterator(M)),
          maps:fold(fun(K, V, Acc) -> [{K, V} | Acc] end, [], M),
          maps:to_list(maps:map(fun(K, _) -> K end, M))}
     end || N <- [33, 100, 1000]].

%% Keys with one hash, first and last and in the middle of the order of their node, among N others.
collision(N) ->
    Others = [{K, {K}} || K <- lists:seq(1000, 999 + N)],
    [begin
         Hash = hash(Word),
         Binaries = [colliding(Hash, [], Seed) || Seed <- [1, 2, 3]],
         Tuples = [{colliding(Hash, [{alpha, 6}, {beta, 1}], Seed)} || Seed <- [1, 2, 3]],
         Keys = [Key | Tuples] ++ Binaries,
         [begin
              Absent = Keys -- Present,
              M = maps:from_list(Others ++ [{K, {K}} || K <- Present]),
              Added = lists:foldl(fun(K, Acc) -> Acc#{K => {K}} end, maps:from_list(Others), Present),
              true = M =:= Added,
              {check(M, Present, Absent ++ [1, 2]), [maps:to_list(maps:remove(K, M)) || K <- Present]}
          end || Present <- [Keys, [Key | Binaries], [Key | Tuples], Binaries, Tuples, tl(Tuples),
                             [Key, hd(Tuples)], [Key, hd(Binaries)]]]
     end || {Key, Word} <- [{3, 3 bsl 4 bor 15}, {[], 16#3B}]].

%% A binary of 16 bytes that brings the state of the hash to an end with the given result, after
%% the steps in Before. The state is two words, and each half of the binary sets one of them.
colliding(Hash, Before, Seed) ->
    Steps = Before ++ [{alpha, 12}, {beta, 128}],
    {A0, B0} = lists:foldl(fun mix/2, {0, 0}, Steps),
    Ticks = length(Steps) + 2,
    A6 = Seed * 16#9E3779B97F4A7C15 band 16#FFFFFFFFFFFFFFFF,
    B5 = ((Hash bxor A6) - A6) band 16#FFFFFFFFFFFFFFFF,
    A4 = unhash((A6 - B5) band 16#FFFFFFFFFFFFFFFF),
    B3 = (unhash(B5) - A4) band 16#FFFFFFFFFFFFFFFF,
    B = B3 bxor Ticks,
    A = (A4 - B3) band 16#FFFFFFFFFFFFFFFF bxor Ticks,
    Low = rotate((A - 16#52DCE729) * inverse(5) - B0, 64 - 27) bxor A0,
    High = rotate((B - 16#38495AB5) * inverse(5) - A, 64 - 31) bxor B0,
    <<(rotate(Low * inverse(c2()), 64 - 31) * inverse(c1())):64/little,
      (rotate(High * inverse(c1()), 64 - 33) * inverse(c2())):64/little>>.

c1() -> 16#87C37B91114253D5.
c2() -> 16#4CF5AD432745937F.

%% IHASH_MIX_ALPHA and IHASH_MIX_BETA.
mix({alpha, X}, {A, B}) ->
    {((rotate(A bxor (rotate(X * c1(), 31) * c2()), 27) + B) * 5 + 16#52DCE729) band 16#FFFFFFFFFFFFFFFF, B};
mix({beta, X}, {A, B}) ->
    {A, ((rotate(B bxor (rotate(X * c2(), 33) * c1()), 31) + A) * 5 + 16#38495AB5) band 16#FFFFFFFFFFFFFFFF}.

%% The batches of an iterator, link by link, for every number of pairs up to 129 and some more that
%% the reductions left allow: through nodes for keys with one hash, which are never cut, and nodes on 16
%% levels, whose paths take two words. On a heap that is never collected, since a collection costs
%% reductions.
batches() ->
    S = self(),
    Pid = spawn_opt(fun() -> S ! {self(), all_batches()} end, [link, {min_heap_size, 10000000}]),
    receive {Pid, All} -> All end.
all_batches() ->
    [begin
         M = maps:from_list([{K, V} || {V, K} <- lists:enumerate(Keys)]),
         L = maps:to_list(M),
         [begin
              {Pairs, Batches} = batches(0, M, 4 * Length, [], []),
              true = L =:= lists:append(lists:reverse(Pairs)),
              {Length, map_size(M), lists:reverse(Batches)}
          end || Length <- lists:seq(1, 129) ++ [200, 300, 500, 990]]
     end || Keys <- deep_and_same()].

%% Walks on small heaps that are filled to every level. A batch that meets a node for keys with one
%% hash gives the rest of its block back and takes another, which lies elsewhere when the heap is
%% full. The map is a literal, so the heap holds the batches only.
full_heaps() ->
    [begin
         M0 = maps:from_list([{K, V} || {V, K} <- lists:enumerate(Keys)]),
         persistent_term:put(map_walk_differential, M0),
         L = maps:to_list(M0),
         [begin
              {Pid, Ref} = spawn_monitor(fun() ->
                  M = persistent_term:get(map_walk_differential),
                  Filled = lists:seq(1, Fill),
                  exit({walked, full_heap(0, M, 4 * Length, []) =:= erlang:phash2(L), length(Filled)})
              end),
              receive {'DOWN', Ref, process, Pid, Reason} -> {walked, true, Fill} = Reason end
          end || Length <- lists:seq(1, 60, 3), Fill <- lists:seq(0, 114, 2)],
         persistent_term:erase(map_walk_differential),
         length(L)
     end || Keys <- deep_and_same()].
full_heap(Path, M, Reds, Pairs) ->
    erlang:yield(),
    erlang:bump_reductions(3990 - Reds),
    {Ps, Next} = batch(erts_internal:map_next(Path, M, iterator), []),
    case Next of
        [NextPath | M] -> full_heap(NextPath, M, Reds, [Ps | Pairs]);
        none -> erlang:phash2(lists:append(lists:reverse([Ps | Pairs])))
    end.

%% The path in an iterator is an integer like any other, and the iterator can be sent as an
%% external term. For Arinsal alone: erl 29.1.1 crashes.
paths() ->
    [begin
         M = maps:from_list([{K, V} || {V, K} <- lists:enumerate(Keys)]),
         path(M, {0, Length}, maps:to_list(M))
     end || Keys <- deep_and_same(), Length <- [1, 2, 3, 20]].
path(M, {Path, Length}, L) ->
    erlang:yield(),
    erlang:bump_reductions(3990 - 4 * Length),
    {Ps, Next} = batch(erts_internal:map_next(Path, M, iterator), []),
    Rest = lists:nthtail(length(Ps), L),
    case Next of
        [P | M] ->
            true = P =:= binary_to_integer(integer_to_binary(P)),
            true = P =:= P + 1 - 1,
            true = #{P => 1} =:= #{binary_to_integer(integer_to_binary(P)) => 1},
            Next1 = binary_to_term(term_to_binary(Next)),
            true = Next1 =:= Next,
            true = Rest =:= maps:to_list(Next1),
            path(M, {P, Length}, Rest);
        none ->
            [] = Rest
    end.

deep_and_same() ->
    Hash = hash(3 bsl 4 bor 15),
    Same = [3, {colliding(Hash, [{alpha, 6}, {beta, 1}], 1)} | [colliding(Hash, [], S) || S <- lists:seq(1, 7)]],
    Deep = lists:append([with_prefix(4 * D, P * 16#9E3779B97F4A7C15 band (1 bsl (4 * D) - 1), 9, 1, [])
                         || D <- [2, 13, 14, 15], P <- [1, 2, 3]]),
    [Same ++ lists:seq(1000, 1200),
     Deep ++ Same ++ lists:seq(1000, 1030),
     Deep ++ lists:seq(1000, 1400)].

batches(Path, M, Reds, Pairs, Batches) ->
    erlang:yield(),
    {reductions, R0} = process_info(self(), reductions),
    erlang:bump_reductions(3990 - Reds),
    Batch = erts_internal:map_next(Path, M, iterator),
    {reductions, R1} = process_info(self(), reductions),
    {Ps, Next} = batch(Batch, []),
    case Next of
        [NextPath | M] ->
            %% As text: the highest word of a path of 16 levels is zero in erl 29.1.1, and
            %% term_to_binary/1 crashes on such an integer.
            Seen = {length(Ps), integer_to_binary(NextPath), R1 - R0},
            batches(NextPath, M, Reds, [Ps | Pairs], [Seen | Batches]);
        none ->
            {[Ps | Pairs], [{length(Ps), none, R1 - R0} | Batches]}
    end.

batch({K, V, Next}, Acc) -> batch(Next, [{K, V} | Acc]);
batch(Next, Acc) -> {lists:reverse(Acc), Next}.

%% The same for the walk that makes the list of maps:to_list/1.
list_batches() ->
    on_large_heap(fun() ->
        [begin
             M = maps:from_list([{K, V} || {V, K} <- lists:enumerate(Keys)]),
             L = maps:to_list(M),
             [begin
                  {Pairs, Batches} = list_batches(0, M, 4 * Length, [], []),
                  true = L =:= Pairs,
                  {Length, map_size(M), lists:reverse(Batches)}
              end || Length <- lists:seq(1, 129) ++ [200, 300, 500, 990]]
         end || Keys <- deep_and_same()]
    end).

list_batches(Path, M, Reds, Acc, Batches) ->
    erlang:yield(),
    {reductions, R0} = process_info(self(), reductions),
    erlang:bump_reductions(3990 - Reds),
    Batch = erts_internal:map_next(Path, M, Acc),
    {reductions, R1} = process_info(self(), reductions),
    case Batch of
        [NextPath, M | Pairs] when is_integer(NextPath) ->
            Seen = {length(Pairs) - length(Acc), integer_to_binary(NextPath), R1 - R0},
            list_batches(NextPath, M, Reds, Pairs, [Seen | Batches]);
        Pairs ->
            {Pairs, [{length(Pairs) - length(Acc), none, R1 - R0} | Batches]}
    end.

lists_on_full_heaps() ->
    [begin
         M0 = maps:from_list([{K, V} || {V, K} <- lists:enumerate(Keys)]),
         persistent_term:put(map_walk_differential, M0),
         L = maps:to_list(M0),
         [begin
              {Pid, Ref} = spawn_monitor(fun() ->
                  M = persistent_term:get(map_walk_differential),
                  Filled = lists:seq(1, Fill),
                  exit({walked, full_heap_list(0, M, 4 * Length, []) =:= erlang:phash2(L), length(Filled)})
              end),
              receive {'DOWN', Ref, process, Pid, Reason} -> {walked, true, Fill} = Reason end
          end || Length <- lists:seq(1, 60, 3), Fill <- lists:seq(0, 114, 2)],
         persistent_term:erase(map_walk_differential),
         length(L)
     end || Keys <- deep_and_same()].
full_heap_list(Path, M, Reds, Acc) ->
    erlang:yield(),
    erlang:bump_reductions(3990 - Reds),
    case erts_internal:map_next(Path, M, Acc) of
        [NextPath, M | Pairs] when is_integer(NextPath) -> full_heap_list(NextPath, M, Reds, Pairs);
        Pairs -> erlang:phash2(Pairs)
    end.

%% Paths that a walk never gives, among them some that lead nowhere.
list_paths() ->
    on_large_heap(fun() -> [begin
         M = maps:from_list([{K, V} || {V, K} <- lists:enumerate(Keys)]),
         [try
              erlang:yield(),
              erlang:bump_reductions(3990 - 4 * 50),
              erts_internal:map_next(Path, M, [last])
          of
              [Next, M | Pairs] when is_integer(Next) -> {integer_to_binary(Next), erlang:phash2(Pairs)};
              Pairs -> erlang:phash2(Pairs)
          catch
              C:R -> {C, R}
          end || Path <- lists:seq(0, 600) ++ [1 bsl I || I <- lists:seq(10, 63)] ++ [a, 1.0, [], {}]]
     end || Keys <- deep_and_same()] end).

%% On a heap that is never collected, since a collection costs reductions.
on_large_heap(F) ->
    S = self(),
    Pid = spawn_opt(fun() -> S ! {self(), F()} end, [link, {min_heap_size, 10000000}]),
    receive {Pid, Result} -> Result end.

%% Merges of trees that share nothing, everything, or some of their nodes and keys: the pairs, the
%% nodes that the new tree has of its own, the input it is if it equals one, and the reductions.
merges() ->
    on_large_heap(fun() ->
        [{Name, merged(A, B), merged(B, A)} || {Name, A, B} <- merge_pairs()]
    end).

merged(A, B) ->
    erlang:yield(),
    {reductions, R0} = process_info(self(), reductions),
    M = maps:merge(A, B),
    {reductions, R1} = process_info(self(), reductions),
    {R1 - R0, merge_result(A, B, M)}.

merge_result(A, B, M) ->
    Expected = lists:foldl(fun({K, V}, Acc) -> Acc#{K => V} end, A, maps:to_list(B)),
    true = M =:= Expected,
    true = maps:to_list(M) =:= maps:to_list(Expected),
    {map_size(M), erlang:phash2(maps:to_list(M)), erts_debug:map_info(M), erts_debug:flat_size(M),
     erts_debug:size({A, B, M}), erts_debug:size({A, M}), erts_debug:size({B, M}),
     erts_debug:same(M, A), erts_debug:same(M, B)}.

%% Merges that stop at every eighth step of the walk, where the reductions of a slice end.
slices() ->
    on_large_heap(fun() ->
        [[begin
              erlang:yield(),
              {reductions, R0} = process_info(self(), reductions),
              erlang:bump_reductions(3990 - Reds),
              M = maps:merge(A, B),
              {reductions, R1} = process_info(self(), reductions),
              {Name, Reds, R1 - R0, merge_result(A, B, M)}
          end || Reds <- lists:seq(1, 40)]
         || {Name, A, B} <- merge_pairs(), map_size(A) + map_size(B) < 900]
    end).

merge_pairs() ->
    Map = fun(Keys, Tag) -> maps:from_list([{K, {Tag, K}} || K <- Keys]) end,
    Sized = lists:append(
        [begin
             A = Map(lists:seq(1, N), a),
             Few = [K * 7 rem N + 1 || K <- lists:seq(1, max(1, N div 20))],
             [{{N, same}, A, A},
              {{N, equal}, A, Map(lists:seq(1, N), a)},
              {{N, distinct}, A, Map(lists:seq(N + 1, 2 * N), b)},
              {{N, half}, A, Map(lists:seq(N div 2, N + N div 2), b)},
              {{N, half_equal}, A, Map(lists:seq(N div 2, N + N div 2), a)},
              {{N, one_more}, A, A#{0 => zero}},
              {{N, one_new}, A, A#{N => new}},
              {{N, few_new}, A, maps:merge(A, #{K => new || K <- Few})},
              {{N, few_more}, A, maps:merge(A, #{-K => new || K <- Few})},
              {{N, both_new}, A#{0 => zero}, A#{N => new}},
              {{N, large_and_least}, A, Map(lists:seq(N - 16, N + 16), b)},
              {{N, large_and_part}, A, Map(lists:seq(1, 33), a)}]
         end || N <- [33, 40, 64, 100, 257, 1000, 3000]]),
    %% Nodes for keys with one hash that have all, some, or none of their keys in common.
    Hash = hash(3 bsl 4 bor 15),
    Same = [3, {colliding(Hash, [{alpha, 6}, {beta, 1}], 1)} | [colliding(Hash, [], S) || S <- lists:seq(1, 6)]],
    Collisions =
        [{{collisions, I, J, N}, Map(lists:sublist(Same, I) ++ lists:seq(1000, 1040), a),
          Map(lists:nthtail(J, Same) ++ lists:seq(1000 + N, 1040 + N), b)}
         || I <- [0, 1, 2, 5, 8], J <- [0, 1, 4, 6, 7], N <- [0, 20, 50]],
    Deep = [{{deep, D, P}, Map(with_prefix(4 * D, 1, 9, 1, []) ++ lists:seq(1000, 1033), a),
             Map(with_prefix(4 * D, P, 12, 1, []) ++ lists:seq(1020, 1060), b)}
            || D <- [1, 2, 7, 14, 15], P <- [1, 2]],
    _ = rand:seed(exsss, {1, 2, 3}),
    Random = [begin
                  Range = 40 + rand:uniform(400),
                  Pick = fun(Tag) -> Map([rand:uniform(Range) || _ <- lists:seq(1, 40 + rand:uniform(300))], Tag) end,
                  A = maps:merge(maps:from_keys(lists:seq(-33, -1), one), Pick(a)),
                  B = case rand:uniform(3) of
                          1 -> maps:merge(maps:from_keys(lists:seq(-33, -1), one), Pick(b));
                          2 -> maps:without([rand:uniform(Range) || _ <- lists:seq(1, 20)], A);
                          3 -> maps:merge(A, #{rand:uniform(Range) => new || _ <- lists:seq(1, 10)})
                      end,
                  {{random, I}, A, B}
              end || I <- lists:seq(1, 60)],
    %% Nodes that are equal and not the same: a key came and went, and the leaves stayed.
    Equal = [begin
                 N = 40 + rand:uniform(400),
                 Pick = fun(Tag) -> #{rand:uniform(2 * N) => {Tag, K} || K <- lists:seq(1, rand:uniform(6))} end,
                 M = Map(lists:seq(1, N), a),
                 Copy = lists:foldl(fun(K, Acc) -> maps:remove(-K, Acc#{-K => new}) end, M, lists:seq(1, rand:uniform(40))),
                 {{equal_nodes, I}, maps:merge(M, Pick(a)), maps:merge(Copy, Pick(b))}
             end || I <- lists:seq(1, 60)],
    Sized ++ Collisions ++ Deep ++ Random ++ Equal.

%% Every key of every small map taken out, first, last and between, and keys that are not there.
removals() ->
    Kinds = [fun(I) -> I end, fun(I) -> {I, I} end, fun(I) -> I * 0.5 end,
             fun(I) -> (1 bsl 70) + I end, fun(I) when I rem 2 =:= 0 -> I; (I) -> [I] end],
    [begin
         M = maps:from_list([{Key(I), {v, I}} || I <- lists:seq(1, N)]),
         [begin
              Less = maps:remove(K, M),
              Taken = maps:take(K, M),
              case Taken of
                  error -> true = erts_debug:same(Less, M);
                  {_, Rest} -> true = Rest =:= Less, true = map_size(Less) =:= N - 1
              end,
              true = maps:from_list([Pair || {K1, _} = Pair <- maps:to_list(M), K1 =/= K]) =:= Less,
              %% Arinsal has one empty map, which is a literal.
              {K, Less, Taken, map_size(Less) > 0 andalso erts_debug:flat_size(Less)}
          end || K <- [Key(I) || I <- lists:seq(0, N + 1)] ++ [[], 1.0, <<"1">>]]
     end || Key <- Kinds, N <- lists:seq(0, 34)].

%% Every key of every small map looked up by generated code, with the key in a variable and in the
%% code itself, and keys that are not there.
small_lookups() ->
    Kinds = [fun(I) -> I end, fun(I) -> list_to_atom("k" ++ integer_to_list(I)) end,
             fun(I) when I rem 2 =:= 0 -> I; (I) -> {I} end],
    [begin
         M = maps:from_list([{Key(I), {v, I}} || I <- lists:seq(1, N)]),
         {N, [{found(K, M), found_in_guard(K, M), found_two(K, Key(1), M)}
              || K <- [Key(I) || I <- lists:seq(0, N + 1)] ++ [absent, []]],
          found_literals(M)}
     end || Key <- Kinds, N <- lists:seq(0, 34)].

found(K, M) -> case M of #{K := V} -> {ok, V}; #{} -> none end.
found_in_guard(K, M) when element(1, map_get(K, M)) =:= v -> yes;
found_in_guard(_, _) -> no.
found_two(K1, K2, M) -> case M of #{K1 := V1, K2 := V2} -> {V1, V2}; #{} -> none end.
found_literals(M) ->
    [case M of #{k1 := V} -> V; #{} -> none end, case M of #{k2 := V} -> V; #{} -> none end,
     case M of #{k3 := V} -> V; #{} -> none end, case M of #{k16 := V} -> V; #{} -> none end,
     case M of #{k17 := V} -> V; #{} -> none end, case M of #{k31 := V} -> V; #{} -> none end,
     case M of #{k32 := V} -> V; #{} -> none end, case M of #{k33 := V} -> V; #{} -> none end,
     case M of #{1 := V} -> V; #{} -> none end, case M of #{32 := V} -> V; #{} -> none end].

rotate(X0, N) ->
    X = X0 band 16#FFFFFFFFFFFFFFFF,
    (X bsl N bor (X bsr (64 - N))) band 16#FFFFFFFFFFFFFFFF.

%% A map with as many full levels as fit in a test, for lookups only.
levels(N) ->
    M = maps:from_keys(lists:seq(1, N), []),
    {length([K || K <- lists:seq(1, N, 7), is_map_key(K, M)]),
     length([K || K <- lists:seq(N + 1, 2 * N, 7), is_map_key(K, M)]),
     length([K || K <- lists:seq(1, N, 70), maps:find(K, M) =:= {ok, []}])}.

with_prefix(Bits, _, N, I, Acc) when N =:= 0; I > 1 bsl (64 - Bits) -> lists:usort(Acc);
with_prefix(Bits, Prefix, N, I, Acc) ->
    High = I * 16#D6E8FEB86659FD93 band (1 bsl (64 - Bits) - 1),
    <<Word:64/signed>> = <<(unhash(High bsl Bits bor Prefix)):64>>,
    %% A word that ends in 1111 is a small integer.
    case Word band 15 of
        15 -> with_prefix(Bits, Prefix, N - 1, I + 1, [Word bsr 4 | Acc]);
        _ -> with_prefix(Bits, Prefix, N, I + 1, Acc)
    end.

%% The hash of a word in erl_term_hashing.c, forwards and backwards.
hash(H0) ->
    H1 = (H0 bxor (H0 bsr 33)) * 16#FF51AFD7ED558CCD band 16#FFFFFFFFFFFFFFFF,
    H2 = (H1 bxor (H1 bsr 33)) * 16#C4CEB9FE1A85EC53 band 16#FFFFFFFFFFFFFFFF,
    H2 bxor (H2 bsr 33).

unhash(H0) ->
    H1 = (H0 bxor (H0 bsr 33)) * inverse(16#C4CEB9FE1A85EC53) band 16#FFFFFFFFFFFFFFFF,
    H2 = (H1 bxor (H1 bsr 33)) * inverse(16#FF51AFD7ED558CCD) band 16#FFFFFFFFFFFFFFFF,
    H2 bxor (H2 bsr 33).

inverse(A) -> inverse(A, A, 6).
inverse(_, X, 0) -> X;
inverse(A, X, N) -> inverse(A, X * (2 - A * X) band 16#FFFFFFFFFFFFFFFF, N - 1).

%% A chain of random updates, each checked by the order of all pairs.
word(Seed) ->
    _ = rand:seed(exsss, {Seed, 1, 2}),
    Kind = lists:nth(Seed rem length(kinds()) + 1, kinds()),
    update(400, Kind, #{}, []).

update(0, _, M, Acc) -> {map_size(M), erlang:phash2(Acc)};
update(N, Kind, M, Acc) ->
    K = key(Kind, rand:uniform(150)),
    M1 = case rand:uniform(8) of
             1 -> maps:remove(K, M);
             2 -> try M#{K := N} catch error:R -> true = R =:= {badkey, K}, M end;
             3 -> try maps:update(K, N, M) catch error:{badkey, _} -> M end;
             4 -> case M of #{K := V} -> M#{K => V}; _ -> M#{K => N, N => K} end;
             5 -> maps:put(K, N, M);
             _ -> M#{K => N}
         end,
    update(N - 1, Kind, M1, [erlang:phash2({pairs(M1), M1 =:= M}) | Acc]).

check(M, Present, Absent) ->
    Some = [K || {I, K} <- lists:enumerate(Present), I rem (length(Present) div 60 + 1) =:= 0],
    Order = [[Key || {Key, _} <- pairs(M#{K => new})] || K <- lists:sublist(Absent, 20)],
    Values = [pairs(M#{K := new}) || K <- lists:sublist(Some, 20)],
    Shapes = [shape(M#{K => new}) || K <- lists:sublist(Absent, 20)],
    {map_size(M), lookups(M, Present), lookups(M, Absent), erlang:phash2(Order),
     erlang:phash2(Values), shape(M), erlang:phash2(Shapes),
     [M =:= M#{K => {K}} || K <- lists:sublist(Some, 20)]}.

%% How many of the keys each lookup finds, and that all of them agree.
lookups(M, Keys) -> lookups(M, Keys, 0, 0, []).
lookups(_, [], Hits, Misses, Wrong) -> {Hits, Misses, Wrong};
lookups(M, [K | Ks], Hits, Misses, Wrong) ->
    Pattern = case M of #{K := V} -> {ok, V}; _ -> error end,
    Two = case M of #{K := V2, map_walk_no_key := _} -> {ok, V2}; _ -> error end,
    Same = [maps:find(K, M),
            try {ok, map_get(K, M)} catch error:{badkey, K} -> error end,
            case maps:get(K, M, Wrong) of Wrong -> error; V1 -> {ok, V1} end,
            case is_map_key(K, M) of true -> Pattern; false -> error end,
            case maps:is_key(K, opaque(M)) of true -> Pattern; false -> error end,
            case guard(K, opaque(M)) of true -> Pattern; false -> error end,
            case M of #{K := {K}} -> {ok, {K}}; #{K := V3} -> {ok, V3}; _ -> error end],
    Wrong1 = case [S || S <- Same, S =/= Pattern] of
                 [] when Two =:= error -> Wrong;
                 Bad -> [{K, Pattern, Bad} | Wrong]
             end,
    case Pattern of
        {ok, _} -> lookups(M, Ks, Hits + 1, Misses, Wrong1);
        error -> lookups(M, Ks, Hits, Misses + 1, Wrong1)
    end.

%% The place of an atom follows its number, which differs between two runs.
pairs(M) ->
    Pairs = maps:to_list(M),
    case lists:any(fun({K, _}) -> is_atom(K) end, Pairs) of
        true -> lists:sort(Pairs);
        false -> Pairs
    end.

%% The nodes at each level.
shape(M) when map_size(M) =< 32 -> small;
shape(M) ->
    case lists:any(fun is_atom/1, maps:keys(M)) of
        true -> atoms;
        false -> erts_debug:map_info(M)
    end.

guard(K, M) when is_map_key(K, M) -> true;
guard(_, _) -> false.

opaque(T) -> element(1, erlang:make_tuple(1, T)).

%% Keys that are hard to compare, in maps that lie in every place where a map can. The answers
%% are checked against a search in the list that the map was made from.
places() ->
    Pairs = [{K, I} || {I, K} <- lists:enumerate(awkward())],
    M = maps:from_list(Pairs),
    Table = ets:new(places, [set]),
    true = ets:insert(Table, {map, M}),
    persistent_term:put(map_walk_differential, M),
    Echo = spawn_link(fun Loop() -> receive {From, T} -> From ! {self(), T}, Loop() end end),
    Echo ! {self(), M},
    Sent = receive {Echo, T1} -> T1 end,
    _ = [erlang:garbage_collect() || _ <- [1, 2]],
    Literal = literal(),
    Answers = [{map_size(Map), wrong(Map, Pairs)}
               || Map <- [M, Sent, ets:lookup_element(Table, map, 2), persistent_term:get(map_walk_differential),
                          binary_to_term(term_to_binary(M, [compressed]))]]
        ++ [{map_size(Literal), wrong(Literal, [{K, {K}} || K <- lists:seq(1, 60)])}],
    persistent_term:erase(map_walk_differential),
    {Answers, erlang:phash2(maps:to_list(M))}.

wrong(M, Pairs) ->
    Others = [other(K) || {K, _} <- Pairs] ++ [0.0, -0.0, 0, <<>>, [], {}],
    {[K || {K, V} <- Pairs, map_get(copy(K), M) =/= V],
     [K || {K, V} <- Pairs, M#{copy(K) := V} =/= M],
     [K || K <- Others, maps:find(K, M) =/= search(K, Pairs)],
     [K || K <- Others, is_map_key(K, M) =/= (search(K, Pairs) =/= error)],
     [K || K <- Others, M#{K => new} =/= maps:from_list(Pairs ++ [{K, new}])]}.

search(K, Pairs) ->
    case [V || {K1, V} <- Pairs, K1 =:= K] of
        [V] -> {ok, V};
        [] -> error
    end.

awkward() ->
    Big = binary:copy(<<"0123456789abcdef">>, 20),
    [0.0, -0.0, 1, 1.0, 1 bsl 59, 1 bsl 59 - 1, -(1 bsl 59), -(1 bsl 59) - 1, [], {}, #{}, <<>>, <<1:1>>]
        ++ [1 bsl (60 + I) || I <- lists:seq(1, 20)]
        ++ [-(1 bsl (60 + I)) || I <- lists:seq(1, 20)]
        %% Parts of one large binary, at every bit.
        ++ [begin <<_:I, Part:640/bits, _/bits>> = Big, Part end || I <- lists:seq(1, 40)]
        ++ [<<Big/binary, I>> || I <- lists:seq(1, 20)]
        ++ [[I | I] || I <- lists:seq(1, 10)]
        ++ [#{I => I} || I <- lists:seq(1, 10)]
        ++ [maps:from_keys(lists:seq(1, 33 + I), I) || I <- lists:seq(1, 10)]
        ++ [I / 7 + 0.25 || I <- lists:seq(1, 20)].

copy(T) -> binary_to_term(term_to_binary(T)).

%% Equal in every way but one.
other(F) when is_float(F) -> -F;
other(I) when is_integer(I) -> I + 1;
other(B) when is_bitstring(B) -> <<B/bits, 0:1>>;
other(M) when is_map(M) -> M#{other => 1};
other(T) -> {T, T}.

literal() ->
    #{1 => {1}, 2 => {2}, 3 => {3}, 4 => {4}, 5 => {5}, 6 => {6}, 7 => {7}, 8 => {8}, 9 => {9}, 10 => {10},
      11 => {11}, 12 => {12}, 13 => {13}, 14 => {14}, 15 => {15}, 16 => {16}, 17 => {17}, 18 => {18},
      19 => {19}, 20 => {20}, 21 => {21}, 22 => {22}, 23 => {23}, 24 => {24}, 25 => {25}, 26 => {26},
      27 => {27}, 28 => {28}, 29 => {29}, 30 => {30}, 31 => {31}, 32 => {32}, 33 => {33}, 34 => {34},
      35 => {35}, 36 => {36}, 37 => {37}, 38 => {38}, 39 => {39}, 40 => {40}, 41 => {41}, 42 => {42},
      43 => {43}, 44 => {44}, 45 => {45}, 46 => {46}, 47 => {47}, 48 => {48}, 49 => {49}, 50 => {50},
      51 => {51}, 52 => {52}, 53 => {53}, 54 => {54}, 55 => {55}, 56 => {56}, 57 => {57}, 58 => {58},
      59 => {59}, 60 => {60}}.

%% is_map_key/2 on every kind of term, in a guard and in a body: answers, errors with their
%% information, what a trace and save_calls see, and reductions.
membership() ->
    Large = maps:from_keys(lists:seq(1, 50), v),
    Terms = [Large, #{1 => a}, #{}, {1, 2}, {}, [1], [], a, 1, 1 bsl 70, 1.5, <<"ab">>, <<1:3>>,
             binary:copy(<<"ab">>, 50), fun in_body/2, fun() -> Large end],
    Ask = fun() -> [{in_guard(K, T), in_body(K, T)} || T <- Terms, K <- [1, 99, {1}, 1.0]] end,
    Answers = Ask(),
    Tracer = spawn_link(fun() -> collect([]) end),
    Matched = erlang:trace_pattern({erlang, is_map_key, 2}, true, [local]),
    1 = erlang:trace(self(), true, [call, {tracer, Tracer}]),
    Answers = Ask(),
    true = apply(erlang, opaque(is_map_key), [1, Large]),
    1 = erlang:trace(self(), false, [call]),
    _ = erlang:trace_pattern({erlang, is_map_key, 2}, false, [local]),
    Delivered = erlang:trace_delivered(self()),
    receive {trace_delivered, _, Delivered} -> ok end,
    Tracer ! {self(), done},
    Traced = receive {Tracer, Events} -> Events end,
    0 = process_flag(save_calls, 50),
    Answers = Ask(),
    {last_calls, Calls} = process_info(self(), last_calls),
    _ = process_flag(save_calls, 0),
    Saved = length([C || {erlang, is_map_key, 2} = C <- Calls]),
    Loop = fun Loop(0) -> ok; Loop(N) -> _ = in_guard(N, Large), _ = in_body(N, Large), Loop(N - 1) end,
    {reductions, R0} = process_info(self(), reductions),
    Loop(200),
    {reductions, R1} = process_info(self(), reductions),
    {Answers, Matched, Traced, Saved, R1 - R0}.

in_guard(K, T) when is_map_key(K, T) -> yes;
in_guard(_, _) -> no.

in_body(K, T) ->
    try is_map_key(K, T) of
        Answer -> Answer
    catch
        Class:Reason:Stack ->
            [{M, F, A, Info} | _] = Stack,
            {Class, element(1, Reason), M, F, length(A), proplists:get_value(error_info, Info)}
    end.

collect(Events) ->
    receive
        {From, done} -> From ! {self(), lists:reverse(Events)};
        {trace, _, call, {M, F, A}} -> collect([{M, F, length(A)} | Events])
    end.
