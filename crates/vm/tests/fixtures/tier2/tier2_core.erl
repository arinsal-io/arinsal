%% Beyond erts: the guard kernels of `tier2_core.rs`. Every kernel is inlined into a self
%% tail-call loop of its own (`l_<kernel>`) whose region the install rule admits: all type tests
%% on every term kind, exact and arithmetic comparisons, `select_val` (linear, two-way, binary
%% search, jump table), `select_tuple_arity`, nested guards, redundant guards that facts remove,
%% phis across a diamond, and a `function_clause` exit on every guard. `self_loop_swap/2` swaps
%% its arguments through the phis of its own loop; `hop/2` and `ext_hop/2` leave their loops by
%% a local and an external tail call.
-module(tier2_core).
-compile([export_all, nowarn_export_all]).
-compile({inline, [t_int/1, t_float/1, t_number/1, t_atom/1, t_bool/1, t_pid/1, t_ref/1,
                    t_nil/1, t_bin/1, t_bitstr/1, t_list/1, t_cons/1, t_tuple/1, t_tuple2/1,
                    t_tagged/1, t_map/1, t_fun1/1, t_fun2_const/1, t_range/1, t_int_ge/1,
                    sel_atoms_lin/1, sel_twoway/1, sel_ints_bin/1, sel_jump_table/1,
                    sel_arity/1, t_fun2_dyn/2, cmp_eq_exact/2, cmp_ne_exact/2, cmp_eq/2,
                    cmp_ne/2, cmp_lt/2, cmp_ge/2, nested_classify/2, nested_redundant/2,
                    guard_chain_exit/3, phi_diamond/2]}).

%% ---- Type tests (a value that fails the guard leaves with function_clause) ----
t_int(X) when is_integer(X) -> {int, X}.
t_float(X) when is_float(X) -> float_ok.
t_number(X) when is_number(X) -> num_ok.
t_atom(X) when is_atom(X) -> atom_ok.
t_bool(X) when is_boolean(X) -> bool_ok.
t_pid(X) when is_pid(X) -> pid_ok.
t_ref(X) when is_reference(X) -> ref_ok.
t_nil([]) -> nil_ok.
t_bin(X) when is_binary(X) -> bin_ok.
t_bitstr(X) when is_bitstring(X) -> bitstr_ok.
t_list(X) when is_list(X) -> list_ok.
t_cons([_ | _]) -> cons_ok.
t_tuple(X) when is_tuple(X) -> tuple_ok.
t_tuple2({_, _}) -> tuple2_ok.
t_tagged({ok, _}) -> tagged_ok.
t_map(X) when is_map(X) -> map_ok.
t_fun1(X) when is_function(X) -> fun1_ok.
t_fun2_const(X) when is_function(X, 2) -> fun2_const_ok.
t_fun2_dyn(X, A) when is_function(X, A) -> fun2_dyn_ok.
t_range(X) when is_integer(X), X >= 0, X =< 10 -> in_range.
t_int_ge(X) when is_integer(X), X >= 5 -> ge_ok.

%% ---- Comparisons ----
cmp_eq_exact(A, B) when A =:= B -> same;
cmp_eq_exact(_, _) -> diff.

cmp_ne_exact(A, B) when A =/= B -> ne;
cmp_ne_exact(_, _) -> eq.

cmp_eq(A, B) when A == B -> eq;
cmp_eq(_, _) -> ne.

cmp_ne(A, B) when A /= B -> ne;
cmp_ne(_, _) -> eq.

cmp_lt(A, B) when A < B -> lt;
cmp_lt(_, _) -> ge.

cmp_ge(A, B) when A >= B -> ge;
cmp_ge(_, _) -> lt.

%% ---- Select shapes (linear, two-way bit trick, >10 binary search, jump_on_val, tuple arity) ----
sel_atoms_lin(alpha) -> 1;
sel_atoms_lin(beta) -> 2;
sel_atoms_lin(gamma) -> 3;
sel_atoms_lin(delta) -> 4;
sel_atoms_lin(_) -> other.

sel_twoway(true) -> bool;
sel_twoway(false) -> bool;
sel_twoway([]) -> empty;
sel_twoway(ok) -> fine.

sel_ints_bin(10) -> a;
sel_ints_bin(20) -> b;
sel_ints_bin(30) -> c;
sel_ints_bin(40) -> d;
sel_ints_bin(50) -> e;
sel_ints_bin(60) -> f;
sel_ints_bin(70) -> g;
sel_ints_bin(80) -> h;
sel_ints_bin(90) -> i;
sel_ints_bin(100) -> j;
sel_ints_bin(110) -> k;
sel_ints_bin(120) -> l;
sel_ints_bin(130) -> m;
sel_ints_bin(_) -> other.

