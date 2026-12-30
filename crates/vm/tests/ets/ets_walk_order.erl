-module(ets_walk_order).
-export([options/0, limited/2]).

%% The result of a test in a process of its own with at most 32 million words of heap: a walk that
%% never ends would collect rows until the machine has no memory left.
limited(Test, Args) ->
    Limit = #{size => 32_000_000, kill => true, error_logger => false},
    {Pid, Ref} = spawn_opt(fun() -> exit({result, test(Test, Args)}) end,
                           [monitor, {max_heap_size, Limit}]),
    receive
        {'DOWN', Ref, process, Pid, {result, Result}} -> Result;
        {'DOWN', Ref, process, Pid, killed} -> error({more_memory_than_a_walk_takes, Test});
        {'DOWN', Ref, process, Pid, Reason} -> error({Test, Reason})
    end.

test(scenario, [Type, Options, N]) -> scenario([Type | Options], N);
test(end_of_table_key, []) -> end_of_table_key();
test(end_of_table_in_tree, []) -> end_of_table_in_tree();
test(bag_next, []) -> bag_next();
test(mark_deleted_reductions, []) -> mark_deleted_reductions();
test(fixed_walks, [Type, Time]) -> fixed_walks(Type, Time);
test(unfixed_walks, [Type, Time]) -> unfixed_walks(Type, Time);
test(stable_next, [Type, Time]) -> stable_next(Type, Time);
test(catree_stats, [Time]) -> catree_stats(Time).

%% The rows of every kind of walk over one table, in the order of the walk.

options() ->
    [[],
     [private],
     [{read_concurrency, true}],
     [{write_concurrency, true}],
     [{write_concurrency, auto}],
     [compressed],
     [compressed, {write_concurrency, true}],
     [{read_concurrency, true}, {write_concurrency, auto}, {decentralized_counters, false}],
     [public, {keypos, 2}, {write_concurrency, true}, {read_concurrency, true}],
     [{write_concurrency, {debug_hash_fixed_number_of_locks, 256}}],
     [public, {write_concurrency, {debug_hash_fixed_number_of_locks, 1024}}]].

scenario(Options, N) ->
    T = ets:new(ets_walk_order, Options),
    KeyPos = ets:info(T, keypos),
    Ks = lists:seq(1, N),
    insert(T, KeyPos, Ks),
    Full = walks(T),
    true = ets:safe_fixtable(T, true),
    Deleted = [K || K <- Ks, K rem 3 =:= 0],
    [delete(T, KeyPos, K) || K <- Deleted],
    Fixed = walks(T),
    FromDeleted = digest([{K, next(T, key(K)), raw_next(T, key(K))} || K <- [0 | Deleted]]),
    insert(T, KeyPos, [K || K <- Deleted, K rem 2 =:= 0]),
    Again = walks(T),
    true = ets:safe_fixtable(T, false),
    Unfixed = walks(T),
    AfterUnfix = digest([{K, next(T, key(K)), raw_next(T, key(K))} || K <- [0 | Deleted]]),
    %% Growth: 5 buckets are split at most per insert.
    insert(T, KeyPos, lists:seq(N + 1, 2 * N + 700)),
    Grown = walks(T),
    [ets:delete(T, key(K)) || K <- lists:seq(N div 4 + 1, 2 * N + 700)],
    Shrunk = walks(T),
    true = ets:safe_fixtable(T, true),
    Count = ets:select_delete(T, [{'$1', [], [true]}]),
    insert(T, KeyPos, lists:seq(1, N div 8)),
    AfterSelectDelete = walks(T),
    true = ets:delete_all_objects(T),
    AllDeleted = walks(T),
    insert(T, KeyPos, lists:seq(1, N div 5)),
    Refilled = walks(T),
    true = ets:safe_fixtable(T, false),
    Last = walks(T),
    true = ets:delete_all_objects(T),
    insert(T, KeyPos, lists:seq(1, N div 2)),
    New = walks(T),
    true = ets:delete(T),
    [{full, Full}, {fixed, Fixed}, {from_deleted, FromDeleted}, {again, Again},
     {unfixed, Unfixed}, {after_unfix, AfterUnfix}, {grown, Grown}, {shrunk, Shrunk},
     {select_delete, Count, AfterSelectDelete}, {all_deleted, AllDeleted},
     {refilled, Refilled}, {last, Last}, {new, New}].

