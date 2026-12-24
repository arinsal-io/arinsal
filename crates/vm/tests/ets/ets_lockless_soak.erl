%% Random writers beside lookups without the table lock (docs/runtime/ets-lock-free-reads.md).
%%
%% Every reader checks by itself what it sees, with rules that hold for any table that is as
%% atomic and isolated as ets promises. `erl` must pass the same program: a rule that `erl`
%% breaks is a wrong rule.
%%
%%   short(Scene)                       what broke in a moment over every kind of table
%%   main([Minutes, Seed])              all scenes over all tables until the time is over
-module(ets_lockless_soak).
-export([short/1, short/3, main/1, scenes/0, tables/1, count_below_zero/1]).

key_count() -> 64.
bag_keys() -> 5.

scenes() -> [keys, wide, bags, whole, counters, resize, batch, names, owners].

tables(Scene) when Scene =:= bags; Scene =:= whole ->
    [[Type | O] || Type <- [bag, duplicate_bag], O <- options()];
tables(owners) ->
    [[set], [bag], [set, {read_concurrency, true}]];
%% `erl` 29.1.1 crashes in db_hash_adapt_number_of_locks when a table with `auto` is deleted
%% beside a lookup by name.
tables(names) ->
    [[set | O] || O <- options(), not lists:member({write_concurrency, auto}, O)];
tables(_) ->
    [[set | O] || O <- options()].

options() ->
    [[], [{read_concurrency, true}], [{write_concurrency, true}],
     [{write_concurrency, auto}, {read_concurrency, true}],
     [{write_concurrency, true}, {decentralized_counters, true}]].

short(Scene) ->
    [Bad || O <- tables(Scene), Bad <- [{O, short(Scene, O, 1)}], element(2, Bad) =/= ok].

short(Scene, Options, Seed) ->
    run(Scene, Options, Seed, 150, counters:new(32, [write_concurrency])).

main([Minutes, Seed]) ->
    End = erlang:monotonic_time(millisecond) + round(num(Minutes) * 60000),
    Ops = counters:new(32, [write_concurrency]),
    settle(),
    Start = memory(),
    io:format("schedulers ~p memory at the start ~p~n", [erlang:system_info(schedulers), Start]),
    Result = soak(End, num(Seed), Ops, 0),
    settle(),
    io:format("result ~p~noperations ~p~nmemory at the start ~p at the end ~p tables ~p~n",
              [Result, [{Name, counters:get(Ops, I)} || {Name, I} <- op_names()],
               Start, memory(), length(ets:all())]),
    halt(case Result of ok -> 0; _ -> 1 end).

num(A) when is_atom(A) -> num(atom_to_list(A));
num(L) when is_list(L) ->
    case string:to_float(L) of
        {F, []} -> F;
        _ -> list_to_integer(L)
    end;
num(N) -> N.

settle() ->
    [erlang:garbage_collect(P) || P <- processes()],
    timer:sleep(1000),
    [erlang:garbage_collect(P) || P <- processes()].

memory() -> [{K, erlang:memory(K)} || K <- [ets, binary, processes, system]].

soak(End, Seed, Ops, Round) ->
    Jobs = [{S, O} || S <- scenes(), O <- tables(S)],
    soak(Jobs, End, Seed, Ops, Round).

soak([], End, Seed, Ops, Round) ->
    io:format("round ~p seed ~p ~p~n", [Round, Seed, memory()]),
    soak(End, Seed + 1, Ops, Round + 1);
soak([{Scene, Options} | Jobs], End, Seed, Ops, Round) ->
    case erlang:monotonic_time(millisecond) >= End of
        true -> ok;
        false ->
            case run(Scene, Options, Seed, 2000, Ops) of
                ok -> soak(Jobs, End, Seed, Ops, Round);
                Bad -> {Scene, Options, Seed, Bad}
            end
    end.

%% ---- running ----------------------------------------------------------------------------

op_names() ->
    lists:zip([lookup, lookup_element, member, insert, insert_new, insert_list, delete, take,
               update_element, update_counter, delete_object, select_delete, select_replace,
               match_delete, delete_all_objects, fixation, resize, rename, give_away, heir,
               setopts, new, delete_table, failed_default],
              lists:seq(1, 24)).

op(Ops, Name) ->
    counters:add(Ops, op_index(Name), 1).

