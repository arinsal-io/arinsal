%% Every term kind through every guard and type test, select on atoms, integers and tuple
%% arity, and comparisons between all kinds, including the small-integer boundary and -0.0.
%% Each test runs inlined in a self tail-recursive loop over the terms (`?LOOP`), the shape
%% whose region the install rule admits, so on Arinsal the tests run in installed regions.
-module(t2_terms).
-export([types/0, select/0, compare/0]).
-compile({inline, [t/2, g/2, clause/1, s_atom/1, s_dense/1, s_sparse/1, s_big/1, s_arity/1,
                   s_tag/1, lt/2, gt/2, le/2, ge/2, eq/2, ne/2, xeq/2, xne/2, val/1,
                   cmp_bits/2, clause_nomap/1, c1/1, c2/1, c3/1, c4/1, c5/1, c6/1, c7/1, cmp_const/1]}).

%% `Name(List, [])` maps `Expr` over `List` (each element bound to `Pat`) in reverse order.
-define(LOOP(Name, Pat, Expr),
        Name([Pat | Xs__], Acc__) -> Name(Xs__, [Expr | Acc__]);
        Name([], Acc__) -> Acc__).

-record(r, {a, b}).
-record #vec{x = 0, y = 0}.

%% The small-integer range of a 64-bit erts is [-2^59, 2^59 - 1].
-define(MAX_SMALL, ((1 bsl 59) - 1)).
-define(MIN_SMALL, (-(1 bsl 59))).

terms() ->
    Fun0 = fun() -> ok end,
    Fun2 = fun(X, Y) -> {X, Y} end,
    Sub = <<0, 1, 2, 3, 4, 5, 6, 7, 8, 9>>,
    <<_:1/binary, Part:3/binary, _/binary>> = opaque(Sub),
    <<Bits:13/bitstring, _/bitstring>> = opaque(Sub),
    [0, 1, -1, 255, 256, ?MAX_SMALL, ?MAX_SMALL - 1, opaque(?MAX_SMALL) + 1,
     ?MIN_SMALL, ?MIN_SMALL + 1, opaque(?MIN_SMALL) - 1, 1 bsl 64, -(1 bsl 64),
     1 bsl 200, 0.0, -0.0, 1.0, -1.0, 2.5, 1.0e308, -1.0e308, float(?MAX_SMALL),
     float(1 bsl 64), ok, true, false, '', 'A b', self(), hd(erlang:ports()),
     make_ref(), Fun0, Fun2, fun erlang:abs/1, fun lists:map/2, {}, {a}, {a, b},
     {a, b, c}, #r{a = 1, b = 2}, {r, 1}, #{}, #{a => 1}, #{1 => a, 1.0 => b},
     maps:from_list([{I, I} || I <- lists:seq(1, 40)]), [], [1], [1 | 2], "abc",
     [[]], <<>>, <<"abc">>, Part, Bits, <<1:1>>, binary:copy(<<7>>, 100), #vec{}, #vec{x = 1},
     external(pid), external(port), external(ref)].

%% A pid, port or reference of another node, a term kind of its own inside the emulator.
external(Kind) ->
    Node = <<119, 13, "nonode@other_">>,
    binary_to_term(opaque(case Kind of
        pid -> <<131, 88, Node/binary, 7:32, 0:32, 1:32>>;
        port -> <<131, 120, Node/binary, 9:64, 1:32>>;
        ref -> <<131, 90, 3:16, Node/binary, 1:32, 1:32, 2:32, 3:32>>
    end)).

opaque(X) -> persistent_term:get({?MODULE, none}, X).

types() ->
    Ts = terms(),
    Rev = lists:reverse(Ts),
    lists:zip3([{tag(T), clause(T), guards_base(T)} || T <- Ts], [body(T) || T <- Ts],
               lists:zip3(tests_l(Rev, []), guards_l(Rev, []), clauses_l(Rev, []))).

