%% Primitive parity matrix: one timed loop per primitive, empty-loop baseline subtracted.
%% Run the same module on erl and Arinsal; tools/bench/parity/run.py interleaves runs and
%% reports the share of primitives where Arinsal is not slower than erl.
-module(parity).
-compile(nowarn_deprecated_catch).
-export([run/1, ops/0]).
-export([init/1, handle_call/3, handle_cast/2]).

-record(r, {a, b, c}).

run([RoundArg]) ->
    Round = list_to_integer(RoundArg),
    io:format("SCHEDULERS ~p ~p~n", [erlang:system_info(schedulers_online),
                                     erlang:system_info(dirty_cpu_schedulers_online)]),
    lists:foreach(fun(Op) -> measure_fresh(Op, Round) end, ops()),
    halt().

ops() ->
    [list_reverse_100, list_append_10, list_sort_1000, list_keyfind_100, list_member_100,
     list_seq_1000, list_length_1000, list_map_100, list_foldl_100, list_subtract_10,
     list_to_tuple_10, tuple_to_list_10,
     map_get_8, map_get_1000, map_put_8, map_put_1000, map_update_8, map_find_1000,
     map_from_list_32, map_from_list_1000, map_keys_8, map_keys_1000, map_to_list_1000,
     map_merge_100, map_match_8,
     ets_insert_set, ets_lookup_set, ets_lookup_oset, ets_update_counter, ets_delete_insert,
     ets_select_100, ets_match_object_100,
     bin_build_32, bin_match_parse, bin_part, bin_copy_1k, bin_match_1k, bin_to_list_1k,
     list_to_bin_1k, iolist_to_bin_nested, iolist_size_nested, bin_concat_append,
     t2b_small, t2b_1k, b2t_small, b2t_1k, phash2_small, phash2_1k, ext_size_1k,
     atom_to_list, list_to_existing_atom, integer_to_list, binary_to_integer, float_to_binary,
     bignum_mul, float_arith,
     setelement_10, element_10, record_update, fun_call, apply_mfa, erlang_apply,
     try_throw, catch_error, function_exported, dict_get_all, fun_info_arity,
     exit_try, raise3, erlang_send2,
     io_format_small, string_split, unicode_chars_to_bin,
     self_send_recv, ping_atom, ping_tuple, ping_list_100, spawn_exit, spawn_monitor_down,
     link_unlink, monitor_demonitor, make_ref, selective_recv_10, send_after_cancel,
     gen_server_call, process_info_msgq].

iters(Op) ->
    case Op of
        %% Keep sub-10 ns samples long enough to clear timer and baseline noise.
        list_append_10 -> 10000000; list_to_tuple_10 -> 10000000; tuple_to_list_10 -> 10000000;
        map_get_8 -> 10000000; map_get_1000 -> 10000000; map_find_1000 -> 10000000;
        map_match_8 -> 10000000; bin_build_32 -> 10000000; bin_match_parse -> 10000000;
        float_arith -> 10000000; setelement_10 -> 10000000; element_10 -> 10000000;
        record_update -> 10000000; fun_call -> 10000000; apply_mfa -> 10000000;
        erlang_apply -> 10000000; function_exported -> 10000000; fun_info_arity -> 10000000;
        make_ref -> 10000000;
        list_sort_1000 -> 2000; list_seq_1000 -> 20000; list_length_1000 -> 50000;
        map_from_list_1000 -> 2000; map_keys_1000 -> 5000; map_to_list_1000 -> 5000;
        map_merge_100 -> 20000; ets_select_100 -> 20000; ets_match_object_100 -> 20000;
        bin_copy_1k -> 100000; bin_match_1k -> 100000; bin_to_list_1k -> 50000;
        list_to_bin_1k -> 50000; t2b_1k -> 50000; b2t_1k -> 50000; phash2_1k -> 50000;
        ext_size_1k -> 50000; spawn_exit -> 20000; spawn_monitor_down -> 20000;
        ping_list_100 -> 50000; selective_recv_10 -> 50000; send_after_cancel -> 50000;
        gen_server_call -> 50000; io_format_small -> 50000; bignum_mul -> 200000;
        code_load -> 500;
        gen_tcp_send_recv -> 100000;
        _ -> 300000
    end.