op_index(lookup) -> 1; op_index(lookup_element) -> 2; op_index(member) -> 3;
op_index(insert) -> 4; op_index(insert_new) -> 5; op_index(insert_list) -> 6;
op_index(delete) -> 7; op_index(take) -> 8; op_index(update_element) -> 9;
op_index(update_counter) -> 10; op_index(delete_object) -> 11; op_index(select_delete) -> 12;
op_index(select_replace) -> 13; op_index(match_delete) -> 14;
op_index(delete_all_objects) -> 15; op_index(fixation) -> 16; op_index(resize) -> 17;
op_index(rename) -> 18; op_index(give_away) -> 19; op_index(heir) -> 20;
op_index(setopts) -> 21; op_index(new) -> 22; op_index(delete_table) -> 23;
op_index(failed_default) -> 24.

%% Run the scene's writers for `Time` ms beside its readers. The first broken rule wins.
run(Scene, Options, Seed, Time, Ops) ->
    Self = self(),
    {Runner, Ref} = spawn_opt(fun() -> Self ! {self(), scene(Scene, Options, Seed, Time, Ops)} end,
                              [monitor, {message_queue_data, off_heap}]),
    receive
        {Runner, Result} ->
            receive {'DOWN', Ref, process, Runner, _} -> ok end,
            Result;
        {'DOWN', Ref, process, Runner, Reason} -> {crashed, Reason}
    end.

