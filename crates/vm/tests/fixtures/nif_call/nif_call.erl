-module(nif_call).
-export([load/0, programs/2, one/1, pressure/0, fragments/0, unaligned/0, echoes/0, yields/0, reraised/0, collections/0, origins/0]).
-export([run/3, dirty/3, e0/0, e1/1, e9/9]).
-nifs([run/3, dirty/3, e0/0, e1/1, e9/9]).

load() ->
    erlang:load_nif(filename:join(filename:dirname(code:which(?MODULE)), "nif_call"), 0).

run(_, _, _) -> erlang:nif_error(not_loaded).
dirty(_, _, _) -> erlang:nif_error(not_loaded).
e0() -> erlang:nif_error(not_loaded).
e1(_) -> erlang:nif_error(not_loaded).
e9(_, _, _, _, _, _, _, _, _) -> erlang:nif_error(not_loaded).

%% The results of the random programs First..Last, each in a process of its own.
programs(First, Last) ->
    [{N, one(N)} || N <- lists:seq(First, Last)].

one(N) ->
    Tracer = self(),
    {Pid, Ref} = spawn_opt(fun() -> exit({done, body(N)}) end,
                           [monitor, {min_heap_size, 34 + 200 * (N rem 7)}]),
    Traced = N rem 3 =:= 0,
    _ = Traced andalso trace(Pid, Tracer),
    Pid ! go,
    receive {'DOWN', Ref, process, Pid, Reason} -> {Reason, traced(Pid, Traced)} end.

trace(Pid, Tracer) ->
    erlang:trace_pattern({?MODULE, run, 3}, [{'_', [], [{return_trace}, {exception_trace}]}], [local]),
    erlang:trace(Pid, true, [call, send, {tracer, Tracer}]).

traced(_, false) -> [];
traced(Pid, true) ->
    Ref = erlang:trace_delivered(Pid),
    receive {trace_delivered, Pid, Ref} -> ok end,
    erlang:trace_pattern({?MODULE, run, 3}, false, [local]),
    collect(Pid).

collect(Pid) ->
    receive
        T when element(1, T) =:= trace, element(2, T) =:= Pid -> [clean(list_to_tuple(tl(tl(tuple_to_list(T))))) | collect(Pid)]
    after 0 -> []
    end.

body(N) ->
    receive go -> ok end,
    S0 = rand:seed_s(exsss, {N, 17, 4}),
    {Calls, S1} = rand:uniform_s(6, S0),
    calls(Calls, S1, [], keep(N)).

