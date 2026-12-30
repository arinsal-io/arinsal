%% The smallest program with the same difference: greedy cuts in the abstract code of a module.
-module(fuzz_shrink).
-export([shrink/4, exports/1]).

%% `Same(Forms)` says whether the difference is still there; it has to be false for what does not
%% compile. The functions named in `Kept` are only taken out as a whole. Ends when no cut is left,
%% or about 10 seconds after `Seconds`. Returns the program and the number of cuts tried.
shrink(Forms, Kept, Same, Seconds) ->
    put(tried, 0),
    put(ends, erlang:monotonic_time(second) + Seconds),
    put(kept, Kept),
    Cut = passes(exports(Forms), Same),
    %% Functions nobody calls any more go also when the time was over before.
    put(ends, erlang:monotonic_time(second) + 10),
    Small = functions(Cut, Same),
    {Small, erase(tried)}.

passes(Forms, Same) ->
    Steps = [fun functions/2, fun(F, S) -> sequences(F, S) end, fun(F, S) -> single(F, S, 1) end, fun functions/2],
    case lists:foldl(fun(Step, F) -> Step(F, Same) end, Forms, Steps) of
        Forms -> Forms;
        Smaller -> passes(Smaller, Same)
    end.

try_(Forms, Same) ->
    case erlang:monotonic_time(second) < get(ends) of
        true -> put(tried, get(tried) + 1), Same(Forms);
        false -> false
    end.

%% The exports of functions that are gone, taken out.
exports(Forms) ->
    Have = [{N, A} || {function, _, N, A, _} <- Forms],
    [case F of
         {attribute, L, export, Es} -> {attribute, L, export, [E || E <- Es, lists:member(E, Have)]};
         _ -> F
     end || F <- Forms].

%% ---- whole functions ------------------------------------------------------------------------

functions(Forms, Same) ->
    lists:foldl(fun(F, Acc) ->
                        Less = exports(Acc -- [F]),
                        case lists:member(F, Acc) andalso try_(Less, Same) of true -> Less; false -> Acc end
                end, Forms, [F || {function, _, N, _, _} = F <- Forms, N =/= fuzz_cases]).

%% ---- sequences: bodies, clauses, elements ---------------------------------------------------

%% From the outside in: half of a sequence, then a quarter, down to single ones.
sequences(Forms, Same) -> sequences(Forms, Same, 1).

sequences(Forms, Same, I) ->
    Ps = [P || {P, seq} <- paths(Forms)],
    case I > length(Ps) of
        true -> Forms;
        false ->
            P = lists:nth(I, Ps),
            sequences(cut(Forms, P, length(at(Forms, P)) div 2, Same), Same, I + 1)
    end.

cut(Forms, _, 0, _) -> Forms;
cut(Forms, P, Size, Same) -> cut(cut_from(Forms, P, Size, length(at(Forms, P)) - Size, Same), P, Size div 2, Same).

%% The last ones first: what stands behind uses what is before.
cut_from(Forms, _, _, From, _) when From < 0 -> Forms;
cut_from(Forms, P, Size, From, Same) ->
    Seq = at(Forms, P),
    case From + Size > length(Seq) orelse length(Seq) =< Size of
        true -> cut_from(Forms, P, Size, From - 1, Same);
        false ->
            {A, B} = lists:split(From, Seq),
            {Gone, C} = lists:split(Size, B),
            New = without(put_at(Forms, P, A ++ C), P, Gone),
            case try_(New, Same) of
                true -> cut_from(New, P, Size, min(From, length(Seq) - Size) - 1, Same);
                false -> cut_from(Forms, P, Size, From - 1, Same)
            end
    end.

%% The variables of statements that are gone are the atom `none` in the rest of the function.
without(Forms, [N | _], Gone) ->
    case [V || {match, _, {var, _, V}, _} <- Gone] of
        [] -> Forms;
        Vs -> put_at(Forms, [N], subst(at(Forms, [N]), Vs))
    end.

subst({var, L, V} = T, Vs) -> case lists:member(V, Vs) of true -> {atom, L, none}; false -> T end;
subst(T, Vs) when is_tuple(T) -> list_to_tuple(subst(tuple_to_list(T), Vs));
subst([H | T], Vs) -> [subst(H, Vs) | subst(T, Vs)];
subst(T, _) -> T.

%% ---- single expressions ---------------------------------------------------------------------

single(Forms, Same, I) ->
    Ps = [P || {P, node} <- paths(Forms)],
    case I > length(Ps) of
        true -> Forms;
        false ->
            P = lists:nth(I, Ps),
            Node = at(Forms, P),
            case first(fun(New) -> New =/= Node andalso try_(put_at(Forms, P, New), Same) end, smaller(Node)) of
                {ok, New} -> single(put_at(Forms, P, New), Same, I);
                none -> single(Forms, Same, I + 1)
            end
    end.

first(_, []) -> none;
first(F, [X | T]) -> case F(X) of true -> {ok, X}; false -> first(F, T) end.

