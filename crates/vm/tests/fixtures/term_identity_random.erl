%% Pairs of terms whose answer is known when they are made: a copy that shares nothing, or a copy
%% with one place changed. Every user of the relation is asked for each pair, and must give the
%% known answer; the digest compares the order, `==` and the hashes with the other runtime.
-module(term_identity_random).
-export([run/2, fixed/0]).

run(Seed, Rounds) ->
    rand:seed(exsss, Seed),
    T = {ets:new(s, [set]), ets:new(o, [ordered_set]), ets:new(b, [bag])},
    D = lists:foldl(fun(N, D) -> round_(N, T, D) end, 0, lists:seq(1, Rounds)),
    [ets:delete(X) || X <- tuple_to_list(T)],
    D.

r(N) -> rand:uniform(N).
pick(L) -> lists:nth(r(length(L)), L).

round_(N, Tabs, D) ->
    A = gen(r(5) - 1),
    B = copy(A),
    is(true, asks(A, B, Tabs), {N, equal, A, B}),
    C = case change(A) of none -> {A, A}; X -> X end,
    is(false, asks(A, C, Tabs), {N, changed, A, C}),
    is(false, asks(C, A, Tabs), {N, changed, C, A}),
    erlang:phash2({D, A < C, C < A, A == C, erlang:phash2(A), erlang:phash2(C), min(A, C) =:= A,
                    %% The list is sorted by the order, in which funs of two builds of a module are the same.
                    maps:size(maps:from_list([{A, 1}, {C, 2}])), maps:size(#{A => 1, C => 2}), length(lists:usort([A, C, B]))}).

is(V, L, Info) ->
    case [I || {I, X} <- lists:enumerate(L), X =/= V] of [] -> ok; Bad -> error({wrong, V, Bad, Info}) end.

%% The answers of all that use `=:=`, or its hash. Each must be the same.
asks(A, B, {S, O, G}) ->
    Pad = r(3),
    M = pad(Pad, #{A => v}),
    Big = maps:merge(maps:from_list([{{p, I}, I} || I <- lists:seq(1, 40)]), #{A => v}),
    ets:insert(S, {A}), ets:insert(G, {A, 1}), ets:insert(G, {B, 1}),
    ets:insert(O, {{A, 1.5}}),
    self() ! {other, A}, self() ! {msg, A},
    Got = receive {msg, B} -> true after 0 -> receive {msg, _} -> false end end,
    receive {other, _} -> ok end,
    L = [
        A =:= B, not (A =/= B), {x, A} =:= {x, B}, [A | x] =:= [B | x], {A, y} =:= {B, y}, #{k => A} =:= #{k => B}, #{A => 1} =:= #{B => 1},
        case {A, B} of {Z, Z} -> true; _ -> false end,
        maps:is_key(B, M), is_map_key(B, Big), maps:find(B, M) =:= {ok, v}, maps:get(B, Big, none) =:= v, case M of #{B := v} -> true; _ -> false end,
        maps:size(M#{B => w}) =:= maps:size(M), maps:size(maps:put(B, w, Big)) =:= maps:size(Big),
        maps:size(maps:remove(B, M)) =:= maps:size(M) - 1, maps:take(B, M) =/= error,
        try maps:get(B, M#{B := w}) =:= w catch error:{badkey, _} -> false end,
        try maps:update(B, w, Big), true catch error:{badkey, _} -> false end,
        lists:member(B, ['$other', A]), ['$other', A] -- [B] =:= ['$other'], ets:member(S, B), length(ets:lookup(G, B)) =:= 1 andalso length(ets:lookup(G, A)) =:= 1 andalso ets:info(G, size) =:= 1,
        Got
    ],
    %% Equal terms have equal hashes, and nothing between them in the order.
    Eq = A =:= B,
    true = (not Eq) orelse (erlang:phash2(A) =:= erlang:phash2(B) andalso A == B andalso not (A < B) andalso not (A > B) andalso A =< B
                            andalso ets:member(O, {B, 1.5})),
    %% The table of ordered keys and `==` say the same.
    true = (A == B) =:= ets:member(O, {B, 1.5}),
    [ets:delete_all_objects(X) || X <- [S, O, G]],
    L.

pad(1, M) -> M;
pad(2, M) -> maps:merge(#{{a, 1} => 1, {z, 2} => 1, <<"0123456789">> => 1, 1.25 => 1}, M);
pad(3, M) -> maps:merge(maps:from_list([{{b_var, I}, I} || I <- lists:seq(1, 28)]), M).

%% ---- terms -------------------------------------------------------------------------------------
gen(0) -> leaf();
gen(D) ->
    case r(13) of
        13 -> rec(pick([n, m]), [gen(D - 1) || _ <- lists:seq(0, r(4))]);
        1 -> [gen(D - 1) || _ <- lists:seq(1, r(6))];
        2 -> [gen(D - 1), gen(0) | leaf()];
        3 -> maps:from_list([{gen(D - 1), gen(D - 1)} || _ <- lists:seq(1, r(5))]);
        4 -> maps:from_list([{{I, gen(0)}, gen(0)} || I <- lists:seq(1, 30 + r(40))]);
        5 -> X = gen(D - 1), {'fun', X};
        6 -> lists:foldl(fun(_, A) -> pick([[A], {A}, [a | A], {A, b}, #{k => A}, #{A => k}]) end, leaf(), lists:seq(1, r(40)));
        7 -> lists:seq(1, r(40)) ++ [gen(0)];
        8 -> list_to_tuple(lists:duplicate(r(70), x) ++ [gen(0), y]);
        _ -> list_to_tuple([gen(D - 1) || _ <- lists:seq(1, r(4))])
    end.
leaf() ->
    case r(16) of
        1 -> pick([0, 1, -1, (1 bsl 59) - 1, -(1 bsl 59)]);
        2 -> pick([1 bsl 59, -(1 bsl 59) - 1, 1 bsl 63, 1 bsl 64, -(1 bsl 64), 1 bsl 128, (1 bsl 192) + 7]);
        3 -> pick([a, b, '', [], {}, #{}, <<>>]);
        4 -> pick([0.0, -0.0, 1.0, -1.5, 1.0e300, 5.0e-324]);
        5 -> rand:bytes(r(9));
        6 -> rand:bytes(55 + r(20));
        7 -> <<(r(1 bsl 40)):(r(150))>>;
        8 -> ext(pid, {'a@h', r(2), r(3), r(3)});
        9 -> ext(port, {'a@h', r(2), r(3)});
        10 -> ext(ref, {'a@h', r(2), [r(9), r(9), r(9) | pick([[], [0], [0, 0], [3], [0, 4]])]});
        11 -> ext(ref, {node(), 0, [r(9), r(9), r(9) | pick([[], [0, 0], [3, 1]])]});
        12 -> ext('fun', {r(2), r(2), r(2), []});
        13 -> ext('fun', {r(2), r(2), r(2), [leaf(), r(3)]});
        14 -> fun lists:append/1;
        15 -> fun no_mod:f/3;
        16 -> r(200)
    end.

%% A native record; its fields are named by their places.
rec(Name, Vs) -> records:create(m, Name, lists:zip(lists:sublist([f1, f2, f3, f4, f5, f6], length(Vs)), Vs), #{is_exported => true}).
fields(R) -> try records:get_field_names(R) of Fs -> [records:get(F, R) || F <- Fs] catch error:_ -> none end.

%% Terms of other nodes and builds, from their external form.
ext(pid, {N, C, I, S}) -> b2t([88, atom(N), <<I:32, S:32, C:32>>]);
ext(port, {N, C, I}) -> b2t([120, atom(N), <<I:64, C:32>>]);
ext(ref, {N, C, W}) -> b2t([90, <<(length(W)):16>>, atom(N), <<(case N =:= node() of true -> creation(); _ -> C end):32>>, [<<X:32>> || X <- W]]);
ext('fun', {Arity, Uniq, Index, Env}) ->
    Body = [Arity, <<Uniq:128, Index:32, (length(Env)):32>>, atom(m), 97, Index, 97, 5, <<88>>, atom('a@h'), <<1:32, 0:32, 1:32>>,
            [begin <<131, E/binary>> = term_to_binary(X), E end || X <- Env]],
    b2t([112, <<(iolist_size(Body) + 4):32>>, Body]).
atom(N) -> B = atom_to_binary(N), [119, byte_size(B), B].
b2t(L) -> binary_to_term(iolist_to_binary([131 | L])).
creation() -> <<131, 90, 3:16, 119, L, _:L/binary, C:32, _/binary>> = term_to_binary(make_ref()), C.

%% ---- a copy that shares no object, made by one of several ways ---------------------------------
copy(T) ->
    case r(5) of
        1 -> binary_to_term(term_to_binary(T));
        2 -> self() ! {c, T}, receive {c, X} -> X end;
        3 -> E = ets:new(c, [compressed || r(2) =:= 1]), ets:insert(E, {k, T}), [{_, X}] = ets:lookup(E, k), ets:delete(E), X;
        _ -> rebuild(T)
    end.
rebuild(T) when is_tuple(T) -> list_to_tuple([rebuild(X) || X <- tuple_to_list(T)]);
rebuild([H | T]) -> [rebuild(H) | rebuild(T)];
%% The entries in another order, so that a large map is built along another way.
rebuild(M) when is_map(M) -> L = [{rebuild(K), rebuild(V)} || {K, V} <- maps:to_list(M)], maps:from_list(lists:reverse(L));
rebuild(B) when is_bitstring(B) -> O = r(70), N = bit_size(B), <<_:O, X:N/bits, _/bits>> = <<0:O, B/bits, (r(255)):9>>, X;
rebuild(X) when is_float(X); is_integer(X) -> binary_to_term(term_to_binary(X));
rebuild(X) -> case fields(X) of none -> X; Vs -> rec(records:get_name(X), [rebuild(V) || V <- Vs]) end.

%% ---- the same term with one place changed ------------------------------------------------------
change(T) when is_tuple(T), T =/= {} ->
    case r(12) of 1 -> list_to_tuple(tuple_to_list(copy(T)) ++ [x]);
        _ -> I = r(tuple_size(T)), setelement(I, copy(T), change(element(I, T))) end;
change([_ | _] = L) ->
    N = cells(L, 0), at(r(N), L);
change(M) when is_map(M), M =/= #{} ->
    %% Sorted: the order of a large map differs from run to run.
    {K, V} = pick(lists:sort(maps:to_list(M))),
    case r(3) of
        1 -> K1 = change(K), case M of #{K1 := _} -> maps:remove(K, M); _ -> (maps:remove(K, copy(M)))#{K1 => V} end;
        2 -> maps:remove(K, copy(M));
        3 -> (copy(M))#{K => change(V)}
    end;
change(B) when is_bitstring(B), B =/= <<>> ->
    C = rebuild(B), N = bit_size(B), I = r(N) - 1, <<P:I/bits, X:1, S/bits>> = C,
    case r(4) of 1 -> <<P/bits, X:1, S/bits, 0:1>>; 2 -> <<P/bits, S/bits>>; _ -> <<P/bits, (1 - X):1, S/bits>> end;
change(+0.0) -> -0.0;
change(-0.0) -> +0.0;
change(F) when is_float(F) -> <<X:64>> = <<F/float>>, <<G/float>> = <<(X bxor (1 bsl (r(50) - 1))):64>>, G;
change(I) when is_integer(I) ->
    case r(3) of 1 when abs(I) < 1 bsl 50 -> float(I); 2 when I =/= 0 -> -I; _ -> I bxor (1 bsl (r(pick([64, 192])) - 1)) end;
change(F) when is_function(F) ->
    case erlang:fun_info(F, type) of
        {_, external} -> fun other:f/3;
        _ -> [A, <<U:128>>, I, E] = [element(2, erlang:fun_info(F, K)) || K <- [arity, new_uniq, new_index, env]],
            case r(4) of
                1 -> ext('fun', {A + 1, U, I, E});
                2 -> ext('fun', {A, U bxor (1 bsl (r(128) - 1)), I, E});
                3 -> ext('fun', {A, U, I + 1, E});
                4 -> ext('fun', {A, U, I, case E of [] -> [x]; [H | T] -> [change(H) | T] end})
            end
    end;
change(P) when is_pid(P) -> {_, C, I, S} = parts(P), ext(pid, pick([{'b@h', C, I, S}, {'a@h', C + 1, I, S}, {'a@h', C, I + 1, S}, {'a@h', C, I, S + 1}]));
change(P) when is_port(P) -> {_, C, I} = parts(P), ext(port, pick([{'b@h', C, I}, {'a@h', C + 1, I}, {'a@h', C, I + 1}, {'a@h', C, I + (1 bsl 40)}]));
change(R) when is_reference(R) ->
    {N, C, W} = parts(R), I = r(length(W)), {P, [X | S]} = lists:split(I - 1, W),
    ext(ref, {N, C, P ++ [X bxor 1 | S]});
change(X) ->
    case fields(X) of
        none -> changed;
        Vs ->
            case r(6) of
                1 -> rec(other, Vs);
                2 -> rec(records:get_name(X), Vs ++ [1]);
                _ -> {P, [V | S]} = lists:split(r(length(Vs)) - 1, Vs), rec(records:get_name(X), P ++ [change(V) | S])
            end
    end.
cells([_ | T], N) -> cells(T, N + 1);
cells([], N) -> N;
cells(_, N) -> N + 1.
at(1, [H | T]) -> case r(6) of 1 -> [x, copy(H) | copy(T)]; _ -> [change(H) | copy(T)] end;
at(1, T) -> change(T);
at(N, [H | T]) -> [copy(H) | at(N - 1, T)].
parts(T) ->
    case term_to_binary(T) of
        <<131, 88, _, L, N:L/binary, I:32, S:32, C:32>> -> {binary_to_atom(N), C, I, S};
        <<131, 89, _, L, N:L/binary, I:32, C:32>> -> {binary_to_atom(N), C, I};
        <<131, 120, _, L, N:L/binary, I:64, C:32>> -> {binary_to_atom(N), C, I};
        <<131, 90, _:16, _, L, N:L/binary, C:32, W/binary>> -> {binary_to_atom(N), C, [X || <<X:32>> <= W]}
    end.

%% ---- single cases ------------------------------------------------------------------------------
fixed() ->
    Deep = fun(F, Z) -> lists:foldl(fun(_, A) -> F(A) end, Z, lists:seq(1, 100000)) end,
    Nests = [fun(A) -> [A] end, fun(A) -> {A} end, fun(A) -> {A, 1} end, fun(A) -> {1, A, 1} end, fun(A) -> [1 | A] end,
             fun(A) -> [A | b] end, fun(A) -> #{k => A} end, fun(A) -> fun() -> A end end],
    Empty = [#{}, maps:remove(a, #{a => 1}), maps:from_list([]), maps:without([{b}], #{{b} => 1}), maps:filter(fun(_, _) -> false end, #{a => 1}),
             binary_to_term(<<131, 116, 0:32>>), maps:map(fun(_, V) -> V end, #{}), maps:with([], #{a => 1}), element(2, maps:take(x, #{x => 1})),
             maps:from_keys([], 1), maps:merge(#{}, #{}), maps:intersect(#{a => 1}, #{b => 1})],
    %% References with fewer words are the same if the missing ones are zero.
    R = fun(N, W) -> ext(ref, {N, 1, W}) end,
    Refs = [R(N, [1, 2, 3 | W]) || N <- ['a@h', node()], W <- [[], [0], [0, 0], [4, 0], [4], [0, 4]]],
    %% The numbers of an alias of this process, with this one and with another process in it.
    Alias = alias(),
    {_, _, [N1, N2, N3 | _]} = parts(Alias),
    %% The last two numbers of an alias are the two halves of the word of its pid, so those of
    %% another process come from an alias that it makes.
    Self = self(),
    spawn(fun() -> {_, _, [_, _, _ | Owner]} = parts(alias()), Self ! {owner, Owner} end),
    Other = receive {owner, Owner} -> ext(ref, {node(), 0, [N1, N2, N3 | Owner]}) end,
    Aliases = [Alias, copy(Alias), Other, copy(Other)],
    Long = lists:seq(1, 300000),
    {[{Deep(F, 1) =:= Deep(F, 1), Deep(F, 1) =:= Deep(F, 2), Deep(F, 1) == Deep(F, 1.0), Deep(F, 1) < Deep(F, 2)} || F <- Nests],
     lists:usort([{A =:= B, #{A => 1} =:= #{B => 1}, maps:is_key({A, 1}, #{{B, 1} => 1}), erlang:phash2(A) =:= erlang:phash2(B)} || A <- Empty, B <- Empty]),
     [{A =:= B, A == B, maps:is_key(A, #{B => 1}), maps:is_key({A}, #{{B} => 1}), erlang:phash2(A) =:= erlang:phash2(B)} || A <- Refs, B <- Refs],
     [{A =:= B, A == B, maps:is_key(A, #{B => 1}), erts_debug:flat_size(A)} || A <- Aliases, B <- Aliases],
     Long =:= lists:seq(1, 300000), Long =:= lists:seq(1, 299999) ++ [x], Long ++ [a | b] =:= Long ++ [a | c]}.
