%% Random comparison of the order of terms: small maps with keys of every kind, large maps, and
%% terms whose first difference comes after equal parts of many kinds.
%% One digest per 100 rounds: the same seed must give the same list on every runtime.
-module(term_order_random).
-export([atoms/0, run/2, ext/1]).

%% Small maps have atoms in the order in which they were made, which is not the order of the terms
%% here. No other module may have them.
atoms() -> [ord_e, ord_b, ord_f, ord_a, ord_d, ord_c].

ext(X) -> X.
r(N) -> rand:uniform(N).
pick(L) -> lists:nth(r(length(L)), L).

run(Seed, Rounds) ->
    rand:seed(exsss, Seed),
    put(refs, [make_ref(), alias(), atomics:new(1, []), make_ref(), atomics:new(1, []), alias()]),
    loop(1, Rounds, 0).

loop(I, N, _) when I > N -> [];
loop(I, N, D0) ->
    D = erlang:phash2({D0, round()}),
    case I rem 100 of 0 -> [{I, D} | loop(I + 1, N, D)]; _ -> loop(I + 1, N, D) end.

round() ->
    A = term(r(4)),
    [B, C] = [change(A, pick([2, 5, 20, 100])) || _ <- [1, 2]],
    [refs(pick(get(refs)), pick(get(refs))) | [order(X, Y) || X <- [A, B, C], Y <- [A, B, C]]].

%% When they were made decides. The numbers in the text are these of the term, the last one first.
refs(A, B) ->
    Numbers = fun(R) -> [list_to_integer(N) || N <- string:tokens(ref_to_list(R), "#Ref<.>")] end,
    [NA, NB] = [Numbers(R) || R <- [A, B]],
    Same = length(NA) =:= length(NB),
    {not Same orelse (A < B) =:= (NA < NB), not Same orelse ({A, 1} > {B, 2}) =:= (NA > NB), (A == B) =:= (NA =:= NB)}.

order(A, B) ->
    {{A, 1} == {B, 1.0}, {1, A, 1, x} < {1, B, 1.0, y}, [A, 1 | A] < [B, 1.0 | B],
     #{ord_e => A, ord_b => 1} < #{ord_e => B, ord_b => 1.0}, #{ord_e => B, ord_a => 1.0} > #{ord_e => A, ord_a => 1}, A < B, A == B, A >= B, sign(erts_internal:cmp_term(A, B)), {A, 1} < {B, 2}, [[A], 2] < [[B], 1],
     {{A, 1}, {A, 2}} < {{B, 1}, {B, 1}}, #{ord_c => A, ord_a => 1} < #{ord_c => B, ord_a => 1.0},
     #{A => 1} == #{B => 1}, lists:sort([{B, 1}, {A, 2}, {B, 0}, {A, 0}]) =:= [{A, 0}, {A, 2}, {B, 0}, {B, 1}],
     max(A, B) =:= A, lists:usort([A, B]) =:= [A, B]}.

sign(0) -> 0;
sign(N) when N < 0 -> -1;
sign(_) -> 1.

term(0) ->
    case r(6) of 1 -> identifier(); _ -> simple() end;
term(D) ->
    case r(13) of
        13 -> record([term(D - 1), term(0), term(0)]);
        N when N < 6 -> map(D - 1);
        6 -> large(D - 1);
        7 -> F = term(D - 1), fun() -> F end;
        8 -> [term(D - 1) | term(D - 1)];
        9 -> [term(D - 1) || _ <- lists:seq(1, r(4))];
        10 -> lists:duplicate(r(12), $a) ++ [term(0)];
        _ -> list_to_tuple([term(D - 1) || _ <- lists:seq(1, r(4))])
    end.

simple() ->
    pick([-(1 bsl 64) - 1, (1 bsl 64) + 1, (1 bsl 140) + 1, -(1 bsl 140), 1, 1.0, 2, 0.0, -0.0, 1 bsl 64, float(1 bsl 64), -(1 bsl 64), 1 bsl 140, 1.5, [], {}, #{}, ord_a, ord_b, ord_f,
          <<>>, <<"ab">>, <<"abcdefgh">>, <<"abcdefghi">>, <<5:3>>, <<"abcdefgh", 1:1>>, <<"ab", 0:4>>,
          fun ?MODULE:ext/1, fun lists:map/2, built(), built()]).

%% References of this node, and the identifiers of others.
identifier() ->
    Node = pick([<<"n@a">>, <<"n@b">>]),
    N = fun() -> <<(r(3) - 1):32>> end,
    binary_to_term(case r(4) of
        1 -> <<131, 90, 3:16, 119, (byte_size(atom_to_binary(node()))), (atom_to_binary(node()))/binary, 0:32, (N())/binary, (N())/binary, (N())/binary>>;
        2 -> C = r(5), <<131, 90, C:16, 119, 3, Node/binary, (r(2)):32, << <<(N())/binary>> || _ <- lists:seq(1, C) >>/binary>>;
        3 -> <<131, 88, 119, 3, Node/binary, (N())/binary, (N())/binary, (r(2)):32>>;
        4 -> <<131, 120, 119, 3, Node/binary, (r(3)):64, (r(2)):32>>
    end).

