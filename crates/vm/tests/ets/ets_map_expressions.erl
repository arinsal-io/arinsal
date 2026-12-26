%% Map expressions of match specifications against a model. erl 29.1.1 is no reference when the
%% keys of a map are equal or in another order once they are evaluated: it can return a map that
%% has one key twice, and it changes the keys inside of the compiled program.
-module(ets_map_expressions).
-export([run/2, large/0, traced/4]).

%% The cases From..To that do not give what the model says.
run(From, To) ->
    [{Seed, Failed} || Seed <- lists:seq(From, To), Failed <- one(Seed)].

one(Seed) ->
    {Pid, Ref} = spawn_monitor(fun() -> exit({done, guarded(Seed)}) end),
    receive
        {'DOWN', Ref, process, Pid, {done, Failed}} -> Failed;
        {'DOWN', Ref, process, Pid, Reason} -> [Reason]
    end.

guarded(Seed) ->
    _ = rand:seed(exsss, Seed),
    Map = map(2),
    Rows = [{I, key(), key(), {I}} || I <- lists:seq(1, 1 + r(60))],
    Want = [{I, value(Map, Row)} || {I, _, _, _} = Row <- Rows],
    Heads = [erlang:insert_element(5, Row, M) || {Row, {_, M}} <- lists:zip(Rows, Want)],
    Type = pick([set, ordered_set]),
    T = ets:new(ets_map_expressions, [Type, public | pick([[], [compressed]])]),
    true = ets:insert(T, Heads),
    Head = {'$1', '$2', '$3', '$4', '$5'},
    Body = [{Head, [], [{{'$1', Map}}]}],
    %% A guard and a trace pattern use the constants where they lie in the program.
    Guard = [{Head, [{'=:=', Map, '$5'}], [{{'$1', '$5'}}]}],
    Compiled = ets:match_spec_compile(Guard),
    Results = [{body, ets:select(T, Body)},
               {pages, pages(ets:select(T, Body, 3))},
               {guard, ets:select(T, Guard)},
               {run, ets:match_spec_run(Heads, Compiled)},
               {run_again, ets:match_spec_run(Heads, Compiled)},
               {parallel, parallel(Heads, Compiled)},
               {trace, trace(Map, Rows)}],
    _ = erlang:garbage_collect(),
    Count = ets:select_count(T, [{Head, [{'=:=', Map, '$5'}], [true]}]),
    [{What, Map} || {What, Result} <- Results, not same(Want, lists:keysort(1, Result))]
        ++ [{count, Map} || Count =/= length(Rows)].

%% Equal, each map with its keys in the order of a map, and each key found.
same(Want, Got) ->
    Want =:= Got andalso
        lists:all(fun({{_, W}, {_, G}}) ->
                      maps:to_list(W) =:= maps:to_list(G) andalso
                          lists:all(fun({K, V}) -> map_get(K, G) =:= V end, maps:to_list(W))
                  end, lists:zip(Want, Got)).

pages('$end_of_table') -> [];
pages({Rows, Next}) -> Rows ++ pages(ets:select(Next)).

%% Several processes run one program at the same time.
parallel(Rows, Compiled) ->
    Pids = [spawn_monitor(fun() ->
                exit({ran, [ets:match_spec_run(Rows, Compiled) || _ <- lists:seq(1, 5)]})
            end) || _ <- [1, 2, 3]],
    [[Result]] = [lists:usort(lists:append(
        [receive {'DOWN', Ref, process, Pid, {ran, Rs}} -> Rs end || {Pid, Ref} <- Pids]))],
    Result.

%% The call events of traced/4 with the map as their message.
trace(Map, Rows) ->
    Me = self(),
    Pid = spawn_link(fun() ->
        receive go -> ok end,
        _ = [ets_map_expressions:traced(A, B, C, D) || {A, B, C, D} <- Rows],
        Me ! called
    end),
    Session = trace:session_create(ets_map_expressions, Me, []),
    1 = trace:process(Session, Pid, true, [call]),
    1 = trace:function(Session, {ets_map_expressions, traced, 4},
                       [{['$1', '$2', '$3', '$4'], [], [{message, {{'$1', Map}}}]}], []),
    Pid ! go,
    receive called -> ok end,
    Result = [receive {trace, Pid, call, _, Message} -> Message end || _ <- Rows],
    true = trace:session_destroy(Session),
    Result.