sel_jump_table(0) -> z0;
sel_jump_table(1) -> z1;
sel_jump_table(2) -> z2;
sel_jump_table(3) -> z3;
sel_jump_table(4) -> z4;
sel_jump_table(5) -> z5;
sel_jump_table(6) -> z6;
sel_jump_table(7) -> z7;
sel_jump_table(_) -> other.

sel_arity({}) -> a0;
sel_arity({_}) -> a1;
sel_arity({_, _}) -> a2;
sel_arity({_, _, _}) -> a3;
sel_arity({_, _, _, _}) -> a4.

%% ---- Nested guards, redundant guards that facts remove, guard-chain exits ----
nested_classify(X, Y) when is_integer(X), X >= 0, X =< 100, is_integer(Y), Y >= 0, Y =< 100 ->
    if
        X < Y -> lt;
        X =:= Y -> eq;
        true -> gt
    end;
nested_classify(X, Y) when is_atom(X), is_atom(Y) ->
    if
        X =:= Y -> same_atom;
        true -> diff_atom
    end;
nested_classify({ok, _}, Y) when is_boolean(Y) -> ok_bool;
nested_classify(X, Y) when is_map(X), is_binary(Y) -> map_bin;
nested_classify(X, Y) when is_list(X), is_float(Y) -> list_float;
nested_classify(_, _) -> fallback.

nested_redundant(X, Y) when is_integer(X), is_number(X), is_integer(Y), X >= 0, X =< 50 ->
    case X < Y of
        true when is_integer(X), is_number(Y) -> less;
        false when is_integer(X) -> not_less
    end;
nested_redundant(X, _) when is_boolean(X), is_atom(X) ->
    case X of
        true -> t;
        false -> f
    end.

guard_chain_exit(X, Y, Z) when is_tuple(X), is_integer(Y), Y >= 1, Y =< 9, is_atom(Z) ->
    case X of
        {_, _} when Z =:= go -> hit_2;
        {_, _, _} when Z =:= run -> hit_3;
        {_, _, _, _} when Y =:= 5 -> hit_4
    end.

%% ---- Phis, a self tail-call loop with a swap cycle, local and external tail calls ----
phi_diamond(Flag, X) ->
    V = case Flag of
        true -> X;
        false -> fallback_atom
    end,
    case is_atom(V) of
        true -> V;
        false -> not_atom
    end.

self_loop_swap(a, B) -> self_loop_swap(B, done);
self_loop_swap(b, B) -> self_loop_swap(B, a);
self_loop_swap(done, B) -> B.

hop([X | T], Acc) when is_atom(X) -> hop(T, [X | Acc]);
hop([X | T], Acc) -> hop(T, [{X} | Acc]);
hop([], Acc) -> callee_id(Acc).

ext_hop([X | T], Acc) when is_list(X) -> ext_hop(T, [X | Acc]);
ext_hop([X | T], Acc) -> ext_hop(T, [[X] | Acc]);
ext_hop([], Acc) -> lists:reverse(Acc).

callee_id(X) -> X.

%% ---- The loops ----
l_t_int([X | T], Acc) -> l_t_int(T, [t_int(X) | Acc]);
l_t_int([], Acc) -> Acc.

l_t_float([X | T], Acc) -> l_t_float(T, [t_float(X) | Acc]);
l_t_float([], Acc) -> Acc.

l_t_number([X | T], Acc) -> l_t_number(T, [t_number(X) | Acc]);
l_t_number([], Acc) -> Acc.

l_t_atom([X | T], Acc) -> l_t_atom(T, [t_atom(X) | Acc]);
l_t_atom([], Acc) -> Acc.

l_t_bool([X | T], Acc) -> l_t_bool(T, [t_bool(X) | Acc]);
l_t_bool([], Acc) -> Acc.

l_t_pid([X | T], Acc) -> l_t_pid(T, [t_pid(X) | Acc]);
l_t_pid([], Acc) -> Acc.

l_t_ref([X | T], Acc) -> l_t_ref(T, [t_ref(X) | Acc]);
l_t_ref([], Acc) -> Acc.

l_t_nil([X | T], Acc) -> l_t_nil(T, [t_nil(X) | Acc]);
l_t_nil([], Acc) -> Acc.

l_t_bin([X | T], Acc) -> l_t_bin(T, [t_bin(X) | Acc]);
l_t_bin([], Acc) -> Acc.

l_t_bitstr([X | T], Acc) -> l_t_bitstr(T, [t_bitstr(X) | Acc]);
l_t_bitstr([], Acc) -> Acc.

