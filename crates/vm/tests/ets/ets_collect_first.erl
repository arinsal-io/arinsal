%% Lookups on heaps that are nearly full: `ets:lookup/2` collects before it copies its rows
%% (docs/runtime/ets-collect-first.md).
%%
%% Row `V` of key `K` is `row(K, V)`, so that a reader can build what it must have found. `erl`
%% passes the same program.
%%
%%   model(Options, Seed)               one process, every result is a part of the value
%%   storm(Options, Seed)               readers beside writers of the same tables, `ok`
%%   main([Minutes, Seed])              storms over all tables until the time is over
-module(ets_collect_first).
-export([model/2, reductions/0, mixed/2, storm/2, storm/3, main/1, deleted/1, renamed/1, closed/1,
         inherited/1, limits/0, deep/1, dirty/1,
         collections/2, memory/1, spin/2, traced/0, tracer/0]).

keys() -> 24.

%% ---- rows -------------------------------------------------------------------------------

%% Keys of all kinds: most live on the heap of the reader, and the collection moves them.
key(I) ->
    case I rem 6 of
        0 -> I;
        1 -> {I, [I, "key"]};
        2 -> <<"key ", (integer_to_binary(I))/binary>>;
        3 -> (1 bsl 80) + I;
        4 -> [I | tail];
        5 -> binary:copy(<<I>>, 100)
    end.

%% A row of 1 to about 300 words; what a field is depends on its place, on `K` and on `V`.
row(K, V) ->
    Size = case (K * 7 + V * 13) rem 5 of
               0 -> 0; 1 -> V rem 3; 2 -> 5; 3 -> V rem 17; 4 -> V rem 41
           end,
    list_to_tuple([key(K), K, V | [field((K + V * N) rem 14, K, V + N) || N <- lists:seq(1, Size)]]).

field(0, _, V) -> V;
field(1, K, V) -> {K, V, atom};
field(2, _, V) -> binary:copy(<<V:16>>, 40);
field(3, _, V) -> <<V:32>>;
field(4, K, V) -> <<_:3, B/bits>> = binary:copy(<<K, V:16>>, 50), B;
field(5, K, V) -> fun(X) -> {X, K, V} end;
field(6, _, _) -> fun lists:map/2;
field(7, _, V) -> element(V rem 4 + 1, persistent_term:get({ets_collect_first, refs}));
field(8, _, V) -> V / 3;
field(9, _, V) -> -(1 bsl 70) - V;
field(10, K, V) -> #{K => V, list => [V, K]};
field(11, K, V) -> maps:from_list([{I, V} || I <- lists:seq(K, K + 33)]);
field(12, _, V) -> lists:seq(1, V rem 30);
field(13, _, _) -> [].

setup() ->
    Refs = list_to_tuple([make_ref() || _ <- lists:seq(1, 4)]),
    persistent_term:put({ets_collect_first, refs}, Refs).

%% `[]` or whole rows of the key `K`; `{ok, Versions}`.
check(_, [], Vs) -> {ok, Vs};
check(K, [R | Rs], Vs) when element(2, R) =:= K ->
    V = element(3, R),
    case row(K, V) of
        R -> check(K, Rs, [V | Vs]);
        _ -> {torn, K, V}
    end;
check(K, _, _) -> {wrong_key, K}.

%% ---- one process ------------------------------------------------------------------------

model(Options, Seed) ->
    setup(),
    in_heap([{min_heap_size, 0}], fun() ->
        rand:seed(exsss, {Seed, 2, 3}),
        T = ets:new(t, Options),
        erlang:phash2([step(T, N) || N <- lists:seq(1, 6000)], 1 bsl 32)
    end).