measure_fresh(Op, Round) ->
    Rss0 = rss_kb(),
    %% Use the young-heap class measured in the large-heap regime as the common floor.
    {Pid, Ref} = spawn_opt(fun() -> measure(Op, Round, Rss0) end,
                          [monitor, {scheduler, 1}, {min_heap_size, 28690}]),
    receive
        {'DOWN', Ref, process, Pid, normal} -> ok;
        {'DOWN', Ref, process, Pid, Reason} -> error({benchmark_worker, Op, Reason})
    end.

measure(Op, Round, Rss0) ->
    1 = erlang:system_info(scheduler_id),
    {heap_size, 28690} = process_info(self(), heap_size),
    N = iters(Op),
    St = setup(Op),
    _ = loop(Op, St, N div 10),
    {Work, WorkCpu} = best3(fun() -> loop(Op, St, N) end),
    {Empty, EmptyCpu} = best3(fun() -> loop(empty, St, N) end),
    Rss1 = rss_kb(),
    teardown(Op, St),
    Ns = max(0.0, (Work - Empty) / N),
    %% Process CPU time (all OS threads: statistics(runtime)) of the three runs, per op.
    CpuNs = max(0.0, (WorkCpu - EmptyCpu) * 1.0e6 / (3 * N)),
    %% OS resident set growth over the op (setup + runs), KB: what the op made the runtime keep.
    io:format("RESULT ~p ~p ~.3f ~.3f ~p~n", [Round, Op, Ns, CpuNs, Rss1 - Rss0]).

