%% `ets:info(Tab, binary)` from another process than the owner: it fixes and walks also a private table
%% (erts_internal:ets_info_binary/1).
-module(ets_foreign_info).
-export([references/1, storm/2, unfix/3, given/2, inherited/2, walked/2, written/2]).

%% The references of a binary in the table, as the owner and another process see them, after each change. A deleted row has given
%% up its reference at once.
references(Options) ->
    T = ets:new(t, Options),
    Other = spawn_link(fun() -> other(T) end),
    Bin = list_to_binary(lists:seq(1, 100)),
    Steps = [fun() -> ok end,
             fun() -> ets:insert(T, {key, Bin}) end,
             fun() -> ets:insert(T, {key2, Bin}) end,
             fun() -> ets:delete(T, key) end,
             fun() -> ets:insert(T, {key2, small}) end,
             fun() -> ets:insert(T, {key3, Bin}) end,
             fun() -> ets:safe_fixtable(T, true), ets:delete(T, key3) end,
             fun() -> ets:safe_fixtable(T, false) end],
    Seen = [begin Step(), {info(T), ask(Other)} end || Step <- Steps],
    unlink(Other), exit(Other, kill),
    {Seen, byte_size(Bin)}.

info(T) -> [{Size, References} || {_, Size, References} <- ets:info(T, binary)].

other(T) -> receive {From, info} -> From ! {self(), info(T)}, other(T) end.

ask(Other) -> Other ! {self(), info}, receive {Other, Seen} -> Seen end.