insert(T, KeyPos, Ks) ->
    [ets:insert(T, row(KeyPos, key(K), J)) || K <- Ks, J <- lists:seq(1, 1 + K rem 3)].

%% Part of the keys of a bag lose one object, the others all.
delete(T, KeyPos, K) when K rem 9 =:= 0 -> ets:delete_object(T, row(KeyPos, key(K), 1));
delete(T, _, K) when K rem 9 =:= 3 -> ets:take(T, key(K));
delete(T, _, K) -> ets:delete(T, key(K)).

row(1, Key, J) -> {Key, J, <<J:64>>};
row(2, Key, J) -> {J, Key, [J, Key]}.

key(K) when K rem 11 =:= 0 -> {K, <<"key">>};
key(K) when K rem 11 =:= 1 -> integer_to_binary(K);
key(K) when K rem 11 =:= 2 -> float(K);
key(K) when K rem 11 =:= 3 -> K bsl 70;
key(K) -> K.

walks(T) ->
    All = [{'$1', [], ['$1']}],
    [{Name, digest(Walk())} || {Name, Walk} <-
        [{first_next, fun() -> walk(T, ets:first(T), fun ets:next/2) end},
         {last_prev, fun() -> walk(T, ets:last(T), fun ets:prev/2) end},
         {first_next_lookup, fun() -> walk_lookup(T, ets:first_lookup(T), fun ets:next_lookup/2) end},
         {last_prev_lookup, fun() -> walk_lookup(T, ets:last_lookup(T), fun ets:prev_lookup/2) end},
         {raw, fun() -> walk(T, erts_internal:ets_raw_first(T), fun erts_internal:ets_raw_next/2) end},
         {foldl, fun() -> ets:foldl(fun(R, A) -> [R | A] end, [], T) end},
         {foldr, fun() -> ets:foldr(fun(R, A) -> [R | A] end, [], T) end},
         {tab2list, fun() -> ets:tab2list(T) end},
         {select, fun() -> ets:select(T, All) end},
         {select_1, fun() -> pages(ets:select(T, All, 1)) end},
         {select_7, fun() -> pages(ets:select(T, All, 7)) end},
         {select_reverse_100, fun() -> pages(ets:select_reverse(T, All, 100)) end},
         {match_object_100, fun() -> match_pages(ets:match_object(T, '_', 100)) end},
         {slot, fun() -> slots(T, 0) end},
         {stats, fun() -> [ets:info(T, stats), ets:info(T, size), ets:info(T, memory)] end}]].

%% Length, checksum and the first elements, which show how two orders differ.
digest(L) -> {length(L), erlang:md5(term_to_binary(L)), lists:sublist(L, 8)}.

walk(_, '$end_of_table', _) -> [];
walk(T, Key, Next) -> [Key | walk(T, Next(T, Key), Next)].

walk_lookup(_, '$end_of_table', _) -> [];
walk_lookup(T, {Key, _} = Found, Next) -> [Found | walk_lookup(T, Next(T, Key), Next)].

pages('$end_of_table') -> [];
pages({Rows, Continuation}) -> [Rows | pages(ets:select(Continuation))].

match_pages('$end_of_table') -> [];
match_pages({Rows, Continuation}) -> [Rows | match_pages(ets:match_object(Continuation))].

slots(T, Slot) ->
    case ets:slot(T, Slot) of
        '$end_of_table' -> [catch_error(fun() -> ets:slot(T, Slot + 1) end)];
        Rows -> [Rows | slots(T, Slot + 1)]
    end.

next(T, Key) ->
    [catch_error(fun() -> F(T, Key) end)
     || F <- [fun ets:next/2, fun ets:prev/2, fun ets:next_lookup/2, fun ets:prev_lookup/2]].

raw_next(T, Key) -> catch_error(fun() -> erts_internal:ets_raw_next(T, Key) end).

catch_error(F) ->
    try F() catch error:Reason:Stack ->
        [{M, N, _, Info} | _] = Stack,
        {error, Reason, M, N, Info}
    end.

%% '$end_of_table' as an argument is a key like others, except in an ordered_set.
end_of_table_key() ->
    [begin
         T = ets:new(t, Options),
         Missing = next(T, '$end_of_table'),
         ets:insert(T, [{'$end_of_table'}, {1}, {"a"}, {{x}}]),
         Result = {Options, Missing, next(T, '$end_of_table'), raw_next(T, '$end_of_table'),
                   ets:tab2list(T)},
         ets:delete(T),
         Result
     end || Options <- [[set], [bag, compressed], [set, {write_concurrency, true}],
                        [duplicate_bag, {write_concurrency, auto}], [ordered_set],
                        [ordered_set, public, {write_concurrency, true}]]].

