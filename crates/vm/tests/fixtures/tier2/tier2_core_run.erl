%% Beyond erts: the driver of `tier2_core.rs`'s guard kernels: every loop of `tier2_core` in a
%% fresh process on every term kind, one term per run (so each failing guard leaves the region
%% with its exception) and in long runs over the terms that pass (so the region yields at its
%% loop head many times).
-module(tier2_core_run).
-export([run/0]).

call(F, Args) -> digest(norm(tier2_call:call(tier2_core, F, Args))).

%% A result of more than 1000 words is compared by class, hash and size.
digest({F, {Res, Reds}}) ->
    case erts_debug:flat_size(Res) of
        N when N > 1000 -> {F, {element(1, Res), erlang:phash2(Res), N}, Reds};
        _ -> {F, Res, Reds}
    end.

%% Pids, references and local funs differ between two nodes; their kind is compared.
norm(T) when is_pid(T) -> pid;
norm(T) when is_reference(T) -> ref;
norm(T) when is_function(T) ->
    case erlang:fun_info(T, type) of
        {type, local} -> {local_fun, element(2, erlang:fun_info(T, arity))};
        {type, external} -> T
    end;
norm([H | T]) -> [norm(H) | norm(T)];
norm(T) when is_tuple(T) -> list_to_tuple(norm(tuple_to_list(T)));
norm(M) when is_map(M) -> maps:from_list(norm(maps:to_list(M)));
norm(T) -> T.

terms() ->
    MaxS = (1 bsl 59) - 1,
    MinS = -(1 bsl 59),
    [0, 1, -1, 5, 10, 42, 100, MaxS, MinS, 1 bsl 70, -(1 bsl 70),
     0.0, -0.0, 1.0, 2.5, -3.5,
     true, false, ok, error, alpha, beta, gamma, delta, go, run, a, b, done,
     [], [1], [1, 2], [a | b],
     {}, {1}, {ok, 1}, {err, 2}, {1, 2}, {1, 2, 3}, {1, 2, 3, 4},
     #{}, #{a => 1},
     <<>>, <<"hi">>, <<1:3>>,
     fun() -> ok end, fun(X) -> X end, fun(X, Y) -> {X, Y} end, fun lists:map/2,
     self(), make_ref()]
    ++ [N * 10 || N <- lists:seq(1, 13)] ++ lists:seq(0, 7).

%% The terms the kernel takes without an exception.
passing(K, Args) ->
    [A || A <- Args, try apply(tier2_core, K, tuple_to_list(A)), true catch error:_ -> false end].

long(L) -> lists:append(lists:duplicate(20000 div max(length(L), 1), L)).

run() ->
    Terms = terms(),
    Unary = [t_int, t_float, t_number, t_atom, t_bool, t_pid, t_ref, t_nil, t_bin, t_bitstr,
             t_list, t_cons, t_tuple, t_tuple2, t_tagged, t_map, t_fun1, t_fun2_const, t_range,
             t_int_ge, sel_atoms_lin, sel_twoway, sel_ints_bin, sel_jump_table, sel_arity],
    C1 = [begin
              L = list_to_atom("l_" ++ atom_to_list(K)),
              [call(L, [[T], []]) || T <- Terms]
                  ++ [call(L, [long([T || {T} <- passing(K, [{T} || T <- Terms])]), []])]
          end || K <- Unary],
    ArityArgs = [-1, 0, 1, 2, 3, 255, 256, 1 bsl 70, atom, 1.0, []],
    FunArgs = [fun() -> ok end, fun(X) -> X end, fun(X, Y) -> {X, Y} end, fun lists:map/2,
               atom, 42, {a, b}],
    FunPairs = [{F, A} || F <- FunArgs, A <- ArityArgs],
    C2 = [call(l_t_fun2_dyn, [[P], []]) || P <- FunPairs]
        ++ [call(l_t_fun2_dyn, [long(passing(t_fun2_dyn, FunPairs)), []])],
    CmpTerms = [0, 1, -1, (1 bsl 59) - 1, -(1 bsl 59), 1 bsl 70, -(1 bsl 70),
                0.0, -0.0, 1.0, 2.5,
                true, false, ok, [], [1, 2], [1 | 2],
                {}, {1, 2}, {1, 2.0}, #{}, #{a => 1}, <<>>, <<"a">>, fun lists:map/2],
    CmpPairs = [{A, B} || A <- CmpTerms, B <- CmpTerms],
    C3 = [call(L, [CmpPairs, []]) || L <- [l_cmp_eq_exact, l_cmp_ne_exact, l_cmp_eq, l_cmp_ne,
                                           l_cmp_lt, l_cmp_ge]]
        ++ [call(l_cmp_lt, [long(CmpPairs), []])],
    NestedArgs = [0, 5, 50, 101, -1, 1 bsl 70, 1.5, true, false, ok, go, run, [], [1], {ok, 1},
                  {err, 2}, {1, 2, 3}, #{}, <<"x">>],
    NestedPairs = [{A, B} || A <- NestedArgs, B <- NestedArgs],
    C4 = [call(l_nested_classify, [NestedPairs, []]),
          call(l_nested_classify, [long(NestedPairs), []])]
        ++ [call(K, [[P], []]) || K <- [l_nested_redundant, l_phi_diamond], P <- NestedPairs]
        ++ [call(l_nested_redundant, [long(passing(nested_redundant, NestedPairs)), []]),
            call(l_phi_diamond, [long(passing(phi_diamond, NestedPairs)), []])],
    Chains = [{X, Y, Z} || X <- [{ok, 1}, {1, 2, 3}, {a, b}, not_tuple, {1, 2, 3, 4}],
                           Y <- [0, 1, 5, 10, atom], Z <- [go, run, other, 1]],
    C5 = [call(l_guard_chain_exit, [[C], []]) || C <- Chains]
        ++ [call(l_guard_chain_exit, [long(passing(guard_chain_exit, Chains)), []])],
    C6 = [call(self_loop_swap, [A, B]) || {A, B} <- [{done, 42}, {a, done}, {b, done}, {b, b},
                                                    {other, 1}, {a, a}]]
        ++ [call(hop, [L, []]) || L <- [[], Terms, long(Terms), [a | b]]]
        ++ [call(ext_hop, [L, []]) || L <- [[], Terms, [a | b]]],
    %% The long call reaches dirty GC. beam_common.c::erts_dirty_process_main charges
    %% those reductions from elapsed time.
    {ext_hop, ExtHop, _Reds} = call(ext_hop, [long(Terms), []]),
    {C1, C2, C3, C4, C5, C6, {ext_hop, ExtHop}}.
