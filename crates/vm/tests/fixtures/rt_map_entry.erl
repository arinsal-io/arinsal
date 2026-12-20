-module(rt_map_entry).
-export([cases/0, run/1, step/2]).
%% Exported, so the compiler cannot turn their fun calls into calls of the one fun it sees.
-export([lp/3, lp2/3, lp3/4, lpk/3, lpo/3, lpo2/4, lpx/4, own/2, lpt/4, keep/3, lpw/3, lp_two/4,
         e_ok/3, e_ok2/3, e_two/4, e_two_o/4, e_keep/3, e_lpk/3, e_lpo/3, e_own/3, e_lpt/4,
         e_nontail/3, e_kept_after/3, e_twice/3, e_escape/3, e_branch/3, e_update/3,
         e_wrongarg/3, e_wrong/3, e_lit/2, e_orig/2, e_two_dead/4]).

%% Counter-examples to the entry sites of the per-process map token (`uniq_map`): a function
%% that calls a fun and hands the fun's result on, in a tail call, to a linear loop of its
%% module (lists:foldl/3 calling the fun for the first element, then lists:foldl_1/3). The
%% fun's copy may be the token already there, when the loop is linear in the parameter it is
%% handed and iterates the fun that was called. Each case reaches an accumulator from somewhere
%% else while that can happen (a loop or a function that keeps what it is handed, a loop that
%% iterates another fun, a result handed on twice or to another parameter, a stack trace, a
%% trace match program) and returns every version it holds. erl 29.1.1 decides every value.