%% next/2 goes past all objects of the key, live or not, also where the key shares its bucket.
bag_next() ->
    [begin
         T = ets:new(t, [Type | Options]),
         [ets:insert(T, {K, J}) || J <- lists:seq(1, 5), K <- lists:seq(1, 600)],
         ets:safe_fixtable(T, true),
         Before = [{K, next(T, K)} || K <- lists:seq(0, 601)],
         [ets:delete_object(T, {K, J}) || J <- [1, 3, 5], K <- lists:seq(1, 600, 2)],
         [ets:delete(T, K) || K <- lists:seq(1, 600, 5)],
         [ets:insert(T, {K, J}) || J <- [6, 7], K <- lists:seq(1, 600, 10)],
         After = [{K, next(T, K), raw_next(T, K)} || K <- lists:seq(0, 601)],
         ets:safe_fixtable(T, false),
         Unfixed = [{K, next(T, K), raw_next(T, K)} || K <- lists:seq(0, 601)],
         ets:delete(T),
         {Type, Options, digest(Before), digest(After), digest(Unfixed)}
     end || Type <- [bag, duplicate_bag],
            Options <- [[], [compressed], [{write_concurrency, true}], [{write_concurrency, auto}]]].

%% delete_all_objects/1 of a fixed table marks 8 buckets for a reduction.
mark_deleted_reductions() ->
    [begin
         T = ets:new(t, []),
         ets:insert(T, [{I} || I <- lists:seq(1, N)]),
         ets:safe_fixtable(T, true),
         {reductions, Before} = process_info(self(), reductions),
         ets:delete_all_objects(T),
         {reductions, After} = process_info(self(), reductions),
         ets:delete(T),
         {N, After - Before}
     end || N <- [10, 256, 257, 258, 264, 265, 273, 1001, 3000]].

%% ---- walks beside writers ----------------------------------------------------------------

stable() -> 600.

%% Negative keys stay in the table, the writers insert and delete the others.
setup(Options, Stable) ->
    T = ets:new(t, [public | Options]),
    ets:insert(T, [{-K, K} || K <- lists:seq(1, Stable)]),
    T.

%% More rows, so that the table grows, then fewer again. In a fixed table neither happens, but
%% the writers go on: what they delete stays in its bucket.
writer(T, Rows, Seed) ->
    [ets:insert(T, {K * 4 + Seed, K}) || K <- lists:seq(1, Rows)],
    [ets:delete(T, K * 4 + Seed) || K <- lists:seq(1, Rows)],
    writer(T, Rows, Seed).

with_writers(Options, Stable, Rows, Time, Walk) ->
    T = setup(Options, Stable),
    Writers = [spawn_link(fun() -> writer(T, Rows, Seed) end) || Seed <- [0, 1, 2]],
    End = erlang:monotonic_time(millisecond) + Time,
    Result = repeat(T, Walk, End, 0),
    [begin unlink(P), M = monitor(process, P), exit(P, kill),
           receive {'DOWN', M, process, P, _} -> ok end
     end || P <- Writers],
    ets:delete(T),
    Result.

repeat(T, Walk, End, Rounds) ->
    case Walk(T) of
        ok ->
            case erlang:monotonic_time(millisecond) > End andalso Rounds > 1 of
                true -> ok;
                false -> repeat(T, Walk, End, Rounds + 1)
            end;
        Bad -> {Rounds, Bad}
    end.

concurrent_options() ->
    [[], [{write_concurrency, true}], [{write_concurrency, auto}],
     [{write_concurrency, auto}, {read_concurrency, true}], [compressed, {write_concurrency, auto}],
     [{write_concurrency, {debug_hash_fixed_number_of_locks, 1024}}]].

%% Under a fixation every row that stays in the table is found once, by every kind of walk.
fixed_walks(Type, Time) ->
    Walks = [fun(T) -> walk(T, ets:first(T), fun ets:next/2) end,
             fun(T) -> [K || {K, [_ | _]} <- walk_lookup(T, ets:first_lookup(T), fun ets:next_lookup/2)] end,
             fun(T) -> walk(T, erts_internal:ets_raw_first(T), fun erts_internal:ets_raw_next/2) end,
             fun(T) -> ets:foldl(fun({K, _}, A) -> [K | A] end, [], T) end,
             fun(T) -> lists:append(pages(ets:select(T, [{{'$1', '_'}, [], ['$1']}], 50))) end],
    [{Options, with_writers([Type | Options], stable(), 900, Time, fun(T) ->
        Found = [lists:sort([K || K <- fixed(T, W), K < 0]) || W <- Walks],
        case [N || {N, F} <- lists:enumerate(Found), F =/= lists:seq(-stable(), -1)] of
            [] -> ok;
            Bad -> {walks, Bad}
        end
     end)} || Options <- concurrent_options()].

