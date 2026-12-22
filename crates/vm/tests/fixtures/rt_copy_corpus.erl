-module(rt_copy_corpus).
-export([cases/0, run/1, hib_wake/2, hib_tail/3, id/1, log/2]).

%% Differential corpus for the message size/copy/receive contract (copy.c size_object_x,
%% copy_struct_x; erl_message.c erts_send_message, erts_try_alloc_message_on_heap,
%% erts_save_message_in_proc; erl_gc.c message handling and max_heap_size). Every case runs
%% in fresh processes and returns {Asserted, Observed}:
%%  * Asserted must equal what erl 29.1.1 returns: received values (full content, checked in
%%    the receiver against an independently rebuilt term), errors, message order, flat and
%%    shared size where erts copies flat, identities inside one VM, refc binary counts and
%%    their release, resource destructor counts, max_heap_size kill/log decisions, sender
%%    reductions (msize / 64 capped at CONTEXT_REDS), accounting invariants.
%%  * Observed (heap_size, total_heap_size, memory, GC counts, fragment sizes) is recorded
%%    for both runtimes and printed, never asserted: shared message regions change it by design.

%% Case list --------------------------------------------------------------------------------

cases() ->
    [{graph, G, Mode, Path, Keep}
     || G <- graphs(), Mode <- [on_heap, off_heap], Path <- [queued, at_once],
        Keep <- keeps(G, Path)]
    ++ [{Special, Mode} || Special <- specials(), Mode <- [on_heap, off_heap]].

graphs() ->
    [imm_list_1mib, imm_list_small, improper_small, improper_big, shared_dag, deep_tree,
     deep_nesting, equal_distinct, flat_map, hamt, map_mixed_keys, map_shared_values,
     literal, literal_tail, literal_in_fresh, heap_bin, refc_bin, sub_bin_refc,
     sub_bin_heap, writable_bin, bin_in_list, fun_env, ids, bignum_float, tuple_big,
     mixed_large].

%% Keep variants matter after receipt only; the at_once path pins the plain receipt.
keeps(_, at_once) -> [all];
keeps(G, queued) ->
    case lists:member(G, [imm_list_1mib, improper_big, shared_dag, literal_tail, bin_in_list,
                          refc_bin, sub_bin_refc, writable_bin, mixed_large]) of
        true -> [all, head, tail, drop];
        false -> [all, drop]
    end.

specials() ->
    [repeated_child, self_send, selective, dies_queued, hibernate, hibernate_live_tail,
     trace_send_receive, messages_inspect, self_inspect_before_dequeue, gc_during_selective,
     interior_old_root, adopt_then_die, alias_discard, sender_death, rejected_enqueue,
     ets_copy, persistent_term_erase_replace, copy_shared, nif_env_resource, literal_purge,
     seq_trace_token, queue_mode_switch, link_exit_payload, send_reds_sweep, max_heap_kill].

run(Case) ->
    Parent = self(),
    {Pid, Mon} = spawn_monitor(fun() ->
                                   put(observed, []),
                                   A = run_case(Case),
                                   Parent ! {self(), result, {A, lists:reverse(get(observed))}}
                               end),
    receive
        {Pid, result, R} -> receive {'DOWN', Mon, _, _, _} -> ok end, R;
        {'DOWN', Mon, _, _, Reason} -> {crashed, Reason}
    after 60000 -> exit(Pid, kill), timeout
    end.

%% Record a measurement that is printed for both runtimes but not asserted.
observe(Key, Value) -> put(observed, [{Key, Value} | get(observed)]).

%% Graphs -----------------------------------------------------------------------------------

id(X) -> X.

graph(imm_list_1mib) -> lists:seq(1, 65536);
graph(imm_list_small) -> lists:seq(1, 40);
graph(improper_small) -> [1, 2.5, a | tail];
graph(improper_big) ->
    lists:foldl(fun(I, Acc) -> [I | Acc] end, {tail, id(1)}, lists:seq(1, 5000));
graph(shared_dag) ->
    L = lists:seq(1, 100),
    T = {L, L, [L | L]},
    lists:duplicate(40, T);
graph(deep_tree) -> tree(13);
graph(deep_nesting) -> lists:foldl(fun(I, Acc) -> [I, Acc] end, [], lists:seq(1, 20000));
graph(equal_distinct) -> {lists:seq(1, 500), lists:seq(1, 500)};
graph(flat_map) -> maps:from_list([{I, {v, I}} || I <- lists:seq(1, 32)]);
graph(hamt) -> maps:from_list([{I, [I]} || I <- lists:seq(1, 2000)]);
graph(map_mixed_keys) ->
    #{id(1) => a, id(1.0) => b, <<"k">> => c, {t, id(2)} => d, [l] => e, id("str") => f,
      -1 => g, (1 bsl 70) => h};
graph(map_shared_values) ->
    V = lists:seq(1, 50),
    maps:from_list([{I, V} || I <- lists:seq(1, 40)]);
graph(literal) -> lit();
graph(literal_tail) -> [id(1), id(2) | lit()];
graph(literal_in_fresh) -> {id(fresh), lit(), [lit(), lit()]};
graph(heap_bin) -> list_to_binary(lists:seq(1, 60));
graph(refc_bin) -> binary:copy(<<7>>, 4096);
graph(sub_bin_refc) ->
    B = binary:copy(<<1, 2, 3, 4>>, 1024),
    binary:part(B, 10, 100);
graph(sub_bin_heap) ->
    B = list_to_binary(lists:seq(1, 50)),
    <<_:3/binary, S:20/binary, _/binary>> = B,
    S;
graph(writable_bin) -> grow_bin(<<>>, 0);
graph(bin_in_list) ->
    B = binary:copy(<<9>>, 2000),
    [B, binary:part(B, 0, 70), B, {B}];
graph(fun_env) ->
    L = lists:seq(1, 50),
    fun(X) -> {X, L} end;
graph(ids) ->
    {self(), make_ref(), [self()], #{ref => make_ref()}, list_to_port("#Port<0.0>"),
     fun() -> self() end};
