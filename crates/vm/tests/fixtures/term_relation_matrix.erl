%% A catalogue of terms of every kind, each of them three times (itself, decoded from its external
%% form, rebuilt part by part), and every term of it against every other one, in both orders.
%% `=:=` in a function body gives the relation; every other user of it (guards, patterns, BIFs
%% called through apply, literals, maps of both sizes on every lookup and update path, tables,
%% match specifications, persistent_term, lists, receive) must give the same answer for the pair
%% itself and for the pair inside a container, and equal terms must have equal hashes. What is
%% returned are the relations as bit rows, which the other runtime must return too.
-module(term_relation_matrix).
-export([run/1, deep/1]).
-compile(nowarn_deprecated_function).

run(Seed) ->
    rand:seed(exsss, Seed),
    Pool = pool(),
    Names = [N || {N, _, _} <- Pool],
    Ts = [T || {_, _, T} <- Pool],
    Tabs = {ets:new(s, [set]), ets:new(o, [ordered_set]), ets:new(b, [bag])},
    Rows = [row(I, X, Pool, Tabs) || {I, X} <- lists:enumerate(Pool)],
    [ets:delete(T) || T <- tuple_to_list(Tabs)],
    [literals(Y) || Y <- Ts],
    Eq = [E || {_, E, _, _, _, _} <- Rows],
    Classes = classes(Eq),
    {{pool, length(Pool), classes, Classes},
     whole_pool(Ts, Eq),
     [mixture(Ts, Eq, K) || K <- [1, 2, 3, 5, 8, 13, 20, 31, 32, 33, 40, 70, 150]],
     [neighbours(Ts, Eq, From) || From <- lists:seq(0, length(Ts) - 1, 10)],
     order(Ts),
     lists:zip(Names, Rows)}.

