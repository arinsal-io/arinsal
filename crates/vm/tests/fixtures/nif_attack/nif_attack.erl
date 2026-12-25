-module(nif_attack).
-export([load/0, edges/2, red_zone/2, getters/0, resources/0, chains/0, tracer/0, on_load/0, storm/2, limits/0, upgrades/0]).
-export([fill/3, dfill/3, get/1, ends/0, res/2, reschedule/3, count/0, echo/1, enabled/3, trace/5]).
-nifs([fill/3, dfill/3, get/1, ends/0, res/2, reschedule/3, count/0, echo/1, enabled/3, trace/5]).
-compile([nowarn_deprecated_catch, {no_auto_import,[get/1]}]).
-on_load(on_load/0).

%% NIFs are called from on_load as well.
on_load() ->
    ok = erlang:load_nif(filename:join(filename:dirname(code:which(?MODULE)), "nif_attack"), 0),
    receive {loaded, 2000} -> ok end,
    [_ | _] = ends(),
    {'EXIT', {badarg, _}} = catch fill(3000, 30, x),
    3000 = tuple_size(fill(3001, 0, x)),
    ok.
load() -> {module, _} = code:ensure_loaded(?MODULE), ok.

fill(_, _, _) -> erlang:nif_error(not_loaded).
dfill(_, _, _) -> erlang:nif_error(not_loaded).
get(_) -> erlang:nif_error(not_loaded).
ends() -> erlang:nif_error(not_loaded).
res(_, _) -> erlang:nif_error(not_loaded).
reschedule(_, _, _) -> erlang:nif_error(not_loaded).
count() -> erlang:nif_error(not_loaded).
echo(_) -> erlang:nif_error(not_loaded).
enabled(_, _, _) -> erlang:nif_error(not_loaded).
trace(_, _, _, _, _) -> erlang:nif_error(not_loaded).

alone(F, Opts) ->
    {P, R} = spawn_opt(fun() -> exit({ok, F()}) end, [monitor | Opts]),
    receive {'DOWN', R, _, P, Result} -> Result end.

%% Every operation that takes its words from the heap as in OTP, with ever fewer free words left:
%% whether the call collected, and what it left in heap fragments.
edges(From, To) ->
    [{Op, [edge(N, Op) || N <- lists:seq(From, To)]} || Op <- lists:seq(0, 32) -- [13, 14, 20, 21]].
edge(N, Op) ->
    Bin = list_to_binary(lists:duplicate(100, 7)),
    {ok, V} = alone(fun() ->
        R = try fill(N, Op, Bin) catch C:E -> {C, E} end,
        {garbage_collection_info, G} = process_info(self(), garbage_collection_info),
        {garbage_collection, L} = process_info(self(), garbage_collection),
        S = [proplists:get_value(K, G) || K <- [mbuf_size, heap_size, stack_size]],
        {proplists:get_value(minor_gcs, L), S, erlang:phash2(clean(R)), clean(echo(R)) =:= clean(R)}
    end, []),
    {N, V}.

%% A BIF that the code calls without a return address fills the heap up to the red zone; the return
%% address of the NIF called next lies in it.
red_zone(From, To) ->
    [{N, alone(fun() ->
        T = erlang:make_tuple(N, 0),
        R = fill(0, 9, x),
        {garbage_collection_info, G} = process_info(self(), garbage_collection_info),
        {tuple_size(T), byte_size(R), [proplists:get_value(K, G) || K <- [mbuf_size, heap_size, stack_size]]}
     end, [])} || N <- lists:seq(From, To)].

clean(T) when is_reference(T); is_pid(T); is_port(T); is_integer(T), T > 100000 -> x;
clean({A, B, C}) when is_integer(A), is_integer(B), is_integer(C) -> now;
clean([H | T]) -> [clean(H) | clean(T)];
clean(T) -> T.