%% A fun of a module that is not loaded, from its external form: of two modules, with two indices
%% and two old unique numbers, which order such funs before their variables do.
built() ->
    {Module, Index, Old} = {pick([<<"ord_m">>, <<"ord_n">>]), r(2), r(2)},
    Env = << <<97, (r(2))>> || _ <- lists:seq(1, r(2) - 1) >>,
    Body = <<0, 0:112, Index, Old, Index:32, (byte_size(Env) div 2):32, 119, 5, Module/binary, 97, Index, 97, Old,
             88, 119, 3, "n@a", 1:32, 0:32, 1:32, Env/binary>>,
    binary_to_term(<<131, 112, (byte_size(Body) + 4):32, Body/binary>>).

%% The instance has its fields in another order than the definition. Most records have one
%% definition; the others differ from it in the module, the name, the export, a field or their number.
record(Values) ->
    record(pick([D || {N, D} <- [{8, {?MODULE, ord_a, [ord_c, ord_e, ord_b], true}}, {1, {?MODULE, ord_a, [ord_c, ord_e, ord_b], false}},
                                 {1, {?MODULE, ord_a, [ord_c, ord_e, ord_f], true}}, {1, {?MODULE, ord_b, [ord_c, ord_e, ord_b], true}},
                                 {1, {lists, ord_a, [ord_c, ord_e, ord_b], true}}, {1, {?MODULE, ord_a, [ord_c, ord_e], true}}],
                      _ <- lists:seq(1, N)]), Values).
record({Module, Name, Fields, Exported}, Values) ->
    records:create(Module, Name, lists:zip(Fields, lists:sublist(Values, length(Fields))), #{is_exported => Exported}).

%% Numbers, atoms, and the kinds after them.
keys(N) ->
    [pick(pick([[1, 1.0, 2, 1 bsl 64, float(1 bsl 64)], atoms(),
                atoms(), [<<"a">>, <<"b">>, {1}, {1.0}, "s", #{ord_a => 1}, #{ord_a => 1.0}]]))
     || _ <- lists:seq(1, N)].
map(D) ->
    Keys = case r(2) of 1 -> [pick(atoms()) || _ <- lists:seq(1, r(4))]; 2 -> keys(r(6)) end,
    maps:from_list([{K, term(pick([0, D]))} || K <- Keys]).
large(D) ->
    maps:from_list([{K, 1} || K <- lists:seq(1, 32 + r(4))] ++ [{K, term(pick([0, D]))} || K <- keys(3)]).

%% A copy that shares nothing, with one part in P changed.
change(T, P) ->
    case r(P) of
        1 -> alter(T);
        _ when is_tuple(T) -> list_to_tuple([change(X, P) || X <- tuple_to_list(T)]);
        _ when is_list(T), T =/= [] -> [change(hd(T), P) | change(tl(T), P)];
        _ when is_record(T) ->
            Fields = records:get_field_names(T),
            Values = [change(records:get(F, T), P) || F <- Fields],
            %% Now and then the same values in a record of another definition.
            case r(3) of
                1 -> record(Values ++ [1]);
                _ -> record({records:get_module(T), records:get_name(T), Fields, records:is_exported(T)}, Values)
            end;
        _ when is_map(T) -> maps:from_list([{case r(3 * P) of 1 -> change(K, P); _ -> copy(K) end, change(V, P)} || {K, V} <- entries(T)]);
        _ -> copy(T)
    end.
alter(M) when is_map(M), map_size(M) > 0 ->
    {K, V} = pick(entries(M)),
    case r(4) of 1 -> maps:remove(K, M); 2 -> maps:put(hd(keys(1)), V, maps:remove(K, M)); _ -> M#{K := alter(V)} end;
alter(1) -> 1.0;
alter(1.0) -> 1;
alter(B) when is_bitstring(B), bit_size(B) > 0 ->
    N = r(bit_size(B)) - 1, <<H:N/bits, X:1, T/bits>> = B, <<H/bits, (1 - X):1, T/bits>>;
alter(F) when is_function(F, 0) ->
    %% Mostly another fun of a module that is not loaded for such a one.
    case {erlang:fun_info(F, module), r(4)} of
        {{module, ?MODULE}, _} -> term(r(2) - 1);
        {_, 1} -> term(r(2) - 1);
        _ -> built()
    end;
alter(_) -> term(r(2) - 1).
copy(T) when is_function(T) -> T;
copy(B) when is_bitstring(B) -> case r(3) of 1 -> <<_:3, X/bits>> = <<0:3, B/bits>>, X; 2 -> <<B/bits>>; 3 -> cut(B) end;
copy(T) -> binary_to_term(term_to_binary(T)).
%% The same bytes in a binary that was made for more of them and then cut, which keeps the header
%% of the longer one if it is on the heap.
cut(B) ->
    case is_binary(B) andalso lists:all(fun(C) -> C < 128 end, binary_to_list(B)) of
        true -> {error, X, _} = unicode:characters_to_binary(binary_to_list(B) ++ [16#D800 | "012345678"]), X;
        false -> <<B/bits>>
    end.
%% In an order that does not depend on the numbers of the atoms.
entries(M) -> lists:sort(maps:to_list(M)).