step(T, N) ->
    K = rand:uniform(keys()),
    case rand:uniform(8) of
        1 -> ets:insert(T, row(K, N));
        2 -> ets:insert(T, [row(K, N + I) || I <- lists:seq(1, rand:uniform(20))]);
        3 -> ets:delete(T, key(K));
        _ -> {ok, Vs} = check(K, look(N rem 5, T, key(K)), []), {K, Vs}
    end.

%% The ways to call the BIF.
look(0, T, K) -> ets:lookup(T, K);
look(1, T, K) -> [R || R <- ets:lookup(T, K)];
look(2, T, K) -> apply(ets, lookup, [T, K]);
look(3, T, K) -> F = fun ets:lookup/2, F(T, K);
look(4, T, K) ->
    A = {K, [K], T},
    R = ets:lookup(T, K),
    A = {K, [K], T},
    R.

%% ---- readers beside writers ---------------------------------------------------------------

main([Minutes, Seed]) ->
    End = erlang:monotonic_time(millisecond) + round(num(Minutes) * 60000),
    All = [[Type | O] || Type <- [set, bag, duplicate_bag, ordered_set],
                         O <- [[], [{read_concurrency, true}], [{write_concurrency, true}],
                               [compressed]]],
    R = soak(End, round(num(Seed)), All),
    io:format("result ~p~n", [R]),
    halt(case R of ok -> 0; _ -> 1 end).

num(L) -> case string:to_float(L) of {F, []} -> F; _ -> list_to_integer(L) end.

soak(End, Seed, All) ->
    case erlang:monotonic_time(millisecond) > End of
        true -> ok;
        false ->
            case [{O, R} || O <- All, R <- [storm(O, Seed, 1000)], R =/= ok] of
                [] -> io:format("seed ~p ~p~n", [Seed, erlang:memory(total)]), soak(End, Seed + 1, All);
                Bad -> {Seed, Bad}
            end
    end.

storm(Options, Seed) -> storm(Options, Seed, 400).

%% Every reader has another kind of heap.
storm(Options, Seed, Time) ->
    setup(),
    T = ets:new(t, [public | Options]),
    [ets:insert(T, row(K, 0)) || K <- lists:seq(1, keys())],
    Stop = atomics:new(1, []),
    Heaps = [[], [{fullsweep_after, 0}], [{message_queue_data, off_heap}, {min_heap_size, 400}],
             [{message_queue_data, on_heap}, {fullsweep_after, 3}], [{min_heap_size, 2000}]],
    Self = self(),
    Readers = [monitored(H, fun() -> rand:seed(exsss, {Seed, N, 1}), Self ! {self(), up},
                                     reader(T, Stop, N, []) end)
               || {N, H} <- lists:enumerate(Heaps)],
    Writers = [monitored([], fun() -> rand:seed(exsss, {Seed, N, 2}), writer(T, Stop, N) end)
               || N <- [1, 2]],
    [receive {P, up} -> ok end || P <- Readers],
    Pings = monitored([], fun() -> pings(Readers, Stop) end),
    timer:sleep(Time),
    atomics:put(Stop, 1, 1),
    Bad = [R || P <- [Pings | Readers ++ Writers], R <- [ended(P)], R =/= done],
    ets:delete(T),
    case Bad of [] -> ok; _ -> hd(Bad) end.

monitored(Options, F) -> {P, _} = spawn_opt(F, [monitor | Options]), P.
ended(P) -> receive {'DOWN', _, process, P, R} -> R end.

%% Messages wait in the queue during the collections.
pings(Readers, Stop) ->
    case atomics:get(Stop, 1) of
        1 -> exit(done);
        0 -> [P ! {ping, row(3, 11)} || P <- Readers], timer:sleep(1), pings(Readers, Stop)
    end.

