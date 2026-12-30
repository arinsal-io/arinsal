%% Scheduled ETS storage and lifetime tests for OTP and Arinsal.
-module(ets_storage_fixture).
-export([tid_lifetime/0, named_collisions/0, ownership_order/0, hash_growth_and_fixation/0,
         lookup_order/0, key_position/0, fixed_timestamps/0, concurrent_insert_lookup/1,
         concurrent_readers/0, concurrent_tree_updates/0, catree_contents/0,
         catree_boxed_keys/0, memory_options/0, fixed_memory/0, fixed_lock_count/0,
         fixed_info/0, fixed_deletion_info/0, concurrent_memory/0, lock_options/0,
         lock_options_single_online/0,
         ordered_walks/0, deterministic_info_keys/0, counter_records/3, compressed_updates/1,
         compressed_nested_binaries/1,
         compressed_atoms_and_floats/1,
         select_order/2,
         match_context/0, start_host_table/0, stop_host_table/0]).

caught(Fun) ->
    try Fun() catch error:badarg -> badarg end.

stats(T) -> ets:info(T, stats).
size_of(T) -> ets:info(T, size).
memory(T) -> ets:info(T, memory).

compressed_updates(Type) ->
    T = ets:new(t, [Type, compressed, {keypos, 2}]),
    Empty = memory(T),
    Key = {key, 13},
    SmallMax = (1 bsl 59) - 1,
    Big = 1 bsl 100,
    Binary = binary:copy(<<23, 42>>, 80),
    Slice = binary:part(Binary, 9, 90),
    true = ets:insert(T, {0, Key, SmallMax, <<"first">>, Binary}),
    Steps = [fun() -> ets:update_element(T, Key, [{1, 2}, {1, 3}]) end,
             fun() -> ets:update_counter(T, Key, 1) end,
             fun() -> ets:update_counter(T, Key, [{3, Big}, {3, -Big}]) end,
             fun() -> ets:update_counter(T, Key, [{3, 10}, {4, 1}]) end,
             fun() -> ets:update_element(T, Key, [{1, Big}, {4, Slice}, {5, <<7:3>>}]) end,
             fun() -> ets:update_counter(T, Key, [{1, -Big}, {3, 1, 0, Big}]) end,
             fun() -> ets:update_element(T, Key, [{4, <<0:360>>}, {1, 5}, {5, done}]) end,
             fun() -> ets:update_element(T, Key, [{3, 0}, {2, bad_key}]) end,
             fun() -> ets:update_counter(T, Key, [{3, 1, 0, 0}, {1, -10}]) end,
             fun() -> ets:update_element(T, Key, [{4, <<>>}, {5, Binary}]) end,
             fun() -> ets:update_counter(T, missing, [{3, 1}, {4, 1}],
                                         {0, placeholder, Big, Binary, 3}) end,
             fun() -> ets:update_counter(T, missing, [{3, 1}, {1, Big}],
                                         {0, placeholder, Big, Binary, 3}) end],
    Results = [{caught(Step), ets:lookup(T, Key), ets:lookup(T, missing), memory(T)}
               || Step <- Steps],
    true = ets:delete_all_objects(T),
    {Empty, Results, memory(T)}.

