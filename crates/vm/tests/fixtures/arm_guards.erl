%% OTP-29.1.1 jit/arm/instr_common.cpp, instr_map.cpp and instr_select.cpp.
-module(arm_guards).
-export([run/0, types/1, map_fields/2, map_size_guard/1, sizes/1, tuple_guard/1,
         shape/1, selects/1, guards/2, arithmetic/2, boolean/2, live_length/5]).

number(X) when is_number(X) -> yes;
number(_) -> no.
reference(X) when is_reference(X) -> yes;
reference(_) -> no.
port(X) when is_port(X) -> yes;
port(_) -> no.
map_type(X) when is_map(X) -> {map, map_size(X)};
map_type(X) when is_integer(X) -> integer;
map_type(_) -> other.

types(X) ->
    {is_integer(X), is_atom(X), is_list(X), is_tuple(X), is_boolean(X),
     is_binary(X), is_bitstring(X), is_float(X), number(X), is_pid(X),
     port(X), reference(X), map_type(X), is_function(X), is_function(X, 1)}.

tuple_guard({tag, A}) -> {tagged, A};
tuple_guard(X) when is_tuple(X), tuple_size(X) =:= 2 -> {two, element(2,X)};
tuple_guard(X) when is_tuple(X), tuple_size(X) =:= 3 -> three;
tuple_guard(_) -> other.

shape(X) ->
    {X =:= {c,3}, X =/= {c,3}, X =:= [1,c], X =/= [1,c],
     X =:= <<>>, X =/= <<>>, X =:= #{}, X =/= #{},
     X =:= 1.0, X =/= 1.0, X =:= 1, X =/= 1, X =:= alpha, X =/= alpha}.

small_select(a) -> one;
small_select(b) -> two;
small_select(_) -> miss.
sparse_select(zz) -> one;
sparse_select(aa) -> two;
sparse_select(yy) -> three;
sparse_select(bb) -> four;
sparse_select(cc) -> five;
sparse_select(xx) -> nine;
sparse_select(dd) -> ten;
sparse_select(ww) -> eleven;
sparse_select(ee) -> twelve;
sparse_select(vv) -> thirteen;
sparse_select(ff) -> fourteen;
sparse_select(uu) -> fifteen;
sparse_select(-100) -> six;
sparse_select(-2) -> seven;
sparse_select(9999) -> eight;
sparse_select(_) -> miss.
dense_select(-2) -> a;
dense_select(-1) -> b;
dense_select(0) -> c;
dense_select(1) -> d;
dense_select(2) -> e;
dense_select(3) -> f;
dense_select(4) -> g;
dense_select(5) -> h;
dense_select(6) -> i;
dense_select(7) -> j;
dense_select(8) -> k;
dense_select(9) -> l;
dense_select(10) -> m;
dense_select(11) -> n;
dense_select(12) -> o;
dense_select(13) -> p;
dense_select(_) -> miss.
selects(X) -> {small_select(X), sparse_select(X), dense_select(X)}.