%% Live data on the heap and the stack: a collection that loses a root changes it.
keep(N) -> {lists:seq(1, 20 + N rem 50), <<N:64>>, #{N => [N]}, binary:copy(<<N>>, 100)}.

calls(0, _, Acc, Keep) ->
    {erlang:phash2(Keep), lists:reverse(Acc), clean(messages())};
calls(C, S0, Acc, Keep) ->
    {Ops, S1} = ops(S0),
    {Arg, S2} = arg(S1),
    {F, S3} = rand:uniform_s(8, S2),
    R = try
            case F of
                1 -> dirty(Ops, Arg, [C]);
                2 -> apply(?MODULE, run, [Ops, Arg, [C]]);
                3 -> (fun ?MODULE:run/3)(Ops, Arg, [C]);
                _ -> run(Ops, Arg, [C])
            end
        of V -> {ok, clean(V)}
        catch Class:Reason:Stack -> {Class, clean(Reason), clean(hd(Stack))}
        end,
    calls(C - 1, S3, [R | Acc], Keep).

messages() -> receive M -> [M | messages()] after 0 -> [] end.

ops(S0) ->
    {Len, S1} = rand:uniform_s(9, S0),
    ops(Len, S1, []).
ops(0, S, Acc) -> {Acc, S};
ops(N, S0, Acc) ->
    {P, S1} = rand:uniform_s(48, S0),
    ops(N - 1, S1, [P - 1 | Acc]).

arg(S0) ->
    {N, S1} = rand:uniform_s(18, S0),
    Bin = binary:copy(<<"0123456789abcdef">>, 20),
    {element(N, {7, -1, 1 bsl 31, -(1 bsl 31), 1 bsl 59, -(1 bsl 59) - 1, 1 bsl 63, (1 bsl 64) - 1, 1 bsl 64, 2.5,
                 atom, <<"small">>, Bin, sub(Bin, 3, 160), sub(<<"abcdefghijk">>, 4, 64), [1, 2, [3], Bin],
                 {tuple, "x", Bin}, #{a => 1}}), S1}.

sub(Bin, Skip, Size) -> <<_:Skip, Sub:Size/bits, _/bits>> = Bin, Sub.

%% References and resources differ from node to node.
clean(T) when is_reference(T) -> ref;
clean(T) when is_pid(T) -> pid;
clean([H | T]) -> [clean(H) | clean(T)];
clean(T) when is_tuple(T), tuple_size(T) > 100 -> {size, tuple_size(T), clean(element(1, T))};
clean(T) when is_tuple(T) -> list_to_tuple(clean(tuple_to_list(T)));
clean(T) when is_map(T) -> maps:from_list(clean(maps:to_list(T)));
clean(T) when is_binary(T), byte_size(T) > 64 -> {bin, byte_size(T), erlang:phash2(T)};
clean(T) -> T.

%% The heap stays bounded: fragments and off-heap binaries of NIFs ask for collections.
pressure() ->
    alone(fun() ->
        [run([Op], <<"x">>, []) || Op <- [15, 13, 17], _ <- lists:seq(1, 3000)],
        {memory, M} = process_info(self(), memory),
        {binary, B} = process_info(self(), binary),
        {M < 3000000, length(B) < 600}
    end).

%% When the call itself collects: for the off-heap binaries it made, and for the fragments of the
%% messages received before it.
collections() ->
    [alone(fun() -> [{run([15], <<"x">>, []) =:= [], minor_gcs()} || _ <- lists:seq(1, 25)] end,
           [{min_heap_size, 50000}]),
     alone(fun() ->
         process_flag(message_queue_data, off_heap),
         Self = self(),
         [begin
              Before = minor_gcs(),
              spawn(fun() -> Self ! lists:seq(1, Len) end),
              ok = receive [_ | _] -> e1(ok) end,
              {Len, minor_gcs() - Before}
          end || Len <- [1, 20, 100, 300, 1000, 5000, 20, 1]]
     end, [])].

minor_gcs() ->
    {garbage_collection, L} = process_info(self(), garbage_collection),
    proplists:get_value(minor_gcs, L).

%% Memory is noted for the module of a NIF only while the NIF runs.
origins() ->
    alone(fun() ->
        FromNif = [run([15], X, []) || X <- [1, 2, 3]],
        FromErlang = [binary:copy(<<X>>, 90000) || X <- lists:seq(1, 20)],
        {ok, {_, _, #{?MODULE := Blocks}}} = instrument:allocations(),
        {length(FromNif), length(FromErlang), Blocks}
    end).

%% Calls while the process has heap fragments that no collection has taken yet.
fragments() ->
    alone(fun() ->
        Self = self(),
        [Self ! {I, lists:seq(1, I)} || I <- lists:seq(1, 50)],
        lists:sum([begin receive {I, L} -> length(e1(L)) + length(run([0], I, L)) end end || I <- lists:seq(1, 50)])
    end).

%% The temporary objects of a call are freed at its end: 4 GB in all.
unaligned() ->
    alone(fun() ->
        Bin = sub(binary:copy(<<"0123456789abcdef">>, 16#10000), 3, 16#10000 * 120),
        First = run([10, 10], Bin, []),
        Before = erlang:memory(system),
        [First = run([10, 10], Bin, []) || _ <- lists:seq(1, 2000)],
        {First, erlang:memory(system) - Before < 50000000}
    end).

echoes() -> {e0(), e1(x), e9(1, 2, 3, 4, 5, 6, 7, 8, [nine]), failed(foo), failed([bar])}.
failed(Ops) -> try run(Ops, 1, []) catch C:R:Stack -> {C, R, hd(Stack)} end.

%% A process that only calls a NIF gives up the scheduler: the other one gets its turn.
yields() ->
    {P, R} = spawn_monitor(fun() -> spin(0) end),
    receive after 50 -> ok end,
    exit(P, kill),
    receive {'DOWN', R, _, _, Why} -> Why end.
spin(N) -> e1(N), spin(N + 1).

alone(F) -> alone(F, []).
alone(F, Opts) ->
    {P, R} = spawn_opt(fun() -> exit({ok, F()}) end, [monitor | Opts]),
    receive {'DOWN', R, _, P, Result} -> Result end.

%% A dirty NIF that raises and still schedules a dirty NIF: the exception is scheduled over it.
reraised() ->
    [try dirty(Ops, 1, []) catch C:R:Stack -> {C, R, hd(Stack)} end || Ops <- [[46, 43], [46, 44], [46, 42], [46, 43, 42]], _ <- [1, 2, 3]].