traced(_, _, _, _) -> ok.

%% The sizes for which a large map of constants alone is not the map of their values. Its keys are
%% no terms of the table and no variables, but most are written in another way than their values.
large() -> [N || N <- [33, 34, 100, 3000], not large(N)].

large(N) ->
    Is = lists:seq(1, N),
    Want = maps:from_list([{large_key(I), {I}} || I <- Is]),
    Map = maps:from_list([{large_key_expression(I), {const, {I}}} || I <- Is]),
    N = map_size(Map),
    T = ets:new(ets_map_expressions, [set]),
    Rows = [{I, Want} || I <- [1, 2, 3]],
    true = ets:insert(T, Rows),
    Alone = ets:select(T, [{'_', [], [Map]}]),
    Nested = ets:select(T, [{{'$1', '_'}, [], [[#{map => Map, row => '$1'}, {{Map}}]]}]),
    Results = Alone ++ lists:append([[M, W] || [#{map := M}, {W}] <- Nested]),
    _ = erlang:garbage_collect(),
    9 = length(Results),
    3 =:= ets:select_count(T, [{{'_', '$1'}, [{'=:=', Map, '$1'}], [true]}]) andalso
        lists:all(fun(M) ->
                      M =:= Want andalso maps:to_list(M) =:= maps:to_list(Want) andalso
                          lists:all(fun(I) -> maps:find(large_key(I), M) =:= {ok, {I}} end, Is)
                  end, Results).

large_key(I) ->
    case I rem 5 of
        0 -> I;
        1 -> {I};
        2 -> {I, x};
        3 -> [{I}];
        4 -> #{key => {I}}
    end.

large_key_expression(I) ->
    case I rem 5 of
        0 -> I;
        1 -> {const, {I}};
        2 -> {{I, x}};
        3 -> [{{I}}];
        4 -> #{key => {{I}}}
    end.

%% An expression for a small map. Different expressions of keys can have equal values.
map(D) ->
    Dynamic = r(3) =:= 0,
    maps:from_list([{key_expression(Dynamic), value_expression(D - 1)}
                    || _ <- lists:seq(1, pick([1, 2, 3, 5, 8, 16, 31]))]).

key_expression(true) -> pick(['$2', '$3', {element, 1, '$4'}, key_expression(false)]);
key_expression(false) ->
    case {r(3), key()} of
        {0, K} when is_tuple(K) -> {K};
        {0, K} when not is_map(K), not is_list(K) -> K;
        {_, K} -> {const, K}
    end.

key() ->
    pick([ok, a, zebra, ets_map_expressions_first, ets_map_expressions_second, 0, 1, 1.0, -7,
          1 bsl 70, 2.5, {t, 1}, {t, 2}, {}, [], [x], <<"key">>, #{a => 1}, {const, a}, r(40)]).

value_expression(D) ->
    pick(['$1', '$4', {{'$1', x}}, ['$1' | tail], {const, {'$1'}}, 17, atom,
          case D > 0 of true -> map(D); false -> '$2' end]).

%% What an expression is for a row: later keys of the expression replace equal ones before them.
value('$1', Row) -> element(1, Row);
value('$2', Row) -> element(2, Row);
value('$3', Row) -> element(3, Row);
value('$4', Row) -> element(4, Row);
value({const, C}, _) -> C;
value({element, N, E}, Row) -> element(N, value(E, Row));
value({T}, Row) when is_tuple(T) -> list_to_tuple([value(E, Row) || E <- tuple_to_list(T)]);
value([H | T], Row) -> [value(H, Row) | value(T, Row)];
value(M, Row) when is_map(M) ->
    lists:foldl(fun({K, V}, Acc) -> Acc#{value(K, Row) => value(V, Row)} end, #{},
                maps:to_list(M));
value(X, _) -> X.

r(N) -> rand:uniform(N) - 1.
pick(L) -> lists:nth(rand:uniform(length(L)), L).