%% One fixation for each walk: rows that are deleted meanwhile stay in their buckets, so that a
%% long fixation makes every walk and every writer slower.
fixed(T, Walk) ->
    ets:safe_fixtable(T, true),
    Found = Walk(T),
    ets:safe_fixtable(T, false),
    Found.

%% Without a fixation a walk may miss a row or fail on a deleted key, but each step returns
%% the objects that the key had at one moment, never a key without objects. With few keys the
%% steps often come to one that is being deleted.
unfixed_walks(Type, Time) ->
    [{Options, with_writers([Type | Options], 20, 10, Time, fun(T) ->
        Steps = [ets:next_lookup(T, K) || K <- lists:seq(-20, -1)],
        Walk = try walk_lookup(T, ets:first_lookup(T), fun ets:next_lookup/2) catch error:badarg -> [] end,
        case [Found || {K, Rows} = Found <- Steps ++ Walk, not rows_of(K, Rows)] of
            [] -> ok;
            Bad -> {rows, Bad}
        end
     end)} || Options <- concurrent_options()].

rows_of(K, [_ | _] = Rows) -> lists:all(fun(R) -> element(1, R) =:= K end, Rows);
rows_of(_, []) -> false.

%% next/2 of a key that is in the table never fails, however its bucket is split or joined.
stable_next(Type, Time) ->
    [{Options, with_writers([Type | Options], stable(), 6000, Time, fun(T) ->
        case [K || K <- lists:seq(-stable(), -1),
                   F <- [fun ets:next/2, fun ets:next_lookup/2, fun erts_internal:ets_raw_next/2],
                   catch_badarg(F, T, K)] of
            [] -> ok;
            Bad -> {badarg, Bad}
        end
     end)} || Options <- concurrent_options()].

catch_badarg(F, T, K) ->
    try F(T, K) of _ -> false catch error:badarg -> true end.

%% The key '$end_of_table' in an ordered_set of several base nodes: next/2 and prev/2 take it for the
%% end of a base node and go on to the next one, so that a walk skips rows. next_lookup/2 and
%% prev_lookup/2 return it.
end_of_table_in_tree() ->
    erts_debug:set_internal_state(available_internal_state, true),
    Before = lists:seq(1, 20) ++ ['$a'],
    After = ['$f', a, b, {x}, "y"],
    [begin
         T = ets:new(t, [ordered_set, public, {write_concurrency, true} | Options]),
         erts_debug:set_internal_state(ets_force_split, {T, Split}),
         Keys = Less ++ ['$end_of_table'] ++ Greater,
         [ets:insert(T, {K}) || K <- Order(Keys)],
         erts_debug:set_internal_state(ets_force_split, {T, false}),
         {_, Bases, _} = ets:info(T, stats),
         Result = {{Options, Split, Less, Greater},
                   {bases, Bases},
                   {steps, [{K, next(T, K), raw_next(T, K)} || K <- ['$b', '$z', 0, 5.5 | Keys]]},
                   {walks, [walk(T, ets:first(T), fun ets:next/2), walk(T, ets:last(T), fun ets:prev/2),
                            ets:tab2list(T)]}},
         ets:delete(T),
         Result
     end || Options <- [[], [compressed]], Split <- [true, false],
            Order <- [fun(L) -> L end, fun lists:reverse/1],
            {Less, Greater} <- [{Before, After}, {[], After}, {Before, []}, {[], []}]].

%% ets:info(T, stats) of an ordered_set counts the nodes of its CA tree beside splits and joins.
catree_stats(Time) ->
    [{Options, with_writers([ordered_set | Options], stable(), 3000, Time, fun(T) ->
        case ets:info(T, stats) of
            {Routes, Bases, Depth} when Routes >= 0, Bases >= 1, Depth >= 0 -> ok;
            Bad -> {stats, Bad}
        end
     end)} || Options <- [[{write_concurrency, true}], [{write_concurrency, auto}]]].