%% Resident set size of this OS process, KB (ps reads the kernel's value; outside timed code).
rss_kb() ->
    list_to_integer(string:trim(os:cmd("ps -o rss= -p " ++ os:getpid()))).

%% Best wall time of three runs, and the summed process CPU ms of the three.
best3(F) ->
    {_, _} = statistics(runtime),
    Wall = lists:min([begin T0 = erlang:monotonic_time(nanosecond), F(),
                            erlang:monotonic_time(nanosecond) - T0 end || _ <- [1, 2, 3]]),
    {_, Cpu} = statistics(runtime),
    {Wall, Cpu}.

loop(_Op, _St, 0) -> ok;
loop(Op, St, N) when N >= 16 ->
    _ = op(Op, St), _ = op(Op, St), _ = op(Op, St), _ = op(Op, St),
    _ = op(Op, St), _ = op(Op, St), _ = op(Op, St), _ = op(Op, St),
    _ = op(Op, St), _ = op(Op, St), _ = op(Op, St), _ = op(Op, St),
    _ = op(Op, St), _ = op(Op, St), _ = op(Op, St), _ = op(Op, St),
    loop(Op, St, N - 16);
loop(Op, St, N) -> _ = op(Op, St), loop(Op, St, N - 1).

seq(N) -> lists:seq(1, N).

%% Object code of a generated 40-function module for code_load (not in ops/0: A/B only).
load_mod() ->
    M = parity_load_mod,
    Names = [list_to_atom("f" ++ integer_to_list(I)) || I <- seq(40)],
    Fs = [{function, 1, F, 1,
           [{clause, 1, [{var, 1, 'X'}], [],
             [{tuple, 1, [{atom, 1, ok}, {op, 1, '+', {var, 1, 'X'}, {integer, 1, I}},
                          {string, 1, atom_to_list(F)}]}]}]}
          || {I, F} <- lists:zip(seq(40), Names)],
    Forms = [{attribute, 1, module, M}, {attribute, 1, export, [{F, 1} || F <- Names]} | Fs],
    {ok, M, Bin} = compile:forms(Forms, [binary]),
    {M, Bin}.
big_term() -> {[{I, <<I:32>>, integer_to_list(I)} || I <- seq(40)], #{a => 1, b => [1, 2, 3]}}.
nested() -> [<<"abc">>, [$d, [<<"efgh">>, $i], <<"jklmno">>], [[$p, $q], <<"rst">>]].

setup(Op) ->
    L100 = seq(100), M8 = maps:from_list([{I, I} || I <- seq(8)]),
    M1000 = maps:from_list([{I, I} || I <- seq(1000)]),
    Bin1k = binary:copy(<<"abcdefgh">>, 128),
    case Op of
        _ when Op =:= ets_insert_set; Op =:= ets_lookup_set; Op =:= ets_update_counter;
               Op =:= ets_delete_insert; Op =:= ets_select_100; Op =:= ets_match_object_100;
               Op =:= ets_lookup_element ->
            T = ets:new(t, [set, public]),
            [ets:insert(T, {I, I, ok}) || I <- seq(1000)],
            T;
        _ when Op =:= ets_lookup_named; Op =:= ets_insert_named; Op =:= ets_update_counter_named ->
            T = ets:new(parity_named, [set, public, named_table]),
            [ets:insert(T, {I, I, ok}) || I <- seq(1000)],
            T;
        ets_lookup_oset ->
            T = ets:new(t, [ordered_set, public]),
            [ets:insert(T, {I, I, ok}) || I <- seq(1000)],
            T;
        list_length_1000 -> seq(1000);
        list_sort_1000 -> [erlang:phash2(I, 100000) || I <- seq(1000)];
        list_keyfind_100 -> [{I, I} || I <- L100];
        map_get_8 -> M8; map_put_8 -> M8; map_update_8 -> M8; map_keys_8 -> M8; map_match_8 -> M8;
        map_get_1000 -> M1000; map_put_1000 -> M1000; map_find_1000 -> M1000;
        map_keys_1000 -> M1000; map_to_list_1000 -> M1000;
        map_from_list_32 -> [{I, I} || I <- seq(32)];
        map_from_list_1000 -> [{I, I} || I <- seq(1000)];
        map_merge_100 -> {maps:from_list([{I, I} || I <- seq(100)]),
                          maps:from_list([{I, -I} || I <- lists:seq(50, 149)])};
        bin_copy_1k -> Bin1k; bin_match_1k -> Bin1k; bin_to_list_1k -> Bin1k;
        list_to_bin_1k -> binary_to_list(Bin1k);
        bin_match_parse -> <<1:32, 7:8, "payload", 9:16>>;
        t2b_1k -> big_term(); phash2_1k -> big_term(); ext_size_1k -> big_term();
        b2t_small -> term_to_binary({ok, 42, [a, b]}); b2t_1k -> term_to_binary(big_term());
        iolist_to_bin_nested -> nested(); iolist_size_nested -> nested();
        list_to_existing_atom -> "parity";
        atom_to_list -> parity;
        list_append_10 -> {seq(5), lists:seq(6, 10)};
        list_subtract_10 -> {seq(10), [3, 7]};
        float_arith -> 1.5;
        integer_to_list -> 1234567;
        bin_part -> <<"0123456789abcdef">>;
        binary_to_integer -> <<"1234567">>;
        bignum_mul -> 1 bsl 200;
        setelement_10 -> list_to_tuple(seq(10)); element_10 -> list_to_tuple(seq(10));
        record_update -> #r{a = 1, b = 2, c = 3};
        list_to_tuple_10 -> seq(10); tuple_to_list_10 -> list_to_tuple(seq(10));
        string_split -> "alpha,beta,gamma,delta";
        unicode_chars_to_bin -> "héllo wörld ünïcode";
        _ when Op =:= ping_atom; Op =:= ping_tuple; Op =:= ping_list_100 ->
            spawn(fun echo/0);
        _ when Op =:= link_unlink; Op =:= monitor_demonitor ->
            spawn(fun() -> receive stop -> ok end end);
        process_info_msgq -> self();
        function_exported -> {module, lists} = code:ensure_loaded(lists), ok;
        dict_get_all -> dict:from_list([{I, I} || I <- seq(100)]);
        fun_info_arity -> fun(X) -> X end;
        erlang_send2 -> spawn(fun sink/0);
        code_load -> load_mod();
        %% Loopback passive TCP pair (not in ops/0: A/B only): inet_drv tcp_inet output/recv path.
        gen_tcp_send_recv ->
            {ok, L} = gen_tcp:listen(0, [binary, {active, false}, {ip, {127, 0, 0, 1}}]),
            {ok, Port} = inet:port(L),
            {ok, C} = gen_tcp:connect({127, 0, 0, 1}, Port, [binary, {active, false}, {nodelay, true}]),
            {ok, S} = gen_tcp:accept(L),
            {C, S, L};
        gen_server_call -> {ok, P} = gen_server:start(?MODULE, [], []), P;
        _ -> L100
    end.

teardown(gen_tcp_send_recv, {C, S, L}) -> gen_tcp:close(C), gen_tcp:close(S), gen_tcp:close(L);
teardown(Op, St) when is_pid(St), Op =/= process_info_msgq -> exit(St, kill);
teardown(_Op, St) when is_reference(St) -> ok;
teardown(_Op, St) ->
    case catch ets:info(St, type) of
        T when is_atom(T), T =/= undefined -> ets:delete(St);
        _ -> ok
    end.

echo() -> receive {From, M} -> From ! M, echo() end.

sink() -> receive _ -> sink() end.

init([]) -> {ok, 0}.
handle_call(ping, _From, S) -> {reply, pong, S}.
handle_cast(_, S) -> {noreply, S}.

op(empty, _) -> ok;
op(list_reverse_100, L) -> lists:reverse(L);
op(list_append_10, {A, B}) -> A ++ B;
op(list_sort_1000, L) -> lists:sort(L);
op(list_keyfind_100, L) -> lists:keyfind(77, 1, L);
op(list_member_100, L) -> lists:member(77, L);
op(list_seq_1000, _) -> lists:seq(1, 1000);
op(list_length_1000, L) -> length(L);
op(list_map_100, L) -> lists:map(fun(X) -> X + 1 end, L);
op(list_foldl_100, L) -> lists:foldl(fun(X, A) -> X + A end, 0, L);
op(list_subtract_10, {A, B}) -> A -- B;
op(list_to_tuple_10, L) -> list_to_tuple(L);
op(tuple_to_list_10, T) -> tuple_to_list(T);
op(map_get_8, M) -> maps:get(5, M);
op(map_get_1000, M) -> maps:get(777, M);
op(map_put_8, M) -> M#{9 => x};
op(map_put_1000, M) -> M#{1001 => x};
op(map_update_8, M) -> M#{5 := x};
op(map_find_1000, M) -> maps:find(777, M);
op(map_from_list_32, L) -> maps:from_list(L);
op(map_from_list_1000, L) -> maps:from_list(L);
op(map_keys_8, M) -> maps:keys(M);
op(map_keys_1000, M) -> maps:keys(M);
op(map_to_list_1000, M) -> maps:to_list(M);
op(map_merge_100, {A, B}) -> maps:merge(A, B);
op(map_match_8, #{3 := V}) -> V;
op(ets_insert_set, T) -> ets:insert(T, {5, 5, ok});
op(ets_lookup_set, T) -> ets:lookup(T, 777);
op(ets_lookup_oset, T) -> ets:lookup(T, 777);
op(ets_lookup_element, T) -> ets:lookup_element(T, 777, 3);
op(ets_lookup_named, T) -> ets:lookup(T, 777);
op(ets_insert_named, T) -> ets:insert(T, {5, 5, ok});
op(ets_update_counter_named, T) -> ets:update_counter(T, 7, 1);
op(ets_update_counter, T) -> ets:update_counter(T, 7, 1);
op(ets_delete_insert, T) -> ets:delete(T, 9), ets:insert(T, {9, 9, ok});
op(ets_select_100, T) -> ets:select(T, [{{'$1', '_', '_'}, [{'<', '$1', 100}], ['$1']}]);
op(ets_match_object_100, T) -> ets:match_object(T, {'_', 50, '_'});
op(bin_build_32, _) -> X = erlang:unique_integer([positive]), <<X:32, 7:8, X:16>>;
op(bin_match_parse, <<Len:32, Tag:8, Rest/binary>>) -> {Len, Tag, byte_size(Rest)};
op(bin_part, B) -> binary_part(B, 3, 8);
op(bin_copy_1k, B) -> binary:copy(B);
op(bin_match_1k, B) -> binary:match(B, <<"zz">>);
op(bin_to_list_1k, B) -> binary_to_list(B);
op(list_to_bin_1k, L) -> list_to_binary(L);
op(iolist_to_bin_nested, L) -> iolist_to_binary(L);
op(iolist_size_nested, L) -> iolist_size(L);
op(bin_concat_append, _) -> lists:foldl(fun(I, Acc) -> <<Acc/binary, I:8>> end, <<>>, [1, 2, 3, 4, 5, 6, 7, 8]);
op(t2b_small, _) -> term_to_binary({ok, 42, [a, b]});
op(t2b_1k, T) -> term_to_binary(T);
op(b2t_small, B) -> binary_to_term(B);
op(b2t_1k, B) -> binary_to_term(B);
op(phash2_small, _) -> erlang:phash2({ok, 42, [a, b]});
op(phash2_1k, T) -> erlang:phash2(T);
op(ext_size_1k, T) -> erlang:external_size(T);
op(atom_to_list, A) -> atom_to_list(A);
op(list_to_existing_atom, S) -> list_to_existing_atom(S);
op(integer_to_list, I) -> integer_to_list(I);
op(binary_to_integer, B) -> binary_to_integer(B);
op(float_to_binary, _) -> float_to_binary(3.14159, [{decimals, 4}]);
op(bignum_mul, X) -> X * X;
op(float_arith, F) -> (F * 2.25 + 0.75) / 1.125;
op(setelement_10, T) -> setelement(5, T, x);
op(element_10, T) -> element(7, T);
op(record_update, R) -> R#r{b = 5};
op(fun_call, _) -> F = fun(X) -> X + 1 end, F(1);
op(apply_mfa, _) -> M = lists, M:reverse([1, 2, 3]);
op(erlang_apply, _) -> erlang:apply(lists, reverse, [[1, 2, 3]]);
op(try_throw, _) -> try throw(x) catch throw:x -> ok end;
op(catch_error, _) -> catch error(badarg);
op(function_exported, _) -> erlang:function_exported(lists, reverse, 1);
%% Fetch key 50 from a prebuilt 100-entry dict.
op(dict_get_all, D) -> dict:fetch(50, D);
%% Inspect the arity of a prebuilt unary function.
op(fun_info_arity, F) -> erlang:fun_info(F, arity);
%% Catch the exit exception raised by exit/1.
op(exit_try, _) -> try exit(x) catch exit:_ -> ok end;
%% Catch the error exception raised with an explicit stacktrace.
op(raise3, _) -> try erlang:raise(error, x, []) catch _:_ -> ok end;
%% Send one message to a benchmark-owned sink process.
op(erlang_send2, P) -> erlang:send(P, msg);
%% Purge the old instance, then load a 40-function module again (prepare + finish).
op(gen_tcp_send_recv, {C, S, _}) ->
    ok = gen_tcp:send(C, <<0:512>>), {ok, <<0:512>>} = gen_tcp:recv(S, 64);
op(code_load, {M, Bin}) ->
    _ = erlang:check_old_code(M) andalso erlang:purge_module(M),
    ok = erlang:finish_loading([erlang:prepare_loading(M, Bin)]);
op(io_format_small, _) -> io_lib:format("~p ~s ~b", [{a, 1}, "str", 42]);
op(string_split, S) -> string:split(S, ",", all);
op(unicode_chars_to_bin, S) -> unicode:characters_to_binary(S);
op(self_send_recv, _) -> self() ! m, receive m -> ok end;
op(ping_atom, P) -> P ! {self(), ping}, receive ping -> ok end;
op(ping_tuple, P) -> P ! {self(), {ping, 1, ok}}, receive {ping, 1, ok} -> ok end;
op(ping_list_100, P) -> P ! {self(), lists:seq(1, 100)}, receive [_ | _] -> ok end;
op(spawn_exit, _) -> spawn(fun() -> ok end);
op(spawn_monitor_down, _) -> {_, R} = spawn_monitor(fun() -> ok end), receive {'DOWN', R, _, _, _} -> ok end;
op(link_unlink, P) -> link(P), unlink(P);
op(monitor_demonitor, P) -> R = monitor(process, P), demonitor(R);
op(make_ref, _) -> make_ref();
op(selective_recv_10, _) ->
    [self() ! {n, I} || I <- [1, 2, 3, 4, 5, 6, 7, 8, 9]], self() ! last,
    receive last -> ok end, [receive {n, I} -> ok end || I <- [1, 2, 3, 4, 5, 6, 7, 8, 9]];
op(send_after_cancel, _) -> erlang:cancel_timer(erlang:send_after(10000, self(), x));
op(gen_server_call, P) -> gen_server:call(P, ping);
op(process_info_msgq, P) -> process_info(P, message_queue_len).