writer(T, Stop, V) ->
    K = rand:uniform(keys()),
    case rand:uniform(10) of
        1 -> ets:delete(T, key(K));
        2 -> ets:delete(T, key(K)), ets:insert(T, [row(K, V + I * 2) || I <- lists:seq(1, 18)]);
        3 -> try ets:update_element(T, key(K), {3, 0}) catch error:badarg -> bag end,
             ets:delete(T, key(K));
        _ -> ets:info(T, type) =:= set orelse ets:delete(T, key(K)), ets:insert(T, row(K, V))
    end,
    case atomics:get(Stop, 1) of 1 -> exit(done); 0 -> writer(T, Stop, V + 2) end.

%% `Kept` stays on the heap over many collections.
reader(T, Stop, N, Kept) ->
    K = rand:uniform(keys()),
    Rows = look(N rem 5, T, key(K)),
    case [R || R <- Rows, element(2, R) =/= K orelse not whole(K, R)] of
        [] -> ok;
        Bad -> exit({bad, K, Bad})
    end,
    [exit({kept, R}) || R <- Kept, not whole(element(2, R), R)],
    Next = if N rem 7 =:= 0 -> lists:sublist(Rows, 1) ++ lists:sublist(Kept, 5); true -> Kept end,
    N rem 50 =:= 0 andalso receive {ping, P} -> true = P =:= row(3, 11) after 0 -> ok end,
    case atomics:get(Stop, 1) of 1 -> exit(done); 0 -> reader(T, Stop, N + 1, Next) end.

%% A writer of this module sets the version of a row to 0 for a moment.
whole(K, R) ->
    case element(3, R) of
        0 -> element(1, R) =:= key(K);
        V -> row(K, V) =:= R
    end.

%% ---- the table goes away during the collection ----------------------------------------------

%% The live heap makes the collection long, so that the other process gets its turn in it.
%% An error names the table and the key, and tells why.
deleted(Kind) ->
    away(fun new/1, fun(T) -> ets:delete(T) end, id, Kind).

renamed(Kind) ->
    away(fun new/1, fun(T) -> ets:rename(T, other), ets:delete(other) end, id, Kind).

%% The owner takes the right to read the table from the others.
closed(Kind) ->
    away(fun new/1, fun(T) -> ets:setopts(T, {protection, private}) end, access, Kind).

%% The owner dies and the heir gets the table, which can be read all the time until that deletes it.
inherited(Kind) ->
    Self = self(),
    away(fun(K) ->
             spawn(fun() -> Self ! {table, new([{heir, Self, self()} | K])}, receive die -> ok end end),
             receive {table, T} -> T end
         end,
         fun(T) ->
             ets:info(T, owner) ! die,
             receive {'ETS-TRANSFER', T, _, _} -> busy(3000), ets:delete(T) end
         end, id, Kind).

new(Kind) ->
    T = ets:new(first, [public | Kind]),
    ets:insert(T, [row(K, 40) || K <- lists:seq(1, keys())]),
    T.

away(New, Remove, Cause, Kind) ->
    setup(),
    Live = [{I, I} || I <- lists:seq(1, 4000)],
    Self = self(),
    Reader = monitored([{fullsweep_after, 0}], fun() -> away_reader(Live, Cause, Self) end),
    lists:foreach(fun(N) ->
        T = New(Kind),
        Reader ! {table, T},
        receive {Reader, reading} -> ok end,
        erlang:yield(),
        busy(N * 40),
        Remove(T),
        receive {Reader, gone} -> ok; {'DOWN', _, _, Reader, Why} -> exit(Why) end,
        Cause =:= id orelse ets:delete(T)
    end, lists:seq(1, 150)),
    Reader ! stop,
    ended(Reader).

busy(0) -> ok;
busy(N) -> busy(N - 1).

away_reader(Live, Cause, Parent) ->
    receive
        stop -> 4000 = length(Live), exit(done);
        {table, T} -> Parent ! {self(), reading}, until_gone(T, Cause, 1), Parent ! {self(), gone},
                      away_reader(Live, Cause, Parent)
    end.

