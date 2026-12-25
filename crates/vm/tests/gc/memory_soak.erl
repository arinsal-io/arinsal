%% Every kind of memory a program uses, taken and given back at random on all schedulers.
%%
%% Whatever a process keeps it also knows how to build again, so each piece is compared with a
%% fresh one before it is dropped: a block with two users or one taken back too early shows as a
%% wrong value, if not as a crash. A process of its own reads the statistics all the time. The
%% rules hold for any legal order of events, and `erl` must pass the same program.
%%
%%   short(Seed)              a few seconds
%%   main([Minutes, Seed])    by hand, with any +M flags, for example
%%       erl +S 4 +Mea r9 +MHacul 99 -noshell -run memory_soak main 20 1
%%     It prints how often each operation ran and the resident memory of the aged node.
-module(memory_soak).
-export([short/1, main/1]).

ops() ->
    [heap, deep_heap, big_heap, binary, append, sub_binary, pass, ets_insert,
     ets_delete, crowd, socket, atoms, timers, read_file, terms, collect_heap, list_ids].

short(Seed) ->
    Counts = counters:new(length(ops()) + 2, [write_concurrency]),
    warm_up(Counts),
    Result = round(Seed, 1500, Counts),
    [Name || {Name, 0} <- counts(Counts)] ++ [Result].

main([Minutes, Seed]) ->
    End = erlang:monotonic_time(millisecond) + list_to_integer(Minutes) * 60000,
    Counts = counters:new(length(ops()) + 2, [write_concurrency]),
    warm_up(Counts),
    rounds(list_to_integer(Seed), End, Counts).

%% Loads the modules and fills the tables that stay.
warm_up(Counts) ->
    case round(0, 1000, Counts) of
        ok -> ok;
        {left_behind, _, _} -> ok
    end.

rounds(Seed, End, Counts) ->
    Result = round(Seed, 20000, Counts),
    io:format("seed ~p ~0p resident ~p kB ~0p~n",
              [Seed, Result, resident(), erlang:memory()]),
    case erlang:monotonic_time(millisecond) < End of
        true when Result =:= ok -> rounds(Seed + 1, End, Counts);
        _ ->
            io:format("~0p~n", [counts(Counts)]),
            timer:sleep(5000),
            io:format("at rest: resident ~p kB ~0p~n", [resident(), erlang:memory()]),
            halt(case Result of ok -> 0; _ -> 1 end)
    end.

counts(Counts) ->
    [{Name, counters:get(Counts, I)} || {I, Name} <- lists:enumerate(ops() ++ [memory, instrument])].

resident() ->
    case file:read_file("/proc/self/status") of
        {ok, Status} ->
            {match, [Size]} = re:run(Status, "VmRSS:\\s+(\\d+)", [{capture, [1], binary}]),
            binary_to_integer(Size);
        _ -> unknown
    end.

round(Seed, Time, Counts) ->
    settle(),
    Before = at_rest(),
    Table = ets:new(shared, [public, {write_concurrency, true}]),
    Stop = atomics:new(1, []),
    Workers = 3 * erlang:system_info(schedulers),
    Names = list_to_tuple(lists:seq(1, Workers)),
    Self = self(),
    Pids = [start(fun() ->
                          receive {peers, Peers} -> ok end,
                          rand:seed(exsss, {Seed, N, 7}),
                          work(#{table => Table, peers => Peers, counts => Counts, stop => Stop},
                               Stop, [])
                  end) || N <- tuple_to_list(Names)],
    Peers = list_to_tuple([P || {P, _} <- Pids]),
    [P ! {peers, Peers} || {P, _} <- Pids],
    Reader = start(fun() -> statistics(Stop, Counts) end),
    erlang:send_after(Time, Self, stop),
    Result = collect([Reader | Pids], Stop, ok),
    %% What was on its way to a worker that had left died with it.
    Bad = [K || {K, V} <- ets:tab2list(Table), V =/= value(K)],
    ets:delete(Table),
    settle(),
    case {Result, Bad} of
        {ok, []} -> back(Before, 20);
        _ -> {Result, Bad}
    end.