%% The owner looks up, inserts and deletes while others walk and fix the table, and are killed in the middle of it; it finds what
%% a map has, and the binaries are whole.
storm(Options, Rounds) ->
    rand:seed(exsss, 7),
    T = ets:new(t, Options),
    Me = self(),
    Others = [spawn_link(fun() -> process_flag(trap_exit, true), keep_walking(Me, T) end) || _ <- lists:seq(1, 3)],
    Left = lists:foldl(fun(_, Model) -> step(T, Model) end, #{}, lists:seq(1, Rounds)),
    [begin unlink(P), exit(P, kill) end || P <- Others],
    [true = ets:lookup(T, K) =:= [{K, V}] || {K, V} <- maps:to_list(Left)],
    {maps:size(Left), ets:info(T, size) =:= maps:size(Left)}.

keep_walking(Owner, T) ->
    Walker = spawn_link(fun() -> walk(T) end),
    receive {'EXIT', Owner, _} -> exit(kill) after rand:uniform(4) -> ok end,
    exit(Walker, kill),
    receive {'EXIT', Walker, _} -> keep_walking(Owner, T) end.

walk(T) ->
    [true = Size > 64 andalso References > 0 || {_, Size, References} <- ets:info(T, binary)],
    walk(T).

step(T, Model) ->
    K = rand:uniform(64),
    case rand:uniform(4) of
        1 ->
            V = binary:copy(<<K>>, 64 + rand:uniform(100)),
            ets:insert(T, {K, V}), Model#{K => V};
        2 ->
            ets:delete(T, K), maps:remove(K, Model);
        _ ->
            Found = case Model of #{K := V} -> [{K, V}]; #{} -> [] end,
            Found = ets:lookup(T, K), Model
    end.

%% The keys, the rows that are deleted under the fixation and the row that stays. In a bag the deleted row follows the live one
%% of its key, and a lookup compares the key of both: a long one, so that the lookup is inside the deleted row for much of its
%% time. In a set the deleted rows are in 512 buckets.
rows(set) -> {lists:seq(1, 512), [{K, K} || K <- lists:seq(1, 512)], []};
rows(_) ->
    K = [[I] || I <- lists:seq(1, 20000)],
    {[K], [{K, 1}], [{K, 0}]}.

%% Under a fixation the first object of a key stays in its chain when it is deleted (`db_erase_object_hash`), and a new object
%% of the key goes in front of it (`db_put_hash`): the live row first, then the deleted ones.
bury(T, {_, Dead, Live}) ->
    [true = ets:insert(T, Row) andalso ets:delete_object(T, Row) || Row <- Dead],
    true = ets:insert(T, Live).

look(T, {[K], _, [{K, V}]}) -> [V] = ets:lookup_element(T, K, 2), true = ets:member(T, K);
look(T, {Keys, _, []}) -> [[] = ets:lookup(T, K) || K <- Keys], [false = ets:member(T, K) || K <- Keys].

%% The rounds of lookups after which the fixation ends: time for a scheduler to take over one of the two processes.
lookups_before({[_], _, _}) -> 20;
lookups_before(_) -> 4.

%% The owner deletes rows under the fixation of another process and looks up their keys while that process ends the fixation
%% (`unfix`) or exits with it (`exit`), which removes the rows.
unfix(Options, How, Rounds) ->
    process_flag(scheduler, 1),
    T = ets:new(t, Options),
    Rows = rows(ets:info(T, type)),
    [unfix_round(T, How, Rows) || _ <- lists:seq(1, Rounds)],
    {ets:info(T, size), ets:info(T, fixed)}.

unfix_round(T, How, Rows) ->
    Go = atomics:new(1, []),
    {_, Ref} = beside(fun() ->
        erts_internal:ets_super_user(true),
        true = ets:safe_fixtable(T, true),
        hold(Go),
        How =:= unfix andalso ets:safe_fixtable(T, false)
    end),
    held(Go),
    bury(T, Rows),
    look_until_down(T, Rows, Go, Ref, lookups_before(Rows)),
    true = ets:delete_all_objects(T).

%% The caller is on scheduler 1 (`process_flag(scheduler, 1)`) and the other process on scheduler 2: on one scheduler they
%% would run one after the other, and a lookup of a long key costs few reductions, so no other scheduler takes one of them.
beside(Fun) -> spawn_opt(Fun, [monitor, {scheduler, 2}]).

%% The one that holds a fixation says so and keeps running until the other one is in its lookups.
hold(Go) -> atomics:put(Go, 1, 1), spin(Go).

spin(Go) -> case atomics:get(Go, 1) of 2 -> ok; _ -> spin(Go) end.

held(Go) -> case atomics:get(Go, 1) of 1 -> ok; _ -> erlang:yield(), held(Go) end.

look_until_down(T, Rows, Go, Ref, Left) ->
    look(T, Rows),
    Left =:= 0 andalso atomics:put(Go, 1, 2),
    receive {'DOWN', Ref, process, _, normal} -> ok after 0 -> look_until_down(T, Rows, Go, Ref, Left - 1) end.

%% The first owner fixes the table and gives it away. The new owner deletes the rows and looks up their keys while the first one
%% exits, which ends the fixation.
given(Options, Rounds) ->
    process_flag(scheduler, 1),
    [given_round(Options) || _ <- lists:seq(1, Rounds)].

given_round(Options) ->
    Me = self(),
    Go = atomics:new(1, []),
    {First, Ref} = beside(fun() ->
        T = ets:new(t, Options),
        true = ets:safe_fixtable(T, true),
        true = ets:give_away(T, Me, gift),
        hold(Go)
    end),
    T = receive {'ETS-TRANSFER', Tab, First, gift} -> Tab end,
    Rows = rows(ets:info(T, type)),
    held(Go),
    bury(T, Rows),
    look_until_down(T, Rows, Go, Ref, lookups_before(Rows)),
    Seen = {ets:info(T, size), ets:info(T, fixed)},
    true = ets:delete(T),
    Seen.

%% The owner fixes its table, deletes the rows and exits. The heir looks up their keys from before it owns the table until the
%% fixation of the dead owner is gone.
inherited(Options, Rounds) ->
    process_flag(scheduler, 1),
    [inherited_round(Options) || _ <- lists:seq(1, Rounds)].

inherited_round(Options) ->
    Me = self(),
    Go = atomics:new(1, []),
    {First, Ref} = beside(fun() ->
        T = ets:new(t, [{heir, Me, gift} | Options]),
        Rows = rows(ets:info(T, type)),
        true = ets:safe_fixtable(T, true),
        bury(T, Rows),
        Me ! {self(), T},
        hold(Go)
    end),
    T = receive {First, Tab} -> Tab end,
    Rows = rows(ets:info(T, type)),
    held(Go),
    look_as_heir(T, Rows, Go, Ref, lookups_before(Rows)),
    receive {'ETS-TRANSFER', T, First, gift} -> ok end,
    look(T, Rows),
    Seen = {ets:info(T, size), ets:info(T, fixed), ets:info(T, owner) =:= Me},
    true = ets:delete(T),
    Seen.

look_as_heir(T, Rows, Go, Ref, Left) ->
    try look(T, Rows) catch error:badarg -> not_yet end,
    Left =:= 0 andalso atomics:put(Go, 1, 2),
    receive {'DOWN', Ref, process, _, normal} -> ok after 0 -> look_as_heir(T, Rows, Go, Ref, Left - 1) end.

%% The owner fills the table, deletes rows and looks up their keys while others walk it with `ets:info(Tab, binary)` and a
%% match, which fix it for the time of the walk.
walked(Options, Rounds) ->
    process_flag(scheduler, 1),
    T = ets:new(t, Options),
    Rows = rows(ets:info(T, type)),
    Walkers = [spawn_opt(fun() -> walk_and_match(T) end, [link, {scheduler, S}]) || S <- [2, 3]],
    [begin
         bury(T, Rows),
         [look(T, Rows) || _ <- lists:seq(1, 4)],
         true = ets:delete_all_objects(T)
     end || _ <- lists:seq(1, Rounds)],
    [begin unlink(P), exit(P, kill) end || P <- Walkers],
    {ets:info(T, size), ets:tab2list(T)}.

%% `ets:info(Tab, binary)` ends with `erts_internal:ets_super_user(false)`.
walk_and_match(T) ->
    _ = ets:info(T, binary),
    erts_internal:ets_super_user(true),
    _ = ets:match_object(T, '_'),
    walk_and_match(T).

%% A super user writes to the table: it puts an object in front of the one of the owner and deletes it again, while the owner
%% looks up the key and so compares that of the new object.
written(Options, Rounds) ->
    process_flag(scheduler, 1),
    T = ets:new(t, Options),
    {[K], [Theirs], [Mine]} = rows(bag),
    true = ets:insert(T, Mine),
    Go = atomics:new(1, []),
    {_, Ref} = beside(fun() ->
        erts_internal:ets_super_user(true),
        hold(Go),
        [true = ets:insert(T, Theirs) andalso ets:delete_object(T, Theirs) || _ <- lists:seq(1, Rounds)]
    end),
    held(Go),
    atomics:put(Go, 1, 2),
    Seen = look_beside_writes(T, K, Ref, #{}),
    {maps:keys(maps:without([[1, 0], [0]], Seen)), ets:tab2list(T) =:= [Mine]}.

look_beside_writes(T, K, Ref, Seen) ->
    Found = ets:lookup_element(T, K, 2),
    receive {'DOWN', Ref, process, _, normal} -> Seen after 0 -> look_beside_writes(T, K, Ref, Seen#{Found => true}) end.
