%% List inserts that take several slices: what is in the table, the result and the reductions.
-module(ets_insert_slices).
-export([random/2, failing/0, between/1, long/0, writers/1, owner_dies/0, killed_in_release/0]).

%% Tables, lists and places in the slice drawn from a seed.
random(Seed, N) -> [random(S) || S <- lists:seq(Seed, Seed + N - 1)].
random(S) ->
  rand:seed(exsss, S),
  Type = pick([set, ordered_set, bag, duplicate_bag]),
  Opts = [Type, {keypos, pick([1, 2])}] ++ pick([[], [compressed]]) ++ pick([[], [{write_concurrency, true}], [{write_concurrency, auto}]]),
  Range = pick([1, 3, 50, 5000, 1000000]),
  Max = pick([3, 40, 600, 5000]),
  N = rand:uniform(if Type =:= bag, Range < 5 -> min(Max, 600); true -> Max end + 1) - 1,
  Rows = [row(Range, 0, I) || I <- lists:seq(1, pick([0, 30, 500]))],
  %% New keys only in half of the lists, or insert_new would hardly ever insert.
  Off = pick([0, 1000000]),
  List = [row(Range, Off, I) || I <- lists:seq(1, N)],
  F = pick([insert, insert_new]),
  Left = rand:uniform(pick([12, 300, 3990])),
  {S, Opts, F, N, Left,
   run(fun() ->
         T = filled(Opts, Rows),
         late(Left),
         R = reds(fun() -> ets:F(T, List) end),
         {R, content(T)}
       end)}.
row(Range, Off, I) ->
  N = Off + rand:uniform(Range),
  K = pick([N, N, N, float(N), {x, N}]),
  pick([{K, K}, {K, K, I}, {K, K, I, <<I:32, 0:800>>}, {K, K, rand:uniform(3), "abc"}]).

%% The object that does not fit, or the improper tail, is found in the first slice or a later one.
failing() ->
  [{Type, N, F, Left, run(fun() ->
                            T = filled([Type], [{0}]),
                            late(Left),
                            {[reds(fun() -> ets:F(T, L) end) || L <- [rows(1, N) ++ [bad], rows(1, N) ++ tail, [bad | rows(1, N)]]],
                             content(T)}
                          end)}
   || Type <- [set, ordered_set, bag, duplicate_bag], N <- [2, 7, 8, 9, 100, 3000, 40000], F <- [insert, insert_new],
      Left <- [1, 2, 3, 13, 200]].

%% One process inserts a list that takes two slices. The first ends in the check, in the copy, in
%% the search for a member or in the insert (or, with a member at the end of the list, in the
%% release of the copies), by the reductions left. Another process of the same scheduler then acts.
between(Acts) ->
  [{Type, C, W, F, Last, Left, Act, between(Act, [Type, public, named_table] ++ C ++ W, F, rows(1, 499) ++ [{Last, a}], Left)}
   || Type <- [set, ordered_set, bag, duplicate_bag], C <- [[], [compressed]], W <- [[], [{write_concurrency, true}]],
      {F, Last, Lefts} <- [{insert, 500, [30, 90, 160, 220]}, {insert_new, 500, [90, 160, 220, 300]}, {insert_new, 0, [90, 160, 220]}],
      Left <- Lefts, Act <- Acts].
%% Every loop takes more than a slice, also the release of the copies when the table is deleted after
%% the first one. Eight lengths, because eight iterations are one reduction.
long() ->
  [{Type, C, F, N, Act, between(Act, [Type, public, named_table] ++ C, F, rows(1, N), 3990)}
   || {Type, C, F} <- [{set, [], insert_new}, {ordered_set, [compressed], insert}, {bag, [], insert_new}, {duplicate_bag, [compressed], insert}],
      N <- lists:seq(33000, 33007), Act <- [look, delete]].
between(Act, Opts, F, List, Left) ->
  Me = self(),
  {Owner, OwnerRef} = on_one(fun() -> T = filled([t, Opts], [{0, old}]), Me ! {tab, ets:whereis(T)}, receive stop -> ok end end),
  Tid = receive {tab, T} -> T end,
  Started = atomics:new(1, []),
  {A, _} = Inserter = on_one(fun() ->
      receive go -> ok end,
      late(Left),
      atomics:put(Started, 1, 1),
      reds(fun() -> ets:F(t, List) end) end),
  Other = on_one(fun() -> A ! go, wait(Started), act(Act, A, Owner) end),
  Results = {result(Inserter), result(Other)},
  Table = result(on_one(fun() -> case ets:info(Tid, name) of undefined -> gone; Name -> {Name, content(Tid)} end end)),
  Owner ! stop,
  receive {'DOWN', OwnerRef, _, _, _} -> ok end,
  {Results, Table}.
%% Until the first slice of the insert has ended: both share a scheduler. A message would do, but the
%% look at the empty queue costs 4 reductions in erl and none in Arinsal.
wait(Started) -> erlang:yield(), case atomics:get(Started, 1) of 1 -> ok; 0 -> wait(Started) end.
act(kill, A, _) -> exit(A, kill);
act(kill_and_look, A, _) -> exit(A, kill), reds(fun() -> ets:member(t, 499) end);
act(delete, _, _) -> reds(fun() -> ets:delete(t) end);
act(delete_owner, _, Owner) -> exit(Owner, kill);
act(rename, _, _) -> reds(fun() -> ets:rename(t, u) end);
act(clear, _, _) -> reds(fun() -> ets:delete_all_objects(t) end);
act(look, _, _) -> reds(fun() -> ets:lookup(t, 499) end);
act(insert, _, _) -> reds(fun() -> ets:insert(t, [{I, b} || I <- lists:seq(300, 700)]) end);
act(insert_new, _, _) -> reds(fun() -> ets:insert_new(t, [{I, b} || I <- lists:seq(500, 900)]) end).