start(Fun) ->
    spawn_opt(Fun, [monitor, {max_heap_size, #{size => 60000000, kill => true}},
                    {message_queue_data, element(rand:uniform(2), {on_heap, off_heap})}]).

collect([], _, Result) -> Result;
collect(Left, Stop, Result) ->
    receive
        stop -> atomics:put(Stop, 1, 1), collect(Left, Stop, Result);
        {'DOWN', Ref, process, Pid, normal} -> collect(Left -- [{Pid, Ref}], Stop, Result);
        {'DOWN', Ref, process, Pid, Reason} ->
            atomics:put(Stop, 1, 1),
            collect(Left -- [{Pid, Ref}], Stop, {Reason, Result})
    end.

settle() ->
    [erlang:garbage_collect(P) || P <- processes()],
    ok.

%% ---- statistics ---------------------------------------------------------------------------

at_rest() ->
    {erlang:system_info(process_count), erlang:system_info(port_count),
     [erlang:memory(K) || K <- [processes_used, binary, ets]]}.

%% Everything a round took is counted as given back. Memory goes back a moment later.
back(Before, 0) -> {left_behind, Before, at_rest()};
back({Processes, Ports, Sizes} = Before, Times) ->
    settle(),
    {P, O, Now} = at_rest(),
    Grown = [N - S || {N, S} <- lists:zip(Now, Sizes), N - S > 300000],
    case P =< Processes andalso O =< Ports andalso Grown =:= [] of
        true -> ok;
        false -> timer:sleep(200), back(Before, Times - 1)
    end.

statistics(Stop, Counts) ->
    counters:add(Counts, length(ops()) + 1, 1),
    M = maps:from_list(erlang:memory()),
    #{total := Total, processes := P, processes_used := PU, system := S, atom := A,
      atom_used := AU, binary := B, code := C, ets := E} = M,
    true = Total =:= P + S andalso PU =< P andalso AU =< A andalso A + B + C + E =< S
        andalso lists:min(maps:values(M)) > 0 andalso Total < 1 bsl 33 orelse exit({memory, M}),
    case rand:uniform(4) of
        1 ->
            counters:add(Counts, length(ops()) + 2, 1),
            {ok, {_, Unscanned, Origins}} = instrument:allocations(),
            true = Unscanned >= 0 andalso map_size(Origins) > 0,
            {ok, {_, Carriers}} = instrument:carriers(),
            %% The blocks of a carrier fit into it.
            [] = [Carrier || {_, _, Size, _, Blocks, _} = Carrier <- Carriers,
                             lists:sum([Bytes || {_, _, Bytes} <- Blocks]) > Size];
        _ -> ok
    end,
    case atomics:get(Stop, 1) of
        0 -> timer:sleep(5), statistics(Stop, Counts);
        1 -> ok
    end.

%% ---- workers ------------------------------------------------------------------------------