compressed_nested_binaries(Type) ->
    T = ets:new(t, [Type, compressed, {keypos, 2}]),
    Empty = memory(T),
    Binary = binary:copy(<<43>>, 512),
    Slice = binary:part(Binary, 9, 200),
    <<_:3, Unaligned:801/bits, _/bits>> = Binary,
    Nested = {nested, [Binary, Slice], #{bits => Unaligned}},
    true = ets:insert(T, {0, key, Nested}),
    Inserted = memory(T),
    true = ets:update_element(T, key, {1, 1 bsl 100}),
    Updated = memory(T),
    [{_, key, FromLookup}] = ets:lookup(T, key),
    FromElement = ets:lookup_element(T, key, 3),
    true = ets:update_element(T, key, {3, {nested, [Slice], #{bits => Unaligned}}}),
    Replaced = memory(T),
    true = ets:delete(T, key),
    {Inserted - Empty, Updated - Empty, Replaced - Empty, memory(T) - Empty,
     Nested =:= FromLookup, Nested =:= FromElement,
     nested_binary_sizes(FromLookup), nested_binary_sizes(FromElement)}.

%% A row holds an atom by its index, in two bytes below 65536 and in three above. The 70000 new
%% atoms put the last ones above it on every node.
compressed_atoms_and_floats(Type) ->
    New = [list_to_atom("compressed_atom_" ++ integer_to_list(I)) || I <- lists:seq(1, 70000)],
    High = lists:nthtail(69990, New),
    [A, B, C | _] = High,
    T = ets:new(t, [Type, compressed]),
    Empty = memory(T),
    Rows = [{1, [ok, true, false], {ok, -0.0, #{ok => 1.5}}},
            {2, High, #{A => {B, 1.0e308}, ok => [C | A]}},
            {3, [2.5 | High], {A, ok, B, 5.0e-324, true, C}},
            {A, #{B => A}, [B]}],
    true = ets:insert(T, Rows),
    Memory = memory(T) - Empty,
    Read = [{ets:lookup(T, K), ets:lookup_element(T, K, 2), ets:lookup_element(T, K, 3)}
            || {K, _, _} <- Rows],
    Selected = [ets:select(T, [{{K, '$1', '$2'}, [], [['$2' | '$1']]}]) || {K, _, _} <- Rows],
    true = ets:delete(T, 2),
    {Memory, Read =:= [{[R], element(2, R), element(3, R)} || R <- Rows],
     Read, Selected, lists:sort(ets:tab2list(T)), memory(T) - Empty}.

nested_binary_sizes({nested, [Binary, Slice], #{bits := Unaligned}}) ->
    [binary:referenced_byte_size(B) || B <- [Binary, Slice, Unaligned]].

insert_range(T, Low, High) ->
    [true = ets:insert(T, {I,I}) || I <- lists:seq(Low, High)],
    ok.

tid_lifetime() ->
    T = ets:new(t, []),
    U = ets:new(t, []),
    true = is_reference(T),
    T = ets:info(T, id),
    U = ets:info(U, id),
    true = T =/= U,
    true = ets:insert(T, {key, value}),
    [{key, value}] = ets:lookup(T, key),
    badarg = caught(fun() -> ets:lookup(make_ref(), key) end),
    badarg = caught(fun() -> ets:lookup(1, key) end),
    true = ets:delete(T),
    {is_reference(T), ets:info(T), caught(fun() -> ets:lookup(T, key) end),
     lists:member(T, ets:all()), lists:member(U, ets:all())}.

named_collisions() ->
    erts_debug:set_internal_state(available_internal_state, true),
    First = ets_storage_collision,
    [Second, Renamed] = erts_debug:set_internal_state(colliding_names, {First, 2}),
    undefined = ets:whereis(First),
    First = ets:new(First, [named_table]),
    Second = ets:new(Second, [named_table]),
    T = ets:whereis(First),
    U = ets:whereis(Second),
    true = is_reference(T),
    true = is_reference(U),
    true = ets:insert(First, {key, first}),
    true = ets:insert(Second, {key, second}),
    badarg = caught(fun() -> ets:new(First, [named_table]) end),
    T = ets:whereis(First),
    Renamed = ets:rename(T, Renamed),
    undefined = ets:whereis(First),
    T = ets:whereis(Renamed),
    U = ets:whereis(Second),
    [{key, first}] = ets:lookup(Renamed, key),
    true = ets:delete(T),
    {ets:whereis(Renamed), ets:whereis(Second) =:= U, ets:lookup(Second, key)}.

ownership_order() ->
    Parent = self(),
    {Pid, Monitor} = spawn_monitor(fun() ->
        A = ets:new(a, [{heir, Parent, first}]),
        B = ets:new(b, [{heir, Parent, second}]),
        A = ets:info(A, id),
        B = ets:info(B, id),
        Parent ! {tables, A, B}
    end),
    receive {tables, A, B} ->
        Transfers = [receive {'ETS-TRANSFER', T, Pid, Gift} -> {T, Gift} end || _ <- [1,2]],
        receive {'DOWN', Monitor, process, Pid, normal} -> ok end,
        [{T =:= A, T =:= B, Gift, ets:info(T, owner) =:= Parent} || {T, Gift} <- Transfers]
    end.

hash_growth_and_fixation() ->
    T = ets:new(t, [set]),
    insert_range(T, 0, 5999),
    true = size_of(T) =:= 6000,
    Before = ets:slot(T, 5000),
    [true = ets:delete(T, I) || I <- lists:seq(0, 5899)],
    true = size_of(T) =:= 100,
    After = caught(fun() -> ets:slot(T, 3000) end),
    true = ets:delete_all_objects(T),
    insert_range(T, 1, 100),
    true = ets:safe_fixtable(T, true),
    Succ = [begin true = ets:delete(T, I), ets:next(T, I) end || I <- lists:seq(1, 40)],
    During = {element(7, stats(T)), size_of(T)},
    true = ets:safe_fixtable(T, false),
    Gone = {element(7, stats(T)), size_of(T)},
    true = ets:safe_fixtable(T, true),
    true = ets:safe_fixtable(T, false),
    {Before, After, Succ, During, Gone, element(7, stats(T)), size_of(T)}.

lookup_order() ->
    [begin
        T = ets:new(t, [Type]),
        [true = ets:insert(T, Row) || Row <- [{1,10},{1,11},{1,10},{2,20},{3,30},{1,12}]],
        {[ets:lookup(T, I) || I <- [1,2,4]],
         ets:lookup_element(T, 1, 2),
         caught(fun() -> ets:lookup_element(T, 9, 2) end),
         caught(fun() -> ets:lookup_element(T, 1, 0) end)}
     end || Type <- [set, ordered_set, bag, duplicate_bag]].

key_position() ->
    T = ets:new(t, [{keypos, 2}]),
    true = ets:insert(T, {1, key, initial}),
    true = ets:insert(T, {2, key, replaced}),
    Before = {ets:lookup(T, 1), ets:lookup(T, key)},
    true = ets:delete(T, key),
    true = ets:insert(T, {3, key, inserted}),
    {Before, ets:lookup(T, key), size_of(T)}.

fixed_timestamps() ->
    T = ets:new(t, [public]),
    Me = self(),
    Before = erlang:monotonic_time(),
    true = ets:safe_fixtable(T, true),
    After = erlang:monotonic_time(),
    {Time, [{Me,1}]} = ets:info(T, safe_fixed_monotonic_time),
    {SystemTime, [{Me,1}]} = ets:info(T, safe_fixed),
    Other = spawn_link(fun() ->
        true = ets:safe_fixtable(T, true),
        Me ! {self(), fixed},
        receive release -> ok end,
        true = ets:safe_fixtable(T, false),
        Me ! {self(), released}
    end),
    receive {Other, fixed} -> ok end,
    true = ets:safe_fixtable(T, true),
    {Time, MonotonicCounts} = ets:info(T, safe_fixed_monotonic_time),
    {SystemTime, SystemCounts} = ets:info(T, safe_fixed),
    true = lists:sort([{Me,2},{Other,1}]) =:= lists:sort(MonotonicCounts),
    true = lists:sort(MonotonicCounts) =:= lists:sort(SystemCounts),
    true = ets:safe_fixtable(T, false),
    Other ! release,
    receive {Other, released} -> ok end,
    {Time, [{Me, 1}]} = ets:info(T, safe_fixed_monotonic_time),
    true = ets:safe_fixtable(T, false),
    {Before =< Time, Time =< After, ets:info(T, safe_fixed)}.

parallel(Indices, Work) ->
    Me = self(),
    Workers = [spawn_link(fun() -> Me ! {self(), Work(I)} end) || I <- Indices],
    [receive {Worker, Result} -> Result end || Worker <- Workers].

concurrent_insert_lookup(Type) ->
    Count = case Type of set -> 1000; ordered_set -> 12000 end,
    T = ets:new(t, [Type, public, {write_concurrency, true}]),
    [ok,ok,ok,ok,ok,ok,ok,ok] = parallel(lists:seq(0, 7), fun(Worker) ->
        [begin
             true = ets:insert(T, {I, I * 2}),
             true = ets:member(T, I),
             [{I, V}] = ets:lookup(T, I),
             V = I * 2
         end || I <- lists:seq(Worker * Count, (Worker + 1) * Count - 1)],
        ok
    end),
    {size_of(T), lists:all(fun(I) -> ets:lookup(T, I) =:= [{I, I*2}] end,
                         lists:seq(0, 8 * Count - 1))}.

concurrent_readers() ->
    T = ets:new(t, [public, {write_concurrency, true}]),
    Row = fun(I) -> {key, I, lists:duplicate(64, I)} end,
    true = ets:insert(T, Row(0)),
    parallel(lists:seq(0, 7), fun
        (0) -> [true = ets:insert(T, Row(I)) || I <- lists:seq(1, 3000)], true;
        (_) -> lists:all(fun(_) ->
            [{key, I, Vs}] = ets:lookup(T, key), lists:duplicate(64, I) =:= Vs
        end, lists:seq(1, 3000))
    end).

concurrent_tree_updates() ->
    T = ets:new(t, [ordered_set, public, {write_concurrency, true}]),
    Done = parallel(lists:seq(0, 7), fun(Worker) ->
        [begin
             I = (Worker * 7919 + Offset * 31) rem 1000,
             case Offset rem 3 of
                 0 -> true = ets:insert(T, {I,I});
                 1 -> true = ets:delete(T, I);
                 2 -> ets:insert_new(T, {I,I})
             end
         end || Offset <- lists:seq(0, 19999)],
        true
    end),
    {Done, lists:all(fun({I,I}) when I >= 0, I < 1000 -> true; (_) -> false end,
                     ets:tab2list(T))}.

force_split(T, Key) ->
    [{Key, Value}] = ets:lookup(T, Key),
    erts_debug:set_internal_state(ets_force_split, {T, true}),
    true = ets:insert(T, {Key, Value}),
    erts_debug:set_internal_state(ets_force_split, {T, false}),
    ok.

catree_contents() ->
    erts_debug:set_internal_state(available_internal_state, true),
    T = ets:new(t, [ordered_set, {write_concurrency, true}]),
    A = ets:new(a, [ordered_set]),
    insert_range(T, 0, 1023),
    insert_range(A, 0, 1023),
    {0, 1, _} = stats(T),
    force_split(T, 0),
    [begin
         insert_range(T, Start, Start + 1),
         insert_range(A, Start, Start + 1),
         force_split(T, Start)
     end || Start <- [2000,2200,2400,2600]],
    {_, Bases, _} = stats(T),
    true = Bases >= 4,
    Check = fun() ->
        Table = ets:tab2list(T),
        Table = ets:tab2list(A),
        Slots = [ets:slot(T, I) || I <- lists:seq(0, size_of(T))],
        Slots = [ets:slot(A, I) || I <- lists:seq(0, size_of(A))],
        From = [0,63,64,511,512,513,1999,2000,2700],
        Adjacent = [{ets:next(T,I), ets:prev(T,I)} || I <- From],
        Adjacent = [{ets:next(A,I), ets:prev(A,I)} || I <- From],
        Before = walk(T, ets:first(T), next, []),
        Before = walk(A, ets:first(A), next, []),
        Reverse = walk(T, ets:last(T), prev, []),
        Reverse = walk(A, ets:last(A), prev, []),
        Spec = [{{'$1','$2'}, [{'>','$1',450}], ['$1']}],
        {Selected, _} = ets:select(T, Spec, 41),
        {Selected, _} = ets:select(A, Spec, 41),
        {Table, Adjacent, Selected}
    end,
    Before = Check(),
    [begin true = ets:delete(Q, 64), true = ets:delete(Q, 512),
           true = ets:insert(Q, [{65,65},{513,513}]) end || Q <- [T,A]],
    {Before, Check()}.

walk(_Table, '$end_of_table', _Direction, Acc) -> lists:reverse(Acc);
walk(Table, Key, Direction, Acc) ->
    walk(Table, apply(ets, Direction, [Table, Key]), Direction, [Key | Acc]).

%% A lock of the tree that is taken for a moment by the housekeeping of another scheduler makes an
%% operation split or join a node more or less. That is one run in 800 on erl and here, so what
%% most of nine runs give is compared.
catree_boxed_keys() ->
    Runs = [catree_boxed_keys_once() || _ <- lists:seq(1, 9)],
    {_, Usual} = lists:max([{length([R || R <- Runs, R =:= Run]), Run} || Run <- Runs]),
    Usual.

catree_boxed_keys_once() ->
    erts_debug:set_internal_state(available_internal_state, true),
    T = ets:new(t, [ordered_set, public, {write_concurrency, true},
                    {decentralized_counters, false}]),
    M0 = memory(T),
    Snapshot = fun() -> {stats(T), memory(T) - M0, ets:tab2list(T)} end,
    erts_debug:set_internal_state(ets_force_split, {T, true}),
    Insert = [begin true = ets:insert(T, {{I, boxed}, I}), Snapshot() end
              || I <- lists:seq(1, 12)],
    erts_debug:set_internal_state(ets_force_split, {T, false}),
    Replace = [{{'$1','$2'}, [], [{{'$1',{'+','$2',100}}}]}],
    Select = [{{{'$1',boxed},'_'}, [{'>=','$1',6}], [true]}],
    Replaced = {ets:select_replace(T, Replace), Snapshot()},
    Removed = {ets:select_count(T, Select), ets:select_delete(T, Select), Snapshot()},
    Delete = [begin true = ets:delete(T, {I, boxed}), Snapshot() end || I <- lists:seq(1, 12)],
    Insert ++ [Replaced, Removed] ++ Delete.

memory_options() ->
    [[begin
        T = ets:new(t, [public, Type, {read_concurrency, R}, {write_concurrency, W},
                       {decentralized_counters, D}]),
        M0 = memory(T),
        true = ets:insert(T, [{I,I} || I <- lists:seq(1,8)]),
        M1 = memory(T),
        true = ets:delete(T, 2),
        true = ets:delete(T, 4),
        {M0, M1, memory(T)}
      end || R <- [false,true], W <- [false,true], D <- [false,true]]
     || Type <- [set, bag, duplicate_bag, ordered_set]].

fixed_memory() ->
    [begin
        T = ets:new(t, [public, Type]),
        true = ets:insert(T, Rows),
        Before = {memory(T),size_of(T)},
        true = ets:safe_fixtable(T,true),
        Result = Op(T),
        During = {memory(T),size_of(T)},
        true = ets:safe_fixtable(T,false),
        {Before, Result, During, {memory(T),size_of(T)}}
     end || {Type, Rows, Op} <- [
        {set, [{I,I} || I <- lists:seq(1,100)],
         fun(T) -> [true = ets:delete(T,I) || I <- lists:seq(1,100)], ok end},
        {set, [{I,I} || I <- lists:seq(1,20)],
         fun(T) -> ets:select_delete(T, [{{'$1','$2'},[{'>','$1',10}],[true]}]) end},
        {set, [{I,I} || I <- lists:seq(1,20)], fun ets:delete_all_objects/1},
        {bag, [{1,10},{1,20}], fun(T) -> ets:delete_object(T,{1,10}) end},
        {bag, [{1,10},{1,20}], fun(T) -> ets:take(T,1) end}]].

fixed_lock_count() ->
    [begin
         T = ets:new(t, [public,set,{write_concurrency,{debug_hash_fixed_number_of_locks,N}}]),
         M0 = memory(T),
         true = ets:insert(T,[{I,I} || I <- lists:seq(1,8)]),
         M1 = memory(T),
         true = ets:delete(T, 2),
         true = ets:delete(T, 4),
         {ets:info(T,write_concurrency), M0, M1, memory(T)}
     end || N <- [65,1024]].

fixed_info() ->
    T = ets:new(t, [set]),
    Me = self(),
    true = ets:safe_fixtable(T,true),
    {Time,[{Me,1}]} = ets:info(T,safe_fixed),
    {Mono,[{Me,1}]} = ets:info(T,safe_fixed_monotonic_time),
    true = ets:safe_fixtable(T,true),
    {Time,[{Me,2}]} = ets:info(T,safe_fixed),
    {Mono,[{Me,2}]} = ets:info(T,safe_fixed_monotonic_time),
    true = ets:safe_fixtable(T,false),
    {Time,[{Me,1}]} = ets:info(T,safe_fixed),
    true = ets:safe_fixtable(T,false),
    {ets:info(T,fixed), ets:info(T,safe_fixed), ets:info(T,safe_fixed_monotonic_time)}.

fixed_deletion_info() ->
    [fixed_deletion_sample() || _ <- lists:seq(1, 16)].

fixed_deletion_sample() ->
    T = ets:new(t, [public, set]),
    Me = self(),
    true = ets:insert(T, {key, value}),
    Before = memory(T),
    false = ets:info(T, safe_fixed),
    false = ets:info(T, safe_fixed_monotonic_time),
    FirstBefore = erlang:monotonic_time(),
    true = ets:safe_fixtable(T, true),
    FirstAfter = erlang:monotonic_time(),
    {Mono, [{Me, 1}]} = ets:info(T, safe_fixed_monotonic_time),
    {Time, [{Me, 1}]} = ets:info(T, safe_fixed),
    Fixed = memory(T),
    true = ets:delete(T, key),
    Deleted = memory(T),
    [] = ets:lookup(T, key),
    true = ets:safe_fixtable(T, true),
    {Mono, [{Me, 2}]} = ets:info(T, safe_fixed_monotonic_time),
    {Time, [{Me, 2}]} = ets:info(T, safe_fixed),
    true = ets:safe_fixtable(T, false),
    {Mono, [{Me, 1}]} = ets:info(T, safe_fixed_monotonic_time),
    {Time, [{Me, 1}]} = ets:info(T, safe_fixed),
    StillFixed = memory(T),
    true = ets:safe_fixtable(T, false),
    Unfixed = memory(T),
    false = ets:info(T, safe_fixed),
    false = ets:info(T, safe_fixed_monotonic_time),

    NextBefore = erlang:monotonic_time(),
    true = ets:safe_fixtable(T, true),
    NextAfter = erlang:monotonic_time(),
    {NextMono, [{Me, 1}]} = ets:info(T, safe_fixed_monotonic_time),
    {NextTime, [{Me, 1}]} = ets:info(T, safe_fixed),
    true = ets:delete(T),
    {{Before, Fixed, Deleted, StillFixed, Unfixed},
     {FirstBefore =< Mono, Mono =< FirstAfter, fixation_timestamp_matches(Mono, Time)},
     {NextBefore =< NextMono, NextMono =< NextAfter, fixation_timestamp_matches(NextMono, NextTime)}}.

fixation_timestamp_matches(Monotonic, {MegaSeconds, Seconds, MicroSeconds}) ->
    System = Monotonic + erlang:time_offset(),
    erlang:convert_time_unit(System, native, microsecond) =:=
        MegaSeconds * 1000000000000 + Seconds * 1000000 + MicroSeconds.

concurrent_memory() ->
    erts_debug:set_internal_state(available_internal_state, true),
    [begin
         T = ets:new(t, [public,Type,{write_concurrency,true},{decentralized_counters,false}]),
         case Type of
             ordered_set ->
                 erts_debug:set_internal_state(ets_force_split,{T,true}),
                 [true = ets:insert(T, {I,I}) || I <- lists:seq(1,1024,256)],
                 erts_debug:set_internal_state(ets_force_split,{T,false});
             set -> ok
         end,
         [ok,ok,ok,ok] = parallel(lists:seq(0,3), fun(I) ->
             insert_range(T, I*256 + 1, (I+1)*256)
         end),
         {memory(T),size_of(T)}
     end || Type <- [set,ordered_set]].

lock_options() ->
    [case caught(fun() -> ets:new(t, [Type, Protection, {read_concurrency,true},
                                     {write_concurrency, Write}]) end) of
         badarg -> badarg;
         T -> {ets:info(T,read_concurrency), ets:info(T,write_concurrency),
               ets:info(T,decentralized_counters), memory(T)}
     end || Type <- [set, ordered_set], Protection <- [public,private],
            Write <- [false,true,auto,{debug_hash_fixed_number_of_locks,4}]].

lock_options_single_online() ->
    Previous = erlang:system_flag(schedulers_online, 1),
    try {erlang:system_info(schedulers), lock_options()}
    after erlang:system_flag(schedulers_online, Previous) end.

ordered_walks() ->
    [begin
         T = ets:new(t, [ordered_set, {write_concurrency,Concurrent}]),
         Empty = {ets:first(T), ets:last(T), ets:next(T,5), ets:prev(T,5)},
         [true = ets:insert(T, {I,-I}) || I <- [10,30,20]],
         Keys = lists:seq(0,40),
         Query = fun() ->
             {ets:first(T), ets:last(T),
              [{ets:next(T,I), ets:prev(T,I)} || I <- Keys],
              [caught(fun() -> ets:slot(T,I) end) || I <- lists:seq(0,size_of(T))],
              walk(T, ets:first(T), next, []), walk(T, ets:last(T), prev, [])}
         end,
         Initial = Query(),
         true = ets:delete(T,20),
         Deleted = Query(),
         true = ets:insert(T,{25,-25}),
         Reinserted = Query(),
         BadSlots = [caught(fun() -> ets:slot(T,I) end) || I <- [-1,bad,100]],
         [true = ets:delete(T,I) || I <- [10,25,30]],
         {Empty,Initial,Deleted,Reinserted,BadSlots,Query()}
     end || Concurrent <- [false,true]].

deterministic_info_keys() ->
    [[{Key,ets:info(T,Key)} || Key <- [name,type,keypos,protection,heir,size,node,
        named_table,read_concurrency,write_concurrency,decentralized_counters,compressed,
        fixed,safe_fixed,safe_fixed_monotonic_time,stats]]
     || Type <- [set,ordered_set,bag,duplicate_bag], T <- [ets:new(info_probe,[Type])]].

counter_records(Options, Rows, Ops) ->
    T = ets:new(t, Options),
    true = ets:insert(T, Rows),
    Result = caught(fun() -> ets:update_counter(T, k, Ops) end),
    Sizes = case Result of badarg -> []; _ -> [erts_debug:flat_size(N) || N <- Result] end,
    {Result, Sizes, ets:lookup(T, k)}.

select_order(Type, Spec) ->
    T = ets:new(t, [Type]),
    true = ets:insert(T, [{1,a},{2,b},{3,c},{4,d},{5,e}]),
    ets:select(T, Spec).

match_context() ->
    T = ets:new(t,[set]),
    Me = self(),
    true = ets:insert(T, [{key,Me},{other,nomatch}]),
    Spec = [{{'$1','$2'},[{'=:=','$2',{self}}],['$1']}],
    [key] = ets:select(T, Spec),
    true = ets:delete_all_objects(T),
    true = ets:insert(T, {1, <<1,2,3>>}),
    true = ets:safe_fixtable(T, true),
    Page = ets:select(T, [{{'$1','$2'},[],[{byte_size,'$2'}]}], 1),
    Tail = case Page of
        {[3],'$end_of_table'} -> '$end_of_table';
        {[3],Continue} -> ets:select(Continue)
    end,
    [{1,<<1,2,3>>}] = ets:lookup(T,1),
    true = ets:delete(T,1),
    true = ets:safe_fixtable(T,false),
    {Tail,size_of(T)}.

start_host_table() ->
    Parent = self(),
    Owner = spawn(fun() ->
        ets_storage_host = ets:new(ets_storage_host, [named_table, public]),
        true = ets:insert(ets_storage_host, {key, value}),
        Parent ! {self(), ready},
        receive {Caller, stop} ->
            true = ets:delete(ets_storage_host),
            Caller ! {self(), stopped}
        end
    end),
    receive {Owner, ready} -> ok end.

stop_host_table() ->
    Owner = ets:info(ets_storage_host, owner),
    Owner ! {self(), stop},
    receive {Owner, stopped} -> ok end.