%% ---- loops -------------------------------------------------------------------------------
lp(F, A, [H | T]) -> lp(F, F(H, A), T);
lp(_, A, []) -> A.
%% linear in parameter 0, the fun is parameter 1
lp2(A, F, [H | T]) -> lp2(F(H, A), F, T);
lp2(A, _, []) -> A.
%% calls its first parameter only; the second is carried along
lp3(G, X, A, [H | T]) -> lp3(G, X, G(H, A), T);
lp3(_, X, A, []) -> {is_function(X), A}.
%% updates the value itself, carries a second fun along
lpo2(G, X, A, [H | T]) -> A1 = A#{own := H}, lpo2(G, X, G(H, A1), T);
lpo2(_, X, A, []) -> {is_function(X), A}.
%% linear in its third parameter (its own update); keeps its second and calls the fun on it
lpx(F, K, A, [H | T]) -> put(kept, [K | get(kept)]), lpx(F, F(H, K), A#{own := H}, T);
lpx(_, K, A, []) -> {K, A}.
%% keeps every accumulator it is passed: not a linear loop
lpk(F, A, [H | T]) -> put(kept, [A | get(kept)]), lpk(F, F(H, A), T);
lpk(_, A, []) -> A.
%% updates the value itself before its site (the token is cleared before the site)
lpo(F, A, [H | T]) -> A1 = A#{own := H}, lpo(F, F(H, A1), T);
lpo(_, A, []) -> A.
%% a loop with no site: only its own updates
own(A, [H | T]) -> own(A#{own := H}, T);
own(A, []) -> A.
%% two funs in turn
lpt(F, G, A, [H | T]) -> lpt(G, F, F(H, A), T);
lpt(_, _, A, []) -> A.
%% no loop: keeps its argument, then loops
keep(F, A, T) -> put(kept, [A | get(kept)]), lp(F, A, T).
%% a loop that is linear in its list, never in the accumulator it is passed last
lpw(F, [H | T], A) -> lpw(F, T, [F(H, hd(A)) | A]);
lpw(_, [], A) -> A.
lp_two(F, A, B, [H | T]) -> lp_two(F, F(H, A), B, T);
lp_two(_, A, B, []) -> {A, B}.

%% ---- entry shapes ------------------------------------------------------------------------
e_ok(F, A, [H | T]) -> lp(F, F(H, A), T);
e_ok(_, A, []) -> A.
e_ok2(F, A, [H | T]) -> lp2(F(H, A), F, T).
%% the loop is handed another fun than the one called here (which stays in the frame)
e_two(F, G, A, [H | T]) -> lp3(G, F, F(H, A), T).
e_two_o(F, G, A, [H | T]) -> lpo2(G, F, F(H, A), T).
%% the same, the fun called here dead after its call
e_two_dead(F, G, A, [H | T]) -> lp(G, F(H, A), T).
%% the result is handed to a parameter the loop is not linear in
e_wrong(F, A, [H | T]) -> lpx(F, F(H, A), A, T).
e_keep(F, A, [H | T]) -> keep(F, F(H, A), T).
e_lpk(F, A, [H | T]) -> lpk(F, F(H, A), T).
e_lpo(F, A, [H | T]) -> lpo(F, F(H, A), T).
e_own(F, A, [H | T]) -> own(F(H, A), T).
e_lpt(F, G, A, [H | T]) -> lpt(G, F, F(H, A), T).
e_nontail(F, A, [H | T]) -> R = lp(F, F(H, A), T), {done, R}.
e_kept_after(F, A, [H | T]) -> R = F(H, A), X = lp(F, R, T), {R, X}.
e_twice(F, A, [H | T]) -> R = F(H, A), lp_two(F, R, R, T).
e_escape(F, A, [H | T]) -> R = F(H, A), put(kept, [R | get(kept)]), lp(F, R, T).
e_branch(F, A, [H | T]) -> R = F(H, A), case T of [] -> R; _ -> lp(F, R, T) end.
e_update(F, A, [H | T]) -> R = F(H, A), lp(F, R#{own := H}, T).
e_wrongarg(F, A, [H | T]) -> lpw(F, T, [F(H, A)]).
e_lit(F, [H | T]) -> lp(F, F(H, #{k => 0, s => 0, own => 0}), T).
%% the entry call's argument is a map this function built and still holds
e_orig(F, [H | T]) ->
    M1 = #{k => H, s => 0, own => 0},
    M2 = M1#{k := 0},
    R = lp(F, F(H, M2), T),
    {M2, R}.

step(X, A = #{s := S}) -> A#{k := X, s := S + X}.

%% ---- funs --------------------------------------------------------------------------------
lin() -> fun(X, A = #{s := S}) -> A#{k := X, s := S + X} end.
lin2() -> fun(X, A) -> A#{k := X * 2} end.
%% keeps its accumulator, then tail-calls a linear fun
keeper(L) -> fun(X, A) -> put(kept, [A | get(kept)]), L(X, A) end.
%% calls a linear fun and keeps what it returned
keeper_r(L) -> fun(X, A) -> R = L(X, A), put(kept, [R | get(kept)]), R end.
%% a linear fun that keeps its own result
keeper_own() -> fun(X, A) -> B = A#{k := X}, put(kept, [B | get(kept)]), B end.
%% a wrapper: the linear fun returns straight to the caller of the wrapper
wrap(L) -> fun(X, A) -> L(X, A) end.

m0() -> #{k => 0, s => 0, own => 0}.

cases() -> [Name || {Name, _} <- case_funs()].

%% Every map as its sorted pairs: the key order of a flatmap follows the atom numbering of
%% the node, which is not the same on two nodes.
pairs(M) when is_map(M) -> {map, lists:sort([{K, pairs(V)} || K := V <- M])};
pairs(T) when is_tuple(T) -> list_to_tuple(pairs(tuple_to_list(T)));
pairs([H | T]) -> [pairs(H) | pairs(T)];
pairs(X) -> X.

%% Each case in its own process: the result with every accumulator something kept.
run(Case) ->
    {Case, F} = lists:keyfind(Case, 1, case_funs()),
    Parent = self(),
    {Pid, Mon} = spawn_monitor(fun() ->
        put(kept, []),
        R = try F() catch C:E -> {caught, C, E} end,
        Parent ! {self(), result, pairs({R, erase(kept)})}
    end),
    receive
        {Pid, result, R} -> receive {'DOWN', Mon, _, _, _} -> ok end, {[R], []};
        {'DOWN', Mon, _, _, Reason} -> {crashed, Reason}
    after 60000 -> exit(Pid, kill), timeout
    end.

case_funs() ->
    L = [1, 2, 3, 4],
    Lin = lin(),
    [{ok_0, fun() -> M = m0(), {e_ok(Lin, M, []), M} end},
     {ok_1, fun() -> M = m0(), {e_ok(Lin, M, [1]), M} end},
     {ok_2, fun() -> M = m0(), {e_ok(Lin, M, [1, 2]), M} end},
     {ok_4, fun() -> M = m0(), {e_ok(Lin, M, L), M} end},
     {ok2_4, fun() -> M = m0(), {e_ok2(Lin, M, L), M} end},
     {ok_ext, fun() -> M = m0(), {e_ok(fun ?MODULE:step/2, M, L), M} end},
     {ok_wrap, fun() -> M = m0(), {e_ok(wrap(Lin), M, L), M} end},
     {ok_keeper, fun() -> M = m0(), {e_ok(keeper(Lin), M, L), M} end},
     {ok_keeper_r, fun() -> M = m0(), {e_ok(keeper_r(Lin), M, L), M} end},
     {ok_keeper_own, fun() -> M = m0(), {e_ok(keeper_own(), M, L), M} end},
     %% the fun called at the entry is not the fun of the loop
     {two, fun() -> M = m0(), {e_two(Lin, keeper(Lin), M, L), M} end},
     {two_rev, fun() -> M = m0(), {e_two(keeper(Lin), Lin, M, L), M} end},
     {two_lin2, fun() -> M = m0(), {e_two(Lin, lin2(), M, L), M} end},
     {two_same_lambda, fun() -> M = m0(), {e_two(lin(), lin(), M, L), M} end},
     {two_o, fun() -> M = m0(), {e_two_o(Lin, keeper(Lin), M, L), M} end},
     {two_dead, fun() -> M = m0(), {e_two_dead(Lin, keeper(Lin), M, L), M} end},
     {wrong, fun() -> M = m0(), {e_wrong(Lin, M, L), M} end},
     {wrong_keeper, fun() -> M = m0(), {e_wrong(keeper(Lin), M, L), M} end},
     {lpt, fun() -> M = m0(), {e_lpt(Lin, keeper(Lin), M, L), M} end},
     {lpt_rev, fun() -> M = m0(), {e_lpt(keeper(Lin), Lin, M, L), M} end},
     %% the entry result goes to code that keeps it
     {keep, fun() -> M = m0(), {e_keep(Lin, M, L), M} end},
     {lpk, fun() -> M = m0(), {e_lpk(Lin, M, L), M} end},
     {escape, fun() -> M = m0(), {e_escape(Lin, M, L), M} end},
     {kept_after, fun() -> M = m0(), {e_kept_after(Lin, M, L), M} end},
     {twice, fun() -> M = m0(), {e_twice(Lin, M, L), M} end},
     {branch_1, fun() -> M = m0(), {e_branch(Lin, M, [1]), M} end},
     {branch_4, fun() -> M = m0(), {e_branch(Lin, M, L), M} end},
     {wrongarg, fun() -> M = m0(), {e_wrongarg(Lin, M, L), M} end},
     %% loops that update the value themselves
     {lpo, fun() -> M = m0(), {e_lpo(Lin, M, L), M} end},
     {lpo_keeper, fun() -> M = m0(), {e_lpo(keeper(Lin), M, L), M} end},
     {own, fun() -> M = m0(), {e_own(Lin, M, L), M} end},
     {own_keeper, fun() -> M = m0(), {e_own(keeper(Lin), M, L), M} end},
     {own_keeper_own, fun() -> M = m0(), {e_own(keeper_own(), M, L), M} end},
     {update, fun() -> M = m0(), {e_update(Lin, M, L), M} end},
     {nontail, fun() -> M = m0(), {e_nontail(Lin, M, L), M} end},
     {lit, fun() -> {e_lit(Lin, L), e_lit(Lin, L)} end},
     {orig, fun() -> e_orig(Lin, L) end},
     %% a result the caller keeps is the argument of the next fold
     {chain, fun() ->
         M = m0(), M1 = e_ok(Lin, M, [1]), M2 = e_ok(Lin, M1, [2, 3]), M3 = e_ok(Lin, M1, [5, 6, 7]),
         {M, M1, M2, M3}
      end},
     %% the entry call returns its argument (nothing changed), or the caller's map again
     {same_first, fun() ->
         M = m0(),
         F = fun(0, A) -> A; (X, A) -> A#{k := X} end,
         {e_ok(F, M, [0, 1, 2]), e_ok(F, M, [0, 0, 3]), M}
      end},
     {same_value, fun() -> M = m0(), F = fun(X, A) -> A#{k => X} end, {e_ok(F, M, [0, 0, 5, 5, 6]), M} end},
     %% exceptions between the entry call and the loop, and in the loop
     {raise_1, fun() ->
         M = m0(),
         F = fun(X, A) when X < 1 -> A#{k := X} end,
         try e_ok(F, M, L) catch error:function_clause:St -> {args(St), M} end
      end},
     {raise_2, fun() ->
         M = m0(),
         F = fun(X, A) when X < 2 -> A#{k := X} end,
         try e_ok(F, M, L)
         catch error:function_clause:St ->
             [_, Acc] = args(St),
             R = e_ok(Lin, Acc, [7, 8, 9]),
             {Acc, R, M}
         end
      end},
     {raise_3, fun() ->
         M = m0(),
         F = fun(X, A) when X < 3 -> A#{k := X} end,
         try e_ok(F, M, L)
         catch error:function_clause:St ->
             [_, Acc] = args(St),
             R = e_ok(Lin, Acc, [7, 8, 9]),
             {Acc, R, M}
         end
      end},
     {badarity, fun() -> M = m0(), F = fun(X) -> X end, {try e_ok(F, M, L) catch error:{badarity, _} -> badarity end, M} end},
     {throw_acc, fun() ->
         M = m0(),
         F = fun(X, A) -> B = A#{k := X}, case X of 2 -> throw(B); _ -> B end end,
         T = try e_ok(F, M, L) catch throw:B1 -> B1 end,
         {T, e_ok(Lin, T, [5, 6]), T, M}
      end},
     %% a collection between the entry call and the loop
     {gc, fun() ->
         M = m0(),
         F = fun(X, A) -> B = A#{k := X}, erlang:garbage_collect(), B end,
         {e_ok(F, M, L), M}
      end},
     %% a fold inside the fun of the entry call
     {nested, fun() ->
         M = m0(),
         F = fun(X, A) -> #{k := K} = e_ok(Lin, m0(), [X, X + 1]), A#{k := K} end,
         {e_ok(F, M, L), M}
      end},
     {nested_keeper, fun() ->
         M = m0(),
         F = fun(X, A) -> #{k := K} = e_ok(keeper(Lin), A, [X, X + 1]), A#{k := K} end,
         {e_ok(F, M, L), M}
      end},
     %% lists:foldl/3 and what calls it
     {foldl, fun() -> M = m0(), {lists:foldl(Lin, M, []), lists:foldl(Lin, M, [1]), lists:foldl(Lin, M, [1, 2]), lists:foldl(Lin, M, L), M} end},
     {foldl_keeper, fun() -> M = m0(), {lists:foldl(keeper(Lin), M, L), M} end},
     {foldl_keeper_r, fun() -> M = m0(), {lists:foldl(keeper_r(Lin), M, L), M} end},
     {foldl_keeper_own, fun() -> M = m0(), {lists:foldl(keeper_own(), M, L), M} end},
     {foldl_wrap, fun() -> M = m0(), {lists:foldl(wrap(Lin), M, L), M} end},
     {foldl_chain, fun() ->
         M = m0(), M1 = lists:foldl(Lin, M, [1]), M2 = lists:foldl(Lin, M1, [2, 3]),
         {M, M1, M2, lists:foldl(Lin, M1, [4])}
      end},
     {foldl_raise, fun() ->
         M = m0(),
         F = fun(X, A) when X < 2 -> A#{k := X} end,
         try lists:foldl(F, M, L)
         catch error:function_clause:St ->
             [_, Acc] = args(St),
             {Acc, lists:foldl(Lin, Acc, [7, 8, 9]), Acc, M}
         end
      end},
     %% a call-trace match program keeps the argument of the hand-off
     {trace_handoff, fun() -> M = m0(), trace({?MODULE, lp, 3}, ['_', '$2', [2 | '_']], fun() -> e_ok(Lin, M, L) end) end},
     {trace_foldl_1, fun() -> M = m0(), trace({lists, foldl_1, 3}, ['_', '$2', [2 | '_']], fun() -> lists:foldl(Lin, M, L) end) end},
     {trace_foldl, fun() -> M = m0(), trace({lists, foldl, 3}, ['_', '$2', '_'], fun() -> {lists:foldl(Lin, M, L), M} end) end},
     %% the module of the loop loaded again while the fun of the entry call runs: the hand-off
     %% is a local call, so the old code's loop and its sites run on until the fold returns
     {reload_ent, fun() ->
         M = m0(),
         F = fun(X, A) -> B = A#{k := X}, _ = X =:= 1 andalso reload(?MODULE), B end,
         R1 = e_ok(F, M, L),
         R2 = e_ok(Lin, M, L),
         {R1, R2, M, code:soft_purge(?MODULE)}
      end},
     {reload_lists, fun() ->
         M = m0(),
         F = fun(X, A = #{s := S}) -> _ = X =:= 1 andalso reload(lists), A#{k := X, s := S + X} end,
         R1 = lists:foldl(F, M, L),
         R2 = lists:foldl(Lin, M, L),
         P = code:soft_purge(lists),
         R3 = lists:foldl(Lin, M, L),
         {R1, R2, R3, M, P}
      end}
    ].

%% Loads the object code of `Mod` from the code path over its current code.
reload(Mod) ->
    {Mod, Bin, File} = code:get_object_code(Mod),
    _ = code:unstick_mod(Mod),
    {module, Mod} = code:load_binary(Mod, File, Bin),
    ok.

args([{_, _, Args, _} | _]) when is_list(Args) -> Args;
args(_) -> none.

%% Runs `Fun` with a call trace on `MFA` whose match program stores the argument `'$2'` of the
%% calls that match `Head` as the seq_trace label, and returns the label with the result.
trace(MFA, Head, Fun) ->
    Tracer = spawn(fun() -> receive stop -> ok end end),
    1 = erlang:trace_pattern(MFA, [{Head, [], [{set_seq_token, label, '$2'}]}], [local]),
    1 = erlang:trace(self(), true, [call, {tracer, Tracer}]),
    R = Fun(),
    Label = seq_trace:get_token(label),
    1 = erlang:trace(self(), false, [call]),
    _ = erlang:trace_pattern(MFA, false, [local]),
    seq_trace:set_token([]),
    Tracer ! stop,
    {R, Label}.