until_gone(T, Cause, N) ->
    K = N rem keys() + 1,
    try ets:lookup(T, key(K)) of
        [R] -> true = whole(K, R), until_gone(T, Cause, N + 1)
    catch
        error:badarg:Stack ->
            [{ets, lookup, Args, Info} | _] = Stack,
            true = Args =:= [T, key(K)],
            #{cause := Cause} = proplists:get_value(error_info, Info),
            true = Cause =:= access orelse ets:info(T, owner) =:= undefined
    end.

%% ---- limits of the heap -------------------------------------------------------------------

%% A process that keeps what it reads is killed at its limit, also in the collection before the
%% copy; one that keeps nothing goes on. The lookup that is killed does not return, and it is the
%% same one as in OTP.
limits() ->
    setup(),
    T = ets:new(t, [public]),
    [ets:insert(T, row(K, 40)) || K <- lists:seq(1, keys())],
    Limit = fun(Size) -> #{size => Size, kill => true, error_logger => false,
                           include_shared_binaries => Size =:= 50000} end,
    [begin
         Count = atomics:new(1, []),
         P = monitored([{max_heap_size, Limit(Size)} | O],
                       fun() -> exit({done, keep(T, Keep, 3000, [], Count)}) end),
         {ended(P), atomics:get(Count, 1)}
     end || Size <- [20000, 50000, 100000], Keep <- [true, false], O <- [[], [{fullsweep_after, 0}]]]
        ++ [in_heap([{fullsweep_after, 0}], fun() -> logged(T, 3000, 0) end)].

keep(_, _, 0, _, _) -> ok;
keep(T, Keep, N, Acc, Count) ->
    Rows = ets:lookup(T, key(N rem keys() + 1)),
    atomics:add(Count, 1, 1),
    keep(T, Keep, N - 1, case Keep of true -> [Rows | Acc]; false -> Acc end, Count).