getters() ->
    P = 1 bsl 31, Q = 1 bsl 59, W = 1 bsl 63,
    Is = lists:usort(lists:append([[X - 1, X, X + 1, -X - 1, -X, -X + 1] || X <- [0, P, 2 * P, Q, W, 2 * W, 1 bsl 100]])),
    [{X, get(X)} || X <- Is] ++ [{X, get(X)} || X <- [1.5, -0.0, a, <<"b">>, <<1:3>>, [], [a | b], {}, {1}, #{}]]
        ++ [get(fun erlang:self/0) =/= [], ends()].

resources() ->
    [alone(fun() ->
        B0 = count(),
        L = res(20, Hold),
        N = length(L),
        true = echo(L) =:= L,
        erlang:garbage_collect(),
        {N, count() - B0, lists:sort(flush(20))}
     end, []) || Hold <- [0, 1], _ <- [1, 2, 3]] ++
    [alone(fun() -> %% destructors that run in the collection a call ends with
        [begin _ = res(40, 1), 3000 = tuple_size(fill(3001, 0, x)) end || _ <- lists:seq(1, 200)],
        erlang:garbage_collect(), length(flush(8000))
     end, [])].
flush(0) -> [];
flush(N) -> receive M -> [M | flush(N - 1)] after 5000 -> [timeout] end.

chains() ->
    [alone(fun() -> R = try reschedule(L, N, []) catch C:E:S -> {C, E, hd(S)} end, {R, echo(R) =:= R, messages()} end, [])
     || L <- [[], [0], [1], [2], [0, 0], [0, 1, 0, 2, 0], [1, 2, 1, 0], [2, 2, 2], [0, x], [1, x], [1, 0, x], [2, 1, x]], N <- [0, 10, 100, 1000, 5000]].
messages() -> receive M -> [M | messages()] after 0 -> [] end.

%% Tracer callbacks run inside the NIF that sends.
tracer() ->
    Self = self(),
    {P, R} = spawn_monitor(fun() -> receive go -> ok end, V = reschedule([0, 1, 0], 500, []), exit({V, messages()}) end),
    erlang:trace_pattern({?MODULE, reschedule, 3}, [{'_', [], [{return_trace}]}], [local]),
    1 = erlang:trace(P, true, [call, send, procs, {tracer, ?MODULE, Self}]),
    P ! go,
    Result = receive {'DOWN', R, _, _, X} -> X end,
    Ref = erlang:trace_delivered(P),
    receive {trace_delivered, _, Ref} -> ok end,
    {Result, [V || V <- messages(), element(2, V) =/= gc_minor_start, element(2, V) =/= gc_minor_end,
                   element(2, V) =/= gc_major_start, element(2, V) =/= gc_major_end]}.

%% Processes that call NIFs while others suspend, collect, trace and kill them.
storm(Procs, Rounds) ->
    Work = fun W(I) ->
        _ = (catch fill(I rem 700, I rem 33, <<0:800>>)),
        _ = (catch dfill(I rem 700, (I * 7) rem 33, <<0:800>>)),
        _ = (catch reschedule([I rem 3, (I bsr 2) rem 3, x], I rem 600, [])),
        _ = res(I rem 9, I rem 2), _ = messages(), W(I + 1) end,
    Opts = [[], [{fullsweep_after, 0}], [{message_queue_data, off_heap}], [{max_heap_size, #{size => 9000, kill => true, error_logger => false}}]],
    Pids = [spawn_opt(fun() -> Work(I) end, lists:nth(I rem 4 + 1, Opts)) || I <- lists:seq(1, Procs)],
    [begin
         case (I + J) rem 5 of
             0 -> catch erlang:suspend_process(P), erlang:garbage_collect(P, [{async, I}]), catch erlang:resume_process(P);
             1 -> erlang:garbage_collect(P, [{async, I}]);
             2 -> process_info(P, [current_function, memory, binary, current_stacktrace]);
             3 -> catch erlang:trace(P, J band 1 =:= 0, [send, 'receive', procs, {tracer, ?MODULE, self()}]);
             4 -> P ! lists:seq(1, J band 255)
         end, messages()
     end || J <- lists:seq(1, Rounds), {I, P} <- lists:enumerate(Pids)],
    Refs = [monitor(process, P) || P <- Pids],
    [exit(P, kill) || P <- Pids],
    [receive {'DOWN', R, _, _, _} -> ok end || R <- Refs],
    done.

%% max_heap_size reached by the memory of a NIF.
limits() ->
    [element(1, spawn_opt_result(fun() -> L = [begin R = F(500, Op, <<0:800>>), R end || _ <- lists:seq(1, 200)], length(echo(L)) end))
     || Op <- [0, 9, 10], F <- [fun fill/3, fun dfill/3]].
spawn_opt_result(F) ->
    {P, R} = spawn_opt(fun() -> exit({ok, F()}) end, [monitor, {max_heap_size, #{size => 20000, kill => true, error_logger => false}}]),
    receive {'DOWN', R, _, P, X} -> {X} end.

%% New versions of the library's module are loaded and purged while its NIFs are scheduled.
upgrades() ->
    {ok, Bin} = file:read_file(code:which(?MODULE)),
    Self = self(),
    Ps = [spawn_link(fun() -> Self ! {self(), length(reschedule(lists:duplicate(40, 1), 50 + I, []))} end) || I <- lists:seq(1, 8)],
    code:purge(?MODULE),
    {module, _} = code:load_binary(?MODULE, code:which(?MODULE), Bin),
    R = [receive {P, N} -> N end || P <- Ps],
    {R, length(ends())}.
