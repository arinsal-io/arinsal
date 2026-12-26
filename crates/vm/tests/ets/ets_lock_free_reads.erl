%% Lookups that run beside writers (docs/runtime/ets-lock-free-reads.md). Every function returns
%% a value that does not depend on timing: `ok`, or what a reader saw and must not see.
-module(ets_lock_free_reads).
-export([model/2, rows/1, counters/1, resize/1, bag/1, long_bag/0, batch/1, delete_table/0,
         named/0, protection/0, owners/0, fixed/1, traversal_writers/1, traversal_steps/1, compressed/0,
         errors/0, versions/1, reclaim/0, values/1]).

%% Run `Read(State)` in a loop on several schedulers while `Write()` runs once.
beside(Read, Write) ->
    Self = self(),
    Stop = atomics:new(1, []),
    Readers = [spawn_opt(fun() -> Self ! {self(), read_loop(Read, Stop, undefined)} end,
                         [link, {scheduler, I + 1}]) || I <- lists:seq(1, 3)],
    Write(),
    atomics:put(Stop, 1, 1),
    case lists:usort([receive {R, Result} -> Result end || R <- Readers]) of
        [ok] -> ok;
        Bad -> Bad
    end.

read_loop(Read, Stop, State) ->
    case Read(State) of
        {bad, What} -> {bad, What};
        Next ->
            case atomics:get(Stop, 1) of
                1 -> ok;
                0 -> read_loop(Read, Stop, Next)
            end
    end.

%% One lookup from every scheduler, so that writers have to expect readers.
share(T) ->
    [begin
         {P, M} = spawn_opt(fun() -> [ets:lookup(T, none) || _ <- [1, 2]] end,
                            [monitor, {scheduler, I}]),
         receive {'DOWN', M, process, P, _} -> ok end
     end || I <- [1, 2, 3, 4]],
    T.

%% A fixed random sequence of all operations on a shared table: results, content and memory.
model(Options, Seed) ->
    T = share(ets:new(t, [public | Options])),
    Type = ets:info(T, type),
    S0 = rand:seed_s(exsss, Seed),
    {Results, _} = lists:mapfoldl(fun(_, S) -> step(T, Type, S) end, S0, lists:seq(1, 6000)),
    Memory = [ets:info(T, memory), ets:info(T, size)],
    Rows = lists:sort(ets:tab2list(T)),
    ets:delete_all_objects(T),
    Empty = [ets:info(T, memory), ets:info(T, size), ets:tab2list(T)],
    ets:delete(T),
    {erlang:phash2(Results), erlang:md5(term_to_binary(Rows)), Memory, Empty}.

key(N) ->
    case N rem 5 of
        0 -> N;
        1 -> {k, N};
        2 -> <<N:32, "key">>;
        3 -> float(N);
        4 -> (1 bsl 70) + N
    end.

value(N) ->
    case N rem 9 of
        0 -> N;
        1 -> {N, [N]};
        2 -> float(N);
        3 -> (1 bsl 65) + N;
        4 -> binary:copy(<<N>>, 100);
        5 -> #{n => N};
        6 -> [];
        7 -> {};
        8 -> {N, N, <<N:64>>}
    end.

step(T, Type, S0) ->
    {Op, S1} = rand:uniform_s(17, S0),
    {KN, S2} = rand:uniform_s(700, S1),
    {VN, S} = rand:uniform_s(4000, S2),
    K = key(KN),
    Row = {K, VN, value(VN)},
    R = case Op of
            _ when Op =< 5 -> ets:insert(T, Row);
            6 -> ets:insert_new(T, Row);
            7 -> ets:delete(T, K);
            8 -> ets:take(T, K);
            9 -> ets:insert(T, [Row, {key(KN + 1), 0, value(KN)}]);
            10 when Type =:= set -> ets:update_element(T, K, {3, value(VN)});
            10 -> ets:delete_object(T, Row);
            11 when Type =:= set -> ets:update_counter(T, K, {2, VN}, {K, 5, x});
            12 when Type =:= set -> 
                attempt(fun() -> ets:update_counter(T, K, [{2, 1}, {3, 1}], {K, 5, x}) end);
            13 when Type =:= set, KN < 5 ->
                ets:select_replace(T, [{{K, '$1', '$2'}, [], [{{{const, K}, '$2', '$1'}}]}]);
            14 when KN < 100 -> ets:match_delete(T, {K, '_', '_'});
            _ -> ok
        end,
    {{R, ets:lookup(T, K), ets:member(T, K), 
      attempt(fun() -> ets:lookup_element(T, K, 3) end),
      ets:lookup_element(T, key(VN), 2, none)}, S}.