graph(bignum_float) -> [1 bsl 200, 3.14, -(1 bsl 100), 2.0e300, -0.0];
graph(tuple_big) -> list_to_tuple(lists:seq(1, 3000));
%% Above any size-based admission threshold: every term kind, shared subterms, literals,
%% refc and heap binaries, maps of both layouts, a fun, bignums and floats (~300k words
%% after the flat copy expands the shared subterms).
graph(mixed_large) ->
    Shared = {shared, lists:seq(1, 20)},
    B = binary:copy(<<5>>, 3000),
    [{I, Shared, float(I), I bsl 70, <<I:32>>, binary:part(B, I rem 100, 10),
      #{I => [I], k => Shared}, lit()}
     || I <- lists:seq(1, 1500)]
    ++ [maps:from_list([{K, {K}} || K <- lists:seq(1, 500)]), B, fun(X) -> {X, Shared} end,
        lists:seq(1, 20000)].

lit() -> [1, 2, 3, {a, b}, <<"literal binary">>, #{lit => map}, "string", {x, [y, z]}].

tree(0) -> leaf;
tree(N) -> {node, N, tree(N - 1), tree(N - 1)}.

grow_bin(B, 300) -> B;
grow_bin(B, I) -> grow_bin(<<B/binary, I:8>>, I + 1).

keep(all, T) -> T;
keep(drop, _) -> dropped;
keep(head, [H | _]) -> H;
keep(head, T) when is_tuple(T), tuple_size(T) > 0 -> element(1, T);
keep(head, T) -> T;
keep(tail, L) when is_list(L) -> last_cell(L);
keep(tail, T) -> T.

last_cell([_ | T]) when is_list(T), T =/= [] -> last_cell(T);
last_cell(L) -> L.

%% Content checks ---------------------------------------------------------------------------

%% Checked in the process that holds T, after the caller sampled its memory. Content is
%% compared exactly with a term rebuilt independently in this process (no hash); pids,
%% references and ports are normalized to their roles; funs are invoked.
check(G, T, Roles) ->
    [{flat_size, erts_debug:flat_size(T)}, {size, erts_debug:size(T)},
     {content, content(G, T, Roles)}, {identities, identities(G, T)}].

content(ids, T, Roles) -> normalize(T, Roles);
content(fun_env, F, _) -> {F(probe) =:= {probe, lists:seq(1, 50)}, erlang:fun_info(F, arity)};
content(mixed_large, T, _) ->
    E = graph(mixed_large),
    [Map, B, F, L] = lists:nthtail(1500, T),
    [EMap, EB, _, EL] = lists:nthtail(1500, E),
    {lists:sublist(T, 1500) =:= lists:sublist(E, 1500), Map =:= EMap, B =:= EB, L =:= EL,
     F(1) =:= {1, {shared, lists:seq(1, 20)}}, length(T)};
content(G, T, _) -> T =:= graph(G).

%% Sharing erts guarantees after a flat copy: no two distinct paths reach the same cell.
identities(shared_dag, [{A, B, [C | D]} | Rest]) ->
    [erts_debug:same(A, B), erts_debug:same(C, D), erts_debug:same(A, element(1, hd(Rest)))];
identities(bin_in_list, [B1, _, B2, {B3}]) -> [erts_debug:same(B1, B2), erts_debug:same(B2, B3)];
identities(map_shared_values, M) -> [erts_debug:same(maps:get(1, M), maps:get(2, M))];
identities(literal_in_fresh, {_, L1, [L2, L3]}) -> [erts_debug:same(L1, L2), erts_debug:same(L2, L3)];
identities(_, _) -> [].

%% Pids, references and ports by role; references by first occurrence.
normalize(T, Roles) ->
    put(norm_refs, []),
    R = norm(T, Roles),
    erase(norm_refs),
    R.

norm(T, Roles) when is_pid(T) ->
    case lists:keyfind(T, 1, Roles) of
        {_, Role} -> {pid, Role};
        false -> {pid, other}
    end;
norm(T, _) when is_reference(T) ->
    Refs = get(norm_refs),
    case lists:keyfind(T, 1, Refs) of
        {_, N} -> {ref, N};
        false -> N = length(Refs) + 1, put(norm_refs, [{T, N} | Refs]), {ref, N}
    end;
norm(T, _) when is_port(T) -> {port, erlang:port_to_list(T)};
norm(T, Roles) when is_function(T) ->
    {module, M} = erlang:fun_info(T, module),
    {arity, A} = erlang:fun_info(T, arity),
    Called = case A of 0 -> norm(T(), Roles); _ -> not_called end,
    {'fun', M, A, Called};
norm(T, Roles) when is_list(T) -> norm_list(T, Roles);
norm(T, Roles) when is_tuple(T) -> list_to_tuple(norm(tuple_to_list(T), Roles));
norm(T, Roles) when is_map(T) -> {map, lists:sort([{norm(K, Roles), norm(V, Roles)} || {K, V} <- maps:to_list(T)])};
norm(T, _) -> T.

norm_list([], _) -> [];
norm_list([H | T], Roles) -> [norm(H, Roles) | norm_list(T, Roles)];
norm_list(T, Roles) -> norm(T, Roles).

%% Observables ------------------------------------------------------------------------------

%% Heap measurements: recorded only.
heap(P) ->
    {garbage_collection, GC} = process_info(P, garbage_collection),
    process_info(P, [heap_size, total_heap_size, memory])
    ++ [{minor_gcs, proplists:get_value(minor_gcs, GC)}].

%% Record the heap of P under Key and return what is asserted about it: queue length, refc
%% binaries {Size, RefCount} (the address is not observable across runtimes) and the
%% accounting invariants heap_size =< total_heap_size and total_heap_size words =< memory.
sample(Key, P) ->
    H = heap(P),
    observe(Key, H),
    {message_queue_len, Q} = process_info(P, message_queue_len),
    Heap = proplists:get_value(heap_size, H),
    Total = proplists:get_value(total_heap_size, H),
    Mem = proplists:get_value(memory, H),
    [{message_queue_len, Q}, {binary, bins(P)},
     {invariants, {Heap =< Total, Total * erlang:system_info(wordsize) =< Mem}}].

bins(P) ->
    {binary, Bs} = process_info(P, binary),
    lists:sort([{Size, Refc} || {_, Size, Refc} <- Bs]).

wait_status(P, S) ->
    case process_info(P, status) of
        {status, S} -> ok;
        undefined -> gone;
        _ -> erlang:yield(), wait_status(P, S)
    end.

send_reds(To, Msg) ->
    {reductions, R0} = process_info(self(), reductions),
    To ! Msg,
    {reductions, R1} = process_info(self(), reductions),
    R1 - R0.

%% Graph cases ------------------------------------------------------------------------------

run_case({graph, G, Mode, Path, Keep}) ->
    Parent = self(),
    Recv = spawn_opt(fun() -> receiver(Parent, G, Path, Keep) end,
                     [{message_queue_data, Mode}]),
    RecvMon = monitor(process, Recv),
    Sender = spawn(fun() -> sender(Parent, G, Recv) end),
    receive {Sender, built, Sizes} -> ok end,
    Recv ! {sender, Sender},
    ok = wait_status(Recv, waiting),
    Sender ! go,
    receive {Sender, sent, Reds} -> ok end,
    ok = wait_status(Recv, waiting),
    Queued = case Path of
                 queued ->
                     Q = sample(queued, Recv),
                     Recv ! release,
                     Q;
                 at_once -> receipt_is_immediate
             end,
    receive {Recv, received} -> ok end,
    ok = wait_status(Recv, waiting),
    AfterRecv = sample(after_receive, Recv),
    Recv ! verify,
    Checked = receive {Recv, checked, C} -> C end,
    ok = wait_status(Recv, waiting),
    Recv ! gc,
    receive {Recv, gc_done} -> ok end,
    ok = wait_status(Recv, waiting),
    AfterGc = sample(after_gc, Recv),
    SenderBinsLive = sender_bins(Sender),
    Recv ! stop,
    Kept = receive {Recv, kept, K} -> K end,
    receive {'DOWN', RecvMon, _, _, normal} -> ok end,
    SenderBinsDead = sender_bins(Sender),
    Sender ! finish,
    Final = receive {Sender, final, F} -> F end,
    [{sizes, Sizes}, {send_reds, Reds}, {queued, Queued}, {after_receive, AfterRecv},
     {received, Checked}, {after_gc, AfterGc}, {kept, Kept},
     {sender_bins_receiver_live, SenderBinsLive}, {sender_bins_receiver_dead, SenderBinsDead},
     {sender_source_intact, Final}];
run_case({Special, Mode}) ->
    special(Special, Mode).

sender(Parent, G, Recv) ->
    T = graph(G),
    Parent ! {self(), built, {erts_debug:flat_size(T), erts_debug:size(T)}},
    receive go -> ok end,
    Reds = send_reds(Recv, {payload, T}),
    Parent ! {self(), sent, Reds},
    sender_loop(Parent, G, T).

%% The sender keeps its original: its refc binary counts show the receiver's references, and
%% the source must come out of the send unchanged.
sender_loop(Parent, G, T) ->
    receive
        bins -> Parent ! {self(), bins, bins(self())}, sender_loop(Parent, G, T);
        finish ->
            Intact = case G of
                         ids -> erts_debug:flat_size(T);
                         fun_env -> T(x) =:= {x, lists:seq(1, 50)};
                         mixed_large -> length(T);
                         _ -> T =:= graph(G)
                     end,
            Parent ! {self(), final, Intact}
    end.

sender_bins(Sender) ->
    Sender ! bins,
    receive {Sender, bins, B} -> B end.

receiver(Parent, G, Path, Keep) ->
    Sender = receive {sender, S} -> S end,
    case Path of
        queued -> receive release -> ok end;
        at_once -> ok
    end,
    T = receive {payload, X} -> X end,
    Parent ! {self(), received},
    receive verify -> ok end,
    Roles = [{Sender, sender}, {Parent, parent}, {self(), receiver}],
    Parent ! {self(), checked, check(G, T, Roles)},
    T0 = case G of ids -> T; _ -> none end,
    %% T is dead from here: only the kept part survives the collection.
    K = keep(Keep, T),
    receive gc -> erlang:garbage_collect() end,
    Parent ! {self(), gc_done},
    receive stop -> ok end,
    KeptOk = case {G, Keep} of
                 {_, drop} -> K =:= dropped;
                 {mixed_large, _} -> erts_debug:flat_size(K);
                 {ids, _} -> normalize(K, Roles) =:= content(ids, T0, Roles);
                 _ -> K =:= keep(Keep, graph(G))
             end,
    Parent ! {self(), kept, {KeptOk, erts_debug:flat_size(K), erts_debug:size(K)}}.

%% Path cases -------------------------------------------------------------------------------

%% A child reused in fresh envelopes is copied once per send, never shared between them.
special(repeated_child, Mode) ->
    Parent = self(),
    Recv = spawn_opt(fun() ->
                         receive go -> ok end,
                         Ms = [receive {env, I, C} -> {I, C} end || I <- [1, 2, 3]],
                         [{_, C1}, {_, C2}, {_, C3}] = Ms,
                         Parent ! {self(), {[I || {I, _} <- Ms],
                                            [C =:= lists:seq(1, 1000) || C <- [C1, C2, C3]],
                                            erts_debug:same(C1, C2), erts_debug:same(C2, C3),
                                            erts_debug:size(Ms), erts_debug:flat_size(Ms)}},
                         receive stop -> ok end
                     end, [{message_queue_data, Mode}]),
    Child = lists:seq(1, 1000),
    ok = wait_status(Recv, waiting),
    Reds = [send_reds(Recv, {env, I, Child}) || I <- [1, 2, 3]],
    ok = wait_status(Recv, waiting),
    Queued = sample(queued, Recv),
    Recv ! go,
    R = receive {Recv, X} -> X end,
    ok = wait_status(Recv, waiting),
    After = sample(after_receive, Recv),
    Recv ! stop,
    [{send_reds, Reds}, {queued, Queued}, {received, R}, {after_receive, After}];

%% An on_heap self-send is not copied (erl_message.c: the sender's heap already holds it);
%% an off_heap one is.
special(self_send, Mode) ->
    process_flag(message_queue_data, Mode),
    T = graph(hamt),
    B = graph(refc_bin),
    Before = sample(before, self()),
    %% Without the look at the queue that process_info takes after a message to itself, which
    %% is cheaper in Arinsal (docs/runtime/direct-signals.md).
    Look = send_reds(self(), look),
    receive look -> ok end,
    Reds = send_reds(self(), {self_payload, T, B}) - Look,
    Queued = sample(queued, self()),
    R = receive {self_payload, X, Y} -> {X =:= graph(hamt), erts_debug:same(X, T),
                                         Y =:= graph(refc_bin), erts_debug:same(Y, B)} end,
    After = sample(after_receive, self()),
    erlang:garbage_collect(),
    [{before, Before}, {send_reds, Reds}, {queued, Queued}, {received, R},
     {after_receive, After}, {after_gc, sample(after_gc, self())}];

%% Selective receive takes the payload out of the middle of the queue.
special(selective, Mode) ->
    Parent = self(),
    Recv = spawn_opt(fun() ->
                         receive go -> ok end,
                         T = receive {payload, X} -> X end,
                         Parent ! {self(), {T =:= graph(shared_dag), erts_debug:size(T)}},
                         receive stop -> ok end,
                         Parent ! {self(), rest, [receive M -> M after 0 -> none end
                                                  || _ <- [1, 2, 3]]}
                     end, [{message_queue_data, Mode}]),
    ok = wait_status(Recv, waiting),
    Recv ! {m1, lists:seq(1, 10)},
    Recv ! {payload, graph(shared_dag)},
    Recv ! {m3, <<"tail message">>},
    ok = wait_status(Recv, waiting),
    Queued = sample(queued, Recv),
    Recv ! go,
    R = receive {Recv, S} -> S end,
    ok = wait_status(Recv, waiting),
    After = sample(after_receive, Recv),
    Recv ! stop,
    Rest = receive {Recv, rest, Rs} -> Rs end,
    [{queued, Queued}, {received, R}, {after_receive, After}, {rest, Rest}];

%% The receiver dies with the payload queued: its refc binary references are released.
special(dies_queued, Mode) ->
    B = binary:copy(<<3>>, 8192),
    Sub = binary:part(B, 100, 200),
    Recv = spawn_opt(fun() -> receive never -> ok end end, [{message_queue_data, Mode}]),
    Mon = monitor(process, Recv),
    ok = wait_status(Recv, waiting),
    Before = bins(self()),
    Recv ! {payload, [B, Sub, lists:seq(1, 1000)]},
    ok = wait_status(Recv, waiting),
    Queued = sample(queued, Recv),
    Mine = bins(self()),
    exit(Recv, kill),
    receive {'DOWN', Mon, _, _, killed} -> ok end,
    [{before, Before}, {queued, Queued}, {sender_bins_queued, Mine},
     {sender_bins_after_death, bins(self())}, {binary_intact, B =:= binary:copy(<<3>>, 8192)}];

%% A hibernated receiver wakes on the payload.
special(hibernate, Mode) ->
    Parent = self(),
    Recv = spawn_opt(fun() -> erlang:hibernate(?MODULE, hib_wake, [Parent, Mode]) end,
                     [{message_queue_data, Mode}]),
    ok = wait_status(Recv, waiting),
    Hibernated = sample(hibernated, Recv),
    Reds = send_reds(Recv, {payload, graph(imm_list_1mib), graph(refc_bin)}),
    R = receive {Recv, S} -> S end,
    ok = wait_status(Recv, waiting),
    After = sample(after_receive, Recv),
    Recv ! stop,
    [{hibernated, Hibernated}, {send_reds, Reds}, {received, R}, {after_receive, After}];

%% The receiver adopts a large payload, keeps only a live tail through hibernation (which
%% compacts the heap), and checks it after waking.
special(hibernate_live_tail, Mode) ->
    Parent = self(),
    Recv = spawn_opt(fun() ->
                         T = receive {payload, X, B} -> {lists:nthtail(60000, X), B} end,
                         erlang:hibernate(?MODULE, hib_tail, [Parent, T, Mode])
                     end, [{message_queue_data, Mode}]),
    ok = wait_status(Recv, waiting),
    Bin = graph(refc_bin),
    Recv ! {payload, graph(imm_list_1mib), Bin},
    ok = wait_status(Recv, waiting),
    Hibernated = sample(hibernated, Recv),
    Mine = bins(self()),
    Recv ! wake,
    R = receive {Recv, S} -> S end,
    ok = wait_status(Recv, waiting),
    After = sample(after_wake, Recv),
    Recv ! stop,
    [{hibernated, Hibernated}, {sender_bins, Mine}, {received, R}, {after_wake, After}];

%% Trace messages carry their own copy of the payload.
special(trace_send_receive, Mode) ->
    Parent = self(),
    Tracer = spawn(fun() -> tracer([]) end),
    Recv = spawn_opt(fun() ->
                         T = receive {payload, X} -> X end,
                         Parent ! {self(), done, T =:= graph(map_shared_values)},
                         receive stop -> ok end
                     end, [{message_queue_data, Mode}]),
    Sender = spawn(fun() ->
                       receive go -> ok end,
                       Recv ! {payload, graph(map_shared_values)},
                       receive stop -> ok end
                   end),
    1 = erlang:trace(Sender, true, [send, {tracer, Tracer}]),
    1 = erlang:trace(Recv, true, ['receive', {tracer, Tracer}]),
    ok = wait_status(Recv, waiting),
    Sender ! go,
    Got = receive {Recv, done, D} -> D end,
    erlang:trace(Sender, false, [send]),
    erlang:trace(Recv, false, ['receive']),
    Ref1 = erlang:trace_delivered(Sender),
    Ref2 = erlang:trace_delivered(Recv),
    [receive {trace_delivered, _, R} -> ok end || R <- [Ref1, Ref2]],
    Tracer ! {collect, self()},
    Events = receive {Tracer, events, Es} -> Es end,
    Expected = graph(map_shared_values),
    Norm = [case E of
                {trace, P, send, {payload, M}, To} ->
                    {send, P =:= Sender, To =:= Recv, M =:= Expected, erts_debug:size(M)};
                {trace, P, 'receive', {payload, M}} ->
                    {'receive', P =:= Recv, M =:= Expected, erts_debug:size(M)};
                {trace, _, Kind, _} -> {other, Kind};
                {trace, _, Kind, _, _} -> {other, Kind}
            end || E <- Events],
    sample(tracer, Tracer),
    [P ! stop || P <- [Recv, Sender, Tracer]],
    [{received, Got}, {events, Norm}];

%% process_info(P, messages) hands out copies of the queued messages.
special(messages_inspect, Mode) ->
    Recv = spawn_opt(fun() -> receive never -> ok end end, [{message_queue_data, Mode}]),
    ok = wait_status(Recv, waiting),
    Msgs = [{m, 1, lists:seq(1, 30)}, {m, 2, graph(refc_bin)}, {m, 3, graph(literal_tail)},
            graph(flat_map), graph(shared_dag)],
    [Recv ! M || M <- Msgs],
    ok = wait_status(Recv, waiting),
    Before = sample(inspector_before, self()),
    {messages, Seen} = process_info(Recv, messages),
    Copied = sample(inspector_after, self()),
    Queued = sample(queued, Recv),
    exit(Recv, kill),
    [{equal, Seen =:= Msgs}, {flat, erts_debug:flat_size(Seen)}, {size, erts_debug:size(Seen)},
     {inspector_before, Before}, {inspector_after, Copied}, {queued, Queued}];

%% The receiver inspects its own queue before taking the message out of it.
special(self_inspect_before_dequeue, Mode) ->
    Parent = self(),
    Recv = spawn_opt(fun() ->
                         receive go -> ok end,
                         {messages, Seen} = process_info(self(), messages),
                         {message_queue_len, N} = process_info(self(), message_queue_len),
                         T = receive {payload, X} -> X end,
                         erlang:garbage_collect(),
                         Parent ! {self(), {N, Seen =:= [{payload, graph(mixed_large)}],
                                            hd(element(2, hd(Seen))) =:= hd(T),
                                            content(mixed_large, T, []),
                                            erts_debug:same(element(2, hd(Seen)), T)}},
                         receive stop -> ok end
                     end, [{message_queue_data, Mode}]),
    ok = wait_status(Recv, waiting),
    Recv ! {payload, graph(mixed_large)},
    ok = wait_status(Recv, waiting),
    Queued = sample(queued, Recv),
    Recv ! go,
    R = receive {Recv, S} -> S end,
    ok = wait_status(Recv, waiting),
    After = sample(after_receive, Recv),
    Recv ! stop,
    [{queued, Queued}, {received, R}, {after_receive, After}];

%% Collections while a selective receive skips the queued payload.
special(gc_during_selective, Mode) ->
    Parent = self(),
    Recv = spawn_opt(fun() ->
                         receive go -> ok end,
                         Skips = [begin
                                      R = receive {wanted, W} -> W after 0 -> none end,
                                      erlang:garbage_collect(self(), [{type, minor}]),
                                      R
                                  end || _ <- [1, 2, 3]],
                         erlang:garbage_collect(),
                         Parent ! {self(), skipped},
                         W2 = receive {wanted, W1} -> W1 end,
                         T = receive {payload, X} -> X end,
                         Parent ! {self(), {Skips, W2, T =:= graph(imm_list_1mib),
                                            erts_debug:size(T)}},
                         receive stop -> ok end
                     end, [{message_queue_data, Mode}]),
    ok = wait_status(Recv, waiting),
    Recv ! {payload, graph(imm_list_1mib)},
    Recv ! {other, graph(hamt)},
    ok = wait_status(Recv, waiting),
    Recv ! go,
    receive {Recv, skipped} -> ok end,
    Recv ! {wanted, 42},
    R = receive {Recv, S} -> S end,
    ok = wait_status(Recv, waiting),
    After = sample(after_receive, Recv),
    Recv ! stop,
    [{received, R}, {after_receive, After}];

%% Only an interior suffix of the payload stays live; it is promoted to the old heap by
%% minor collections and checked after more collections.
special(interior_old_root, Mode) ->
    Parent = self(),
    Recv = spawn_opt(fun() ->
                         Tail = receive {payload, X} -> {held, lists:nthtail(40000, X)} end,
                         [begin
                              _ = lists:seq(1, 5000),
                              erlang:garbage_collect(self(), [{type, minor}])
                          end || _ <- lists:seq(1, 4)],
                         Parent ! {self(), {Tail =:= {held, lists:seq(40001, 65536)},
                                            erts_debug:size(Tail)}},
                         receive stop -> ok end
                     end, [{message_queue_data, Mode}]),
    ok = wait_status(Recv, waiting),
    Recv ! {payload, graph(imm_list_1mib)},
    R = receive {Recv, S} -> S end,
    ok = wait_status(Recv, waiting),
    After = sample(after_receive, Recv),
    Recv ! stop,
    [{received, R}, {after_receive, After}];

%% The receiver adopts the payload and dies holding it: the references it held are released.
special(adopt_then_die, Mode) ->
    Parent = self(),
    B = graph(refc_bin),
    Recv = spawn_opt(fun() ->
                         T = receive {payload, X} -> X end,
                         Parent ! {self(), T =:= [B, graph(mixed_large)]},
                         receive die -> exit({died_holding, length(T)}) end
                     end, [{message_queue_data, Mode}]),
    Mon = monitor(process, Recv),
    ok = wait_status(Recv, waiting),
    Recv ! {payload, [B, graph(mixed_large)]},
    R = receive {Recv, S} -> S end,
    ok = wait_status(Recv, waiting),
    Held = sample(adopted, Recv),
    Live = bins(self()),
    Recv ! die,
    Reason = receive {'DOWN', Mon, _, _, Rs} -> Rs end,
    [{received, R}, {adopted, Held}, {sender_bins_live, Live}, {reason, Reason},
     {sender_bins_dead, bins(self())}];

%% Messages to a deactivated alias (plain and priority) are discarded on arrival.
special(alias_discard, Mode) ->
    Parent = self(),
    B = graph(refc_bin),
    Recv = spawn_opt(fun() ->
                         A1 = alias(),
                         A2 = alias([priority]),
                         Parent ! {self(), aliases, A1, A2},
                         receive deactivate -> unalias(A1), unalias(A2) end,
                         Parent ! {self(), deactivated},
                         receive go -> ok end,
                         Ms = [receive M -> M after 0 -> none end || _ <- [1, 2, 3]],
                         Parent ! {self(), [norm_msg(M) || M <- Ms]},
                         receive stop -> ok end
                     end, [{message_queue_data, Mode}]),
    {A1, A2} = receive {Recv, aliases, X1, X2} -> {X1, X2} end,
    A1 ! {via_alias, B, graph(shared_dag)},
    erlang:send(A2, {via_priority_alias, B}, [priority]),
    ok = wait_status(Recv, waiting),
    BeforeDeactivate = bins(self()),
    Recv ! deactivate,
    receive {Recv, deactivated} -> ok end,
    A1 ! {discarded, B, graph(shared_dag)},
    erlang:send(A2, {discarded_priority, B}, [priority]),
    Recv ! {plain, 1},
    ok = wait_status(Recv, waiting),
    Queued = sample(queued, Recv),
    After = bins(self()),
    Recv ! go,
    R = receive {Recv, Rs} -> Rs end,
    Recv ! stop,
    [{sender_bins_before, BeforeDeactivate}, {queued, Queued}, {sender_bins_after, After},
     {received, R}];

%% The sender dies right after the send: the receiver's copy is independent of it.
special(sender_death, Mode) ->
    Parent = self(),
    Recv = spawn_opt(fun() ->
                         receive go -> ok end,
                         T = receive {payload, X} -> X end,
                         erlang:garbage_collect(),
                         Parent ! {self(), {content(mixed_large, T, []), bins(self())}},
                         receive stop -> ok end
                     end, [{message_queue_data, Mode}]),
    ok = wait_status(Recv, waiting),
    {Sender, Mon} = spawn_monitor(fun() -> Recv ! {payload, graph(mixed_large)} end),
    receive {'DOWN', Mon, _, _, normal} -> ok end,
    ok = wait_status(Recv, waiting),
    Queued = sample(queued, Recv),
    false = is_process_alive(Sender),
    Recv ! go,
    R = receive {Recv, S} -> S end,
    Recv ! stop,
    [{queued, Queued}, {received, R}];

%% Sends that are never enqueued: to a dead process and to an exiting one.
special(rejected_enqueue, Mode) ->
    B = graph(refc_bin),
    {Dead, Mon} = spawn_opt(fun() -> ok end, [monitor, {message_queue_data, Mode}]),
    receive {'DOWN', Mon, _, _, normal} -> ok end,
    Before = bins(self()),
    Reds = send_reds(Dead, {payload, B, graph(mixed_large)}),
    AfterDead = bins(self()),
    {Exiting, Mon2} = spawn_opt(fun() -> receive go -> exit(bye) end end,
                                [monitor, {message_queue_data, Mode}]),
    ok = wait_status(Exiting, waiting),
    Exiting ! go,
    Exiting ! {payload, B},
    receive {'DOWN', Mon2, _, _, bye} -> ok end,
    [{before, Before}, {send_reds, Reds}, {after_dead, AfterDead},
     {after_exiting, bins(self())}];

%% ETS insert/lookup copies the payload in and out of the table.
special(ets_copy, Mode) ->
    process_flag(message_queue_data, Mode),
    T = ets:new(rt_copy_corpus, [set, private]),
    P = graph(mixed_large),
    B = graph(refc_bin),
    true = ets:insert(T, {k, P, B}),
    InTable = bins(self()),
    [{k, P1, B1}] = ets:lookup(T, k),
    R = {content(mixed_large, P1, []), B1 =:= B, erts_debug:same(P1, P),
         erts_debug:size(B1)},
    ets:delete(T),
    erlang:garbage_collect(),
    [{received, R}, {bins_in_table, InTable}, {bins_after_delete, bins(self())},
     {source_intact, content(mixed_large, P, [])}];

%% persistent_term values are shared with readers until erase/replacement, which copies them
%% into every process still holding them.
special(persistent_term_erase_replace, Mode) ->
    Key = {rt_copy_corpus, Mode},
    Parent = self(),
    persistent_term:put(Key, {v1, graph(mixed_large), graph(refc_bin)}),
    Holder = spawn_opt(fun() ->
                           V = persistent_term:get(Key),
                           Parent ! {self(), got},
                           receive check -> ok end,
                           Parent ! {self(), {element(1, V), content(mixed_large, element(2, V), []),
                                              element(3, V) =:= graph(refc_bin)}},
                           receive stop -> ok end
                       end, [{message_queue_data, Mode}]),
    receive {Holder, got} -> ok end,
    ok = wait_status(Holder, waiting),
    Read = sample(holder_reading, Holder),
    persistent_term:put(Key, {v2, small}),
    Replaced = persistent_term:get(Key),
    persistent_term:erase(Key),
    ok = literal_collector_idle(),
    ok = wait_status(Holder, waiting),
    AfterErase = sample(holder_after_erase, Holder),
    Holder ! check,
    R = receive {Holder, S} -> S end,
    Holder ! stop,
    [{holder_reading, Read}, {replaced, Replaced}, {holder_after_erase, AfterErase},
     {received, R}, {erased, persistent_term:get(Key, erased)}];

%% erts_debug:copy_shared/1 preserves sharing, unlike a message copy.
special(copy_shared, Mode) ->
    process_flag(message_queue_data, Mode),
    G = graph(shared_dag),
    C = erts_debug:copy_shared(G),
    [{H1, H2, _} | _] = C,
    M = graph(map_shared_values),
    CM = erts_debug:copy_shared(M),
    [{dag, {C =:= G, erts_debug:size(C), erts_debug:flat_size(C), erts_debug:same(H1, H2),
            erts_debug:same(C, G)}},
     {map, {CM =:= M, erts_debug:size(CM), erts_debug:same(maps:get(1, CM), maps:get(2, CM))}}];

%% A process-independent NIF environment copy of the payload outlives the process that built
%% it; its resource destructor runs once its last holder drops it.
special(nif_env_resource, Mode) ->
    Parent = self(),
    D0 = rt_corpus_nif:destroyed(),
    Maker = spawn(fun() ->
                      P = {graph(mixed_large), graph(refc_bin)},
                      Parent ! {self(), res, rt_corpus_nif:env_keep(P)}
                  end),
    Res = receive {Maker, res, R0} -> R0 end,
    Holder = spawn_opt(fun() ->
                           receive {res, R} -> ok end,
                           V = rt_corpus_nif:env_get(R),
                           Parent ! {self(), {content(mixed_large, element(1, V), []),
                                              element(2, V) =:= graph(refc_bin)}},
                           receive drop -> ok end
                       end, [{message_queue_data, Mode}]),
    HMon = monitor(process, Holder),
    Holder ! {res, Res},
    Got = receive {Holder, G} -> G end,
    DWhileHeld = rt_corpus_nif:destroyed() - D0,
    Holder ! drop,
    receive {'DOWN', HMon, _, _, normal} -> ok end,
    DAfterHolder = rt_corpus_nif:destroyed() - D0,
    Own = rt_corpus_nif:env_get(Res),
    OwnOk = {content(mixed_large, element(1, Own), []), element(2, Own) =:= graph(refc_bin)},
    [{received, Got}, {own_copy, OwnOk}, {destroyed_while_held, DWhileHeld},
     {destroyed_after_holder, DAfterHolder}, {destroyed_final, final_destroyed(D0)}];

%% A literal payload sent before its module is purged stays intact both in the receiver that
%% adopted it and in a queue that still holds it; a refc literal binary is released.
special(literal_purge, Mode) ->
    Mod = list_to_atom("rt_copy_corpus_lit_" ++ atom_to_list(Mode)),
    Payload = {lit, lists:seq(1, 200), binary:copy(<<"literal area binary">>, 10),
               #{a => [1, 2]}, lit()},
    Forms = [{attribute, 1, module, Mod}, {attribute, 1, export, [{payload, 0}]},
             {function, 1, payload, 0, [{clause, 1, [], [], [erl_parse:abstract(Payload)]}]}],
    {ok, Mod, Bin} = compile:forms(Forms, []),
    {module, Mod} = code:load_binary(Mod, atom_to_list(Mod) ++ ".erl", Bin),
    Parent = self(),
    Recv = spawn_opt(fun() ->
                         T = receive {payload, X} -> X end,
                         Parent ! {self(), got, erts_debug:flat_size(T), erts_debug:size(T)},
                         receive check -> ok end,
                         Parent ! {self(), checked, T =:= Payload, erts_debug:flat_size(T),
                                   erts_debug:size(T), bins(self())},
                         receive stop -> ok end
                     end, [{message_queue_data, Mode}]),
    ok = wait_status(Recv, waiting),
    Reds = send_reds(Recv, {payload, Mod:payload()}),
    Got = receive {Recv, got, F, S} -> {F, S} end,
    ok = wait_status(Recv, waiting),
    Held = sample(held, Recv),
    Queued = spawn_opt(fun() -> receive never -> ok end end, [{message_queue_data, Mode}]),
    Queued ! {queued_literal, Mod:payload()},
    ok = wait_status(Queued, waiting),
    true = code:delete(Mod),
    Purged = code:purge(Mod),
    ok = literal_collector_idle(),
    ok = wait_status(Recv, waiting),
    AfterPurge = sample(after_purge, Recv),
    QueuedAfter = sample(queued_after_purge, Queued),
    Recv ! check,
    Checked = receive {Recv, checked, Eq, F2, S2, Bs} -> {Eq, F2, S2, Bs} end,
    {messages, [{queued_literal, QL}]} = process_info(Queued, messages),
    exit(Queued, kill),
    Recv ! stop,
    [{send_reds, Reds}, {got, Got}, {held, Held}, {purged, Purged}, {after_purge, AfterPurge},
     {queued_after, QueuedAfter}, {checked, Checked}, {queued_after_purge, QL =:= Payload}];

%% The sequential trace token travels with the message and is copied with it.
special(seq_trace_token, Mode) ->
    Parent = self(),
    Recv = spawn_opt(fun() ->
                         T = receive {payload, X} -> X end,
                         Token = seq_trace:get_token(),
                         Label = seq_trace:get_token(label),
                         seq_trace:set_token([]),
                         Parent ! {self(), {T =:= graph(imm_list_small), element(1, Token),
                                            element(3, Token), element(5, Token), Label}},
                         receive stop -> ok end
                     end, [{message_queue_data, Mode}]),
    ok = wait_status(Recv, waiting),
    seq_trace:set_token(label, {big_label, lists:seq(1, 64)}),
    seq_trace:set_token(serial, {5, 9}),
    Reds = send_reds(Recv, {payload, graph(imm_list_small)}),
    seq_trace:set_token([]),
    R = receive {Recv, S} -> S end,
    Recv ! stop,
    [{send_reds, Reds}, {received, R}];

%% Switching the queue mode with messages queued keeps them intact and in order.
special(queue_mode_switch, Mode) ->
    Other = case Mode of on_heap -> off_heap; off_heap -> on_heap end,
    Parent = self(),
    Gs = [{1, hamt}, {2, refc_bin}, {3, improper_big}, {4, mixed_large}],
    Recv = spawn_opt(fun() ->
                         receive switch -> ok end,
                         Old = process_flag(message_queue_data, Other),
                         Parent ! {self(), switched, Old},
                         receive go -> ok end,
                         Ms = [receive {payload, I, X} -> {I, X} end || _ <- Gs],
                         Parent ! {self(), [{I, case G of
                                                    mixed_large -> content(G, X, []);
                                                    _ -> X =:= graph(G)
                                                end}
                                            || {{I, X}, {_, G}} <- lists:zip(Ms, Gs)]},
                         receive stop -> ok end
                     end, [{message_queue_data, Mode}]),
    ok = wait_status(Recv, waiting),
    [Recv ! {payload, I, graph(G)} || {I, G} <- Gs],
    ok = wait_status(Recv, waiting),
    Queued = sample(queued, Recv),
    Recv ! switch,
    Old = receive {Recv, switched, O} -> O end,
    ok = wait_status(Recv, waiting),
    Switched = sample(switched, Recv),
    Recv ! go,
    R = receive {Recv, Ms} -> Ms end,
    ok = wait_status(Recv, waiting),
    After = sample(after_receive, Recv),
    Recv ! stop,
    [{queued, Queued}, {old, Old}, {switched, Switched}, {received, R}, {after_receive, After}];

%% An exit signal reason is copied like a message payload.
special(link_exit_payload, Mode) ->
    Parent = self(),
    Recv = spawn_opt(fun() ->
                         process_flag(trap_exit, true),
                         Parent ! {self(), ready},
                         R = receive
                                 {'EXIT', _, {big_reason, D, B}} ->
                                     {D =:= graph(shared_dag), B =:= graph(refc_bin),
                                      erts_debug:size(D)}
                             end,
                         Parent ! {self(), R},
                         receive stop -> ok end
                     end, [{message_queue_data, Mode}]),
    receive {Recv, ready} -> ok end,
    Dier = spawn(fun() ->
                     link(Recv),
                     receive go -> exit({big_reason, graph(shared_dag), graph(refc_bin)}) end
                 end),
    ok = wait_status(Dier, waiting),
    Dier ! go,
    R = receive {Recv, S} -> S end,
    ok = wait_status(Recv, waiting),
    After = sample(after_receive, Recv),
    Recv ! stop,
    [{received, R}, {after_receive, After}];

%% erl_message.c erts_send_message charges msize / ERTS_MSG_COPY_WORDS_PER_REDUCTION (64)
%% reductions above 64 words, capped at CONTEXT_REDS (4000); each send from a fresh process.
special(send_reds_sweep, Mode) ->
    Sizes = [3, 64, 65, 66, 127, 128, 129, 192, 255999, 256000, 256063, 256064, 256065,
             300000],
    [{Words, reds_for(Words, Mode)} || Words <- Sizes];

%% max_heap_size: kill and logger decisions with a payload far above the limit, and the
%% matched control far below it.
special(max_heap_kill, Mode) ->
    [{{Limit, Kill}, max_heap(Mode, Limit, Kill)} || Limit <- [5000, 50000000], Kill <- [true, false]].

%% Helpers for the special cases --------------------------------------------------------------

norm_msg({Tag, B, D}) when is_binary(B) -> {Tag, byte_size(B), D =:= graph(shared_dag)};
norm_msg({Tag, B}) when is_binary(B) -> {Tag, byte_size(B)};
norm_msg(M) -> M.

%% The message {payload, T} where T is a tuple, so that the whole message is Words words.
reds_for(Words, Mode) ->
    Parent = self(),
    Recv = spawn_opt(fun() -> receive {payload, _} -> ok end end, [{message_queue_data, Mode}]),
    ok = wait_status(Recv, waiting),
    {_, Mon} = spawn_monitor(fun() ->
                                 T = case Words of
                                         3 -> small;
                                         _ -> erlang:make_tuple(Words - 4, 0)
                                     end,
                                 Size = erts_debug:flat_size({payload, T}),
                                 Parent ! {reds, Size, send_reds(Recv, {payload, T})}
                             end),
    R = receive {reds, S, Rd} -> {S, Rd} end,
    receive {'DOWN', Mon, _, _, _} -> ok end,
    R.

max_heap(Mode, Limit, Kill) ->
    Parent = self(),
    HandlerId = rt_copy_corpus_capture,
    %% The node's primary level decides whether the event is logged at all (the reference
    %% server runs at emergency): fix it for the case and restore it after. The node's own
    %% handlers are silenced meanwhile (the reference server speaks on stdout).
    #{level := Primary} = logger:get_primary_config(),
    Others = [{Id, L} || #{id := Id, level := L} <- logger:get_handler_config()],
    [ok = logger:set_handler_config(Id, level, none) || {Id, _} <- Others],
    ok = logger:set_primary_config(level, notice),
    ok = logger:add_handler(HandlerId, ?MODULE, #{config => #{pid => self()}, level => all}),
    {Recv, Mon} = spawn_opt(fun() ->
                                T = receive {payload, X} -> X end,
                                erlang:garbage_collect(),
                                Parent ! {self(), survived, length(T)},
                                receive stop -> ok end
                            end,
                            [monitor, {message_queue_data, Mode},
                             {max_heap_size, #{size => Limit, kill => Kill,
                                               error_logger => true}}]),
    ok = wait_status(Recv, waiting),
    Recv ! {payload, graph(imm_list_1mib)},
    Outcome = receive
                  {Recv, survived, N} -> Recv ! stop, {survived, N};
                  {'DOWN', Mon, _, _, Reason} -> {died, Reason}
              end,
    case Outcome of
        {survived, _} -> receive {'DOWN', Mon, _, _, _} -> ok end;
        _ -> ok
    end,
    %% The logger call happens in the GC of the killed process before it exits.
    Logs = collect_logs(Recv, Limit),
    ok = logger:remove_handler(HandlerId),
    ok = logger:set_primary_config(level, Primary),
    [ok = logger:set_handler_config(Id, level, L) || {Id, L} <- Others],
    {Outcome, Logs}.

collect_logs(Pid, Limit) ->
    receive
        {logged, #{level := Level, msg := Msg}} ->
            [{Level, norm_log(Msg, Pid, Limit)} | collect_logs(Pid, Limit)]
    after 200 -> []
    end.

%% The report's sizes depend on heap accounting and are recorded, not asserted.
norm_log({report, #{label := Label} = R}, _, _) ->
    observe(log_report, R),
    {report, Label, lists:sort(maps:keys(R))};
%% Sizes other than the configured limit (Total Heap Size, GC info) are heap accounting.
norm_log({Format, Args}, Pid, Limit) when is_list(Args) ->
    observe(log_args, [case is_pid(A) of true -> pid; false -> A end || A <- Args]),
    {format, Format, [case A of
                          P when P =:= Pid -> receiver;
                          P when is_pid(P) -> pid;
                          Limit -> limit;
                          V when is_integer(V) -> integer;
                          V when is_atom(V) -> V;
                          _ -> term
                      end || A <- Args]};
norm_log(Other, _, _) -> {other, Other}.

%% logger handler callback: forwards events to the capturing case process.
log(Event, #{config := #{pid := Pid}}) -> Pid ! {logged, Event}, ok.

final_destroyed(D0) ->
    erlang:garbage_collect(),
    wait_destroyed(D0, 100).

wait_destroyed(D0, 0) -> rt_corpus_nif:destroyed() - D0;
wait_destroyed(D0, N) ->
    case rt_corpus_nif:destroyed() - D0 of
        1 -> 1;
        _ -> receive after 10 -> ok end, wait_destroyed(D0, N - 1)
    end.

%% The purge releases the literal area asynchronously; wait as OTP's
%% literal_area_collector_test:check_idle/1 does so the next case starts on an idle collector.
literal_collector_idle() ->
    [Pid] = [P || P <- processes(),
                  process_info(P, initial_call) =:=
                      {initial_call, {erts_literal_area_collector, start, 0}}],
    literal_collector_idle(Pid, alias(), 500).

literal_collector_idle(_, Alias, 0) ->
    unalias(Alias),
    busy;
literal_collector_idle(Pid, Alias, N) ->
    Ref = make_ref(),
    Pid ! {get_status, Ref, Alias},
    receive
        {Ref, idle} -> unalias(Alias), ok;
        {Ref, _} -> receive after 10 -> ok end, literal_collector_idle(Pid, Alias, N - 1)
    end.

tracer(Acc) ->
    receive
        {collect, P} -> P ! {self(), events, lists:reverse(Acc)}, receive stop -> ok end;
        E -> tracer([E | Acc])
    end.

hib_wake(Parent, _Mode) ->
    R = receive
            {payload, L, B} ->
                {L =:= graph(imm_list_1mib), B =:= graph(refc_bin), erts_debug:size(L),
                 bins(self())}
        end,
    Parent ! {self(), R},
    receive stop -> ok end.

hib_tail(Parent, {Tail, B}, _Mode) ->
    receive wake -> ok end,
    Parent ! {self(), {Tail =:= lists:seq(60001, 65536), B =:= graph(refc_bin),
                       erts_debug:size(Tail), bins(self())}},
    receive stop -> ok end.
