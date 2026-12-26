%% Scans of many rows by a program that needs a run heap of its own (more than 128 words) and
%% builds terms in its guards: what one row leaves behind must not reach the next one.
-module(ets_program_scans).
-export([run/0, memory/0, traced/2]).

run() ->
    [{Type, Opts, Wide, scans(Type, Opts, spec(Wide))}
     || {Type, Opts} <- [{set, []}, {set, [{write_concurrency, true}]}, {set, [compressed]},
                         {duplicate_bag, []}, {ordered_set, []}, {ordered_set, [compressed]},
                         {ordered_set, [{write_concurrency, true}]}],
        Wide <- [3, 126, 127, 128, 129, 400]].

%% Three clauses. The guards build a tuple of Wide elements, a list and a map for each row; the
%% first one fails for most rows, so that the program starts again at the next clause.
spec(Wide) ->
    Tuple = {list_to_tuple(lists:duplicate(Wide - 2, '$1') ++ [['$2' | '$1'], #{'$1' => '$3'}])},
    Head = {'$1', '$2', '$3'},
    [{Head, [{'=:=', {element, Wide - 1, Tuple}, [[x] | 7]}], [{{first, '$_'}}]},
     {Head, [{'=:=', {'rem', '$1', 3}, 0},
             {'=:=', {map_get, '$1', {element, Wide, Tuple}}, '$3'}], [{{'$1', Tuple, '$2'}}]},
     {Head, [{'=:=', {hd, '$2'}, x}, {'>', {'div', {'*', '$1', 1 bsl 70}, 1 bsl 68}, 9000}],
      [{{last, '$1'}}]}].

scans(Type, Opts, Spec) ->
    T = ets:new(ets_program_scans, [Type, public | Opts]),
    Rows = [{I, [x], {I, <<I:32>>}} || I <- lists:seq(1, 2500)],
    true = ets:insert(T, Rows),
    Count = [{H, G, [true]} || {H, G, _} <- Spec],
    Keep = [{{'$1', '$2', '$3'}, G, [{{'$1', {{'$2', '$2'}}, '$3'}}]} || {_, G, _} <- Spec],
    Results = [ets:select(T, Spec),
               ets:select_reverse(T, Spec),
               pages(ets:select(T, Spec, 700)),
               ets:select(T, lists:append([bind(Spec, I) || I <- [9, 2400, 10]])),
               ets:match_spec_run(Rows, ets:match_spec_compile(Spec)),
               ets:select_count(T, Count),
               %% The guard sees what the function itself is called by.
               {self, ets:select_count(T, [{'_', [{'=:=', {self}, self()}], [true]}])},
               case Type of
                   duplicate_bag -> none;
                   _ -> {ets:select_replace(T, Keep), erlang:phash2(lists:sort(ets:tab2list(T)))}
               end,
               ets:select_delete(T, Count),
               lists:sort(ets:tab2list(T))],
    true = ets:delete(T),
    _ = erlang:garbage_collect(),
    [case R of [_ | _] -> {length(R), erlang:phash2(lists:sort(R))}; _ -> R end || R <- Results].

%% The clauses for the row with the key Key.
bind(Spec, Key) -> [{replace(H, Key), replace(G, Key), replace(B, Key)} || {H, G, B} <- Spec].

replace('$1', K) -> K;
replace(T, K) when is_tuple(T) -> list_to_tuple(replace(tuple_to_list(T), K));
replace([H | T], K) -> [replace(H, K) | replace(T, K)];
replace(M, K) when is_map(M) ->
    maps:from_list([{replace(A, K), replace(B, K)} || {A, B} <- maps:to_list(M)]);
replace(X, _) -> X.

pages('$end_of_table') -> [];
pages({Rows, Next}) -> Rows ++ pages(ets:select(Next)).

%% What the guards built is freed before the next row and before the next clause: whether the
%% allocator of heaps and fragments needs less than 2 MB more during a scan. All 900 tuples of 400
%% elements take 3.6 MB, one of them 4 KB.
memory() ->
    Fails = {'=:=', {element, 1, {list_to_tuple(lists:duplicate(400, '$1'))}}, none},
    [begin
         T = ets:new(ets_program_scans, [Type, public]),
         true = ets:insert(T, [{I} || I <- lists:seq(1, Rows)]),
         Spec = lists:duplicate(Clauses, {{'$1'}, [Fails], [true]}),
         {Before, _} = heaps(),
         0 = scan(Op, T, Spec),
         {_, Peak} = heaps(),
         true = ets:delete(T),
         {Type, Op, Rows, Peak - Before < 2000000 orelse Peak - Before}
     end || Type <- [set, ordered_set], Op <- [select, select_count],
            {Rows, Clauses} <- [{900, 1}, {1, 900}]].

scan(select, T, Spec) -> length(ets:select(T, Spec));
scan(select_count, T, Spec) -> ets:select_count(T, Spec).

%% The present size of the blocks and the largest since the last call.
heaps() ->
    Blocks = [{Size, Peak}
              || {instance, _, Carriers} <- erlang:system_info({allocator_sizes, eheap_alloc}),
                 {_, Info} <- Carriers, {blocks, Types} <- Info, {_, Sizes} <- Types,
                 {size, Size, Peak, _} <- Sizes],
    {lists:sum([S || {S, _} <- Blocks]), lists:sum([P || {_, P} <- Blocks])}.

%% Trace patterns with the same run heap, called between the scans of one process.
traced(Calls, Wide) ->
    Me = self(),
    Elements = lists:duplicate(Wide - 1, '$1') ++ [['$2']],
    Message = [{['$1', '$2'], [{'=:=', {element, Wide, {list_to_tuple(Elements)}}, [y]}],
                [{message, {{'$1', {element, Wide, {list_to_tuple(Elements)}}}}}]}],
    T = ets:new(ets_program_scans, [set]),
    true = ets:insert(T, [{I, [x], I} || I <- lists:seq(1, 50)]),
    Session = trace:session_create(ets_program_scans, Me, []),
    Pid = spawn_link(fun() ->
        receive go -> ok end,
        Me ! {counts, [begin
                           _ = call(I, lists:nth(1 + I rem 2, [x, y])),
                           erlang:phash2(lists:sort(ets:select(T, spec(Wide))))
                       end || I <- lists:seq(1, Calls)]}
    end),
    1 = trace:process(Session, Pid, true, [call]),
    1 = trace:function(Session, {ets_program_scans, call, 2}, Message, [local]),
    Pid ! go,
    Counts = receive {counts, C} -> C end,
    Messages = drain(Pid),
    true = trace:session_destroy(Session),
    {Counts, Messages}.

call(I, X) -> {I, X}.

drain(Pid) ->
    receive {trace, Pid, call, _, M} -> [M | drain(Pid)] after 500 -> [] end.