%% What may stand in the place of an expression, the shortest first.
smaller({integer, _, 0}) -> [];
smaller({integer, L, N}) -> [{integer, L, M} || M <- lists:usort([0, 1, N div 2, N - sign(N)]), abs(M) < abs(N)];
smaller({float, L, F}) -> [{float, L, 1.0} || F =/= 1.0];
smaller({atom, _, _}) -> [];
smaller({nil, _}) -> [];
smaller({var, _, _}) -> [];
smaller({char, L, _}) -> [{integer, L, 0}];
smaller({string, _, ""}) -> [];
smaller({string, L, S}) -> [{string, L, ""}, {string, L, lists:sublist(S, length(S) div 2)}, {string, L, tl(S)}];
smaller({cons, L, H, T}) -> [{nil, L}, T, H];
smaller({tuple, L, Es}) -> [{atom, L, none} | Es] ++ [{tuple, L, Es -- [E]} || E <- Es];
smaller({map, L, Fs}) -> [{map, L, []} || Fs =/= []];
smaller({map, _, M, _}) -> [M];
smaller({bin, L, Es}) -> [{bin, L, []} || Es =/= []] ++ [E || {bin_element, _, E, default, _} <- Es];
smaller({op, L, _, A}) -> [{atom, L, none}, A];
smaller({op, L, _, A, B}) -> [{atom, L, none}, A, B];
smaller({match, _, _, E}) -> [E];
smaller({'catch', _, E}) -> [E];
smaller({block, _, [E]}) -> [E];
smaller({call, L, F, As}) ->
    [{atom, L, none} | As] ++ case F of {'fun', _, {clauses, [{clause, _, [], [], [E]}]}} -> [E]; _ -> [] end;
smaller({'fun', L, {clauses, [{clause, L1, Ps, _, B} | _]}}) ->
    [{atom, L, none}] ++ [{'fun', L, {clauses, [{clause, L1, Ps, [], [{atom, L, ok}]}]}} || B =/= [{atom, L, ok}]];
smaller({'case', L, E, Cs}) -> [{atom, L, none}, E | [{block, L, B} || {clause, _, _, _, B} <- Cs]];
smaller({'if', L, Cs}) -> [{block, L, B} || {clause, _, _, _, B} <- Cs];
smaller({'receive', L, Cs, _, After}) -> [{atom, L, none}, {block, L, After} | [{block, L, B} || {clause, _, _, _, B} <- Cs]];
smaller({'try', L, B, _, _, _}) -> [{block, L, B}];
smaller({Comprehension, L, E, _}) when Comprehension =:= lc; Comprehension =:= bc; Comprehension =:= mc -> [{nil, L}, E];
smaller(T) when is_tuple(T), tuple_size(T) > 2 -> [{atom, element(2, T), none}];
smaller(_) -> [].

sign(N) when N < 0 -> -1;
sign(_) -> 1.

%% ---- places ---------------------------------------------------------------------------------

%% The places of the functions that may change, outer ones first: sequences that may get shorter
%% and expressions.
paths(Forms) ->
    lists:append([walk(F, [I]) || {I, {function, _, N, _, _} = F} <- lists:enumerate(Forms), not lists:member(N, get(kept))]).

walk({function, _, _, _, Cs}, P) -> [{P ++ [5], seq} | kids(Cs, P ++ [5])];
walk({clause, _, Ps, Gs, B}, P) ->
    [{P ++ [5], seq}] ++ kids(Ps, P ++ [3]) ++ [{P ++ [4], seq} || Gs =/= []]
        ++ lists:append([kids(G, P ++ [4, I]) || {I, G} <- lists:enumerate(Gs)]) ++ kids(B, P ++ [5]);
walk({clauses, Cs}, P) -> [{P ++ [2], seq} | kids(Cs, P ++ [2])];
walk({Tag, _, Name}, _) when Tag =:= atom; Tag =:= var; Tag =:= remote, is_atom(Name) -> [];
walk({call, _, F, As}, P) ->
    Fun = case F of {atom, _, _} -> []; {remote, _, _, _} -> []; _ -> walk(F, P ++ [3]) end,
    [{P, node}] ++ Fun ++ kids(As, P ++ [4]);
walk({bin_element, _, E, S, _}, P) -> walk(E, P ++ [3]) ++ case S of default -> []; _ -> walk(S, P ++ [4]) end;
walk(T, P) when is_tuple(T), tuple_size(T) > 1, is_atom(element(1, T)) ->
    Kids = [case X of
                [Y | _] when is_tuple(Y) -> [{P ++ [I], seq} | kids(X, P ++ [I])];
                _ when is_tuple(X), I > 2 -> walk(X, P ++ [I]);
                _ -> []
            end || {I, X} <- lists:enumerate(tuple_to_list(T)), I > 1],
    [{P, node} | lists:append(Kids)];
walk(_, _) -> [].

kids(L, P) -> lists:append([walk(X, P ++ [I]) || {I, X} <- lists:enumerate(L)]).

at(T, []) -> T;
at(T, [I | P]) when is_tuple(T) -> at(element(I, T), P);
at(T, [I | P]) -> at(lists:nth(I, T), P).

put_at(_, [], New) -> New;
put_at(T, [I | P], New) when is_tuple(T) -> setelement(I, T, put_at(element(I, T), P, New));
put_at(T, [I | P], New) -> {A, [X | B]} = lists:split(I - 1, T), A ++ [put_at(X, P, New) | B].
