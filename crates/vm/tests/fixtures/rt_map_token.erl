-module(rt_map_token).
-export([cases/0, run/1, id/1, upd/2]).
-export([undefined_lambda/3, undefined_function/3]).
-export([store_then_tail_call/0, verified_then_wrapped/0, nested_same_fun/0, fold_result_refolded/0,
         captured_iterated/0, literal_unchanged/0, clause_stacktrace/0, gc_between/0,
         save_calls/0, return_trace/0, reload_mid_fold/0, error_handler_args/0,
         hibernate_in_fun/0]).
-export([recv_token/0, apply_fun/0, fold_over_token/0, throw_after_update/0,
         bif_returns_arg/0, nif_returns_arg/0, iterator_unchanged/0, pdict_ets_acc/0,
         acc_returned_old/0, stats_fold_shapes/0, loop_site_handoff/0,
         trace_keeps_argument/0, fold_in_refused_fun/0, refused_fun_runs_loop/0,
         assoc_pairs_fold/0, out_of_line_raise/0]).
-export([upd_thread/3, two_sites/4, tka_own/2, tka_thread/3, tka_put/3]).

%% Counter-examples to the per-process map token (`uniq_map`): a linear fun (a lambda that
%% updates its accumulator and returns it) called from a threading site (lists:foldl/3,
%% maps:fold/3, a self-recursive function handing a fun's result back to itself) may update
%% the accumulator in place when it is the token. Each case reaches the accumulator from
%% somewhere else while that can happen (pdict, ETS, a message, a stack trace, a trace
%% message, a fun environment, an error handler, an iterator, a BIF or NIF result that is the
%% argument itself) and returns every version it holds. erl 29.1.1 decides every value;
%% erts_debug:same/2 pins the identities erl_map.c keeps.

cases() ->
    [store_then_tail_call, verified_then_wrapped, nested_same_fun, fold_result_refolded, captured_iterated,
     literal_unchanged, clause_stacktrace, gc_between, save_calls, return_trace,
     reload_mid_fold, error_handler_args, hibernate_in_fun, recv_token, apply_fun,
     fold_over_token, throw_after_update, bif_returns_arg, nif_returns_arg,
     iterator_unchanged, pdict_ets_acc, acc_returned_old, stats_fold_shapes,
     loop_site_handoff, trace_keeps_argument, fold_in_refused_fun, refused_fun_runs_loop,
     assoc_pairs_fold, out_of_line_raise].

run(Case) ->
    Parent = self(),
    {Pid, Mon} = spawn_monitor(fun() -> Parent ! {self(), result, ?MODULE:Case()} end),
    receive
        {Pid, result, R} -> receive {'DOWN', Mon, _, _, _} -> ok end, {R, []};
        {'DOWN', Mon, _, _, Reason} -> {crashed, Reason}
    after 60000 -> exit(Pid, kill), timeout
    end.

id(X) -> X.

upd(X, A) -> A#{X rem 3 => X}.

flat(N) -> maps:from_list([{K, K * 10} || K <- lists:seq(1, N)]).

layout(M) -> {map_size(M), erts_debug:flat_size(M), lists:sort(maps:to_list(M))}.

pd(Tag) -> [{K, layout(V)} || {{T, K}, V} <- lists:sort(get()), T =:= Tag].

%% A user threading site: the fun's result is the next accumulator.
thread(_F, [], A) -> A;
thread(F, [H | T], A) -> thread(F, T, F(H, A)).

%% A threading site that calls a hook before each call of the fun.
thread_hook(_F, _H, [], A) -> A;
thread_hook(F, H, [X | T], A) -> H(X), thread_hook(F, H, T, F(X, A)).

%% 1. A fun that stores the accumulator, then tail-calls a linear fun: the linear fun returns
%% to the threading site of the storing fun.
store_then_tail_call() ->
    G = fun(X, A) -> A#{X rem 3 => X} end,
    F = fun(X, A) -> put({stc, X}, A), G(X, A) end,
    R = lists:foldl(F, flat(3), lists:seq(1, 8)),
    R2 = thread(F, lists:seq(10, 14), R),
    H = fun(X, A) -> put({stc2, X}, A), A end,
    K = fun(X, A) -> A1 = A#{X rem 3 => -X}, H(X, A1) end,
    R3 = lists:foldl(K, R2, lists:seq(20, 25)),
    [{r, layout(R)}, {r2, layout(R2)}, {r3, layout(R3)}, {pd, pd(stc)}, {pd2, pd(stc2)}].

%% A successful caller check must expire at the end of the first fold. The same lists
%% sites then call a wrapper that preserves each input and tail-calls the same lambda.
verified_then_wrapped() ->
    G = fun(X, A) -> A#{1 := X} end,
    Seed = flat(1),
    Verified = lists:foldl(G, Seed, [1, 2, 3]),
    F = fun(X, A) -> put({vtw, X}, A), G(X, A) end,
    Result = lists:foldl(F, Verified, [4, 5, 6]),
    [{seed, layout(Seed)}, {verified, layout(Verified)}, {result, layout(Result)}, {pd, pd(vtw)}].

%% 2. The same fun folds the accumulator of an outer fold of itself, and two folds start from
%% one map.
nested_same_fun() ->
    F = fun(X, A) -> A#{X rem 5 => X} end,
    Seed = flat(4),
    Outer = lists:foldl(fun(Y, O) -> F(Y * 100, lists:foldl(F, O, [Y, Y + 1])) end,
                        Seed, lists:seq(1, 6)),
    Alias = lists:foldl(fun(Y, O) ->
                                I1 = lists:foldl(F, O, [Y]),
                                I2 = lists:foldl(F, O, [Y + 50]),
                                maps:merge(I1, I2#{{i2, Y} => true})
                        end, Seed, lists:seq(1, 5)),
    Rec = fun Self(X, A) when X > 0 ->
                  A1 = A#{X => X},
                  B = lists:foldl(Self, A, [X - 1]),
                  maps:merge(B, A1);
              Self(_, A) ->
                  A#{zero => true}
          end,
    Recur = lists:foldl(Rec, Seed, [3, 2]),
    [{outer, layout(Outer)}, {alias, layout(Alias)}, {recur, layout(Recur)},
     {seed, layout(Seed)}].

%% 3. A fold's result is folded again while it is still held.
fold_result_refolded() ->
    F = fun(X, A) -> A#{X rem 4 => X} end,
    R1 = lists:foldl(F, flat(4), lists:seq(1, 10)),
    R2 = lists:foldl(F, R1, lists:seq(20, 30)),
    R3 = maps:fold(fun(K, V, A) -> A#{K => V + 1} end, R2, R1),
    R4 = thread(F, lists:seq(40, 44), R3),
    R5 = thread(F, lists:seq(50, 54), R3),
    R6 = lists:foldl(F, R5, []),
    [{versions, [layout(M) || M <- [R1, R2, R3, R4, R5, R6]]},
     {zero_trip_same, erts_debug:same(R5, R6)}].

%% 4. The accumulator is captured by the fun and is the map being iterated.
captured_iterated() ->
    M = lists:foldl(fun(X, A) -> A#{X => X * 3} end, #{}, lists:seq(1, 6)),
    G = fun(K, V, A) -> A#{K => V + maps:get(K, M) + map_size(M)} end,
    R = maps:fold(G, M, M),
    H = fun(X, A) -> A#{X => maps:get(X, M) + 1} end,
    R2 = lists:foldl(H, M, lists:sort(maps:keys(M))),
    Big = maps:from_list([{K, K} || K <- lists:seq(1, 40)]),
    RB = maps:fold(fun(K, V, A) -> A#{K => V + maps:get(K, Big)} end, Big, Big),
    [{m, layout(M)}, {r, layout(R)}, {r2, layout(R2)}, {big, layout(Big)}, {rb, layout(RB)}].

%% 5. A literal accumulator, updated with unchanged and with changed values.
literal_unchanged() ->
    Seed = lit(),
    Same = lists:foldl(fun(_, A) -> A#{a => 1} end, Seed, lists:seq(1, 5)),
    SameExact = lists:foldl(fun(_, A) -> A#{b := 2} end, Seed, lists:seq(1, 5)),
    Changed = lists:foldl(fun(X, A) -> A#{a => X} end, Seed, lists:seq(1, 5)),
    Exact = lists:foldl(fun(X, A) -> A#{b := X} end, Seed, lists:seq(1, 5)),
    Back = lists:foldl(fun(X, A) -> A#{a => X rem 2} end, Seed, lists:seq(1, 4)),
    [{same, layout(Same)}, {same_is_seed, erts_debug:same(Same, Seed)},
     {same_exact_is_seed, erts_debug:same(SameExact, Seed)},
     {changed, layout(Changed)}, {exact, layout(Exact)}, {back, layout(Back)},
     {seed, layout(Seed)}, {lit, layout(lit())}].

lit() -> #{a => 1, b => 2}.

%% 6. function_clause in the fun; the accumulator is taken from the stack trace and reused.
clause_stacktrace() ->
    F = fun(X, A) when X < 5 -> A#{X rem 2 => X} end,
    A = try lists:foldl(F, flat(3), lists:seq(1, 8))
        catch error:function_clause:St -> [{_, _, [5, Acc], _} | _] = St, Acc
        end,
    R = lists:foldl(fun(X, M) -> M#{X rem 3 => -X} end, A, lists:seq(1, 6)),
    G = fun(X, M) when X =/= 3 -> M#{X rem 3 => X} end,
    B = try thread(G, lists:seq(1, 5), R)
        catch error:function_clause:St2 -> [{_, _, [3, AccB], _} | _] = St2, AccB
        end,
    RB = thread(fun(X, M) -> M#{X rem 3 => {b, X}} end, lists:seq(1, 4), B),
    [{a, layout(A)}, {r, layout(R)}, {b, layout(B)}, {rb, layout(RB)}].

%% 7. Collections between iterations and between an update and the return.
gc_between() ->
    F = fun(X, A) -> X rem 2 =:= 0 andalso erlang:garbage_collect(), A#{X rem 4 => X} end,
    Keep = flat(3),
    R = lists:foldl(F, Keep, lists:seq(1, 12)),
    G = fun(X, A) ->
                A1 = A#{X rem 4 => X},
                erlang:garbage_collect(self(), [{type, minor}]),
                A1#{X rem 4 => -X}
        end,
    R2 = thread(G, lists:seq(1, 6), R),
    Thr = gc_thread(F, lists:seq(1, 10), Keep),
    [{keep, layout(Keep)}, {r, layout(R)}, {r2, layout(R2)}, {thr, layout(Thr)}].

gc_thread(_F, [], A) -> A;
gc_thread(F, [H | T], A) -> erlang:garbage_collect(), gc_thread(F, T, F(H, A)).

%% 8. process_flag(save_calls): fun calls go through the save-calls dispatch.
save_calls() ->
    {_, Mon} = spawn_monitor(
                 fun() ->
                         process_flag(save_calls, 30),
                         F = fun(X, A) -> A#{X rem 3 => X} end,
                         Keep = flat(2),
                         R = lists:foldl(F, Keep, lists:seq(1, 10)),
                         R2 = thread(F, lists:seq(1, 5), R),
                         {last_calls, L} = process_info(self(), last_calls),
                         exit({done, [layout(Keep), layout(R), layout(R2)],
                               [C || {lists, _, _} = C <- L]})
                 end),
    receive {'DOWN', Mon, _, _, {done, Values, Calls}} -> [{values, Values}, {calls, Calls}] end.

%% 9. return_trace on the fun: its return goes through the trace frame.
return_trace() ->
    Parent = self(),
    Tracer = spawn(fun() -> collect([]) end),
    {Pid, Mon} = spawn_monitor(fun() -> receive go -> ok end, exit({done, rtr_run()}) end),
    1 = erlang:trace(Pid, true, [call, {tracer, Tracer}]),
    1 = erlang:trace_pattern({?MODULE, '-rtr_fun/0-fun-0-', 2},
                             [{'_', [], [{return_trace}]}], [local]),
    Pid ! go,
    R = receive {'DOWN', Mon, _, _, {done, R0}} -> R0 end,
    Ref = erlang:trace_delivered(Pid),
    receive {trace_delivered, Pid, Ref} -> ok end,
    erlang:trace_pattern({?MODULE, '-rtr_fun/0-fun-0-', 2}, false, [local]),
    Tracer ! {collect, Parent},
    Events = receive {Tracer, Es} -> Es end,
    Norm = [case E of
                {trace, Pid, call, {?MODULE, _, [X, M]}} -> {call, X, layout(M)};
                {trace, Pid, return_from, {?MODULE, _, 2}, M} -> {return, layout(M)};
                {trace, _, Kind, _} -> {other, Kind};
                {trace, _, Kind, _, _} -> {other, Kind}
            end || E <- Events],
    [{r, R}, {events, Norm}].

rtr_fun() -> fun(X, A) -> A#{X rem 3 => X} end.

rtr_run() ->
    F = rtr_fun(),
    Keep = flat(2),
    R = lists:foldl(F, Keep, lists:seq(1, 6)),
    R2 = thread(F, lists:seq(7, 9), R),
    [layout(Keep), layout(R), layout(R2)].

collect(Acc) ->
    receive
        {collect, P} -> P ! {self(), lists:reverse(Acc)};
        E -> collect([E | Acc])
    end.

%% 10. Reload and purge of the fun's module and of a user threading site mid-fold.
reload_mid_fold() ->
    Mod = rt_map_token_dyn,
    load_dyn(Mod, 1),
    Self = self(),
    Hook = fun(4) ->
                   load_dyn(Mod, 2),
                   Self ! {soft_purge_mid, code:soft_purge(Mod)};
              (_) ->
                   ok
           end,
    F1 = Mod:mk(Hook),
    Keep = flat(2),
    Fold = lists:foldl(F1, Keep, lists:seq(1, 8)),
    P1 = receive {soft_purge_mid, A} -> A end,
    load_dyn(Mod, 3),
    F3 = Mod:mk(Hook),
    Ext = Mod:ext_thread(F3, lists:seq(1, 8), Fold),
    P2 = receive {soft_purge_mid, B} -> B end,
    load_dyn(Mod, 5),
    Hook2 = fun(3) -> load_dyn(Mod, 6), Self ! {soft_purge_loc, code:soft_purge(Mod)};
               (_) -> ok
            end,
    Loc = Mod:loc_thread(Mod:mk(Hook2), lists:seq(1, 6), Ext),
    P3 = receive {soft_purge_loc, C} -> C end,
    P4 = code:soft_purge(Mod),
    code:delete(Mod),
    P5 = code:purge(Mod),
    [{keep, layout(Keep)}, {fold, layout(Fold)}, {ext, layout(Ext)}, {loc, layout(Loc)},
     {purges, [P1, P2, P3, P4, P5]}].

load_dyn(Mod, V) ->
    Src = "-module(rt_map_token_dyn).\n"
          "-export([version/0, mk/1, ext_thread/3, loc_thread/3]).\n"
          "version() -> " ++ integer_to_list(V) ++ ".\n"
          "mk(H) -> fun(X, A) -> H(X), A#{X rem 3 => {version(), X}} end.\n"
          "ext_thread(_F, [], A) -> A;\n"
          "ext_thread(F, [H | T], A) ->\n"
          "    rt_map_token_dyn:ext_thread(F, T, F(H, A)).\n"
          "loc_thread(_F, [], A) -> A;\n"
          "loc_thread(F, [H | T], A) -> loc_thread(F, T, F(H, A)).\n",
    {module, Mod} = code:load_binary(Mod, "rt_map_token_dyn.erl", compile_src(Src)),
    ok.

compile_src(Src) ->
    {ok, Toks, _} = erl_scan:string(Src),
    {ok, _, Bin} = compile:forms(split_forms(Toks, [], []), []),
    Bin.

split_forms([], [], Acc) -> lists:reverse(Acc);
split_forms([{dot, _} = Dot | Rest], Cur, Acc) ->
    {ok, Form} = erl_parse:parse_form(lists:reverse([Dot | Cur])),
    split_forms(Rest, [], [Form | Acc]);
split_forms([T | Rest], Cur, Acc) -> split_forms(Rest, [T | Cur], Acc).

%% 11. A replaced error handler keeps the arguments of a call to an unloaded fun (the
%% accumulator among them), has the module loaded again and applies the fun. Another process
%% loads and unloads rt_map_token_eh, so nothing but the handler runs in between.
error_handler_args() ->
    {_, Mon} = spawn_monitor(
                 fun() ->
                         Src = "-module(rt_map_token_eh).\n"
                               "-export([mk/0]).\n"
                               "mk() -> fun(X, A) -> A#{X rem 2 + 1 => {eh, X}} end.\n",
                         Bin = compile_src(Src),
                         put(eh_loader, spawn_link(fun() -> eh_loader(Bin) end)),
                         eh_code(load),
                         G = rt_map_token_eh:mk(),
                         put(eh_args, []),
                         %% Unloaded before the call at 3: the accumulator G's call at 2
                         %% returned reaches the handler.
                         H = fun(3) -> eh_code(unload); (_) -> false end,
                         Keep = flat(2),
                         process_flag(error_handler, ?MODULE),
                         R = thread_hook(G, H, lists:seq(1, 6), Keep),
                         process_flag(error_handler, error_handler),
                         exit({done, [{keep, layout(Keep)}, {r, layout(R)},
                                      {args, [{I, layout(M)} || [I, M] <- get(eh_args)]}]})
                 end),
    receive {'DOWN', Mon, _, _, {done, Values}} -> Values end.

eh_code(Op) ->
    get(eh_loader) ! {Op, self()},
    receive {eh_loader, Op} -> true end.

eh_loader(Bin) ->
    receive
        {Op, From} ->
            eh_op(Op, Bin),
            From ! {eh_loader, Op},
            eh_loader(Bin)
    end.

eh_op(load, Bin) ->
    {module, _} = code:load_binary(rt_map_token_eh, "rt_map_token_eh.erl", Bin);
eh_op(unload, _Bin) ->
    true = code:delete(rt_map_token_eh),
    false = code:purge(rt_map_token_eh).

undefined_lambda(rt_map_token_eh, Fun, Args) ->
    put(eh_args, [Args | get(eh_args)]),
    eh_code(load),
    R = erlang:apply(Fun, Args),
    eh_code(unload),
    R;
undefined_lambda(Module, Fun, Args) ->
    error_handler:undefined_lambda(Module, Fun, Args).

undefined_function(Module, Function, Args) ->
    error_handler:undefined_function(Module, Function, Args).

%% 12. erlang:hibernate/0 from inside the fun, before and after its update.
hibernate_in_fun() ->
    Parent = self(),
    {Pid, Mon} = spawn_monitor(
                   fun() ->
                           F = fun(X, A) -> X =:= 3 andalso hib(Parent), A#{X rem 2 => X} end,
                           Keep = flat(2),
                           R = lists:foldl(F, Keep, lists:seq(1, 6)),
                           G = fun(X, A) -> A1 = A#{X rem 2 => -X}, X =:= 2 andalso hib(Parent), A1 end,
                           R2 = thread(G, lists:seq(1, 4), R),
                           exit({done, [layout(Keep), layout(R), layout(R2)]})
                   end),
    receive {hibernating, Pid} -> Pid ! wake end,
    receive {hibernating, Pid} -> Pid ! wake end,
    receive {'DOWN', Mon, _, _, {done, L}} -> L end.

hib(Parent) ->
    Parent ! {hibernating, self()},
    erlang:hibernate(),
    receive wake -> true end.

%% Own attacks ------------------------------------------------------------------------------

%% The accumulator is sent to the process itself, during and between updates.
recv_token() ->
    F = fun(X, A) -> A1 = A#{X rem 3 => X}, self() ! {acc, X, A1}, A1 end,
    R = lists:foldl(F, flat(2), lists:seq(1, 6)),
    Got = [receive {acc, X, M} -> {X, layout(M)} end || X <- lists:seq(1, 6)],
    G = fun(X, A) -> self() ! {acc2, A}, receive {acc2, M} -> M#{X rem 3 => X} end end,
    R2 = lists:foldl(G, R, lists:seq(1, 5)),
    H = fun(X, A) -> self() ! {acc3, X, A}, A#{X rem 3 => {h, X}} end,
    R3 = thread(H, lists:seq(1, 4), R2),
    Got3 = [receive {acc3, X, M} -> {X, layout(M)} end || X <- lists:seq(1, 4)],
    [{r, layout(R)}, {got, Got}, {r2, layout(R2)}, {r3, layout(R3)}, {got3, Got3}].

%% The fun is called through erlang:apply/2,3 instead of a fun call.
apply_fun() ->
    F = fun(X, A) -> A#{X rem 3 => X} end,
    Keep = flat(2),
    R1 = apply_thread(F, lists:seq(1, 6), Keep),
    R2 = lists:foldl(fun(X, A) -> erlang:apply(F, ?MODULE:id([X, A])) end, R1,
                     lists:seq(7, 9)),
    R3 = lists:foldl(fun(X, A) -> erlang:apply(?MODULE, upd, ?MODULE:id([X, A])) end, R2,
                     lists:seq(10, 12)),
    R4 = lists:foldl(fun ?MODULE:upd/2, R3, lists:seq(13, 15)),
    [{versions, [layout(M) || M <- [Keep, R1, R2, R3, R4]]}].

apply_thread(_F, [], A) -> A;
apply_thread(F, [H | T], A) -> apply_thread(F, T, erlang:apply(F, ?MODULE:id([H, A]))).

%% maps:fold/3 over the map that is also its accumulator, built in place just before.
fold_over_token() ->
    M1 = #{a => id(1), b => id(2), c => id(3)},
    M2 = M1#{d => id(4)},
    R = maps:fold(fun(K, V, A) -> A#{K => V * 10} end, M2, M2),
    L = lists:foldl(fun(X, A) -> A#{X => X} end, #{}, lists:seq(1, 5)),
    R2 = maps:fold(fun(K, V, A) -> A#{K => V + map_size(A)} end, L, L),
    H = lists:foldl(fun(X, A) -> A#{X => X} end, #{}, lists:seq(1, 40)),
    RH = maps:fold(fun(K, V, A) -> A#{K => V + maps:get(K, A)} end, H, H),
    [{m1, layout(M1)}, {m2, layout(M2)}, {r, layout(R)}, {l, layout(L)}, {r2, layout(R2)},
     {h, layout(H)}, {rh, layout(RH)}].

%% An exception between an update and the return; the thrown map is folded again.
throw_after_update() ->
    F = fun(X, A) -> A1 = A#{X rem 3 => X}, X =:= 5 andalso throw({stop, A1}), A1 end,
    Thrown = try lists:foldl(F, flat(2), lists:seq(1, 8)) catch throw:{stop, M} -> M end,
    R = lists:foldl(fun(X, A) -> A#{X rem 3 => -X} end, Thrown, lists:seq(1, 6)),
    E = fun(X, A) -> A1 = A#{X rem 3 => X}, X =:= 4 andalso error({bad, A1}), A1 end,
    {Err, St} = try thread(E, lists:seq(1, 6), R) of
                    _ -> {none, none}
                catch error:{bad, M2}:S -> {M2, [Args || {_, _, Args, _} <- S, is_list(Args)]}
                end,
    R2 = thread(fun(X, A) -> A#{X rem 3 => {again, X}} end, lists:seq(1, 6), Err),
    [{thrown, layout(Thrown)}, {r, layout(R)}, {err, layout(Err)}, {st, St},
     {r2, layout(R2)}].

%% BIFs that return their argument (maps:merge/2 with an empty map, maps:remove/2 of a
%% missing key, maps:put/3 and maps:update/3 with the value already there, an exported
%% identity function) while the argument is also kept.
bif_returns_arg() ->
    Seed = maps:from_list([{k0, 0} | [{K, K} || K <- lists:seq(1, 3)]]),
    Funs = [{merge_r, fun(X, A) -> B = maps:merge(A, #{}), put({merge_r, X}, A), B#{k0 => X} end},
            {merge_l, fun(X, A) -> B = maps:merge(#{}, A), put({merge_l, X}, A), B#{k0 => X} end},
            {remove, fun(X, A) -> B = maps:remove(nokey, A), put({remove, X}, A), B#{k0 => X} end},
            {put_same, fun(X, A) -> B = maps:put(k0, 0, A), put({put_same, X}, A), B#{k0 => X} end},
            {update_same,
             fun(X, A) -> B = maps:update(k0, 0, A), put({update_same, X}, A), B#{k0 => X} end},
            {update_with,
             fun(X, A) ->
                     B = maps:update_with(k0, fun(V) -> V end, A),
                     put({update_with, X}, A),
                     B#{k0 => X}
             end},
            {merge_self, fun(X, A) -> B = maps:merge(A, A), put({merge_self, X}, A), B#{k0 => X} end},
            {id, fun(X, A) -> B = ?MODULE:id(A), put({id, X}, A), B#{k0 => X} end},
            {max, fun(X, A) -> B = max(A, A), put({max, X}, A), B#{k0 => X} end}],
    [{Name, layout(lists:foldl(F, Seed, lists:seq(10, 14))), pd(Name)} || {Name, F} <- Funs]
        ++ [{same, [erts_debug:same(maps:merge(Seed, #{}), Seed),
                    erts_debug:same(maps:merge(#{}, Seed), Seed),
                    erts_debug:same(maps:remove(nokey, Seed), Seed),
                    erts_debug:same(maps:put(k0, 0, Seed), Seed),
                    erts_debug:same(maps:update(k0, 0, Seed), Seed),
                    erts_debug:same(maps:merge(Seed, Seed), Seed)]}].

%% A NIF that returns its argument (enif_make_map_put with the value already there).
nif_returns_arg() ->
    Seed = maps:from_list([{k0, 0}, {1, 1}]),
    F = fun(X, A) ->
                {ok, V} = rt_corpus_nif:map_get(A, k0),
                B = rt_corpus_nif:map_put(A, k0, V),
                put({nif, X}, A),
                B#{1 => X}
        end,
    R = lists:foldl(F, Seed, lists:seq(1, 5)),
    G = fun(X, A) -> A1 = A#{1 => -X}, rt_corpus_nif:map_put(A1, k0, 0) end,
    R2 = thread(G, lists:seq(1, 5), R),
    H = fun(X, A) -> B = rt_corpus_nif:map_put(A, k0, 0), put({nif_h, X}, B), B#{1 => {h, X}} end,
    R3 = thread(H, lists:seq(1, 4), R2),
    [{r, layout(R)}, {pd, pd(nif)}, {r2, layout(R2)}, {r3, layout(R3)}, {pd_h, pd(nif_h)},
     {same, erts_debug:same(rt_corpus_nif:map_put(Seed, k0, 0), Seed)}].

%% An iterator of the accumulator (maps:iterator/1, maps:next/1) consumed after its update.
iterator_unchanged() ->
    F = fun(X, A) ->
                It = maps:iterator(A, ordered),
                A1 = A#{X rem 3 => -X},
                put({it, X}, iter_list(maps:next(It))),
                A1
        end,
    R = lists:foldl(F, flat(3), lists:seq(1, 6)),
    G = fun(X, A) -> A1 = A#{X rem 3 => X}, put({it2, X}, maps:iterator(A1, ordered)), A1 end,
    R2 = thread(G, lists:seq(1, 4), R),
    [{r, layout(R)}, {it, [{K, V} || {{it, K}, V} <- lists:sort(get())]}, {r2, layout(R2)},
     {it2, [{K, iter_list(maps:next(I))} || {{it2, K}, I} <- lists:sort(get())]}].

iter_list(none) -> [];
iter_list({K, V, I}) -> [{K, V} | iter_list(maps:next(I))].

%% A fun that stores its accumulator, before or after its update, in the process dictionary
%% or ETS and returns it.
pdict_ets_acc() ->
    T = ets:new(pea, [public, ordered_set]),
    F = fun(X, A) -> put({pd_in, X}, A), A#{X rem 3 => X} end,
    G = fun(X, A) -> A1 = A#{X rem 3 => X}, put({pd_out, X}, A1), A1 end,
    E = fun(X, A) -> A1 = A#{X rem 3 => {e, X}}, true = ets:insert(T, {X, A1}), A1 end,
    P = fun(X, A) -> persistent_term:put({?MODULE, X}, A), A#{X rem 3 => {p, X}} end,
    R1 = lists:foldl(F, flat(2), lists:seq(1, 6)),
    R2 = lists:foldl(G, R1, lists:seq(7, 10)),
    R3 = thread(E, lists:seq(11, 14), R2),
    R4 = lists:foldl(P, R3, lists:seq(15, 17)),
    Pt = [{X, layout(persistent_term:get({?MODULE, X}))} || X <- lists:seq(15, 17)],
    [persistent_term:erase({?MODULE, X}) || X <- lists:seq(15, 17)],
    [{versions, [layout(M) || M <- [R1, R2, R3, R4]]}, {pd_in, pd(pd_in)}, {pd_out, pd(pd_out)},
     {ets, [{X, layout(M)} || {X, M} <- ets:tab2list(T)]}, {pt, Pt}].

%% A fun that returns its old accumulator after updating it, or an update of a map it captured.
acc_returned_old() ->
    Cap = flat(3),
    F = fun(X, A) ->
                A1 = A#{X rem 2 => X},
                try X = 3, A1 catch error:{badmatch, _} -> A end
        end,
    R = lists:foldl(F, flat(2), lists:seq(1, 6)),
    G = fun(X, _A) when X rem 2 =:= 0 -> Cap#{X rem 2 => {cap, X}};
           (X, A) -> A#{X rem 2 => X}
        end,
    R2 = thread(G, lists:seq(1, 6), R),
    H = fun(X, A) -> case X of 3 -> Cap; _ -> A#{X rem 2 => {h, X}} end end,
    R3 = thread(H, lists:seq(1, 6), R2),
    [{r, layout(R)}, {r2, layout(R2)}, {r3, layout(R3)}, {cap, layout(Cap)}].

%% The running-statistics accumulator: a literal seed matched in the fun head, `min`/`max`, a
%% named fun (`fun stats_step/2`, a linear fun that is also called directly), an inline lambda,
%% and maps:fold/3 through a lambda that calls either. The seed, a version stored by a direct
%% call between fold steps and a version a second fold starts from keep their values.
stats_step(X, #{n := N, sum := S, min := Mi, max := Ma} = Acc) ->
    Acc#{n := N + 1, sum := S + X, min := min(Mi, X), max := max(Ma, X)}.

stats_fold_shapes() ->
    Seed = #{n => 0, sum => 0, min => infinity, max => 0},
    L = [(I * 7919) rem 1000 || I <- lists:seq(1, 300)],
    M = maps:from_list([{K, K * 2} || K <- L]),
    Inline = fun(X, #{n := N, sum := S, min := Mi, max := Ma} = Acc) ->
                     Acc#{n := N + 1, sum := S + X, min := min(Mi, X), max := max(Ma, X)}
             end,
    Named = lists:foldl(fun stats_step/2, Seed, L),
    Inl = lists:foldl(Inline, Seed, L),
    Kept = lists:foldl(fun(X, A) -> put({stats, X}, stats_step(X, A)), stats_step(-X, A) end,
                       Seed, lists:sublist(L, 20)),
    MCall = maps:fold(fun(_, V, A) -> stats_step(V, A) end, Seed, M),
    MInl = maps:fold(fun(_, V, A) -> Inline(V, A) end, Seed, M),
    Mid = lists:foldl(fun stats_step/2, Seed, lists:sublist(L, 10)),
    Again = lists:foldl(fun stats_step/2, Mid, lists:sublist(L, 11, 50)),
    [{seed, layout(Seed)}, {named, layout(Named)}, {inline, layout(Inl)}, {kept, layout(Kept)},
     {pd, pd(stats)}, {mcall, layout(MCall)}, {minl, layout(MInl)}, {mid, layout(Mid)},
     {again, layout(Again)}, {same, erts_debug:same(Named, Seed)}].

%% A loop hands a token it did not get from the site's own fun: it updated the accumulator
%% itself before the site (the update may have made its copy the token), or its two sites
%% call different funs (the first fun's checked return makes the token, the second fun gets
%% it). The fun keeps the first map it is given (and returns it, or tail-calls a linear fun
%% with it); a later update in the loop or in the linear fun must not write that map. The
%% loops are called through their exports, so the compiler does not specialise them to one
%% fun.
upd_thread(_F, [], A) -> A;
upd_thread(F, [H | T], A) -> A1 = A#{x := H}, upd_thread(F, T, F(H, A1)).

two_sites(_F, _G, [], A) -> A;
two_sites(F, G, [H | T], A) -> two_sites(F, G, T, G(H, F(H, A))).

keep_first(Tag) ->
    fun(X, A) ->
            case get({Tag, first}) of
                undefined -> put({Tag, first}, {X, A});
                _ -> ok
            end,
            A
    end.

loop_site_handoff() ->
    Lin = fun(X, A) -> A#{y := X} end,
    Tail = fun(X, A) ->
                   case get({lsh_tail, first}) of
                       undefined -> put({lsh_tail, first}, {X, A});
                       _ -> ok
                   end,
                   Lin(X, A)
           end,
    Seed = #{x => 0, y => 0},
    R1 = ?MODULE:upd_thread(keep_first(lsh_keep), lists:seq(1, 5), Seed),
    R2 = ?MODULE:upd_thread(Tail, lists:seq(1, 5), Seed),
    R3 = ?MODULE:upd_thread(Lin, lists:seq(1, 5), Seed),
    R4 = ?MODULE:two_sites(fun(X, A) -> A#{x := X} end, keep_first(lsh_two),
                           lists:seq(1, 5), Seed),
    R5 = ?MODULE:two_sites(Lin, Lin, lists:seq(1, 5), Seed),
    Kept = [{T, X, layout(M)} || T <- [lsh_keep, lsh_tail, lsh_two],
                                 {X, M} <- [get({T, first})]],
    [{r, [layout(R) || R <- [R1, R2, R3, R4, R5]]}, {kept, Kept}, {seed, layout(Seed)}].

%% A call trace match spec keeps an argument in the process: `{set_seq_token, label, '$1'}`
%% stores the term itself as the seq_trace label. The breakpoint runs it at the entry of a
%% linear fun (called from a user site and from lists:foldl/3), of a loop that updates its
%% accumulator, of a threading loop, of lists:foldl_1/3, and of maps:put/3 (traced for one
%% call of a loop whose earlier call made the token; the kept map is then updated by another
%% loop). The kept map is an earlier accumulator and must keep its value.
tka_fun() -> fun(X, A) -> A#{k := X} end.

tka_own([H | T], A) -> tka_own(T, A#{k := H});
tka_own([], A) -> A.

tka_thread(F, [H | T], A) -> tka_thread(F, T, F(H, A));
tka_thread(_F, [], A) -> A.

tka_put([H | T], A, Hook) -> Hook(H), tka_put(T, maps:put(k, H, A), Hook);
tka_put([], A, _Hook) -> A.

tka_seed() -> maps:from_list([{k, 0}, {a, 1}]).

tka_keep(Head) -> [{Head, [], [{set_seq_token, label, '$1'}]}].

tka_label() ->
    {label, L} = seq_trace:get_token(label),
    seq_trace:set_token([]),
    L.

%% `Run` in a process with call trace on, `MFA` traced with `MS` from the start when `On`.
tka(MFA, MS, On, Run) ->
    Tracer = spawn(fun() -> collect([]) end),
    {Pid, Mon} = spawn_monitor(fun() -> receive go -> ok end, exit({done, Run()}) end),
    1 = erlang:trace(Pid, true, [call, {tracer, Tracer}]),
    On andalso (1 = erlang:trace_pattern(MFA, MS, [local])),
    Pid ! go,
    R = receive {'DOWN', Mon, _, _, {done, R0}} -> R0 end,
    erlang:trace_pattern(MFA, false, [local]),
    exit(Tracer, kill),
    R.

trace_keeps_argument() ->
    Lin = tka_fun(),
    LinMfa = {?MODULE, '-tka_fun/0-fun-0-', 2},
    Kept = fun(Fold) -> fun() -> R = Fold(), [layout(R), layout(tka_label())] end end,
    L = [1, 2, 3, 4],
    PutMfa = {maps, put, 3},
    PutMs = tka_keep(['_', 2, '$1']),
    Hook = fun(2) -> 1 = erlang:trace_pattern(PutMfa, PutMs, [local]);
              (3) ->
                   erlang:trace_pattern(PutMfa, false, [local]),
                   K = tka_label(),
                   Before = layout(K),
                   R = ?MODULE:tka_own([9], K),
                   put(tka, [Before, layout(R), layout(K), erts_debug:same(R, K)]);
              (_) -> ok
           end,
    [{lin_thread, tka(LinMfa, tka_keep(['_', '$1']), true,
                      Kept(fun() -> thread(Lin, L, tka_seed()) end))},
     {lin_foldl, tka(LinMfa, tka_keep(['_', '$1']), true,
                     Kept(fun() -> lists:foldl(Lin, tka_seed(), L) end))},
     {own_loop, tka({?MODULE, tka_own, 2}, tka_keep([[3 | '_'], '$1']), true,
                    Kept(fun() -> ?MODULE:tka_own(L, tka_seed()) end))},
     {site_loop, tka({?MODULE, tka_thread, 3}, tka_keep(['_', [3 | '_'], '$1']), true,
                     Kept(fun() -> ?MODULE:tka_thread(Lin, L, tka_seed()) end))},
     {foldl_1, tka({lists, foldl_1, 3}, tka_keep(['_', '$1', [4]]), true,
                   Kept(fun() -> lists:foldl(Lin, tka_seed(), L) end))},
     {put_toggle, tka(PutMfa, PutMs, false,
                      fun() ->
                              R = ?MODULE:tka_put(L, tka_seed(), Hook),
                              [layout(R) | get(tka)]
                      end)}].

%% A linear fun its caller refuses (a wrapper in lists:foldl/3 keeps the accumulator, then
%% tail-calls it, so it returns to a site whose fun slot holds the wrapper) runs a fold of a
%% linear fun through the same site code before its own update; inner folds start from the
%% accumulator the wrapper kept.
fold_in_refused_fun() ->
    Inner = fun(Y, C) -> C#{Y rem 3 + 1 := Y} end,
    J = fun(X, A) ->
                Base = case get({fir, 4}) of undefined -> flat(3); Kept -> Kept end,
                #{1 := S} = lists:foldl(Inner, Base, [X, X + 1, X + 2]),
                A#{max => S}
        end,
    Seed = flat(3),
    R = lists:foldl(fun(X, A) -> X =:= 4 andalso put({fir, X}, A), J(X, A) end,
                    Seed, lists:seq(1, 8)),
    [{r, layout(R)}, {seed, layout(Seed)}, {pd, pd(fir)}].

%% A loop that updates its own accumulator: its return clears the token.
own_loop([H | T], M) -> own_loop(T, M#{k := H});
own_loop([], M) -> M.

%% A linear fun its caller refuses whose element runs a loop that clears the token before
%% its update; the seed and the accumulator the wrapper kept stay as they were.
refused_fun_runs_loop() ->
    J = fun(X, A) ->
                #{k := S} = own_loop([X, X + 1], #{k => 0}),
                A#{sum => S, X rem 4 => X}
        end,
    Seed = flat(2),
    R = lists:foldl(fun(X, A) -> X =:= 3 andalso put({rrl, X}, A), J(X, A) end,
                    Seed, lists:seq(1, 9)),
    [{r, layout(R)}, {seed, layout(Seed)}, {pd, pd(rrl)}].

%% A linear fun whose `=>` updates of two pairs add keys before, between and after the keys
%% the map has, or meet only keys it has; and the same fun refused by its caller, which keeps
%% each accumulator it passes on. Every kept version and the seed stay as they were.
assoc_pairs_fold() ->
    F = fun(X, A) ->
                case X rem 5 of
                    0 -> A#{a => X, z => X};
                    1 -> A#{m => X, n => X};
                    2 -> A#{b => X, c => X};
                    3 -> A#{0 => X, zz => X};
                    _ -> A#{X rem 7 => X, mm => X}
                end
        end,
    Seed = #{b => 0, c => 0, m => 0, n => 0},
    R = lists:foldl(F, Seed, lists:seq(1, 40)),
    K = lists:foldl(fun(X, A) -> put({apf, X}, A), F(X, A) end, Seed, lists:seq(1, 12)),
    [{r, layout(R)}, {k, layout(K)}, {seed, layout(Seed)}, {pd, pd(apf)}].

%% Exceptions raised by the token's paths of a linear fun's updates, which the JIT places out
%% of line: a `:=` of a key the token lacks (the in-place update), a source that is no map
%% (the copy whose caller is checked), and `maps:update/3` of a missing key (the owned BIF).
%% The reason, the fun's frame and its line must be erl's.
out_of_line_raise() ->
    Frames = fun(St) -> [{F, A, Loc} || {_, F, A, Loc} <- lists:sublist(St, 2)] end,
    Raise = fun(Fun) -> try Fun() catch error:R:St -> {R, Frames(St)} end end,
    [Raise(fun() -> lists:foldl(fun(K, A) -> A#{K := 1} end, #{a => 0, b => 0},
                                [a, b, a, c, b]) end),
     Raise(fun() -> lists:foldl(fun(K, A) -> A#{K := 1, b := 2} end, #{a => 0, b => 0},
                                [a, b, d]) end),
     Raise(fun() -> lists:foldl(fun(K, A) -> A#{K => 1} end, not_a_map, [a]) end),
     Raise(fun() -> lists:foldl(fun(K, A) -> B = maps:update(K, 1, A), B#{K => 2} end,
                                #{a => 0}, [a, a, c]) end)].