%% Many processes insert at once and some of them are killed. A list is in the table as a whole, each
%% row once, or not at all. Returns the lists of which that is not true.
writers(Rounds) -> lists:append([round(Type, C, W) || _ <- lists:seq(1, Rounds), Type <- [set, ordered_set, bag, duplicate_bag],
                                                     C <- [[], [compressed]], W <- [[], [{write_concurrency, true}]]]).
round(Type, C, W) ->
  T = ets:new(t, [Type, public] ++ C ++ W),
  Ps = [begin
          F = case I rem 2 of 0 -> insert; 1 -> insert_new end,
          N = I * 700,
          {I, N, spawn_monitor(fun() -> L = [{{I, J}, I} || J <- lists:seq(1, N)], receive go -> exit({result, ets:F(T, L)}) end end)}
        end || I <- lists:seq(1, 12)],
  [P ! go || {_, _, {P, _}} <- Ps],
  [begin erlang:yield(), exit(P, kill) end || {I, _, {P, _}} <- Ps, I rem 3 =:= 0],
  Rs = [{I, N, result(P)} || {I, N, P} <- Ps],
  ets:member(T, x),
  Rows = maps:groups_from_list(fun({_, I}) -> I end, fun({{_, J}, _}) -> J end, ets:tab2list(T)),
  ets:delete(T),
  [{Type, C, W, I, N, R, length(maps:get(I, Rows, []))}
   || {I, N, R} <- Rs,
      not case lists:sort(maps:get(I, Rows, [])) of
            [] -> R =:= killed;
            Js -> (R =:= killed orelse R =:= {result, true}) andalso Js =:= lists:seq(1, N)
          end].

%% The owner dies while the table is busy with a list: 200,000 objects take 13 slices to check and
%% to copy, and as many again to insert. The inserter gets the error of a table that is gone, with
%% its own arguments in the stack trace. Returns the cases of which that is not true.
owner_dies() ->
  List = rows(1, 200000),
  [{Type, F, R} || Type <- [set, ordered_set, bag, duplicate_bag], F <- [insert, insert_new],
                   R <- [result(on_one(fun() -> owner_dies(Type, F, List) end))],
                   R =/= {result, {result, {true, [{error_info, #{cause => id, module => erl_stdlib_errors}}]}}}].
owner_dies(Type, F, List) ->
  Me = self(),
  Owner = on_one(fun() -> Me ! {tab, ets:new(t, [Type, public])}, receive stop -> ok end end),
  T = receive {tab, Tab} -> Tab end,
  Inserter = on_one(fun() ->
      Me ! go,
      try ets:F(T, List) catch error:badarg:St -> [{ets, F, Args, Info} | _] = St, {Args =:= [T, List], Info} end end),
  receive go -> ok end,
  yields(18),
  exit(element(1, Owner), kill),
  result(Inserter).
yields(N) -> [erlang:yield() || _ <- lists:seq(1, N)].

%% The inserter is killed after each of its first slices, also in those that release the copies for a
%% table that is gone. Returns the bytes of ETS memory that were not given back.
killed_in_release() ->
  List = [{I, <<I:32, 0:800>>} || I <- lists:seq(1, 60000)],
  Before = erlang:memory(ets),
  [result(on_one(fun() ->
     T = ets:new(t, [set, public]),
     Me = self(),
     {A, _} = Inserter = on_one(fun() -> Me ! go, ets:insert(T, List) end),
     receive go -> ok end,
     erlang:yield(),
     ets:delete(T),
     yields(Slices),
     exit(A, kill),
     result(Inserter)
   end)) || Slices <- lists:seq(0, 12)],
  case erlang:memory(ets) - Before of Lost when Lost < 1000000 -> ok; Lost -> {lost, Lost} end.

pick(L) -> lists:nth(rand:uniform(length(L)), L).
rows(From, To) -> [{I, a} || I <- lists:seq(From, To)].
filled([Name, Opts], Rows) when is_list(Opts) -> T = ets:new(Name, Opts), [ets:insert(T, R) || R <- Rows], T;
filled(Opts, Rows) -> filled([t, Opts], Rows).
%% Left reductions of the slice are left.
late(Left) -> erlang:garbage_collect(), erlang:yield(), erlang:bump_reductions(4000 - Left).
reds(F) ->
  {reductions, R0} = process_info(self(), reductions),
  Res = try F() catch C:E:St -> {C, E, St} end,
  {reductions, R1} = process_info(self(), reductions),
  {case Res of
     {Class, Error, [{M, Fun, [_, Arg], Info} | _]} -> {Class, Error, M, Fun, erlang:phash2(Arg), Info};
     Tab when is_reference(Tab) -> table;
     _ -> Res
   end, R1 - R0}.
%% The rows of each key in their order, and all of them.
content(T) ->
  All = ets:tab2list(T),
  Keys = lists:usort([element(ets:info(T, keypos), R) || R <- All]),
  {ets:info(T, size), length(All), erlang:phash2([ets:lookup(T, K) || K <- Keys]), erlang:phash2(lists:sort([term_to_binary(R) || R <- All]))}.
run(F) -> result(spawn_opt(fun() -> exit({result, F()}) end, [monitor, {min_heap_size, 400000}])).
on_one(F) -> spawn_opt(fun() -> exit({result, F()}) end, [monitor, {scheduler, 1}, {min_heap_size, 50000}]).
result({P, Ref}) -> receive {'DOWN', Ref, process, P, R} -> R end.
