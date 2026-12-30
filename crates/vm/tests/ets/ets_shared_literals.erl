%% Rows with terms that are literals of the node elsewhere (the empty map and the empty tuple,
%% external funs, definitions of native records), read by every function that reads a table.
-module(ets_shared_literals).
-export([empty_maps/1, funs/1, records/1, outside/0]).

-record #point{x = 1, y = 2}.
-record #nothing{}.

%% Empty maps at each depth, alone and beside terms with a size of their own.
empty_maps(Options) ->
    E = #{},
    Deep = lists:foldl(fun(I, T) -> case I rem 4 of 0 -> {T, E}; 1 -> [T | E]; 2 -> #{I => T, E => I}; 3 -> [E, T] end end,
                       E, lists:seq(1, 12)),
    X = opaque(E),
    run(Options,
        [E, {E}, {E, E}, [E], [E | E], [E, E, E], {{}, E, {}}, #{k => E}, #{E => k}, #{E => E}, #{k => #{k => E}},
         maps:from_list([{I, E} || I <- lists:seq(1, 40)]), maps:from_list([{{I, E}, [E]} || I <- lists:seq(1, 40)]),
         {E, 1.5}, {1 bsl 70, E}, {<<"abc">>, E, <<1:3>>}, {E, binary:copy(<<7>>, 100), E}, fun() -> X end, Deep],
        [1, E, {E}, {1, E}, [E | E], #{E => E}]).

%% `erl` crashes when it reads these and the native records from a compressed table.
funs(Options) ->
    M = opaque(lists),
    F = fun M:map/2,
    run(Options, [F, {F}, [F | F], {F, #{}, F}, #{F => F}, fun M:no_such_function/3, fun() -> F end], [1, F, {F, F}]).

records(Options) ->
    P = #point{x = opaque(3)},
    N = opaque(#nothing{}),
    run(Options, [P, N, {P, N}, [N | P], #{N => P}, #point{x = P, y = {#{}, N}}], [1, {P}]).

%% The results as text: a native record has no external format.
run(Options, Values, Keys) ->
    [{text({K, V}), [{Name, text(apart(fun() -> Read(rows(Options, K, V), K, V) end))} || {Name, Read} <- reads()]}
     || {K, V} <- [{1, V} || V <- Values] ++ [{K, V} || K <- tl(Keys), V <- [hd(Values), a]]].

%% Each read in its own process, whose heap is then collected twice around new terms.
apart(Fun) ->
    {Pid, Ref} = spawn_monitor(
                   fun() ->
                           Result = Fun(),
                           Hash = erlang:phash2(Result),
                           erlang:garbage_collect(self(), [{type, minor}]),
                           Filler = [{I, #{}} || I <- lists:seq(1, 300)],
                           erlang:garbage_collect(),
                           Hash = erlang:phash2(Result),
                           300 = length(Filler),
                           exit({result, Result})
                   end),
    receive {'DOWN', Ref, process, Pid, Reason} -> Reason end.

%% Two rows of the key in a bag, the value before and after the key, and a row between.
rows(Options, K, V) ->
    T = ets:new(t, [{keypos, 2} | Options]),
    true = ets:insert(T, [{V, K, V, 0, V}, {other, other_key, V, 0, []}, {0, K, V, 0, {V, V}}]),
    T.

text(T) -> iolist_to_binary(io_lib:format("~0p", [T])).

sorted(L) -> lists:sort(L).

all(Select, Continue) -> all(Select, Continue, []).
all('$end_of_table', _, Acc) -> sorted(Acc);
all({L, C}, Continue, Acc) -> all(Continue(C), Continue, L ++ Acc).

walk('$end_of_table', _) -> [];
walk({K, Rows}, Next) -> [{K, sorted(Rows)} | walk(Next(K), Next)].

reads() ->
    Pattern = {'$1', '$2', '$3', '$4', '$5'},
    Spec = fun(Guards, Body) -> [{Pattern, Guards, [Body]}] end,
    [{tab2list, fun(T, _, _) -> sorted(ets:tab2list(T)) end},
     {lookup, fun(T, K, _) -> sorted(ets:lookup(T, K)) end},
     {lookup_element, fun(T, K, _) -> [sorted_elements(ets:lookup_element(T, K, I)) || I <- [1, 2, 3, 5]] end},
     {lookup_default, fun(T, _, V) -> ets:lookup_element(T, {no, V}, 1, V) end},
     {member, fun(T, K, _) -> ets:member(T, K) end},
     {select_row, fun(T, _, _) -> sorted(ets:select(T, Spec([], '$_'))) end},
     {select_variables, fun(T, _, _) -> sorted(ets:select(T, Spec([], '$$'))) end},
     {select_one, fun(T, _, _) -> [sorted(ets:select(T, Spec([], X))) || X <- ['$1', '$2', '$3', '$5']] end},
     {select_built, fun(T, _, _) -> sorted(ets:select(T, Spec([], {{'$5', ['$1' | '$3'], #{'$2' => '$1'}, '$_', #{}}}))) end},
     {select_element, fun(T, _, _) -> sorted(ets:select(T, Spec([], {element, 5, '$_'}))) end},
     {select_guards, fun(T, _, V) ->
                             [sorted(ets:select(T, Spec([G], '$_')))
                              || G <- [{'=:=', '$3', {const, V}}, {is_map, '$1'}, {'==', '$1', #{}}, {'=/=', '$5', #{}},
                                       {is_function, '$3'}, {'=:=', {element, 1, '$_'}, {const, V}}]]
                     end},
     {select_key, fun(T, K, _) -> sorted(ets:select(T, [{{'$1', K, '_', '_', '_'}, [], ['$_']}])) end},
     {select_limit, fun(T, _, _) -> all(ets:select(T, Spec([], '$_'), 1), fun ets:select/1) end},
     {select_reverse, fun(T, _, _) -> sorted(ets:select_reverse(T, Spec([], '$_'))) end},
     {select_reverse_limit, fun(T, _, _) -> all(ets:select_reverse(T, Spec([], '$_'), 1), fun ets:select_reverse/1) end},
     {select_count, fun(T, _, V) -> ets:select_count(T, Spec([{'=:=', '$3', {const, V}}], true)) end},
     {match, fun(T, K, _) -> sorted(ets:match(T, {'$1', K, '$2', '_', '$3'})) end},
     {match_limit, fun(T, _, _) -> all(ets:match(T, Pattern, 1), fun ets:match/1) end},
     {match_map, fun(T, _, _) -> sorted(ets:match_object(T, {#{}, '_', '$1', '_', '$1'})) end},
     {match_object, fun(T, _, V) -> sorted(ets:match_object(T, {'_', '_', V, '_', '_'})) end},
     {match_object_limit, fun(T, _, _) -> all(ets:match_object(T, Pattern, 1), fun ets:match_object/1) end},
     {foldl, fun(T, _, _) -> sorted(ets:foldl(fun(R, A) -> [R | A] end, [], T)) end},
     {foldr, fun(T, _, _) -> sorted(ets:foldr(fun(R, A) -> [R | A] end, [], T)) end},
     {slot, fun(T, _, _) -> sorted(ets:slot(T, 0)) =:= [] orelse slot end},
     {first_next, fun(T, _, _) ->
                          Next = fun F('$end_of_table') -> []; F(K) -> [K | F(ets:next(T, K))] end,
                          sorted(Next(ets:first(T)))
                  end},
     {next_lookup, fun(T, _, _) -> sorted(walk(ets:first_lookup(T), fun(K) -> ets:next_lookup(T, K) end)) end},
     {prev_lookup, fun(T, _, _) -> sorted(walk(ets:last_lookup(T), fun(K) -> ets:prev_lookup(T, K) end)) end},
     {take, fun(T, K, _) -> {sorted(ets:take(T, K)), ets:tab2list(T)} end},
     {update_element, fun(T, K, V) ->
                              {catch_error(fun() -> ets:update_element(T, K, [{3, [V]}, {1, {}}]) end),
                               catch_error(fun() -> ets:update_element(T, K, {5, #{}}) end),
                               catch_error(fun() -> ets:update_element(T, {V}, {1, V}, {V, {V}, V, 0, V}) end),
                               sorted(ets:tab2list(T))}
                      end},
     {update_counter, fun(T, K, V) ->
                              {catch_error(fun() -> ets:update_counter(T, K, {4, 1 bsl 70}) end),
                               catch_error(fun() -> ets:update_counter(T, {V}, {4, 2}, {V, {V}, V, 0, V}) end),
                               sorted(ets:tab2list(T))}
                      end},
     {select_replace, fun(T, _, V) ->
                              Body = {{{{'$5', '$1'}}, '$2', {const, [V]}, '$4', #{}}},
                              {catch_error(fun() -> ets:select_replace(T, Spec([], Body)) end), sorted(ets:tab2list(T))}
                      end},
     {select_delete, fun(T, _, V) ->
                             {ets:select_delete(T, Spec([{'=:=', '$1', {const, V}}], true)), sorted(ets:tab2list(T))}
                     end},
     {delete_object, fun(T, K, V) ->
                             {ets:delete_object(T, {V, K, V, 0, V}), ets:match_delete(T, {'_', '_', V, 0, []}), sorted(ets:tab2list(T))}
                     end},
     {insert_equal, fun(T, K, V) ->
                            {ets:insert(T, {V, K, V, 0, V}), ets:insert(T, [{V, K, V, 0, V}, {0, K, V, 0, {V, V}}]),
                             ets:insert_new(T, {V, K, V, 0, V}), ets:info(T, size), sorted(ets:select(T, Spec([], '$_')))}
                    end},
     {heir, fun(T, K, V) ->
                    Self = self(),
                    {Pid, Ref} = spawn_monitor(fun() ->
                                                       H = ets:new(h, [{keypos, 2}, {heir, Self, {V, #{}, V}} | options(T)]),
                                                       ets:insert(H, {V, K, V, 0, V})
                                               end),
                    receive {'DOWN', Ref, process, Pid, Reason} -> Reason end,
                    receive {'ETS-TRANSFER', H, Pid, Data} -> {Data, ets:tab2list(H)} end
            end}].

options(T) -> [ets:info(T, type) | [compressed || ets:info(T, compressed)]].

sorted_elements(L) when is_list(L) -> try lists:sort(L) catch error:_ -> L end;
sorted_elements(E) -> E.

catch_error(Fun) -> try Fun() catch error:Reason -> Reason end.

opaque(T) -> binary_to_term(term_to_binary(T)).

%% The same values where a term is written to a block of its own that is copied, sent or swept.
outside() ->
    E = #{},
    Values = [E, {E}, [E | E], #{k => E}, #{E => E}, {{}, E}, maps:from_list([{I, E} || I <- lists:seq(1, 40)]),
              [{I, E, <<I>>} || I <- lists:seq(1, 5000)], fun lists:map/2, {fun lists:map/2, E, #nothing{}, #point{}}],
    Ways = [{etf, fun(V) -> binary_to_term(term_to_binary(V)) end},
            {etf_compressed, fun(V) -> binary_to_term(term_to_binary(V, [compressed]), [used]) end},
            {persistent_term, fun(V) ->
                                      Key = {ets_shared_literals, self()},
                                      persistent_term:put(Key, V),
                                      Got = persistent_term:get(Key),
                                      [Got] = [G || {K, G} <- persistent_term:get(), K =:= Key],
                                      persistent_term:erase(Key),
                                      erlang:garbage_collect(),
                                      Got
                              end},
            {message, fun(V) ->
                              self() ! {off, V},
                              Pid = spawn_link(fun() -> receive {From, G} -> From ! {on, G} end end),
                              Pid ! {self(), V},
                              {receive {off, A} -> A end, receive {on, B} -> B end}
                      end},
            {spawned, fun(V) -> {_, Ref} = spawn_monitor(erlang, exit, [V]), receive {'DOWN', Ref, _, _, G} -> G end end},
            {traced, fun(V) ->
                             Pid = spawn_link(fun() -> receive {From, G} -> From ! {got, G} end end),
                             erlang:trace(Pid, true, [send, 'receive']),
                             Pid ! {self(), V},
                             receive {got, G} -> G end,
                             {receive {trace, Pid, 'receive', {_, A}} -> A end, receive {trace, Pid, send, {got, B}, _} -> B end}
                     end},
            {dictionary, fun(V) -> put(value, V), {dictionary, D} = process_info(self(), dictionary), proplists:get_value(value, D) end},
            {match_spec, fun(V) -> ets:match_spec_run([{V, 1}], ets:match_spec_compile([{{'$1', '$2'}, [], [{{'$1', '$_', #{}, {const, V}}}]}])) end}],
    [{Name, [apart(fun() -> Way(V) end) =:= {result, expected(Name, V)} || V <- Values]} || {Name, Way} <- Ways].

expected(etf_compressed, V) -> {V, byte_size(term_to_binary(V, [compressed]))};
expected(Name, V) when Name =:= message; Name =:= traced -> {V, V};
expected(match_spec, V) -> [{V, {V, 1}, #{}, V}];
expected(_, V) -> V.