%% Rows are never seen half written, whatever their old and new shapes are.
rows(Options) ->
    Shapes = [fun(N) -> {N, N, N} end,
              fun(N) -> {{N, N}, [N | N], N} end,
              fun(N) -> {N, {N, N}, [N | N]} end,
              fun(N) -> {(1 bsl 66) + N, float(N), N} end,
              fun(N) -> {float(N), (1 bsl 66) + N, N} end,
              fun(N) -> {binary:copy(<<N:32>>, 30), N, [N]} end,
              fun(N) -> {<<N:32>>, #{n => N}, N} end],
    Keys = [1, {a, 2}, <<"three">>, 4.0],
    [begin
         T = ets:new(t, [public | Options]),
         ets:insert(T, row(K, 0, F, G)),
         beside(fun(_) ->
                        [Row] = ets:lookup(T, K),
                        N = element(2, Row),
                        E = ets:lookup_element(T, K, 4),
                        case Row =:= row(K, N, F, G) andalso
                            (E =:= element(4, row(K, element_n(E), F, F)) orelse
                             E =:= element(4, row(K, element_n(E), G, G))) of
                            true -> ok;
                            false -> {bad, {Row, E}}
                        end
                end,
                fun() -> [ets:insert(T, row(K, N, F, G)) || N <- lists:seq(1, 4000)] end)
     end || K <- Keys, F <- Shapes, G <- Shapes, F =/= G].

row(K, N, F, G) ->
    {A, B, C} = case N rem 3 of 0 -> G(N); _ -> F(N) end,
    {K, N, A, B, C}.

element_n({N, N}) -> N;
element_n([N | N]) -> N;
element_n(#{n := N}) -> N;
element_n(N) when is_float(N) -> trunc(N);
element_n(N) when N >= 1 bsl 66 -> N - (1 bsl 66);
element_n(N) when is_integer(N) -> N.

%% One writer counts up: readers never see a smaller value again, the default object of
%% update_counter/4, or a big number beside its small half.
counters(Options) ->
    T = ets:new(t, [public | Options]),
    Updates = beside(fun(Last) ->
                   case ets:lookup(T, c) of
                       [] when Last =:= undefined -> undefined;
                       [{c, A, B, x, D}] when A =:= B, A > 0, Last =:= undefined orelse A >= Last,
                                              D =:= {A, A} orelse D =:= A + (1 bsl 59) - 5000 ->
                           A;
                       Other -> {bad, {Last, Other}}
                   end
           end,
           fun() ->
                   ets:insert(T, {c, 1, 1, x, {1, 1}}),
                   [ets:update_element(T, c, [{2, N}, {5, value2(N)}, {3, N}])
                    || N <- lists:seq(2, 30000)]
           end),
    D = ets:new(t, [public | Options]),
    Default = beside(fun(_) ->
                   case ets:lookup(D, k) of
                       [] -> ok;
                       [{k, 1001}] -> ok;
                       Other -> {bad, Other}
                   end
           end,
           fun() -> [begin 1001 = ets:update_counter(D, k, 1, {k, 1000}), ets:delete(D, k) end
                     || _ <- lists:seq(1, 30000)] end),
    {Updates, Default}.

value2(N) when N rem 2 =:= 0 -> {N, N};
value2(N) -> N + (1 bsl 59) - 5000.

%% Keys that stay are always found and absent keys never, while the table grows and shrinks.
resize(Options) ->
    T = ets:new(t, [public | Options]),
    [ets:insert(T, {{stay, K}, K}) || K <- lists:seq(1, 500)],
    beside(fun(undefined) -> 1;
              (K0) ->
                   K = K0 rem 500 + 1,
                   case {ets:lookup(T, {stay, K}), ets:member(T, {stay, K}),
                         ets:lookup_element(T, {stay, K}, 2, none), ets:lookup(T, {away, K})} of
                       {[{{stay, K}, K}], true, E, []} when E =:= K; E =:= [K] -> K;
                       Other -> {bad, Other}
                   end
           end,
           fun() ->
                   [begin
                        [ets:insert(T, {K, K}) || K <- lists:seq(1, 12000)],
                        [ets:delete(T, K) || K <- lists:seq(1, 12000)]
                    end || _ <- lists:seq(1, 6)]
           end).

%% The objects of a key in a bag appear one by one and disappear at once.
bag(Options) ->
    T = ets:new(t, [public | Options]),
    Allowed = [[], [{k, 1}], [{k, 1}, {k, 2}], [{k, 1}, {k, 2}, {k, 3}]],
    Read = fun(_) ->
                   L = ets:lookup(T, k),
                   E = ets:lookup_element(T, k, 2, []),
                   case lists:member(L, Allowed) andalso lists:member([{k, N} || N <- E], Allowed) of
                       true -> ok;
                       false -> {bad, {L, E}}
                   end
           end,
    Write = fun(Remove) ->
                    fun() ->
                            [begin
                                 [ets:insert(T, {k, N}) || N <- [1, 2, 3]],
                                 Remove()
                             end || _ <- lists:seq(1, 8000)]
                    end
            end,
    Plain = [beside(Read, Write(fun() -> ets:delete(T, k) end)),
             beside(Read, Write(fun() -> ets:take(T, k) end)),
             beside(Read, Write(fun() -> ets:match_delete(T, {k, '_'}) end)),
             beside(Read, Write(fun() -> ets:match_delete(T, {'_', '_'}) end))],
    ets:safe_fixtable(T, true),
    ets:insert(T, {k, 1}),
    ets:delete(T, k),
    Fixed = beside(fun(_) ->
                           case ets:lookup(T, k) of
                               [] -> ok;
                               [{k, N}] when is_integer(N) -> ok;
                               Other -> {bad, Other}
                           end
                   end,
                   fun() -> [begin ets:insert(T, {k, N rem 2}), ets:delete(T, k) end
                             || N <- lists:seq(1, 3000)] end),
    ets:safe_fixtable(T, false),
    {Plain, Fixed}.

%% More objects at a key than a lookup collects without the lock.
long_bag() ->
    [begin
         T = share(ets:new(t, [public, Type])),
         [ets:insert(T, {k, N}) || N <- lists:seq(1, 40)],
         [begin
              [ets:delete_object(T, {k, N}) || N <- lists:seq(Left + 1, 40)],
              {ets:lookup(T, k), ets:lookup_element(T, k, 2)}
          end || Left <- [40, 17, 16, 15, 1]]
     end || Type <- [bag, duplicate_bag]].

%% A list insert and delete_all_objects are one change for readers of several keys.
batch(Options) ->
    T = ets:new(t, [public | Options]),
    Keys = lists:seq(1, 20),
    Get = fun(K) -> case ets:lookup(T, K) of [] -> none; [{K, N}] -> N end end,
    beside(fun(_) ->
                   A = Get(1), B = Get(20), C = Get(7),
                   case ordered(A, B) andalso ordered(B, C) of
                       true -> ok;
                       false -> {bad, {A, B, C}}
                   end
           end,
           fun() ->
                   [begin
                        ets:insert(T, [{K, N} || K <- Keys]),
                        N rem 3 =:= 0 andalso ets:delete_all_objects(T),
                        N rem 500 =:= 0 andalso
                            begin
                                ets:insert(T, [{K, N} || K <- lists:seq(1, 9000)]),
                                ets:delete_all_objects(T)
                            end
                    end || N <- lists:seq(1, 6000)]
           end).

%% A later read never returns an older generation; deletion only follows N rem 3 =:= 0.
ordered(none, _) -> true;
ordered(_, none) -> true;
ordered(A, B) -> B >= A.

%% Tables deleted under readers: a full row or badarg.
delete_table() ->
    Slot = ets:new(slot, [public, {read_concurrency, true}]),
    Read = fun(_) ->
                   case ets:lookup(Slot, tab) of
                       [{tab, T}] ->
                           try ets:lookup(T, 77) of
                               [{77, 77, {77, [77]}}] -> ok;
                               [] -> ok;
                               Other -> {bad, Other}
                           catch error:badarg -> ok
                           end;
                       [] -> ok
                   end
           end,
    beside(Read, fun() ->
                         [begin
                              T = ets:new(t, [public, Type | Options]),
                              [ets:insert(T, {K, K, {K, [K]}}) || K <- lists:seq(1, Size)],
                              ets:insert(Slot, {tab, T}),
                              erlang:yield(),
                              ets:delete(T)
                          end || Size <- [100, 100, 100, 5000], _ <- lists:seq(1, 60),
                                 Type <- [set, duplicate_bag],
                                 Options <- [[], [{write_concurrency, true}]]]
                 end).

%% A name is never answered by a table that does not have it.
named() ->
    beside(fun(_) ->
                   try {ets:lookup(lfr_a, name), ets:lookup_element(lfr_b, name, 2)} of
                       {[{name, lfr_a, _}], lfr_b} -> ok;
                       {[], _} -> ok;
                       Other -> {bad, Other}
                   catch error:badarg -> ok
                   end
           end,
           fun() ->
                   [begin
                        ets:new(lfr_a, [public, named_table]),
                        ets:insert(lfr_a, {name, lfr_a, N}),
                        erlang:yield(),
                        ets:rename(lfr_a, lfr_c),
                        ets:insert(lfr_c, {name, lfr_b, N}),
                        ets:rename(lfr_c, lfr_b),
                        erlang:yield(),
                        ets:delete(lfr_b)
                    end || N <- lists:seq(1, 4000)]
           end).

%% The access of other processes comes and goes with the protection.
protection() ->
    T = ets:new(t, [private]),
    ets:insert(T, {k, 0, 0}),
    beside(fun(_) ->
                   try ets:lookup(T, k) of
                       [{k, N, N}] when is_integer(N) -> ok;
                       Other -> {bad, Other}
                   catch error:badarg -> ok
                   end
           end,
           fun() ->
                   [begin
                        ets:setopts(T, {protection, protected}),
                        ets:insert(T, {k, N, N}),
                        ets:setopts(T, {protection, private}),
                        ets:insert(T, {k, make_ref(), N}),
                        ets:delete(T, k),
                        ets:insert(T, {k, N, N}),
                        [{k, N, N}] = ets:lookup(T, k)
                    end || N <- lists:seq(1, 10000)]
           end).

%% A private table goes round between processes on different schedulers.
owners() ->
    Self = self(),
    T = ets:new(t, [private]),
    ets:insert(T, {n, 0}),
    Loop = fun Loop() ->
                   receive
                       {'ETS-TRANSFER', T, _, {0, _}} -> Self ! ets:lookup(T, n);
                       {'ETS-TRANSFER', T, _, {N, [Next | Rest]}} ->
                           ets:insert(T, {n, ets:lookup_element(T, n, 2) + 1}),
                           ets:insert(T, {{x, N}, N}),
                           N > 5 andalso ets:delete(T, {x, N + 5}),
                           ets:give_away(T, Next, {N - 1, Rest ++ [self()]}),
                           Loop()
                   end
           end,
    [First | Rest] = [spawn_opt(Loop, [link, {scheduler, I}]) || I <- [1, 2, 3, 4]],
    ets:give_away(T, First, {3000, Rest}),
    receive [{n, _}] = Result -> Result end.

%% Objects deleted and inserted again in a fixed table.
fixed(Options) ->
    T = ets:new(t, [public | Options]),
    [ets:insert(T, {K, 0, 0}) || K <- lists:seq(1, 300)],
    Result = beside(fun(_) ->
                            case {ets:lookup(T, 5), ets:lookup(T, 6), ets:lookup(T, 7)} of
                                {[{5, 0, 0}], [{6, N, N}], L} when L =:= []; tl(L) =:= [] -> ok;
                                Other -> {bad, Other}
                            end
                    end,
                    fun() ->
                            [begin
                                 ets:safe_fixtable(T, true),
                                 [ets:delete(T, K) || K <- lists:seq(7, 60)],
                                 [ets:insert(T, {K, N, {K, N}}) || K <- lists:seq(7, 60)],
                                 ets:insert(T, {6, N, N}),
                                 [ets:delete(T, K) || K <- lists:seq(7, 90)],
                                 ets:safe_fixtable(T, false)
                             end || N <- lists:seq(1, 1500)]
                    end),
    {Result, ets:info(T, size), fixed_memory(Options, T)}.

%% With `auto` the number of locks, which is part of the memory, follows the contention of the run.
fixed_memory(Options, T) ->
    case lists:member({write_concurrency, auto}, Options) of
        true -> auto;
        false -> ets:info(T, memory)
    end.

%% select_delete and select_replace beside lookups.
traversal_writers(Options) ->
    T = ets:new(t, [public | Options]),
    [ets:insert(T, {K, 0, 0}) || K <- lists:seq(1, 400)],
    beside(fun(_) ->
                   case {ets:lookup(T, 9), ets:lookup(T, 1000)} of
                       {[{9, N, N}], L} when L =:= []; tl(L) =:= [] -> ok;
                       Other -> {bad, Other}
                   end
           end,
           fun() ->
                   [begin
                        [ets:insert(T, {K, N, N}) || K <- lists:seq(1000, 1050)],
                        ets:select_replace(T, [{{'$1', '$2', '$2'}, [],
                                                [{{'$1', {'+', '$2', 1}, {'+', '$2', 1}}}]}]),
                        ets:select_delete(T, [{{'$1', '_', '_'}, [{'>=', '$1', 1000}], [true]}])
                    end || N <- lists:seq(1, 1500)]
           end).

%% In a table with one lock, select_replace and select_delete of a small table are one change each.
%% Generation N has the values 2N and 2N + 1; then its objects disappear together.
traversal_steps(Options) ->
    T = ets:new(t, [public | Options]),
    Keys = lists:seq(1, 30),
    Get = fun(K) -> ets:lookup_element(T, K, 2, none) end,
    beside(fun(I) ->
                   K = case I of undefined -> 0; _ -> I end,
                   A = Get(K rem 30 + 1), B = Get((K + 11) rem 30 + 1), C = Get((K + 17) rem 30 + 1),
                   case {A, B, C} of
                       {A, none, C} when is_integer(A), is_integer(C), C div 2 =< A div 2 ->
                           {bad, {A, B, C}};
                       _ ->
                           case ordered(A, B) andalso ordered(B, C) of
                               true -> K + 1;
                               false -> {bad, {A, B, C}}
                           end
                   end
           end,
           fun() ->
                   [begin
                        ets:insert(T, [{K, 2 * N} || K <- Keys]),
                        ets:select_replace(T, [{{'$1', '$2'}, [], [{{'$1', {'+', '$2', 1}}}]}]),
                        ets:select_delete(T, [{'_', [], [true]}])
                    end || N <- lists:seq(1, 20000)]
           end).

%% Compressed tables are looked up under the lock.
compressed() ->
    [begin
         T = share(ets:new(t, [public, compressed, Type])),
         [ets:insert(T, {K, {K, lists:seq(1, 20)}}) || K <- lists:seq(1, 50)],
         {ets:lookup(T, 7), ets:lookup_element(T, 8, 2), ets:member(T, 9), ets:lookup(T, no),
          ets:info(T, memory)}
     end || Type <- [set, bag, duplicate_bag]].

errors() ->
    Private = ets:new(p, [private]),
    ets:insert(Private, {k, 1}),
    Self = self(),
    spawn(fun() -> Self ! {foreign, [failure(fun() -> ets:F(Private, k) end) || F <- [lookup, member]]} end),
    Foreign = receive {foreign, X} -> X end,
    Gone = ets:new(g, [public]),
    ets:delete(Gone),
    T = share(ets:new(t, [public, {read_concurrency, true}])),
    ets:insert(T, [{k, 1}, {big, 1 bsl 80}]),
    {Foreign,
     [failure(F) || F <- [fun() -> ets:lookup(Gone, k) end,
                          fun() -> ets:member(no_such_name, k) end,
                          fun() -> ets:lookup_element(T, absent, 2) end,
                          fun() -> ets:lookup_element(T, k, 3) end,
                          fun() -> ets:lookup_element(T, k, 3, d) end,
                          fun() -> ets:lookup_element(T, k, 0) end,
                          fun() -> ets:lookup_element(T, k, 0, d) end,
                          fun() -> ets:lookup_element(T, k, a, d) end,
                          fun() -> ets:lookup_element(T, absent, 3, d) end,
                          fun() -> ets:lookup_element(T, big, 2) end,
                          fun() -> ets:lookup(T, 1.0) end,
                          fun() -> ets:lookup(self(), k) end]]}.

failure(F) ->
    try F()
    catch C:R:Stack ->
            [{M, N, A, Info} | _] = Stack,
            {C, R, M, N, length(A), proplists:get_value(error_info, Info)}
    end.

attempt(F) ->
    try F() catch C:R -> {C, R} end.

%% So many writes to one row that its version number is used up. The readers pause between
%% lookups, or they would hold up the writer in erl.
versions(Writer) ->
    T = ets:new(t, [public]),
    ets:insert(T, {k, 0, 0}),
    share(T),
    Memory = ets:info(T, memory),
    Read = fun(Last) ->
                   _ = lists:seq(1, 500),
                   case ets:lookup(T, k) of
                       [{k, N, N}] when Last =:= undefined; N >= Last -> N;
                       Other -> {bad, {Last, Other}}
                   end
           end,
    Write = case Writer of
                counter -> fun(_) -> ets:update_counter(T, k, [{2, 1}, {3, 1}]) end;
                insert -> fun(N) -> ets:insert(T, {k, N, N}) end
            end,
    Loop = fun Loop(N) when N > 2200000 -> ok;
               Loop(N) -> Write(N), Loop(N + 1)
           end,
    Result = beside(Read, fun() -> Loop(1) end),
    {Result, ets:lookup(T, k), ets:info(T, memory) - Memory}.

%% Unlinked rows are freed while readers go on, also after the last write.
reclaim() ->
    erlang:garbage_collect(),
    Before = erlang:memory(ets),
    T = ets:new(t, [public, {read_concurrency, true}]),
    Read = fun(undefined) -> 1;
              (K) ->
                   case ets:lookup(T, K) of
                       [] -> K rem 2000 + 1;
                       [{K, {K, B}}] when byte_size(B) =:= 60 -> K rem 2000 + 1;
                       Other -> {bad, Other}
                   end
           end,
    Result = beside(Read, fun() ->
                                  [begin
                                       ets:insert(T, {K, {K, binary:copy(<<K>>, 60)}}),
                                       ets:delete(T, (K * 7) rem 2000)
                                   end || _ <- lists:seq(1, 200), K <- lists:seq(1, 2000)]
                          end),
    During = erlang:memory(ets) - Before < 20000000,
    [ets:insert(T, {K, {K, binary:copy(<<K>>, 60)}}) || K <- lists:seq(1, 200000)],
    ets:delete(T),
    {Result, During, freed(Before + 1000000, 200)}.

freed(_, 0) -> {left, erlang:memory(ets)};
freed(Limit, N) ->
    case erlang:memory(ets) =< Limit of
        true -> true;
        false -> receive after 50 -> freed(Limit, N - 1) end
    end.

%% An object with a value of every kind replaces one with a value of every other kind, for keys of
%% every kind, beside lookups that must see one of the two.
values(Options) ->
    T = share(ets:new(t, [public | Options])),
    N = list_to_integer("1"),
    Values = [N, 1.5 * N, 2.5 * N, (1 bsl 70) + N, -(1 bsl 70) - N, <<N>>, <<N, N:40>>, <<N:7>>,
              binary:copy(<<N>>, 100), binary:copy(<<2>>, 100 * N),
              binary:part(binary:copy(<<N>>, 200), 3, 90), [N, N], [N | 2.0], [[N], [2]], [2.0 * N, N],
              {}, {N}, {N, {2.0, [N]}}, [{}], #{}, #{N => [N]}, maps:from_keys(lists:seq(N, 50), N),
              fun() -> N + 0.5 end, fun erlang:length/1, make_ref(), self(),
              lists:seq(N, 70), lists:duplicate(20, <<N:16>>), atomics:new(1, [])],
    Keys = [key(I) || I <- lists:seq(0, 4)],
    Now = ets:new(now, [public]),
    ets:insert(Now, {pair, none, none}),
    Read = fun(undefined) -> 0;
              (I) ->
                   [{_, A, B}] = ets:lookup(Now, pair),
                   Key = lists:nth(1 + I rem 5, Keys),
                   Found = ets:lookup(T, Key),
                   Element = ets:lookup_element(T, Key, 3, none),
                   case ets:lookup(Now, pair) of
                       [{_, A, B}] when A =/= none ->
                           Rows = [[{Key, V, V, a, V}] || V <- [A, B]],
                           case lists:member(Found, Rows) andalso lists:member(Element, [A, B]) of
                               true -> I + 1;
                               false -> {bad, {Key, A, B, Found, Element}}
                           end;
                       _ -> I + 1
                   end
           end,
    Write = fun() ->
                    [begin
                         ets:insert(Now, {pair, none, none}),
                         [ets:insert(T, {K, A, A, a, A}) || K <- Keys],
                         ets:insert(Now, {pair, A, B}),
                         [begin
                              true = ets:insert(T, {K, B, B, a, B}),
                              [{K, B, B, a, B}] = ets:lookup(T, K),
                              B = ets:lookup_element(T, K, 2),
                              B = ets:lookup_element(T, K, 5)
                          end || K <- Keys]
                     end || A <- Values, B <- Values],
                    ok
            end,
    Result = beside(Read, Write),
    erlang:garbage_collect(),
    ets:delete(T),
    Result.