work(#{counts := Counts} = S, Stop, Kept) ->
    case atomics:get(Stop, 1) of
        1 -> [check(K) || K <- Kept], ok;
        0 ->
            I = rand:uniform(length(ops())),
            counters:add(Counts, I, 1),
            New = op(lists:nth(I, ops()), S) ++ received(),
            work(S, Stop, drop(New ++ Kept))
    end.

%% Keep up to 40 pieces, of any age.
drop(Kept) when length(Kept) =< 40 -> Kept;
drop(Kept) ->
    {Out, In} = lists:partition(fun(_) -> rand:uniform(3) =:= 1 end, Kept),
    [check(K) || K <- Out],
    drop(In).

received() ->
    receive {piece, Piece} -> [Piece | received()] after 0 -> [] end.

check({What, Key, Value}) ->
    case build(What, Key) of
        Value -> ok;
        Other -> exit({broken, What, Key, first_difference(Value, Other)})
    end.

first_difference(A, B) when is_binary(A), is_binary(B) ->
    {byte_size(A), byte_size(B), binary:longest_common_prefix([A, B])};
first_difference(_, _) -> term.

piece(What, Key) -> {What, Key, build(What, Key)}.

build(binary, {N, Size}) -> binary:part(binary:copy(<<N:64>>, Size div 8 + 1), 0, Size);
build(append, {N, Words}) -> append(N, Words, <<>>);
build(list, {N, Length}) -> lists:seq(N, N + Length);
build(term, N) -> value(N).

append(_, 0, Bin) -> Bin;
append(N, Words, Bin) -> append(N + 1, Words - 1, <<Bin/binary, N:64>>).

%% Heap terms of every kind, some with binaries outside of the heap.
value(N) ->
    {N, float(N), N bsl 70, #{N => [N], {N} => <<N:64>>, big => binary:copy(<<N>>, N rem 300)},
     integer_to_list(N), fun() -> N end =:= ok,
     maps:from_list([{K, N} || K <- lists:seq(1, N rem 50)])}.

size() ->
    case rand:uniform(20) of
        1 -> rand:uniform(1500000);
        N when N < 5 -> rand:uniform(70000);
        _ -> rand:uniform(3000)
    end.

number() -> rand:uniform(1 bsl 40).

op(heap, _) -> [piece(list, {number(), rand:uniform(500)})];
op(deep_heap, _) -> [piece(list, {number(), rand:uniform(20000)})];
%% A heap of this size is collected on a dirty scheduler.
op(big_heap, _) ->
    case rand:uniform(20) of
        1 -> check(piece(list, {number(), 1500000})), erlang:garbage_collect();
        _ -> ok
    end,
    [];
op(binary, _) -> [piece(binary, {number(), size()})];
op(append, _) -> [piece(append, {number(), rand:uniform(3000)})];
op(sub_binary, _) ->
    {_, {N, _}, Bin} = piece(binary, {number(), 100 + size()}),
    Part = rand:uniform(100),
    [{binary, {N, Part}, binary:part(Bin, 0, Part)}];
op(pass, #{peers := Peers}) ->
    Piece = piece(element(rand:uniform(2), {binary, append}), {number(), rand:uniform(3000)}),
    element(rand:uniform(tuple_size(Peers)), Peers) ! {piece, Piece},
    [];
op(ets_insert, #{table := Table}) ->
    [begin K = rand:uniform(3000), ets:insert(Table, {K, value(K)}) end
     || _ <- lists:seq(1, 30)],
    [];
op(ets_delete, #{table := Table}) ->
    [case ets:take(Table, K) of
         [] -> ok;
         [{K, Value}] -> check({term, K, Value})
     end || K <- [rand:uniform(3000) || _ <- lists:seq(1, 30)]],
    [];
op(crowd, _) ->
    %% Processes start and end all over the table, each with a heap of its own size.
    Children = [spawn_opt(fun() ->
                                  N = number(),
                                  Kept = [piece(list, {N, rand:uniform(900)}),
                                          piece(binary, {N, rand:uniform(900)})],
                                  erlang:yield(),
                                  [check(K) || K <- Kept]
                          end, [monitor, {min_heap_size, 1 bsl rand:uniform(14)}])
                || _ <- lists:seq(1, rand:uniform(100))],
    [receive {'DOWN', Ref, process, Pid, normal} -> ok;
             {'DOWN', Ref, process, Pid, Reason} -> exit(Reason) end || {Pid, Ref} <- Children],
    [];
op(socket, _) ->
    {ok, Socket} = gen_udp:open(0, [{inet_backend, inet}, {ip, {127,0,0,1}}, binary,
                                    {active, true}]),
    {ok, Port} = inet:port(Socket),
    {_, _, Bin} = Piece = piece(binary, {number(), rand:uniform(3000)}),
    ok = gen_udp:send(Socket, {127,0,0,1}, Port, Bin),
    Got = receive {udp, Socket, _, _, Data} -> [setelement(3, Piece, Data)]
          after 1000 -> [] end,
    gen_udp:close(Socket),
    receive {udp, Socket, _, _, _} -> ok after 0 -> ok end,
    Got;
op(atoms, _) ->
    [begin
         Name = "memory_soak_" ++ integer_to_list(rand:uniform(30000)),
         Name = atom_to_list(list_to_atom(Name))
     end || _ <- lists:seq(1, 20)],
    [];
op(timers, _) ->
    Piece = piece(binary, {number(), rand:uniform(200)}),
    Timers = [erlang:send_after(rand:uniform(20), self(), {piece, Piece})
              || _ <- lists:seq(1, 10)],
    [erlang:cancel_timer(T) || T <- Timers, rand:uniform(2) =:= 1],
    [];
op(read_file, _) ->
    %% A dirty scheduler makes the binary.
    File = code:where_is_file("lists.beam"),
    {ok, Bin} = file:read_file(File),
    {ok, {lists, _}} = beam_lib:md5(Bin),
    [];
op(terms, _) ->
    N = rand:uniform(100000),
    Value = binary_to_term(term_to_binary(value(N), [{compressed, N rem 10}])),
    [{term, N, Value}];
op(collect_heap, _) ->
    erlang:garbage_collect(self(), [{type, element(rand:uniform(2), {minor, major})}]),
    [];
op(list_ids, #{peers := Peers, stop := Stop}) ->
    %% Whoever lives all the time is there, and nobody twice, though others come and go.
    Processes = processes(),
    Missing = tuple_to_list(Peers) -- Processes,
    %% At the end the workers leave one after the other.
    true = Missing =:= [] orelse atomics:get(Stop, 1) =:= 1,
    true = length(lists:usort(Processes)) =:= length(Processes),
    Ports = erlang:ports(),
    true = length(lists:usort(Ports)) =:= length(Ports),
    [].