%% Identifies a term in a result without returning pids, ports, references or funs.
tag(T) when is_pid(T) -> pid;
tag(T) when is_port(T) -> port;
tag(T) when is_reference(T) -> ref;
tag(T) when is_function(T) -> {function, fun_arity(T)};
tag(T) when is_float(T) -> {float, <<T:64/float>>};
tag(#vec{x = X, y = Y}) -> {native_record, X, Y};
tag(T) -> T.

fun_arity(F) -> {arity, A} = erlang:fun_info(F, arity), A.

%% Each type test in a guard of its own, which compiles to the specific test instruction; the
%% results as the bits of one integer.
?LOOP(tests_l, T,
      t(atom, T) bor (t(binary, T) bsl 1) bor (t(bitstring, T) bsl 2)
      bor (t(boolean, T) bsl 3) bor (t(float, T) bsl 4) bor (t(function, T) bsl 5)
      bor (t(function0, T) bsl 6) bor (t(function2, T) bsl 7) bor (t(integer, T) bsl 8)
      bor (t(list, T) bsl 9) bor (t(map, T) bsl 10) bor (t(nil, T) bsl 11)
      bor (t(nonempty, T) bsl 12) bor (t(number, T) bsl 13) bor (t(pid, T) bsl 14)
      bor (t(port, T) bsl 15) bor (t(reference, T) bsl 16) bor (t(tuple, T) bsl 17)
      bor (t(tagged, T) bsl 18) bor (t(record, T) bsl 19) bor (t(arity2, T) bsl 20)).

t(atom, X) when is_atom(X) -> 1;
t(binary, X) when is_binary(X) -> 1;
t(bitstring, X) when is_bitstring(X) -> 1;
t(boolean, X) when is_boolean(X) -> 1;
t(float, X) when is_float(X) -> 1;
t(function, X) when is_function(X) -> 1;
t(function0, X) when is_function(X, 0) -> 1;
t(function2, X) when is_function(X, 2) -> 1;
t(integer, X) when is_integer(X) -> 1;
t(list, X) when is_list(X) -> 1;
t(map, X) when is_map(X) -> 1;
t(nil, []) -> 1;
t(nonempty, [_ | _]) -> 1;
t(number, X) when is_number(X) -> 1;
t(pid, X) when is_pid(X) -> 1;
t(port, X) when is_port(X) -> 1;
t(reference, X) when is_reference(X) -> 1;
t(tuple, X) when is_tuple(X) -> 1;
t(tagged, {r, _}) -> 1;
t(record, X) when is_record(X, r) -> 1;
t(arity2, {_, _}) -> 1;
t(_, _) -> 0.

%% Guard BIFs, whose failure branches to the next clause. Regions do not contain `length/1`
%% and the map BIFs, and the install rule admits no loop of the size BIFs and `node/1` alone:
%% those run in the baseline (`guards_base/1`).
?LOOP(guards_l, T,
      {g(abs, T), g(hd, T), g(tl, T), g(size, T), g(element, T), g(round, T), g(trunc, T),
       g(float, T), g(plus, T), g(minus, T), g(times, T), g(band_, T), g('or', T),
       g('not', T)}).

guards_base(T) ->
    [g(Op, T) || Op <- [length, map_size, is_map_key, map_get, tuple_size, byte_size, bit_size,
                        node]].

g(abs, X) when abs(X) >= 0 -> abs(X);
g(hd, X) when hd(X) =:= hd(X) -> yes;
g(tl, X) when tl(X) =:= tl(X) -> yes;
g(length, X) when length(X) >= 0 -> length(X);
g(size, X) when size(X) >= 0 -> size(X);
g(tuple_size, X) when tuple_size(X) >= 0 -> tuple_size(X);
g(byte_size, X) when byte_size(X) >= 0 -> byte_size(X);
g(bit_size, X) when bit_size(X) >= 0 -> bit_size(X);
g(map_size, X) when map_size(X) >= 0 -> map_size(X);
g(element, X) when element(1, X) =:= element(1, X) -> yes;
g(round, X) when round(X) =:= round(X) -> round(X);
g(trunc, X) when trunc(X) =:= trunc(X) -> trunc(X);
g(float, X) when float(X) =:= float(X) -> <<(float(X)):64/float>>;
g(node, X) when node(X) =:= node() -> yes;
g(plus, X) when X + 1 =:= X + 1 -> yes;
g(minus, X) when -X =:= -X -> yes;
g(times, X) when X * 2 > 0 -> positive;
g(band_, X) when X band 1 =:= 1 -> odd;
g('or', X) when X orelse false -> yes;
g('not', X) when not X -> yes;
g(is_map_key, X) when is_map_key(a, X) -> yes;
g(map_get, X) when map_get(a, X) =:= 1 -> yes;
g(_, _) -> no.

%% The same BIFs in a body, where failure raises.
body(T) ->
    [try b(Op, T) of
         V -> {ok, V}
     catch
         %% The reason of map_size/1 carries the term.
         error:{badmap, T} -> {error, {badmap, tag(T)}};
         error:R -> {error, R}
     end || Op <- [hd, tl, length, size, tuple_size, byte_size, map_size, element]].

b(hd, X) -> hd(X) =:= hd(X);
b(tl, X) -> tl(X) =:= tl(X);
b(length, X) -> length(X);
b(size, X) -> size(X);
b(tuple_size, X) -> tuple_size(X);
b(byte_size, X) -> byte_size(X);
b(map_size, X) -> map_size(X);
b(element, X) -> element(1, X) =:= element(1, X).

%% `clause/1` without its map and native record patterns, which regions do not contain.
?LOOP(clauses_l, T, clause_nomap(T)).

clause_nomap(T) when is_map(T) -> map;
clause_nomap(T) ->
    case T of
        [] -> nil;
        [_ | R] when is_list(R) -> list;
        [_ | _] -> improper;
        {} -> empty_tuple;
        {_} -> one;
        {r, _, _} -> record;
        {_, _} -> pair;
        <<>> -> empty_binary;
        <<_, _/binary>> -> binary;
        ok -> ok;
        0 -> zero;
        1.0 -> one_float;
        +0.0 -> positive_zero;
        -0.0 -> negative_zero;
        _ -> other
    end.

clause(T) ->
    case T of
        [] -> nil;
        [_ | R] when is_list(R) -> list;
        [_ | _] -> improper;
        {} -> empty_tuple;
        {_} -> one;
        {r, _, _} -> record;
        #vec{x = 1} -> native_record_x1;
        #vec{} -> native_record;
        {_, _} -> pair;
        <<>> -> empty_binary;
        <<_, _/binary>> -> binary;
        #{a := _} -> map_a;
        #{} -> map;
        ok -> ok;
        0 -> zero;
        1.0 -> one_float;
        +0.0 -> positive_zero;
        -0.0 -> negative_zero;
        _ -> other
    end.

%% Values around every select key: atoms, dense and sparse integers, bignum keys and tuple
%% arities.
select() ->
    Atoms = [a, b, c, d, e, f, g, h, i, j, k, l, m, n, o, p, q, zz, 1, "a", {a}, [], 1.0],
    Dense = lists:seq(-3, 20),
    Sparse = [-1000000, -1, 0, 1, 7, 99, 100, 101, 999, 1000, 1001, 65535, 65536,
              ?MAX_SMALL, ?MAX_SMALL - 1, ?MIN_SMALL, 1 bsl 64, (1 bsl 64) + 1,
              -(1 bsl 64), 1.0, 100.0, a],
    Tuples = [list_to_tuple(lists:seq(1, N)) || N <- lists:seq(0, 9)] ++ [not_a_tuple, [1]],
    {lists:reverse(sel_atom(Atoms, [])), lists:reverse(sel_dense(opaque(Dense), [])),
     lists:reverse(sel_sparse(opaque(Sparse), [])), lists:reverse(sel_big(opaque(Sparse), [])),
     lists:reverse(sel_arity(Tuples, [])), lists:reverse(sel_tag(Atoms, []))}.

?LOOP(sel_atom, X, s_atom(X)).
?LOOP(sel_dense, X, s_dense(X)).
?LOOP(sel_sparse, X, s_sparse(X)).
?LOOP(sel_big, X, s_big(X)).
?LOOP(sel_arity, X, s_arity(X)).
?LOOP(sel_tag, X, s_tag(X)).

s_atom(a) -> 1;
s_atom(b) -> 2;
s_atom(c) -> 3;
s_atom(d) -> 4;
s_atom(e) -> 5;
s_atom(f) -> 6;
s_atom(g) -> 7;
s_atom(h) -> 8;
s_atom(i) -> 9;
s_atom(j) -> 10;
s_atom(k) -> 11;
s_atom(l) -> 12;
s_atom(m) -> 13;
s_atom(n) -> 14;
s_atom(o) -> 15;
s_atom(p) -> 16;
s_atom(q) -> 17;
s_atom(_) -> other.

s_dense(0) -> zero;
s_dense(1) -> one;
s_dense(2) -> two;
s_dense(3) -> three;
s_dense(4) -> four;
s_dense(5) -> five;
s_dense(6) -> six;
s_dense(8) -> eight;
s_dense(9) -> nine;
s_dense(10) -> ten;
s_dense(_) -> other.

s_sparse(-1000000) -> 1;
s_sparse(-1) -> 2;
s_sparse(7) -> 3;
s_sparse(100) -> 4;
s_sparse(1000) -> 5;
s_sparse(65536) -> 6;
s_sparse(100000) -> 7;
s_sparse(1000000) -> 8;
s_sparse(10000000) -> 9;
s_sparse(_) -> other.

s_big(?MAX_SMALL) -> max_small;
s_big(?MIN_SMALL) -> min_small;
s_big(18446744073709551616) -> big;
s_big(-18446744073709551616) -> neg_big;
s_big(1.0) -> float;
s_big(_) -> other.

s_arity(T) ->
    case T of
        {} -> a0;
        {_} -> a1;
        {_, _} -> a2;
        {_, _, _} -> a3;
        {_, _, _, _, _} -> a5;
        {_, _, _, _, _, _, _} -> a7;
        _ when is_tuple(T) -> more;
        _ -> none
    end.

s_tag(X) ->
    case X of
        {a} -> tagged_a;
        {b, _} -> tagged_b;
        a -> a;
        1 -> int_one;
        1.0 -> float_one;
        "a" -> string;
        [] -> nil;
        _ -> other
    end.

%% All pairs through every comparison, both as guard tests and as boolean values.
compare() ->
    Terms = terms(),
    Pairs = [{A, B} || A <- Terms, B <- Terms],
    Bits = << <<X:16>> || X <- lists:reverse(cmp_l(Pairs, [])) >>,
    Exact = << <<X:16>> || X <- lists:reverse(cmp_const_l(Terms, [])) >>,
    {length(Terms), Bits, Exact}.

?LOOP(cmp_l, {A, B}, cmp_bits(A, B)).
?LOOP(cmp_const_l, A, cmp_const(A)).

cmp_bits(A, B) ->
    (lt(A, B) bsl 0) bor (gt(A, B) bsl 1) bor (le(A, B) bsl 2) bor (ge(A, B) bsl 3)
        bor (eq(A, B) bsl 4) bor (ne(A, B) bsl 5) bor (xeq(A, B) bsl 6)
        bor (xne(A, B) bsl 7) bor (val(A < B) bsl 8) bor (val(A == B) bsl 9)
        bor (val(A =:= B) bsl 10) bor (val(min(A, B) =:= A) bsl 11)
        bor (val(max(A, B) =:= A) bsl 12).

lt(A, B) when A < B -> 1;
lt(_, _) -> 0.
gt(A, B) when A > B -> 1;
gt(_, _) -> 0.
le(A, B) when A =< B -> 1;
le(_, _) -> 0.
ge(A, B) when A >= B -> 1;
ge(_, _) -> 0.
eq(A, B) when A == B -> 1;
eq(_, _) -> 0.
ne(A, B) when A /= B -> 1;
ne(_, _) -> 0.
xeq(A, B) when A =:= B -> 1;
xeq(_, _) -> 0.
xne(A, B) when A =/= B -> 1;
xne(_, _) -> 0.

val(true) -> 1;
val(false) -> 0.

%% Comparisons against constants, which the loader specializes per constant kind.
cmp_const(A) ->
    (c1(A) bsl 0) bor (c2(A) bsl 2) bor (c3(A) bsl 4) bor (c4(A) bsl 6)
        bor (c5(A) bsl 8) bor (c6(A) bsl 10) bor (c7(A) bsl 12).

c1(A) when A < 0 -> 1;
c1(A) when A >= 576460752303423487 -> 2;
c1(_) -> 0.
c2(A) when A =:= 1 -> 1;
c2(A) when A == 1 -> 2;
c2(_) -> 0.
c3(A) when A =:= +0.0 -> 1;
c3(A) when A == 0 -> 2;
c3(_) -> 0.
c4(A) when A =:= ok -> 1;
c4(A) when A < ok -> 2;
c4(_) -> 0.
c5(A) when A > -576460752303423488 -> 1;
c5(A) when A =:= -576460752303423489 -> 2;
c5(_) -> 0.
c6(A) when A =:= [] -> 1;
c6(A) when A =:= {a, b} -> 2;
c6(_) -> 0.
c7(A) when A =:= <<"abc">> -> 1;
c7(A) when A > <<"abc">> -> 2;
c7(_) -> 0.