%% The limit without `kill` changes nothing for the lookup.
logged(T, N, Sum) ->
    process_flag(max_heap_size, #{size => 300, kill => false, error_logger => false}),
    logged_loop(T, N, Sum).
logged_loop(_, 0, Sum) -> Sum;
logged_loop(T, N, Sum) ->
    K = N rem keys() + 1,
    [R] = ets:lookup(T, key(K)),
    true = whole(K, R),
    logged_loop(T, N - 1, Sum + tuple_size(R)).

%% A deep stack below the lookup, which the collection moves.
deep(Options) ->
    setup(),
    T = ets:new(t, Options),
    [ets:insert(T, row(K, V)) || K <- lists:seq(1, keys()), V <- [7, 40]],
    in_heap([], fun() -> erlang:phash2(deep(T, 3000), 1 bsl 32) end).
deep(_, 0) -> [];
deep(T, N) ->
    K = N rem keys() + 1,
    {ok, Vs} = check(K, ets:lookup(T, key(K)), []),
    [{K, Vs} | deep(T, N - 1)].

%% Heaps that are collected on a dirty scheduler.
dirty(Options) ->
    setup(),
    T = ets:new(t, Options),
    [ets:insert(T, row(K, 40)) || K <- lists:seq(1, keys())],
    in_heap([], fun() ->
        Live = [{I, I} || I <- lists:seq(1, 60000)],
        Sum = logged_loop(T, 30000, 0),
        {length(Live), Sum, large_rows(1000)}
    end).

%% Here it is the lookup that finds no room and has to wait for the dirty scheduler.
large_rows(N) ->
    T = ets:new(t, [bag]),
    Rows = [{1, I, lists:seq(1, 3000)} || I <- [1, 2, 3]],
    ets:insert(T, Rows),
    lists:usort([ets:lookup(T, 1) =:= Rows || _ <- lists:seq(1, N)]).

in_heap(Options, F) ->
    P = monitored(Options, fun() -> exit({done, F()}) end),
    ended(P).

%% ---- what the collections look like ---------------------------------------------------------

%% What a loop of reads costs: its reductions, and the sizes and the number of collections of its
%% heap at the end, all exact. No collection here is so large that it goes to a dirty scheduler.
reductions() ->
    [begin
        T = ets:new(t, [public, Type]),
        ets:insert(T, [{1, N, lists:seq(1, Cells)} || N <- [1, 2, 3]]),
        {done, Cost} = in_heap([], fun() ->
            Live = lists:seq(1, Keep),
            spin(T, 1000),
            {_, Before} = process_info(self(), reductions),
            spin(T, 5000),
            [{_, After}, Heap] = process_info(self(), [reductions, garbage_collection_info]),
            {After - Before, Heap, length(Live)}
        end),
        ets:delete(T),
        {Type, Cells, Keep, Cost}
     end || Type <- [set, bag, ordered_set], Cells <- [1, 10, 20, 30, 100, 300, 1000, 3000],
            Keep <- [0, 3000], {Type, Cells} =/= {bag, 3000}].

%% The same for a random program: rows of all lengths and with binaries of up to 80,000 bytes, some
%% of them kept, and other garbage between the reads. The keys are built for each lookup and are
%% garbage after it. The heap stays too small for a dirty scheduler, whose timing would change the
%% costs.
mixed(Kind, Seed) ->
    T = ets:new(t, [public, named_table | Kind]),
    rand:seed(exsss, {Seed, 5, 6}),
    [ets:insert(T, {key(K), N, binary:copy(<<K>>, len(rand:uniform(6)) * 40),
                    list_to_tuple(lists:seq(1, len(rand:uniform(6))))})
     || K <- lists:seq(1, 30), N <- lists:seq(1, rand:uniform(3))],
    Options = lists:nth(Seed rem 4 + 1, [[], [{fullsweep_after, 0}], [{min_heap_size, 2000}],
                                         [{message_queue_data, off_heap}, {fullsweep_after, 5}]]),
    {done, Costs} = in_heap(Options, fun() ->
        rand:seed(exsss, {Seed, 7, 8}),
        mixed(T, 200, [], [])
    end),
    ets:delete(T),
    Costs.

len(1) -> 0;
len(2) -> rand:uniform(20);
len(3) -> rand:uniform(100);
len(4) -> rand:uniform(300);
len(5) -> rand:uniform(1000);
len(6) -> rand:uniform(2000).

mixed(_, 0, _, Costs) -> Costs;
mixed(T, N, Kept, Costs) ->
    {_, Before} = process_info(self(), reductions),
    Next = mixed_steps(T, 20, Kept),
    [{_, After}, Heap] = process_info(self(), [reductions, garbage_collection_info]),
    mixed(T, N - 1, Next, [erlang:phash2({After - Before, Heap}, 1 bsl 27) | Costs]).

mixed_steps(_, 0, Kept) -> Kept;
mixed_steps(T, N, Kept) ->
    Next = case rand:uniform(10) of
        1 -> lists:sublist(Kept, rand:uniform(3));
        2 -> _ = lists:seq(1, rand:uniform(500)), Kept;
        3 -> lists:sublist([look(N rem 5, T, key(rand:uniform(30))) | Kept], 3);
        _ -> _ = look(N rem 5, T, key(rand:uniform(33))), Kept
    end,
    mixed_steps(T, N - 1, Next).

%% Every collection of such a loop. Its events tell about a heap without the row that is copied after
%% it; in OTP the row is in a fragment before the collection and on the heap after it. Those are the
%% fields that `tracer/1` leaves out. The loop takes less than one time slice: a process that is
%% scheduled in again may collect, and with a tracer the slices of `erl` do not always end at the
%% same place.
collections(Cells, Bytes) ->
    T = ets:new(t, [public, named_table]),
    ets:insert(T, {1, lists:seq(1, Cells), binary:copy(<<1>>, Bytes)}),
    {done, Events} = in_heap([], fun() ->
        S = self(),
        Tracer = spawn_link(ets_collect_first, tracer, []),
        erlang:trace(S, true, [garbage_collection, {tracer, Tracer}]),
        erlang:yield(),
        spin(T, 40000 div (Cells + 40)),
        erlang:trace(S, false, [garbage_collection]),
        Ref = erlang:trace_delivered(S),
        receive {trace_delivered, S, Ref} -> ok end,
        Tracer ! {events, S},
        receive {events, X} -> X end
    end),
    ets:delete(T),
    {length(Events), lists:sublist(Events, 20), erlang:phash2(Events, 1 bsl 32)}.

%% The words that call_memory counts for the function that reads. The first collection also moves the
%% messages that wait to the heap, and they count as well, once.
memory(Cells) ->
    T = ets:new(t, [public]),
    ets:insert(T, {1, lists:seq(1, Cells)}),
    [memory(T, Messages, 1000) || Messages <- [0, 200]].

memory(T, Messages, N) ->
    MFA = {ets_collect_first, spin, 2},
    1 = erlang:trace_pattern(MFA, true, [local, call_memory]),
    P = monitored([], fun() ->
        receive go -> ok end,
        erlang:trace(self(), true, [call]),
        spin(T, N),
        erlang:trace(self(), false, [call]),
        exit(done)
    end),
    [P ! {I, lists:seq(1, 50)} || I <- lists:seq(1, Messages)],
    P ! go,
    done = ended(P),
    {call_memory, [{_, Calls, Words}]} = erlang:trace_info(MFA, call_memory),
    1 = erlang:trace_pattern(MFA, false, [local, call_memory]),
    {Calls, Words}.

spin(_, 0) -> ok;
spin(T, N) -> [_ | _] = ets:lookup(T, 1), spin(T, N - 1).

tracer() -> tracer([]).
tracer(Events) ->
    receive
        {trace, _, Tag, Info} ->
            Hidden = case Tag of
                gc_minor_start -> [mbuf_size];
                gc_major_start -> [mbuf_size];
                gc_minor_end -> [mbuf_size, heap_size, recent_size];
                gc_major_end -> [mbuf_size, heap_size, recent_size]
            end,
            tracer([{Tag, [E || {K, _} = E <- Info, not lists:member(K, Hidden)]} | Events]);
        {events, P} -> P ! {events, lists:reverse(Events)}
    end.

%% The lookup with a call trace on it: every call and its return, in order.
traced() ->
    setup(),
    T = ets:new(t, [public]),
    [ets:insert(T, row(K, 40)) || K <- lists:seq(1, keys())],
    Self = self(),
    P = monitored([], fun() ->
        receive go -> ok end,
        logged_loop(T, 500, 0),
        try ets:lookup(none, key(2)) catch error:badarg -> exit(done) end
    end),
    erlang:trace(P, true, [call, return_to, {tracer, Self}]),
    erlang:trace_pattern({ets, lookup, 2}, [{'_', [], [{exception_trace}]}], []),
    P ! go,
    done = ended(P),
    erlang:trace_pattern({ets, lookup, 2}, false, []),
    Ref = erlang:trace_delivered(all),
    receive {trace_delivered, all, Ref} -> ok end,
    Events = traced(P, T, []),
    {length(Events), erlang:phash2(Events)}.

traced(P, T, Acc) ->
    receive
        {trace, P, call, {ets, lookup, [T, K]}} -> traced(P, T, [{call, K} | Acc]);
        {trace, P, return_from, MFA, [R]} ->
            traced(P, T, [{MFA, whole(element(2, R), R), element(1, R)} | Acc]);
        {trace, P, Tag, A} -> traced(P, T, [{Tag, A} | Acc]);
        {trace, P, Tag, A, B} -> traced(P, T, [{Tag, A, B} | Acc])
    after 0 -> lists:reverse(Acc)
    end.