l_t_list([X | T], Acc) -> l_t_list(T, [t_list(X) | Acc]);
l_t_list([], Acc) -> Acc.

l_t_cons([X | T], Acc) -> l_t_cons(T, [t_cons(X) | Acc]);
l_t_cons([], Acc) -> Acc.

l_t_tuple([X | T], Acc) -> l_t_tuple(T, [t_tuple(X) | Acc]);
l_t_tuple([], Acc) -> Acc.

l_t_tuple2([X | T], Acc) -> l_t_tuple2(T, [t_tuple2(X) | Acc]);
l_t_tuple2([], Acc) -> Acc.

l_t_tagged([X | T], Acc) -> l_t_tagged(T, [t_tagged(X) | Acc]);
l_t_tagged([], Acc) -> Acc.

l_t_map([X | T], Acc) -> l_t_map(T, [t_map(X) | Acc]);
l_t_map([], Acc) -> Acc.

l_t_fun1([X | T], Acc) -> l_t_fun1(T, [t_fun1(X) | Acc]);
l_t_fun1([], Acc) -> Acc.

l_t_fun2_const([X | T], Acc) -> l_t_fun2_const(T, [t_fun2_const(X) | Acc]);
l_t_fun2_const([], Acc) -> Acc.

l_t_range([X | T], Acc) -> l_t_range(T, [t_range(X) | Acc]);
l_t_range([], Acc) -> Acc.

l_t_int_ge([X | T], Acc) -> l_t_int_ge(T, [t_int_ge(X) | Acc]);
l_t_int_ge([], Acc) -> Acc.

l_sel_atoms_lin([X | T], Acc) -> l_sel_atoms_lin(T, [sel_atoms_lin(X) | Acc]);
l_sel_atoms_lin([], Acc) -> Acc.

l_sel_twoway([X | T], Acc) -> l_sel_twoway(T, [sel_twoway(X) | Acc]);
l_sel_twoway([], Acc) -> Acc.

l_sel_ints_bin([X | T], Acc) -> l_sel_ints_bin(T, [sel_ints_bin(X) | Acc]);
l_sel_ints_bin([], Acc) -> Acc.

l_sel_jump_table([X | T], Acc) -> l_sel_jump_table(T, [sel_jump_table(X) | Acc]);
l_sel_jump_table([], Acc) -> Acc.

l_sel_arity([X | T], Acc) -> l_sel_arity(T, [sel_arity(X) | Acc]);
l_sel_arity([], Acc) -> Acc.

l_t_fun2_dyn([{A, B} | T], Acc) -> l_t_fun2_dyn(T, [t_fun2_dyn(A, B) | Acc]);
l_t_fun2_dyn([], Acc) -> Acc.

l_cmp_eq_exact([{A, B} | T], Acc) -> l_cmp_eq_exact(T, [cmp_eq_exact(A, B) | Acc]);
l_cmp_eq_exact([], Acc) -> Acc.

l_cmp_ne_exact([{A, B} | T], Acc) -> l_cmp_ne_exact(T, [cmp_ne_exact(A, B) | Acc]);
l_cmp_ne_exact([], Acc) -> Acc.

l_cmp_eq([{A, B} | T], Acc) -> l_cmp_eq(T, [cmp_eq(A, B) | Acc]);
l_cmp_eq([], Acc) -> Acc.

l_cmp_ne([{A, B} | T], Acc) -> l_cmp_ne(T, [cmp_ne(A, B) | Acc]);
l_cmp_ne([], Acc) -> Acc.

l_cmp_lt([{A, B} | T], Acc) -> l_cmp_lt(T, [cmp_lt(A, B) | Acc]);
l_cmp_lt([], Acc) -> Acc.

l_cmp_ge([{A, B} | T], Acc) -> l_cmp_ge(T, [cmp_ge(A, B) | Acc]);
l_cmp_ge([], Acc) -> Acc.

l_nested_classify([{A, B} | T], Acc) -> l_nested_classify(T, [nested_classify(A, B) | Acc]);
l_nested_classify([], Acc) -> Acc.

l_nested_redundant([{A, B} | T], Acc) -> l_nested_redundant(T, [nested_redundant(A, B) | Acc]);
l_nested_redundant([], Acc) -> Acc.

l_phi_diamond([{A, B} | T], Acc) -> l_phi_diamond(T, [phi_diamond(A, B) | Acc]);
l_phi_diamond([], Acc) -> Acc.

l_guard_chain_exit([{X, Y, Z} | T], Acc) ->
    l_guard_chain_exit(T, [guard_chain_exit(X, Y, Z) | Acc]);
l_guard_chain_exit([], Acc) -> Acc.