%% `Writers` and `Readers` are funs of a random state (and a reader's own state) that run until
%% the time is over. A writer returns its last state to the caller.
together(Writers, Readers, Time) ->
    Stop = atomics:new(1, []),
    Seeds = lists:seq(1, length(Writers) + length(Readers)),
    {WS, RS} = lists:split(length(Writers), Seeds),
    W = [spawn_monitor(fun() -> rand:seed(exsss, {S, rand:uniform(1 bsl 30), 1}),
                                exit({done, write_loop(F, Stop, St)}) end)
         || {{F, St}, S} <- lists:zip(Writers, WS)],
    R = [spawn_monitor(fun() -> rand:seed(exsss, {S, rand:uniform(1 bsl 30), 2}),
                                read_loop(F, Stop, St), exit({done, ok}) end)
         || {{F, St}, S} <- lists:zip(Readers, RS)],
    timer:send_after(Time, stop),
    collect([P || {P, _} <- W], [P || {P, _} <- W ++ R], Stop, []).

collect(_, [], _, Done) -> {ok, Done};
collect(Writers, Pids, Stop, Done) ->
    receive
        stop -> atomics:put(Stop, 1, 1), collect(Writers, Pids, Stop, Done);
        {'DOWN', _, process, P, {done, State}} ->
            New = case lists:member(P, Writers) of true -> [State | Done]; false -> Done end,
            collect(Writers, lists:delete(P, Pids), Stop, New);
        {'DOWN', _, process, _, Reason} ->
            [exit(P, kill) || P <- Pids],
            {bad, Reason}
    end.

write_loop(F, Stop, State) ->
    case atomics:get(Stop, 1) of
        1 -> State;
        0 -> write_loop(F, Stop, F(State))
    end.

read_loop(F, Stop, State) ->
    case atomics:get(Stop, 1) of
        1 -> ok;
        0 -> read_loop(F, Stop, F(State))
    end.

readers(F, State) -> [{F, State} || _ <- lists:seq(1, max(2, erlang:system_info(schedulers) - 2))].

check(true, _) -> ok;
check(false, What) -> exit({broken, What}).

%% ---- rows -------------------------------------------------------------------------------

%% {Key, Seq, A, B, Sum}: `Sum` covers the whole row.
row(K, Seq) ->
    {A, B} = shape(Seq rem 11, Seq),
    {K, Seq, A, B, erlang:phash2({K, Seq, A, B})}.

shape(0, N) -> {N, N};
shape(1, N) -> {{N, N}, [N | N]};
shape(2, N) -> {[N, N], {N, N, N}};
shape(3, N) -> {float(N), (1 bsl 66) + N};
shape(4, N) -> {(1 bsl 66) + N, float(N)};
shape(5, N) -> {binary:copy(<<N:64>>, 20), N};
shape(6, N) -> {[binary:copy(<<N:64>>, 9)], #{n => N}};
shape(7, N) -> {<<N:64>>, <<N:32, 5:3>>};
shape(8, N) -> {make_fun(N), N};
shape(9, N) -> {N, N + 1};
shape(10, N) -> {lists:seq(1, N rem 40), N}.

make_fun(N) -> fun() -> N end.

good_row(K, Row = {K, Seq, A, B, Sum}) ->
    check(Sum =:= erlang:phash2({K, Seq, A, B}), {torn_row, Row}),
    Seq;
good_row(K, Row) -> exit({broken, {wrong_row, K, Row}}).

key(N) ->
    case N rem 5 of
        0 -> N;
        1 -> {k, N};
        2 -> <<N:32, "key">>;
        3 -> float(N);
        4 -> (1 bsl 70) + N
    end.

%% ---- the history of a key ---------------------------------------------------------------

%% One writer per key. `begun` and `done` are the number of its last change that began and that
%% ended; `gone` is the last removal that began. `done` also tells whether the key is there.
%% So a reader knows which states were current at some time during its lookup.
history() -> {atomics:new(key_count(), []), atomics:new(key_count(), []), atomics:new(key_count(), [])}.

begin_put({Begun, _, _}, I, Seq) -> atomics:put(Begun, I, Seq).
begin_remove({Begun, _, Gone}, I, Seq) -> atomics:put(Gone, I, Seq), atomics:put(Begun, I, Seq).
done({_, Done, _}, I, Seq, There) -> atomics:put(Done, I, Seq * 2 + There).

seen(H = {Begun, Done, Gone}, T, Ops, Last) ->
    I = rand:uniform(key_count()),
    K = key(I),
    Before = atomics:get(Done, I),
    How = rand:uniform(4),
    Seen = case How of
               1 -> op(Ops, member),
                    ets:member(T, K);
               2 -> op(Ops, lookup_element),
                    ets:lookup_element(T, K, 2, false);
               _ -> op(Ops, lookup),
                    case ets:lookup(T, K) of
                        [] -> false;
                        [Row] -> good_row(K, Row);
                        Rows -> exit({broken, {many_rows, Rows}})
                    end
           end,
    Low = Before bsr 1,
    New = case Seen of
              false ->
                  check(Before band 1 =:= 0 orelse atomics:get(Gone, I) > Low,
                        {lost_row, K, How, Before}),
                  Last;
              true ->
                  %% There now, or since a change that began after `Before`.
                  check(Before band 1 =:= 1 orelse atomics:get(Begun, I) > Low,
                        {row_came_back, K, How, Before}),
                  Last;
              Seq ->
                  High = atomics:get(Begun, I),
                  check(Seq >= Low andalso Seq =< High andalso
                        (Seq > Low orelse Before band 1 =:= 1),
                        {stale_row, K, How, Seq, Before, High}),
                  Mine = maps:get(I, Last, 0),
                  check(Seq >= Mine, {older_than_before, K, How, Seq, Mine}),
                  Last#{I => Seq}
          end,
    _ = H,
    New.

%% ---- scenes -----------------------------------------------------------------------------

scene(Scene, Options, Seed, Time, Ops) ->
    rand:seed(exsss, {Seed, erlang:phash2({Scene, Options}), 7}),
    play(Scene, Options, Time, Ops).

%% Four writers with their own keys and all operations on one key.
play(keys, Options, Time, Ops) ->
    T = ets:new(t, [public | Options]),
    H = history(),
    Writers = [{fun(St) -> change(T, H, Ops, St) end, {W, 1, #{}}} || W <- [1, 2, 3, 4]],
    Fixer = {fun(St) -> fixation(T, Ops, St) end, fixer},
    Result = together([Fixer | Writers], readers(fun(L) -> seen(H, T, Ops, L) end, #{}), Time),
    finish(T, Result);
%% One writer that also changes all keys at once.
play(wide, Options, Time, Ops) ->
    T = ets:new(t, [public | Options]),
    H = history(),
    Result = together([{fun(St) -> change_all(T, H, Ops, St) end, {all, 1, #{}}},
                       {fun(St) -> fixation(T, Ops, St) end, fixer}],
                      readers(fun(L) -> seen(H, T, Ops, L) end, #{}), Time),
    finish(T, Result);
play(bags, Options, Time, Ops) ->
    T = ets:new(t, [public | Options]),
    Fixer = {fun(St) -> fixation(T, Ops, St) end, fixer},
    Writers = [{fun(St) -> bag_change(T, Ops, W, St) end, {1, none}} || W <- [0, 1, 2]],
    Wipe = {fun(St) -> bag_wipe(T, Ops, St) end, 1},
    Result = together([Fixer, Wipe | Writers], readers(fun(L) -> bag_seen(T, Ops, L) end, #{}), Time),
    ets:delete(T),
    no_state(Result);
%% The objects of one key come with one insert and go with one delete.
play(whole, Options, Time, Ops) ->
    T = ets:new(t, [public | Options]),
    Rows = [{k, I} || I <- lists:seq(1, 12)],
    Write = fun(N) ->
                    op(Ops, insert_list), op(Ops, delete),
                    ets:insert(T, Rows),
                    case N rem 2 of 0 -> ets:delete(T, k); 1 -> ets:delete_all_objects(T) end,
                    N + 1
            end,
    Read = fun(L) ->
                   op(Ops, lookup),
                   Found = ets:lookup(T, k),
                   check(Found =:= Rows orelse Found =:= [], {part_of_a_list, Found}),
                   L
           end,
    Result = together([{Write, 0}], readers(Read, 0), Time),
    ets:delete(T),
    no_state(Result);
play(counters, Options, Time, Ops) ->
    T = ets:new(t, [public | Options]),
    [ets:insert(T, counter_row(K)) || K <- lists:seq(1, 6)],
    Writers = [{fun(N) -> count(T, Ops, N) end, 0} || _ <- [1, 2, 3, 4]],
    case together(Writers, readers(fun(L) -> count_seen(T, Ops, L) end, #{}), Time) of
        {ok, Ns} ->
            Sum = lists:sum([element(2, hd(ets:lookup(T, K))) - element(2, counter_row(K))
                             || K <- lists:seq(1, 6)]),
            ets:delete(T),
            case lists:sum(Ns) of
                Sum -> ok;
                Other -> {bad, {lost_updates, Sum, Other}}
            end;
        Bad -> Bad
    end;
%% Keys that stay in a table that grows and shrinks, and keys that never were in it.
play(resize, Options, Time, Ops) ->
    T = ets:new(t, [public | Options]),
    Stay = 200,
    [ets:insert(T, row(key(I), I)) || I <- lists:seq(1, Stay)],
    Write = fun(Round) ->
                    N = 2000 + rand:uniform(12000),
                    op(Ops, resize),
                    [ets:insert(T, row({grow, I}, I)) || I <- lists:seq(1, N)],
                    case Round rem 3 of
                        0 -> op(Ops, select_delete),
                             ets:select_delete(T, [{{{grow, '_'}, '_', '_', '_', '_'}, [], [true]}]);
                        1 -> op(Ops, match_delete),
                             ets:match_delete(T, {{grow, '_'}, '_', '_', '_', '_'});
                        2 -> [ets:delete(T, {grow, I}) || I <- lists:seq(1, N)]
                    end,
                    Round + 1
            end,
    Replace = fun(N) ->
                      I = rand:uniform(Stay),
                      ets:insert(T, row(key(I), N * Stay + I)),
                      N + 1
              end,
    Read = fun(L) ->
                   I = rand:uniform(Stay),
                   K = key(I),
                   op(Ops, lookup),
                   op(Ops, member),
                   case ets:lookup(T, K) of
                       [Row] ->
                           Seq = good_row(K, Row),
                           check(Seq rem Stay =:= I rem Stay, {wrong_key, K, Row});
                       Lost -> exit({broken, {lost_row, K, Lost}})
                   end,
                   check(ets:member(T, K), {not_member, K}),
                   check(not ets:member(T, {never, I}), {member_never, I}),
                   case ets:lookup(T, {grow, I}) of
                       [] -> ok;
                       [Grown] -> good_row({grow, I}, Grown)
                   end,
                   L
           end,
    Result = together([{Write, 0}, {Replace, 1}], readers(Read, 0), Time),
    ets:delete(T),
    no_state(Result);
%% A list is inserted, and all objects are deleted, as one change.
play(batch, Options, Time, Ops) ->
    T = ets:new(t, [public | Options]),
    ets:insert(T, [{I, 0} || I <- lists:seq(0, 40)]),
    Write = fun(N) ->
                    op(Ops, insert_list),
                    %% The first value of a key that is in the list twice is never seen.
                    Len = 1 + rand:uniform(40),
                    ets:insert(T, [{I, wrong} || I <- lists:seq(0, Len)] ++
                                   [{I, N} || I <- lists:seq(40, 0, -1)]),
                    case N rem 16 of
                        0 ->
                            [begin
                                 op(Ops, failed_default),
                                 {'EXIT', _} = catch ets:update_counter(T, never, Bad, {x, 1, y})
                             end || Bad <- [{3, 1}, [{2, 1}, {3, 1}], {9, 1}]],
                            {'EXIT', _} = catch ets:update_element(T, never, {9, 1}, {x, 1, y});
                        _ -> ok
                    end,
                    N + 1
            end,
    Read = fun(Last) ->
                   op(Ops, lookup),
                   A = rand:uniform(41) - 1,
                   B = rand:uniform(41) - 1,
                   [{A, VA}] = ets:lookup(T, A),
                   VB = ets:lookup_element(T, B, 2),
                   check(is_integer(VA) andalso is_integer(VB), {inside_a_list, VA, VB}),
                   check(VA >= Last andalso VB >= VA, {list_in_steps, Last, VA, VB}),
                   check(not ets:member(T, never), member_of_a_failed_default),
                   check(ets:lookup(T, never) =:= [], row_of_a_failed_default),
                   VB
           end,
    Result = together([{Write, 1}], readers(Read, 0), Time),
    ets:delete(T),
    no_state(Result);
%% A row under a name was written before the table lost that name.
play(names, Options, Time, Ops) ->
    Names = {soak_a, soak_b, soak_c},
    Write = fun(G) ->
                    op(Ops, new), op(Ops, rename), op(Ops, delete_table),
                    T = ets:new(soak_a, [named_table, public | Options]),
                    ets:insert(T, [{I, soak_a, G} || I <- lists:seq(1, 8)]),
                    [_ = ets:lookup(soak_a, 1) || _ <- lists:seq(1, rand:uniform(50))],
                    lists:foldl(
                      fun(New, Old) ->
                              New = ets:rename(Old, New),
                              case rand:uniform(2) of
                                  1 -> ets:insert(New, [{I, New, G} || I <- lists:seq(1, 8)]);
                                  2 -> [ets:insert(New, {I, New, G}) || I <- lists:seq(1, 8)]
                              end,
                              New
                      end, soak_a, [soak_b, soak_c]),
                    ets:delete(soak_c),
                    G + 1
            end,
    Read = fun(Last) ->
                   Name = element(rand:uniform(3), Names),
                   op(Ops, lookup),
                   case catch ets:lookup(Name, rand:uniform(8)) of
                       {'EXIT', {badarg, _}} -> Last;
                       [] when Name =:= soak_a -> Last;
                       [{_, Name, G}] ->
                           check(G >= Last, {older_table, Name, G, Last}),
                           G;
                       %% Between the rename and the first insert under the new name.
                       [{_, soak_a, G}] when Name =:= soak_b ->
                           check(G >= Last, {older_table, Name, G, Last}),
                           G;
                       [{_, soak_b, G}] when Name =:= soak_c ->
                           check(G >= Last, {older_table, Name, G, Last}),
                           G;
                       Other -> exit({broken, {wrong_name, Name, Other}})
                   end
           end,
    no_state(together([{Write, 1}], readers(Read, 0), Time));
%% One table goes through private, protected and public, new owners and heirs, and is deleted.
play(owners, Options, Time, Ops) ->
    Slot = ets:new(slot, [public]),
    ets:insert(Slot, {t, ets:new(t, [public | Options])}),
    Read = fun(L) ->
                   [{t, T}] = ets:lookup(Slot, t),
                   I = rand:uniform(8),
                   op(Ops, lookup),
                   case catch ets:lookup(T, I) of
                       {'EXIT', {badarg, _}} -> ok;
                       Rows -> [begin
                                    Seq = good_row(I, Row),
                                    check(Seq rem 2 =:= 0, {private_row, Row})
                                end || Row <- Rows]
                   end,
                   L
           end,
    Result = together([{fun(N) -> life(Slot, Options, Ops, N) end, 2} || _ <- [1, 2]],
                      readers(Read, 0), Time),
    ets:delete(Slot),
    no_state(Result).

no_state({ok, _}) -> ok;
no_state(Bad) -> Bad.

%% At the end the table holds what the last write of every key left there.
finish(T, {ok, States}) ->
    Expected = lists:sort(lists:append([maps:values(M) || {_, _, M} <- States])),
    Found = lists:sort(ets:tab2list(T)),
    Size = ets:info(T, size),
    One = lists:sort(lists:append([ets:lookup(T, key(I)) || I <- lists:seq(1, key_count())])),
    ets:delete(T),
    case {Found, One, Size} of
        {Expected, Expected, S} when S =:= length(Expected) -> ok;
        _ -> {bad, {end_state, Expected, Found, One, Size}}
    end;
finish(_, Bad) -> Bad.

%% One change of one key of writer `W`, checked against its own model.
change(T, H, Ops, {W, Seq, M}) ->
    I = (rand:uniform(key_count() div 4) - 1) * 4 + W,
    change_key(T, H, Ops, I, {W, Seq, M}).

change_key(T, H, Ops, I, {W, Seq, M}) ->
    K = key(I),
    There = maps:is_key(I, M),
    Row = row(K, Seq),
    Old = maps:get(I, M, none),
    Put = fun(Name, F, New) ->
                  op(Ops, Name),
                  begin_put(H, I, Seq),
                  F(),
                  done(H, I, Seq, 1),
                  M#{I => New}
          end,
    Remove = fun(Name, F) ->
                     op(Ops, Name),
                     begin_remove(H, I, Seq),
                     F(),
                     done(H, I, Seq, 0),
                     maps:remove(I, M)
             end,
    New = case rand:uniform(12) of
              N when N =< 4 -> Put(insert, fun() -> true = ets:insert(T, Row) end, Row);
              5 when There ->
                  op(Ops, insert_new),
                  false = ets:insert_new(T, Row),
                  M;
              5 -> Put(insert_new, fun() -> true = ets:insert_new(T, Row) end, Row);
              6 -> Remove(delete, fun() -> true = ets:delete(T, K) end);
              7 ->
                  Taken = [Old || There],
                  Remove(take, fun() -> Taken = ets:take(T, K) end);
              8 ->
                  {_, _, A, B, Sum} = Row,
                  Up = [{2, Seq}, {3, A}, {4, B}, {5, Sum}],
                  Put(update_element,
                      fun() ->
                              case There of
                                  true -> true = ets:update_element(T, K, Up);
                                  false -> true = ets:update_element(T, K, Up, {K, 0, 0, 0, 0})
                              end
                      end, Row);
              9 when There ->
                  Remove(delete_object, fun() -> true = ets:delete_object(T, Old) end);
              10 when There ->
                  {_, _, A, B, Sum} = Row,
                  MS = [{{K, '_', '_', '_', '_'}, [],
                         [{{{const, K}, Seq, {const, A}, {const, B}, Sum}}]}],
                  Put(select_replace, fun() -> 1 = ets:select_replace(T, MS) end, Row);
              11 ->
                  Count = length([x || There]),
                  Remove(select_delete,
                         fun() -> Count = ets:select_delete(T, [{{K, '_', '_', '_', '_'}, [], [true]}])
                         end);
              _ -> Put(insert_list, fun() -> true = ets:insert(T, [Row, Row]) end, Row)
          end,
    %% The own write is visible to the writer at once.
    case ets:lookup(T, K) of
        [Found] -> check(Found =:= maps:get(I, New, none), {own_write, Found, maps:get(I, New, none)});
        [] -> check(not maps:is_key(I, New), {own_write_lost, K})
    end,
    {W, Seq + 1, New}.

change_all(T, H, Ops, St = {W, Seq, M}) ->
    All = lists:seq(1, key_count()),
    case rand:uniform(20) of
        1 ->
            [begin_remove(H, I, Seq) || I <- All],
            op(Ops, delete_all_objects),
            true = ets:delete_all_objects(T),
            [done(H, I, Seq, 0) || I <- All],
            {W, Seq + 1, #{}};
        2 ->
            [begin_put(H, I, Seq) || I <- All],
            op(Ops, insert_list),
            Rows = [row(key(I), Seq) || I <- All],
            true = ets:insert(T, Rows),
            [done(H, I, Seq, 1) || I <- All],
            {W, Seq + 1, maps:from_list(lists:zip(All, Rows))};
        3 ->
            %% Odd half: remove the rows whose number is below the median one.
            Limit = Seq - 30,
            Old = [I || {I, R} <- maps:to_list(M), element(2, R) < Limit],
            [begin_remove(H, I, Seq) || I <- Old],
            op(Ops, select_delete),
            Count = length(Old),
            Count = ets:select_delete(T, [{{'_', '$1', '_', '_', '_'}, [{'<', '$1', Limit}], [true]}]),
            [done(H, I, Seq, 0) || I <- Old],
            {W, Seq + 1, maps:without(Old, M)};
        _ ->
            change_key(T, H, Ops, rand:uniform(key_count()), St)
    end.

fixation(T, Ops, _) ->
    op(Ops, fixation),
    ets:safe_fixtable(T, true),
    case rand:uniform(3) of
        1 -> walk(T, ets:first(T), 200);
        2 -> select(ets:select(T, [{'_', [], [true]}], 7));
        3 -> erlang:yield()
    end,
    ets:safe_fixtable(T, false),
    [erlang:yield() || _ <- lists:seq(1, rand:uniform(200))],
    fixer.

walk(_, '$end_of_table', _) -> ok;
walk(_, _, 0) -> ok;
walk(T, K, N) -> walk(T, ets:next(T, K), N - 1).

select('$end_of_table') -> ok;
select({_, Cont}) -> select(ets:select(Cont)).

%% A key of a bag holds the objects 1..M of one generation, M >= batch(G), or none.
batch(G) -> 1 + G * 7 rem 19.

bag_key(W, N) -> key(W + 3 * (N rem bag_keys()) + 1).
bag_row(K, G, I) -> {K, G, I, element(1, shape(G rem 11, G))}.

%% The keys of writer `W` are removed as a whole and filled as a whole.
bag_change(T, Ops, W, {G, _}) ->
    K = bag_key(W, rand:uniform(bag_keys())),
    op(Ops, delete),
    case rand:uniform(4) of
        1 -> ets:delete(T, K);
        2 -> ets:take(T, K);
        3 -> ets:match_delete(T, {K, '_', '_', '_'});
        4 -> ets:select_delete(T, [{{K, '_', '_', '_'}, [], [true]}])
    end,
    %% The same generation again brings pseudo-deleted objects back.
    Next = case rand:uniform(3) of 1 -> G; _ -> G + 1 end,
    N = batch(Next),
    op(Ops, insert_list),
    ets:insert(T, [bag_row(K, Next, I) || I <- lists:seq(1, N)]),
    [begin op(Ops, insert), ets:insert(T, bag_row(K, Next, N + I)) end || I <- [1, 2]],
    [begin op(Ops, delete_object), ets:delete_object(T, bag_row(K, Next, N + I)) end || I <- [2, 1]],
    {Next, K}.

bag_wipe(T, Ops, N) ->
    [erlang:yield() || _ <- lists:seq(1, rand:uniform(100))],
    op(Ops, delete_all_objects),
    ets:delete_all_objects(T),
    N.

bag_seen(T, Ops, Last) ->
    W = rand:uniform(3) - 1,
    K = bag_key(W, rand:uniform(bag_keys())),
    op(Ops, lookup),
    {Gs, Is} = case rand:uniform(3) of
                   1 ->
                       {none, ets:lookup_element(T, K, 3, [])};
                   _ ->
                       Rows = ets:lookup(T, K),
                       [check(R =:= bag_row(K, G, I), {torn_row, R}) || R = {_, G, I, _} <- Rows],
                       {lists:usort([element(2, R) || R <- Rows]), [element(3, R) || R <- Rows]}
               end,
    %% `delete_all_objects` runs between two single inserts too: then a tail of 1 or 2 is left.
    case Is of
        [] -> Last;
        _ ->
            M = lists:max(Is),
            case Gs of
                none -> check(tail_or_all(Is, M), {part_of_a_key, K, Is}), Last;
                [G] ->
                    check(Is =:= lists:seq(1, M) andalso M >= batch(G) andalso M =< batch(G) + 2
                          orelse hd(Is) > batch(G) andalso Is =:= lists:seq(hd(Is), M),
                          {part_of_a_key, K, G, Is}),
                    check(G >= maps:get(K, Last, 0), {older_generation, K, G, Last}),
                    Last#{K => G};
                _ -> exit({broken, {two_generations, K, Gs}})
            end
    end.

tail_or_all(Is, M) -> Is =:= lists:seq(hd(Is), M) andalso (hd(Is) =:= 1 orelse length(Is) =< 2).

%% Two counters of a row that change together, from small through big integers.
counter_row(1) -> {1, 0, 0, x};
counter_row(2) -> {2, (1 bsl 59) - 5000, 0, x};
counter_row(3) -> {3, -(1 bsl 59) - 5000, 0, x};
counter_row(4) -> {4, 0, 0, binary:copy(<<"refc">>, 50)};
counter_row(5) -> {5, (1 bsl 70), 0, [binary:copy(<<"refc">>, 50)]};
counter_row(6) -> {6, (1 bsl 64) - 5000, 0, 1.0}.

count(T, Ops, N) ->
    K = rand:uniform(6),
    op(Ops, update_counter),
    [_, _] = ets:update_counter(T, K, [{2, 1}, {3, 1}]),
    case N rem 64 of
        0 -> op(Ops, update_element),
             ets:update_element(T, K, {4, case rand:uniform(3) of
                                              1 -> N;
                                              2 -> binary:copy(<<N:32>>, 30);
                                              3 -> {N, [N]}
                                          end});
        _ -> ok
    end,
    N + 1.

count_seen(T, Ops, Last) ->
    K = rand:uniform(6),
    op(Ops, lookup),
    [Row = {K, A, B, _}] = ets:lookup(T, K),
    check(A - B =:= element(2, counter_row(K)), {torn_counters, Row}),
    check(B >= maps:get(K, Last, 0), {counter_went_back, Row, Last}),
    C = ets:lookup_element(T, K, 3),
    check(C >= B, {counter_went_back, K, B, C}),
    Last#{K => C}.

%% Rows written while the table is private have odd numbers and are gone before it is not.
life(Slot, Options, Ops, N) ->
    op(Ops, new), op(Ops, give_away), op(Ops, heir), op(Ops, setopts),
    Self = self(),
    Fill = fun(T, From) -> [ets:insert(T, row(I, From)) || I <- lists:seq(1, 8)] end,
    Mine = fun(T, From) ->
                   [begin
                        Rows = ets:lookup(T, I),
                        check(lists:any(fun(R) -> R =:= row(I, From) end, Rows),
                              {private_lost, I, From, Rows})
                    end || I <- lists:seq(1, 8)]
           end,
    Private = fun(T) ->
                      ets:setopts(T, {protection, private}),
                      ets:delete_all_objects(T),
                      Fill(T, N + 1),
                      Mine(T, N + 1),
                      ets:delete_all_objects(T),
                      Fill(T, N),
                      ets:setopts(T, {protection, public})
              end,
    Heir = spawn_link(fun() ->
                              receive {'ETS-TRANSFER', T, _, heir} ->
                                      Mine(T, N),
                                      Private(T),
                                      ets:insert(T, row(1, N)),
                                      op(Ops, delete_table),
                                      ets:delete(T),
                                      Self ! {self(), done}
                              end
                      end),
    Second = spawn(fun() ->
                           receive {'ETS-TRANSFER', T, _, given} ->
                                   Mine(T, N + 1),
                                   ets:delete_all_objects(T),
                                   Fill(T, N),
                                   ets:setopts(T, {protection, public}),
                                   ets:insert(Slot, {t, T}),
                                   [erlang:yield() || _ <- lists:seq(1, 50)],
                                   Private(T),
                                   [erlang:yield() || _ <- lists:seq(1, 50)]
                           end
                   end),
    T = ets:new(t, [private, {heir, Heir, heir} | Options]),
    Fill(T, N + 1),
    Mine(T, N + 1),
    ets:give_away(T, Second, given),
    receive {Heir, done} -> ok end,
    N + 2.

%% `take` counts a pseudo-deleted object between live ones as removed a second time, in erl too.
%% A table whose number of objects went below zero still grows, shrinks and finds its objects.
count_below_zero(Options) ->
    T = ets:new(t, [duplicate_bag, public | Options]),
    [begin
         ets:safe_fixtable(T, true),
         ets:insert(T, [{k, 1}, {k, 2}]),
         ets:delete_object(T, {k, 2}),
         ets:insert(T, {k, 3}),
         [{k, 1}, {k, 3}] = ets:take(T, k),
         ets:safe_fixtable(T, false)
     end || _ <- lists:seq(1, 100)],
    Lost = [N || N <- lists:seq(1, 2000),
                 begin
                     ets:insert(T, {N, N}),
                     ets:delete(T, N - 5),
                     ets:lookup(T, N) =/= [{N, N}]
                 end],
    {ets:info(T, size), proplists:get_value(size, ets:info(T)), lists:sort(ets:tab2list(T)), Lost}.