%% Terms nested so deep that the stack of the comparison grows beyond its frame, compared many
%% times with each way out: equal, unequal at the bottom with the stack full, unequal at the
%% top. The memory of the node must not grow with the number of comparisons.
deep(Times) ->
    Nest = fun(Bottom) -> lists:foldl(fun(I, A) when I rem 2 =:= 0 -> [A, I]; (I, A) -> {A, I, x} end, Bottom, lists:seq(1, 60000)) end,
    {A, B, C, D} = {Nest(a), Nest(a), Nest(b), {Nest(a), top}},
    Ask = fun() -> {A =:= B, A =:= C, A =/= C, {A, top} =:= D, {A, bottom} =:= D, A == B, A == C, A < C, C < A, A < B,
                    maps:is_key(C, #{A => 1}), maps:is_key(B, #{A => 1}), lists:member(C, [A]), lists:member(B, [C, A])} end,
    First = Ask(),
    erlang:garbage_collect(),
    Before = erlang:memory(total),
    Same = lists:all(fun(_) -> Ask() =:= First end, lists:seq(1, Times)),
    erlang:garbage_collect(),
    {First, Same, erlang:memory(total) - Before < 16 * 1024 * 1024}.

%% ---- one term against the whole catalogue ------------------------------------------------------
row(I, {_, StableX, X}, Pool, {S, O, G} = Tabs) ->
    ets:insert(S, {X, v}), ets:insert(O, {X, v}),
    persistent_term:put({?MODULE, X}, v),
    Maps = {#{X => v}, {pad(1, X), pad(2, X), pad(3, X), pad(4, X)}, large(X)},
    %% Every user is asked about terms that are identical or of one kind, which are near each
    %% other in the catalogue, and about one pair in six of the others; the operators and the
    %% hashes about all.
    R = [pair(X, Y, StableX andalso StableY, abs(I - J) =< 45 orelse rand:uniform(6) =:= 1, Maps, Tabs)
         || {J, {_, StableY, Y}} <- lists:enumerate(Pool)],
    persistent_term:erase({?MODULE, X}),
    [ets:delete_all_objects(T) || T <- [S, O, G]],
    {phash2_shape(X), bits([E || {E, _, _, _, _} <- R]), bits([L || {_, L, _, _, _} <- R]),
     bits([H || {_, _, H, _, _} <- R]), bits([C || {_, _, _, C, _} <- R]), erlang:phash2([U || {_, _, _, _, U} <- R])}.

%% In erl 29.1.1 two references of another node that differ only in zero words at the end are
%% identical and have different hashes, so what a container that hashes its keys answers for
%% them changes from one start of the node to the next. They are compared and ordered here, and
%% are keys only of containers that do not hash. Arinsal finds the one by the other
%% (internal_hash_differential.rs).
zero_ended(T) when is_reference(T), node(T) =/= node() -> lists:last(element(3, parts(T))) =:= 0;
zero_ended(_) -> false.

%% Terms that are not put into one container with others. Besides the references above: funs of
%% two builds of a module that have the same index and old unique number are not identical and
%% are equal in the term order, by which erl 29.1.1 sorts the keys it is given before it drops
%% those that are there twice, so `maps:from_list/1` keeps either one of them or both.
alone(T) when is_function(T) -> erlang:fun_info(T, module) =:= {module, other_build};
alone(T) -> zero_ended(T).

%% The hash of a term that is the same in both runtimes: of its kind only if it has a part that
%% this node made.
phash2_shape(X) -> case local(X) of true -> local; false -> erlang:phash2(X) end.

pair(X, Y, Stable, Near, Maps, Tabs) ->
    E = X =:= Y,
    L = X == Y,
    H = erlang:phash2(X) =:= erlang:phash2(Y),
    true = E =:= guard_eq(Y, X),
    true = L =:= guard_loose(Y, X),
    true = (not E) orelse (L andalso H),
    1 = length([1 || true <- [X < Y, L, X > Y]]),
    Inside = case E orelse Near of
                 true -> users(X, Y, E, L, H, Maps, Tabs);
                 false -> []
             end,
    {E, L, H, Stable andalso X < Y, Inside}.

users(X, Y, E, L, H, {Small, Pads, Large}, {S, O, G}) ->
    Padded = element(rand:uniform(4), Pads),
    ets:insert(G, {X, 1}), ets:insert(G, {Y, 1}),
    Bag = ets:info(G, size) =:= 1,
    ets:delete_all_objects(G),
    self() ! {other, X}, self() ! {msg, X},
    Got = receive {msg, Y} -> true after 0 -> receive {msg, _} -> false end end,
    receive {other, _} -> ok end,
    Exact = [
        not (X =/= Y), guard_eq(X, Y), not guard_ne(X, Y), same_var(X, Y), same_var2({X, Y}),
        apply(erlang, op('=:='), [X, Y]), not apply(erlang, op('=/='), [X, Y]),
        Y =:= X, apply(erlang, op('=:='), [Y, X]),
        maps:is_key(Y, Small), is_map_key(Y, Small), maps:find(Y, Small) =:= {ok, v}, maps:get(Y, Small, none) =:= v,
        match_key(Y, Small), try maps:get(Y, Small) =:= v catch error:{badkey, _} -> false end,
        maps:size(Small#{Y => w}) =:= 1, maps:size(maps:put(Y, w, Small)) =:= 1, maps:remove(Y, Small) =:= #{},
        maps:take(Y, Small) =:= {v, #{}}, update(Y, Small), try maps:update(Y, w, Small) =:= #{X => w} catch error:{badkey, _} -> false end,
        maps:find(Y, Padded) =:= {ok, v}, match_key(Y, Padded), maps:get(Y, Padded, none) =:= v,
        try Padded#{Y := w} =:= Padded#{X := w} catch error:{badkey, _} -> false end,
        maps:put(Y, w, Padded) =:= maps:put(X, w, Padded), maps:remove(Y, Padded) =:= maps:remove(X, Padded),
        maps:take(Y, Padded) =:= maps:take(X, Padded),
        lists:member(Y, [other, X]), [other, X] -- [Y] =:= [other], lists:delete(Y, [X]) =:= [],
        Got
        | case rand:uniform(8) of
              1 -> [ets:select(S, [{{'$1', '_'}, [{'=:=', '$1', {const, Y}}], [true]}]) =:= [true],
                    ets:select(S, [{{'$1', '_'}, [{'=/=', '$1', {const, Y}}], [true]}]) =:= []];
              _ -> []
          end
    ],
    all(E, Exact, {exact, X, Y}),
    Loose = [
        not (X /= Y), Y == X, apply(erlang, op('=='), [X, Y]), not apply(erlang, op('/='), [X, Y]), guard_loose(X, Y),
        ets:member(O, Y), lists:keyfind(Y, 1, [{X, v}]) =/= false, lists:keymember(Y, 1, [{X, v}]),
        (X =< Y) andalso (X >= Y), not (X < Y) andalso not (X > Y)
        | case rand:uniform(8) of
              1 -> [ets:select(S, [{{'$1', '_'}, [{'==', '$1', {const, Y}}], [true]}]) =:= [true]];
              _ -> []
          end
    ],
    all(L, Loose, {loose, X, Y}),
    %% The users that hash the key first.
    Hashed = [
        maps:is_key(Y, Large), match_key(Y, Large), maps:find(Y, Large) =:= {ok, v}, update(Y, Large),
        maps:size(Large#{Y => w}) =:= maps:size(Large), maps:size(maps:remove(Y, Large)) < maps:size(Large),
        maps:take(Y, Large) =/= error,
        ets:member(S, Y), ets:lookup(S, Y) =/= [], ets:lookup_element(S, Y, 2, none) =:= v, Bag,
        persistent_term:get({?MODULE, Y}, none) =:= v
    ],
    case zero_ended(X) orelse zero_ended(Y) of
        true -> true = E orelse not lists:member(true, Hashed);
        false -> all(E, Hashed, {hashed, X, Y})
    end,
    %% Identical terms are equal, have equal hashes, and one of the three orders holds.
    true = (not E) orelse (L andalso H andalso erlang:phash(X, 1 bsl 27) =:= erlang:phash(Y, 1 bsl 27)),
    true = (X < Y) =:= (Y > X),
    true = (X < Y) =:= apply(erlang, op('<'), [X, Y]),
    true = (X >= Y) =:= apply(erlang, op('>='), [X, Y]),
    true = (min(X, Y) =:= X) =:= (X =< Y),
    [inside(W, X, Y, E) || W <- lists:seq(1, wraps()), rand:uniform(7) =:= 1].

%% The same relation between the two terms as parts of two containers of one shape. `==` of the
%% containers goes to the result: a key of a map is compared exactly, an element is not.
inside(W, X, Y, E) ->
    A = wrap(W, X), B = wrap(W, Y),
    M = #{A => v},
    all(E, [A =:= B, not (A =/= B), B =:= A, guard_eq(A, B), apply(erlang, op('=:='), [A, B]),
            maps:is_key(B, M), match_key(B, M), update(B, M), lists:member(B, [A])], {inside, W, X, Y}),
    true = (not E) orelse erlang:phash2(A) =:= erlang:phash2(B),
    1 = length([1 || true <- [A < B, A == B, A > B]]),
    true = zero_ended(X) orelse zero_ended(Y) orelse maps:is_key(B, large(A)) =:= E,
    {W, A == B}.

wraps() -> 20.
wrap(1, T) -> {T};
wrap(2, T) -> {T, x};
wrap(3, T) -> {x, T};
wrap(4, T) -> {x, T, y};
wrap(5, T) -> {1, 2, 3, T};
wrap(6, T) -> [T];
wrap(7, T) -> [T | x];
wrap(8, T) -> [x | T];
wrap(9, T) -> [x, T, y];
wrap(10, T) -> #{k => T};
wrap(11, T) -> #{T => k};
wrap(12, T) -> {{{T}}};
wrap(13, T) -> [[[T]]];
wrap(14, T) -> {x, [T], #{k => {T}}};
wrap(15, T) -> fun() -> T end;
wrap(16, T) -> fun(A) -> {A, T, x} end;
wrap(17, T) -> maps:from_list([{{p, I}, I} || I <- lists:seq(1, 40)] ++ [{last, T}]);
wrap(18, T) -> lists:foldl(fun(I, A) when I rem 3 =:= 0 -> [A]; (I, A) when I rem 3 =:= 1 -> {A, I}; (_, A) -> #{k => A} end, T, lists:seq(1, 60));
wrap(19, T) -> {T, T};
wrap(20, T) -> [{b_var, 17}, <<"abcdefgh">>, T | T].

guard_eq(X, Y) when X =:= Y -> true;
guard_eq(_, _) -> false.
guard_ne(X, Y) when X =/= Y -> true;
guard_ne(_, _) -> false.
guard_loose(X, Y) when X == Y, not (X /= Y) -> true;
guard_loose(_, _) -> false.
same_var(X, X) -> true;
same_var(_, _) -> false.
same_var2({X, X}) -> true;
same_var2(_) -> false.
match_key(K, M) -> case M of #{K := v} -> true; #{} -> false end.
update(K, M) -> try M#{K := w} of #{K := w} = N -> maps:size(N) =:= maps:size(M) catch error:{badkey, _} -> false end.
%% The name of an operator that the compiler cannot see, so that the BIF is called.
op(Name) -> list_to_atom(atom_to_list(Name)).

all(V, L, Info) ->
    case [I || {I, X} <- lists:enumerate(L), X =/= V] of
        [] -> ok;
        Bad -> error({disagree, V, Bad, Info})
    end.

%% A small map with keys of the kind of the one looked for, and a large one.
pad(1, X) -> #{X => v};
pad(2, X) -> maps:merge(#{{a, 1} => 1, {z, 2} => 1, <<"0123456789">> => 1, 1.25 => 1, [a] => 1, 1 bsl 70 => 1}, #{X => v});
pad(3, X) -> maps:merge(maps:from_list([{{b_var, I}, I} || I <- lists:seq(1, 28)]), #{X => v});
pad(4, X) -> maps:merge(maps:from_list([{K, 1} || K <- near(X)]), #{X => v}).
large(X) -> maps:merge(maps:from_list([{{p, I}, I} || I <- lists:seq(1, 40)]), #{X => v}).

%% Terms that are not the given one but begin as it does.
near(X) when is_tuple(X) -> [erlang:append_element(X, 1), {X}, list_to_tuple([n | tuple_to_list(X)]), [X]];
near([H | T]) -> [[H, n | T], [n | T], [H | n], {H, T}];
near(X) when is_bitstring(X) -> [<<X/bits, 0:1>>, <<X/bits, 0:8>>, <<0:8, X/bits>>, <<1:1, X/bits>>];
near(X) when is_integer(X) -> [X + 1, -X - 1, X bsl 64, float(X band 16#fffff) + 0.5];
near(X) when is_float(X) -> [X + 1.0, -X - 1.0, trunc(X) + 1 bsl 64];
near(X) when is_map(X) -> [X#{n => n}, maps:to_list(X), {X}];
near(X) -> [{X}, [X], #{X => X}].

%% ---- literals ----------------------------------------------------------------------------------
%% For each literal of the module: the generic relation with the literal as one of two variables,
%% and the instructions that have the literal as their operand.
literals(Y) ->
    [begin
         All = lit(I, Y),
         all(Lit =:= Y, All, {literal, I, Y}),
         true = (Lit == Y) =:= lit_loose(I, Y),
         true = (maps:get(Y, lit_map(), none) =:= I) =:= (Lit =:= Y),
         true = (lit_key(I, #{Y => v, {pad, I} => 1}) =:= v) =:= (Lit =:= Y)
     end || {I, Lit} <- lits()],
    ok.

lits() ->
    [{1, {x, 3}}, {2, {b_var, 17}}, {3, <<"abc">>}, {4, <<"abcdefgh">>}, {5, 1.0}, {6, 18446744073709551616},
     {7, "abc"}, {8, [x | y]}, {9, #{a => 1}}, {10, {x, {y}}}, {11, -0.0}, {12, {}}, {13, <<5:63>>},
     {14, -1152921504606846977}, {15, [{x, 3}]}, {16, {x, 3.0}}].
lit_map() ->
    #{{x, 3} => 1, {b_var, 17} => 2, <<"abc">> => 3, <<"abcdefgh">> => 4, 1.0 => 5, 18446744073709551616 => 6,
      "abc" => 7, [x | y] => 8, #{a => 1} => 9, {x, {y}} => 10, -0.0 => 11, {} => 12, <<5:63>> => 13,
      -1152921504606846977 => 14, [{x, 3}] => 15, {x, 3.0} => 16}.

lit(1, Y) -> [Y =:= {x, 3}, {x, 3} =:= Y, not (Y =/= {x, 3}), case Y of {x, 3} -> true; _ -> false end, lg(1, Y)];
lit(2, Y) -> [Y =:= {b_var, 17}, {b_var, 17} =:= Y, not (Y =/= {b_var, 17}), case Y of {b_var, 17} -> true; _ -> false end, lg(2, Y)];
lit(3, Y) -> [Y =:= <<"abc">>, <<"abc">> =:= Y, not (Y =/= <<"abc">>), case Y of <<"abc">> -> true; _ -> false end, lg(3, Y)];
lit(4, Y) -> [Y =:= <<"abcdefgh">>, <<"abcdefgh">> =:= Y, not (Y =/= <<"abcdefgh">>), case Y of <<"abcdefgh">> -> true; _ -> false end, lg(4, Y)];
lit(5, Y) -> [Y =:= 1.0, 1.0 =:= Y, not (Y =/= 1.0), case Y of 1.0 -> true; _ -> false end, lg(5, Y)];
lit(6, Y) -> [Y =:= 18446744073709551616, 18446744073709551616 =:= Y, not (Y =/= 18446744073709551616), case Y of 18446744073709551616 -> true; _ -> false end, lg(6, Y)];
lit(7, Y) -> [Y =:= "abc", "abc" =:= Y, not (Y =/= "abc"), case Y of "abc" -> true; _ -> false end, lg(7, Y)];
lit(8, Y) -> [Y =:= [x | y], [x | y] =:= Y, not (Y =/= [x | y]), case Y of [x | y] -> true; _ -> false end, lg(8, Y)];
lit(9, Y) -> [Y =:= #{a => 1}, #{a => 1} =:= Y, not (Y =/= #{a => 1}), lg(9, Y)];
lit(10, Y) -> [Y =:= {x, {y}}, {x, {y}} =:= Y, not (Y =/= {x, {y}}), case Y of {x, {y}} -> true; _ -> false end, lg(10, Y)];
lit(11, Y) -> [Y =:= -0.0, -0.0 =:= Y, not (Y =/= -0.0), case Y of -0.0 -> true; _ -> false end, lg(11, Y)];
lit(12, Y) -> [Y =:= {}, {} =:= Y, not (Y =/= {}), case Y of {} -> true; _ -> false end, lg(12, Y)];
lit(13, Y) -> [Y =:= <<5:63>>, <<5:63>> =:= Y, not (Y =/= <<5:63>>), case Y of <<5:63>> -> true; _ -> false end, lg(13, Y)];
lit(14, Y) -> [Y =:= -1152921504606846977, -1152921504606846977 =:= Y, not (Y =/= -1152921504606846977), lg(14, Y)];
lit(15, Y) -> [Y =:= [{x, 3}], [{x, 3}] =:= Y, not (Y =/= [{x, 3}]), case Y of [{x, 3}] -> true; _ -> false end, lg(15, Y)];
lit(16, Y) -> [Y =:= {x, 3.0}, {x, 3.0} =:= Y, not (Y =/= {x, 3.0}), case Y of {x, 3.0} -> true; _ -> false end, lg(16, Y)].

lg(1, Y) when Y =:= {x, 3} -> true;
lg(2, Y) when Y =:= {b_var, 17} -> true;
lg(3, Y) when Y =:= <<"abc">> -> true;
lg(4, Y) when Y =:= <<"abcdefgh">> -> true;
lg(5, Y) when Y =:= 1.0 -> true;
lg(6, Y) when Y =:= 18446744073709551616 -> true;
lg(7, Y) when Y =:= "abc" -> true;
lg(8, Y) when Y =:= [x | y] -> true;
lg(9, Y) when Y =:= #{a => 1} -> true;
lg(10, Y) when Y =:= {x, {y}} -> true;
lg(11, Y) when Y =:= -0.0 -> true;
lg(12, Y) when Y =:= {} -> true;
lg(13, Y) when Y =:= <<5:63>> -> true;
lg(14, Y) when Y =:= -1152921504606846977 -> true;
lg(15, Y) when Y =:= [{x, 3}] -> true;
lg(16, Y) when Y =:= {x, 3.0} -> true;
lg(_, _) -> false.

lit_loose(1, Y) -> Y == {x, 3};
lit_loose(2, Y) -> Y == {b_var, 17};
lit_loose(3, Y) -> Y == <<"abc">>;
lit_loose(4, Y) -> Y == <<"abcdefgh">>;
lit_loose(5, Y) -> Y == 1.0;
lit_loose(6, Y) -> Y == 18446744073709551616;
lit_loose(7, Y) -> Y == "abc";
lit_loose(8, Y) -> Y == [x | y];
lit_loose(9, Y) -> Y == #{a => 1};
lit_loose(10, Y) -> Y == {x, {y}};
lit_loose(11, Y) -> Y == -0.0;
lit_loose(12, Y) -> Y == {};
lit_loose(13, Y) -> Y == <<5:63>>;
lit_loose(14, Y) -> Y == -1152921504606846977;
lit_loose(15, Y) -> Y == [{x, 3}];
lit_loose(16, Y) -> Y == {x, 3.0}.

%% The value under a key that is a literal of the instruction.
lit_key(1, M) -> case M of #{{x, 3} := V} -> V; #{} -> none end;
lit_key(2, M) -> case M of #{{b_var, 17} := V} -> V; #{} -> none end;
lit_key(3, M) -> case M of #{<<"abc">> := V} -> V; #{} -> none end;
lit_key(4, M) -> case M of #{<<"abcdefgh">> := V} -> V; #{} -> none end;
lit_key(5, M) -> case M of #{1.0 := V} -> V; #{} -> none end;
lit_key(6, M) -> case M of #{18446744073709551616 := V} -> V; #{} -> none end;
lit_key(7, M) -> case M of #{"abc" := V} -> V; #{} -> none end;
lit_key(8, M) -> case M of #{[x | y] := V} -> V; #{} -> none end;
lit_key(9, M) -> case M of #{#{a => 1} := V} -> V; #{} -> none end;
lit_key(10, M) -> case M of #{{x, {y}} := V} -> V; #{} -> none end;
lit_key(11, M) -> case M of #{-0.0 := V} -> V; #{} -> none end;
lit_key(12, M) -> case M of #{{} := V} -> V; #{} -> none end;
lit_key(13, M) -> case M of #{<<5:63>> := V} -> V; #{} -> none end;
lit_key(14, M) -> case M of #{-1152921504606846977 := V} -> V; #{} -> none end;
lit_key(15, M) -> case M of #{[{x, 3}] := V} -> V; #{} -> none end;
lit_key(16, M) -> case M of #{{x, 3.0} := V} -> V; #{} -> none end.

%% ---- the catalogue as the keys of one container ------------------------------------------------
%% The numbers of the classes of `=:=`, first members first.
classes(Eq) ->
    lists:sum([case Row band ((1 bsl I) - 1) of 0 -> 1; _ -> 0 end || {I, Row} <- lists:enumerate(0, Eq)]).

bit_length(0) -> 0;
bit_length(N) -> 1 + bit_length(N bsr 1).

whole_pool(Ts0, Eq) ->
    Numbered = [{I, T} || {I, T} <- lists:enumerate(0, Ts0), not alone(T)],
    Ts = [T || {_, T} <- Numbered],
    N = length(Ts),
    %% The last term identical to each, and how many have none before them.
    Last = [begin {I, _} = lists:last(lists:filter(fun({_, X}) -> X =:= T end, Numbered)), I end || T <- Ts],
    Mask = lists:sum([1 bsl I || {I, _} <- Numbered]),
    Last = [bit_length(lists:nth(I + 1, Eq) band Mask) - 1 || {I, _} <- Numbered],
    Classes = length(lists:usort(Last)),
    M = maps:from_list([{T, I} || {I, T} <- Numbered]),
    S = ets:new(w, [set]), B = ets:new(w, [bag]),
    [ets:insert(S, {T, I}) || {I, T} <- Numbered],
    [ets:insert(B, {T, 1}) || T <- Ts],
    Sizes = {maps:size(M), ets:info(S, size), ets:info(B, size), length(lists:uniq(Ts)), map_size(maps:from_keys(Ts, 1)),
             length(Ts -- lists:uniq(Ts)), sets:size(sets:from_list(Ts, [{version, 2}]))},
    Sizes = {Classes, Classes, Classes, Classes, Classes, N - Classes, Classes},
    Last = [maps:get(T, M) || T <- Ts],
    Last = [begin [{T1, I}] = ets:lookup(S, T), true = T1 =:= T, I end || T <- Ts],
    ets:delete(S), ets:delete(B),
    {terms, N, classes, Classes, usort, length(lists:usort(Ts))}.

%% `K` terms in random order as the keys of a map, built on three ways, and every term of the
%% catalogue looked for in it and taken out of it. The value of a key is the number of the last
%% term put that is identical to it.
mixture(Ts, Eq, K) ->
    N = length(Ts),
    keyed(Ts, Eq, lists:sublist(shuffle(lists:seq(0, N - 1)), K)).

%% Thirty terms that follow each other in the catalogue, and so are of one kind, as the keys of
%% one small map: the search of such a map looks at one or two words of each key first.
neighbours(Ts, Eq, From) ->
    keyed(Ts, Eq, shuffle(lists:seq(From, min(From + 29, length(Ts) - 1)))).

shuffle(L) -> [I || {_, I} <- lists:sort([{rand:uniform(), I} || I <- L])].

keyed(Ts, Eq, Keys0) ->
    T = list_to_tuple(Ts),
    N = tuple_size(T),
    Keys = [I || I <- Keys0, not alone(element(I + 1, T))],
    K = length(Keys),
    Put = lists:foldl(fun(I, M) -> maps:put(element(I + 1, T), I, M) end, #{}, Keys),
    Syntax = lists:foldl(fun(I, M) -> M#{element(I + 1, T) => I} end, #{}, Keys),
    From = maps:from_list([{element(I + 1, T), I} || I <- Keys]),
    true = Put =:= Syntax, true = Put =:= From, true = From == Put,
    true = erlang:phash2(Put) =:= erlang:phash2(From),
    [begin
         Row = lists:nth(J + 1, Eq),
         Want = case [I || I <- Keys, Row band (1 bsl I) =/= 0] of [] -> none; Same -> lists:last(Same) end,
         Y = element(J + 1, T),
         Want = maps:get(Y, Put, none),
         Want = case Put of #{Y := V} -> V; #{} -> none end,
         Want = case maps:find(Y, From) of {ok, V2} -> V2; error -> none end,
         true = (Want =/= none) =:= is_map_key(Y, Syntax),
         true = (Want =/= none) =:= (maps:size(maps:remove(Y, Put)) =:= maps:size(Put) - 1),
         true = (Want =/= none) =:= (maps:size(Put#{Y => new}) =:= maps:size(Put)),
         true = case maps:take(Y, From) of {Want, Rest} -> maps:size(Rest) =:= maps:size(Put) - 1; error -> Want =:= none end,
         true = try maps:get(Y, Put#{Y := new}) =:= new catch error:{badkey, _} -> Want =:= none end
     end || J <- lists:seq(0, N - 1), maps:size(Put) =< 32 orelse not zero_ended(element(J + 1, T))],
    {K, maps:size(Put)}.

%% The order is total: sorted on two ways the catalogue is the same list up to `==`, and no term
%% is less than one before it.
order(Ts) ->
    Sorted = lists:sort(Ts),
    Sorted2 = lists:sort(fun(A, B) -> A =< B end, lists:reverse(Ts)),
    true = Sorted == Sorted2,
    T = list_to_tuple(Sorted),
    N = tuple_size(T),
    [true = element(I, T) =< element(J, T) || I <- lists:seq(1, N), J <- lists:seq(I, N)],
    {sorted, N, length(lists:usort(Ts)), length(lists:umerge([[X] || X <- Sorted]))}.

bits(L) -> lists:foldl(fun({I, true}, A) -> A bor (1 bsl I); (_, A) -> A end, 0, lists:enumerate(0, L)).

%% ---- the catalogue -----------------------------------------------------------------------------
%% {Name, whether its order against the others is the same in every runtime, Term}.
pool() ->
    lists:append([[{N, S, T}, {{decoded, N}, S, binary_to_term(term_to_binary(T))}, {{rebuilt, N}, S, rebuild(T)}]
                  ++ [{{cut, N}, S, cut(T)} || is_binary(T), lists:all(fun(C) -> C < 128 end, binary_to_list(T))]
                  || {N, T} <- lists:enumerate(base()), S <- [not local(T)]]).

%% The same bytes in a binary that was made for more of them and then cut: the conversion of
%% characters cuts its result before a code point that is no character. In erl 29.1.1 a binary on the
%% heap then keeps the header of the longer one, so its size alone tells where its bits end.
cut(B) ->
    {error, Cut, _} = unicode:characters_to_binary(binary_to_list(B) ++ [16#D800 | "012345678"]),
    Cut.

%% Whether a part of the term was made by this node: a reference, a pid, a port.
local(T) when is_reference(T); is_pid(T); is_port(T) -> node(T) =:= node();
local(T) when is_tuple(T) -> lists:any(fun local/1, tuple_to_list(T));
local([H | T]) -> local(H) orelse local(T);
local(T) when is_map(T) -> local(maps:to_list(T));
local(T) when is_function(T) -> local(element(2, erlang:fun_info(T, env)));
local(_) -> false.

base() ->
    R1 = make_ref(), R2 = make_ref(),
    Alias = alias(),
    {_, _, [N1, N2, N3 | Owner]} = parts(Alias),
    Dead = spawn(fun() -> ok end),
    %% The last two numbers of an alias are the two halves of the word of its pid, so those of
    %% another process come from an alias that it makes.
    Self = self(),
    spawn(fun() -> {_, _, [_, _, _ | Words]} = parts(alias()), Self ! {owner, Words} end),
    Other = receive {owner, Words} -> Words end,
    Magic1 = atomics:new(1, []), Magic2 = counters:new(1, []),
    Port = case erlang:ports() of [P | _] -> P; [] -> self() end,
    B = dyn(<<"abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz0123456789">>),
    Big = dyn(1 bsl 64),
    [
     %% Words.
     0, 1, -1, 3, 17, (1 bsl 59) - 1, -(1 bsl 59), a, b, x, b_var, true, [], '',
     %% Numbers on the heap.
     dyn(1 bsl 59), -(1 bsl 59) - 1, 1 bsl 60, -(1 bsl 60), Big, Big + 1, -Big, 1 bsl 127, Big * Big, Big * Big + 1, -(Big * Big),
     (1 bsl 192) + 7, 0.0, -0.0, 1.0, 3.0, 17.0, -1.0, 1.0e300, float(1 bsl 60), float(Big), 5.0e-324,
     %% Bitstrings: in a word, in two, of whole bytes or not, in a binary of their own.
     <<>>, <<1>>, <<"abc">>, <<"abd">>, <<"abcdefg">>, <<"abcdefgh">>, <<"abcdefgX">>, <<"Xbcdefgh">>, <<"abcdefghi">>,
     <<"abcdefghijklmnop">>, <<"abcdefghijklmnoX">>, <<1:1>>, <<0:1>>, <<1:7>>, <<5:63>>, <<5:64>>, <<5:65>>, <<"abcdefgh", 1:1>>,
     <<"abcdefgh", 0:1>>, binary:part(B, 0, 64), binary:part(B, 0, 65), B, <<B/binary, 1:3>>, binary:part(B, 36, 36),
     %% Tuples.
     {}, {x}, {y}, {3}, {x, 3}, {x, 4}, {x, -3}, {y, 3}, {3, x}, {x, 3, 3}, {b_var, 17}, {b_var, 18}, {x, {y}}, {{y}, x}, {x, 3.0},
     {x, <<"abc">>}, {Big, x}, {x, Big}, {x, Big + 1}, {{x, 3}, {x, 3}}, {{x, 3}, {x, 4}}, {1, 2, 3, 4, 5}, {1, 2, 3, 4, 6}, {1, 2, 9, 4, 5},
     {[x], y}, {R1, x}, {x, R1}, {x, R2},
     %% Lists.
     [x], [y], [x | y], [x | 3], [x, 3], [3, x], "abc", "abd", [[x]], [x, [y]], [[x], y], [{x, 3}], [x | {x, 3}], [Big], [1.0], [1],
     lists:seq(1, 50), lists:seq(1, 49) ++ [x], lists:seq(1, 50) ++ x, [x | <<"abc">>],
     %% Maps.
     #{}, #{a => 1}, #{a => 2}, #{b => 1}, #{a => 1, b => 2}, #{{x, 3} => 1}, #{1 => a}, #{1.0 => a}, #{a => 1.0}, #{a => #{a => 1}},
     many(40, x), many(40, y), many(41, x), (many(40, x))#{extra => 1}, many(300, x), (many(300, x))#{{k, 150} := y},
     %% References.
     %% An alias, an ordinary reference with its numbers, and the same alias of another process.
     R1, R2, Alias, alias(), ext(ref, {node(), creation(), [N1, N2, N3]}), ext(ref, {node(), creation(), [N1, N2, N3 | Other]}),
     ext(ref, {node(), creation(), [N1, N2, N3 | Owner]}), Magic1, Magic2, {Magic1}, [Alias],
     ext(ref, {'a@h', 1, [1, 2, 3]}), ext(ref, {'a@h', 1, [1, 2, 4]}), ext(ref, {'a@h', 2, [1, 2, 3]}), ext(ref, {'b@h', 1, [1, 2, 3]}),
     ext(ref, {'a@h', 1, [1, 2, 3, 0]}), ext(ref, {'a@h', 1, [1, 2, 3, 0, 0]}), ext(ref, {'a@h', 1, [1, 2, 3, 4, 0]}), ext(ref, {'a@h', 1, [1, 2, 3, 0, 4]}),
     ext(ref, {'a@h', 1, [1]}), ext(ref, {'a@h', 1, [1, 0]}), ext(ref, {'a@h', 1, [1, 0, 0]}), ext(ref, {'a@h', 1, [1, 2]}),
     %% Pids and ports.
     self(), Dead, Port, ext(pid, {'a@h', 1, 1, 0}), ext(pid, {'a@h', 1, 2, 0}), ext(pid, {'a@h', 1, 1, 1}), ext(pid, {'a@h', 2, 1, 0}),
     ext(pid, {'b@h', 1, 1, 0}), ext(port, {'a@h', 1, 1}), ext(port, {'a@h', 1, 2}), ext(port, {'a@h', 2, 1}), ext(port, {'b@h', 1, 1}),
     ext(port, {'a@h', 1, 1 bsl 40}), {ext(pid, {'a@h', 1, 1, 0})}, [ext(port, {'a@h', 1, 1})],
     %% Funs.
     fun lists:append/1, fun lists:append/2, fun lists:reverse/1, fun no_mod:f/3, fun no_mod:f/2, fun dyn/1,
     fun() -> ok end, fun() -> error end, fun(A) -> A end, closure(x), closure(y), closure({x, 3}), closure({x, 4}), closure(R1),
     closure2(x, y), closure2(x, z), closure2({x, 3}, <<"abc">>),
     ext('fun', {0, 1, 1, []}), ext('fun', {1, 1, 1, []}), ext('fun', {0, 2, 1, []}), ext('fun', {0, 1, 2, []}),
     ext('fun', {0, 1, 1, [x]}), ext('fun', {0, 1, 1, [y]}), ext('fun', {0, 2, 1, [x]}), ext('fun', {0, 1, 1, [x, {x, 3}]}),
     {fun lists:append/1}, [closure(x)]
    ].

%% A term that the compiler cannot know, so that the operations on it run.
dyn(T) -> binary_to_term(term_to_binary(T)).
closure(V) -> fun() -> V end.
closure2(V, W) -> fun(A) -> {A, V, W} end.
many(N, V) -> maps:from_list([{{k, I}, V} || I <- lists:seq(1, N)]).

%% The term again, with no object of the old one where its kind can be built.
rebuild(T) when is_tuple(T) -> list_to_tuple([rebuild(X) || X <- tuple_to_list(T)]);
rebuild([H | T]) -> [rebuild(H) | rebuild(T)];
rebuild(M) when is_map(M) -> maps:from_list(lists:reverse([{rebuild(K), rebuild(V)} || {K, V} <- maps:to_list(M)]));
rebuild(B) when is_bitstring(B) ->
    O = lists:nth(rand:uniform(5), [1, 3, 8, 61, 64]), N = bit_size(B),
    <<_:O, X:N/bits, _/bits>> = <<0:O, B/bits, 16#1ff:9>>,
    X;
rebuild(X) when is_integer(X) -> (X + dyn(1 bsl 70)) - dyn(1 bsl 70);
rebuild(X) when is_float(X) -> <<Y/float>> = dyn(<<X/float>>), Y;
rebuild(X) -> X.

%% Terms of other nodes and of other builds of a module, from their external form.
ext(pid, {N, C, I, S}) -> b2t([88, atom(N), <<I:32, S:32, C:32>>]);
ext(port, {N, C, I}) -> b2t([120, atom(N), <<I:64, C:32>>]);
ext(ref, {N, C, W}) -> b2t([90, <<(length(W)):16>>, atom(N), <<C:32>>, [<<X:32>> || X <- W]]);
ext('fun', {Arity, Uniq, Index, Env}) ->
    Body = [Arity, <<Uniq:128, Index:32, (length(Env)):32>>, atom(other_build), 97, Index, 97, 5, <<88>>, atom('a@h'), <<1:32, 0:32, 1:32>>,
            [begin <<131, E/binary>> = term_to_binary(X), E end || X <- Env]],
    b2t([112, <<(iolist_size(Body) + 4):32>>, Body]).
atom(N) -> B = atom_to_binary(N), [119, byte_size(B), B].
b2t(L) -> binary_to_term(iolist_to_binary([131 | L])).
creation() -> element(2, parts(make_ref())).
parts(T) ->
    <<131, 90, _:16, 119, L, N:L/binary, C:32, W/binary>> = term_to_binary(T),
    {binary_to_atom(N), C, [X || <<X:32>> <= W]}.