map_fields(K, M = #{7 := X, idle := Y}) -> {X, Y, maps:get(K,M,missing)};
map_fields(_, _) -> missing.
map_size_guard(X) when map_size(X) =:= 2 -> two;
map_size_guard(_) -> other.

sizes(X) -> {byte_size(X), bit_size(X)}.
boolean(A,B) -> {A and B, A or B, not A}.
guards(A,B) when A+B > 5 -> big;
guards(_,_) -> small.
arithmetic(A,B) ->
    {A+B,A-B,A*B,A div B,A rem B,A band B,A bor B,A bxor B,
     A bsl B,A bsr B,bnot A,-A,A+1,A-1}.

typed(A) when is_integer(A), A >= 0, A < 20 -> {A*8,A*3+5}.

inclusive(X) when X >= -769, X =< 17000 -> in;
inclusive(_) -> out.
strict_lower(X) when X >= -769, X > 17000 -> in;
strict_lower(_) -> out.
integer_range(X) when is_integer(X), X >= -769, X =< 17000 -> in;
integer_range(_) -> out.
exact_guard(X) when X =:= [a] -> single;
exact_guard(X) when X =:= [a,b] -> list;
exact_guard(X) when X =:= {a,b,c} -> tuple;
exact_guard(X) when X =:= 1 bsl 80 -> big;
exact_guard(X) when X =/= <<>>, X =/= #{} -> other;
exact_guard(_) -> empty.

guard_arith(A,B) when A+B > 5, A-B > 0, A*B > 0, A div B > 0,
                      A rem B >= 0, A band B >= 0, A bor B > 0,
                      A bxor B >= 0, A bsl B > 0, A bsr B >= 0 -> pass;
guard_arith(_,_) -> fail.
live_plus(A,B,C,D,E,F) -> {A+B,A,B,C,D,E,F}.
live_length(A,B,C,D,E) -> {length(A),A,B,C,D,E}.
bad_guard_bifs(X) ->
    [error_result(F) || F <- [fun() -> hd(X) end, fun() -> tl(X) end,
                             fun() -> node(X) end, fun() -> tuple_size(X) end,
                             fun() -> bit_size(X) end, fun() -> byte_size(X) end]].

cursor(<<A:3, 0:1, Rest/bitstring>>) when bit_size(Rest) rem 2 =:= 0 -> {first,A,Rest};
cursor(<<A:5, Rest/bitstring>>) -> {second,A,Rest};
cursor(_) -> short.
error_result(F) -> try F() catch error:R -> R end.

run() ->
    Self = self(),
    Port = open_port({spawn_executable, os:find_executable("cat")}, [binary]),
    Types = [types(E) || E <- [1,1.0,1 bsl 80,[],[1|2],{},true,a,<<>>,
                              <<1:1>>,#{},Self,Port,make_ref(),fun erlang:abs/1]],
    true = port_close(Port),
    Small = #{7 => 42, idle => true},
    Large = maps:merge(maps:from_list([{I,I} || I <- lists:seq(8,80)]), Small),
    {Types, [tuple_guard(E) || E <- [{tag,3},{other,4},{a,b,c},<<>>]],
     [shape(E) || E <- [{c,3},{c,3.0},[1,c],[1,c|a],<<>>,<<0>>,#{},#{a=>b},1,1.0,alpha]],
     [selects(E) || E <- [a,b,c,zz,aa,yy,bb,cc,xx,dd,ww,ee,vv,ff,uu,0,-2,-100,9999,7,13,14,0.0]],
     {map_fields(7,Small), map_fields(80,Large), map_fields(8,Small), map_fields(7,#{}),
      map_size_guard(Small), map_size_guard(42), sizes(<<1:7>>)},
     [boolean(A,B) || A <- [true,false], B <- [true,false]],
     error_result(fun() -> boolean(false, bad) end),
     {guards(7,3), guards(bad,3), arithmetic(7,3), arithmetic(-7,3), arithmetic(7,-3), typed(4)},
     [{inclusive(X), strict_lower(X), integer_range(X)}
      || X <- [-1 bsl 80, -770, -769.5, -769, -769.0, 0, 17000, 17000.0,
               17000.5, 17001, 1 bsl 80, atom, {}, [1], <<>>]],
     [exact_guard(X) || X <- [[a],[a,b],[a|b],{a,b,c},{a,b},1 bsl 80,
                             (1 bsl 80) + 1,#{},<<>>,atom]],
     [guard_arith(A,B) || {A,B} <- [{7,3}, {1 bsl 80,3}, {7,0}, {7,bad}, {bad,3}]],
     live_plus(1 bsl 80, 5, third, fourth, fifth, sixth),
     live_length([1,2,3], second, third, fourth, fifth),
     error_result(fun() -> live_length([1|2], second, third, fourth, fifth) end),
     arithmetic(1 bsl 80, 7), bad_guard_bifs(bad),
     [cursor(E) || E <- [<<1:3,0:1,2:2>>, <<1:3,1:1,5:4>>, <<0:1>>]]}.
