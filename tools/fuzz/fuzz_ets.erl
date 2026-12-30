%% One or two tables of every type under every operation, by one process. (Random match
%% specifications are ets_random_specs, processes at the same time ets_lock_free_reads.)
-module(fuzz_ets).
-export([program/2]).
-import(fuzz_gen, [r/1, pick/1, chance/1, choose/1, commas/1, s/2]).

program(_Seed, Name) ->
    Cases = [["f", integer_to_list(I)] || I <- lists:seq(1, r(3))],
    {fuzz_gen:module(Name, Cases, [body(F) || F <- Cases]), #{}}.

body(F) ->
    Tabs = ["T1" | [T || T <- ["T2"], chance(25)]],
    New = [{T, begin
                   Type = pick(["set", "ordered_set", "bag", "duplicate_bag"]),
                   put({type, T}, Type),
                   put({pos, T}, pick([1, 1, 1, 1, 2])),
                   ["ets:new(t, [", commas([Type, s("{keypos, ~p}", [get({pos, T})]) | options()]), "])"]
               end} || T <- Tabs],
    Fill = [{["F", T], s("ets:insert(v(~s), [~s || I <- lists:seq(1, ~p)])", [T, row(T, "I"), pick([0, 1, 3, 10, 40, 600])])} || T <- Tabs],
    Ops = [{["R", integer_to_list(I)], op(pick(Tabs))} || I <- lists:seq(1, 3 + r(12))],
    End = [{["E", T], [sorted(T, ["ets:tab2list(v(", T, "))"])]} || T <- Tabs],
    fuzz_gen:steps(F, New ++ Fill ++ Ops ++ End).

options() ->
    lists:append([[O || chance(20)] || O <- ["compressed", "public", "{read_concurrency, true}", "{write_concurrency, true}",
                                             "{write_concurrency, auto}", "{decentralized_counters, true}", "private", "named_table"]]).

%% The rows of a key are in the order of insertion in no table but the bags, which all tests
%% read by key; a whole hash table is in the order of its hashes.
sorted(T, Text) ->
    case get({type, T}) of
        "ordered_set" -> Text;
        _ -> ["lists:sort(", Text, ")"]
    end.

row(T, Key) ->
    %% Now and then the key again, or the float that is equal to it.
    Value = pick([Key, "I * 1.0", "k1", "{I}", "<<I:32>>", "I * 1.5", "0", "[I | k2]"]),
    V = re:replace(Value, "I", "(I)", [global]),
    Row = case get({pos, T}) of
              1 -> ["{", Key, ", ", V, ", 0, k3}"];
              2 -> ["{", V, ", ", Key, ", 1.5}"]
          end,
    case Key of "I" -> Row; _ -> ["(fun(I) -> ", Row, " end)(7)"] end.

%% No funs: the hash of a fun is made from the index of its module's atom, and the order of the rows
%% of a hash table, which some of the operations show, would be another one in each node.
key() ->
    choose([{8, fun() -> integer_to_list(r(12)) end}, {2, fun() -> integer_to_list(r(700)) end},
            {2, fun() -> s("~p.0", [r(12)]) end}, {3, fun fuzz_gen:key/0}, {1, fun() -> fuzz_gen:term(0) end}]).

obj(T) ->
    case chance(85) of
        true -> row(T, key());
        false -> pick(["{}", "{1}", "{1, 2}", "{k1, k2, k3}", "k1", "{2, 2, 2, 2, 2}", ["{", fuzz_gen:term(0), ", ", fuzz_gen:term(0), "}"]])
    end.

pattern(T) ->
    P = case get({pos, T}) of
            1 -> [pick(["'$1'", "'_'", key(), key()]), pick(["'_'", "'$2'", "'$1'", "k1"]), "'_'", "'_'"];
            2 -> [pick(["'_'", "'$2'", "'$1'", "k1"]), pick(["'$1'", "'$1'", key(), "{'$1', a}"]), "'_'"]
        end,
    case chance(94) of true -> ["{", commas(P), "}"]; false -> pick(["'_'", "'$1'", "[]", "{'$1'}"]) end.

spec(T, Body) ->
    Guard = pick(["", "", "{'>', '$1', 5}", "{'=<', '$1', {const, 3}}", "{is_integer, '$1'}", "{'=:=', {'rem', '$1', 2}, 0}",
                  "{'orelse', {'<', '$1', 3}, {'==', '$1', 9}}", "{'andalso', {'>', '$1', 2}, {'<', '$1', 8}}"]),
    P = case Guard of "" -> pattern(T); _ -> case get({pos, T}) of 1 -> "{'$1', '_', '_', '_'}"; 2 -> "{'_', '$1', '_'}" end end,
    ["[{", P, ", [", Guard, "], [", Body, "]}]"].

body() -> pick(["'$_'", "'$$'", "'$1'", "{{'$1', k1}}", "true", "['$1' | '$1']", "{element, 1, '$_'}", "{'+', '$1', 1}"]).

op(T) ->
    V = ["v(", T, ")"],
    K = key(),
    %% The value of a counter, where there is one, is behind the key.
    choose([{4, fun() -> ["ets:insert(", V, ", ", obj(T), ")"] end},
            {2, fun() -> ["ets:insert(", V, ", [", commas(fuzz_gen:times(r(4), fun() -> obj(T) end)), "])"] end},
            {2, fun() -> ["ets:insert_new(", V, ", ", pick([obj(T), ["[", obj(T), ", ", obj(T), "]"]]), ")"] end},
            {4, fun() -> ["ets:lookup(", V, ", ", K, ")"] end},
            {2, fun() -> ["ets:lookup_element(", V, ", ", K, ", ", integer_to_list(r(5)), pick(["", [", ", fuzz_gen:term(0)]]), ")"] end},
            {1, fun() -> ["ets:member(", V, ", ", K, ")"] end},
            {3, fun() -> ["ets:delete(", V, ", ", K, ")"] end},
            {2, fun() -> ["ets:delete_object(", V, ", ", obj(T), ")"] end},
            {2, fun() -> ["ets:take(", V, ", ", K, ")"] end},
            {5, fun() -> ["ets:update_counter(", V, ", ", K, ", ", counter(), pick(["", "", [", ", obj(T)]]), ")"] end},
            {4, fun() -> ["ets:update_element(", V, ", ", K, ", ", element_(), pick(["", "", [", ", obj(T)]]), ")"] end},
            {3, fun() -> sorted(T, ["ets:select(", V, ", ", spec(T, body()), ")"]) end},
            {1, fun() -> ["ets:select_reverse(", V, ", ", spec(T, body()), ")"] end},
            {2, fun() -> ["ets:select_count(", V, ", ", spec(T, pick(["true", "true", "false", "'$1'"])), ")"] end},
            {2, fun() -> ["ets:select_delete(", V, ", ", spec(T, pick(["true", "true", "{'>', '$1', 4}"])), ")"] end},
            {2, fun() -> ["ets:select_replace(", V, ", ", spec(T, replace(T)), ")"] end},
            {2, fun() -> ["(fun F('$end_of_table', A) -> A; F({L, C}, A) -> F(ets:select(C), A ++ L) end)(ets:select(", V, ", ", spec(T, "'$_'"), ", ", integer_to_list(r(9)), "), [])"] end},
            {2, fun() -> sorted(T, ["ets:match(", V, ", ", pattern(T), ")"]) end},
            {1, fun() -> sorted(T, ["ets:match_object(", V, ", ", pattern(T), ")"]) end},
            {1, fun() -> ["ets:match_delete(", V, ", ", pattern(T), ")"] end},
            {3, fun() -> ["ets:", pick(["next", "prev", "next_lookup", "prev_lookup"]), "(", V, ", ", K, ")"] end},
            {2, fun() -> ["ets:", pick(["first", "last", "first_lookup", "last_lookup"]), "(", V, ")"] end},
            {1, fun() -> ["ets:slot(", V, ", ", integer_to_list(r(40) - 2), ")"] end},
            {1, fun() -> ["ets:info(", V, ", ", pick(["size", "type", "keypos", "protection", "compressed", "named_table", "k1", "fixed", "read_concurrency", "write_concurrency"]), ")"] end},
            {1, fun() -> ["ets:safe_fixtable(", V, ", ", pick(["true", "false"]), ")"] end},
            {1, fun() -> ["ets:foldl(fun(X, A) -> [X | A] end, [], ", V, ")"] end},
            {1, fun() -> ["ets:setopts(", V, ", {heir, none})"] end},
            {1, fun() -> ["ets:delete_all_objects(", V, ")"] end},
            {1, fun() -> ["ets:rename(", V, ", t3)"] end}]).

counter() ->
    pick([fuzz_gen:small(), ["{3, ", fuzz_gen:small(), "}"], ["{", integer_to_list(r(5)), ", ", fuzz_gen:int(), "}"],
          limited(), limited(),
          ["[{3, ", fuzz_gen:small(), "}, ", limited(), "]"], "[]", "k1"]).

%% With a threshold. Counters begin at 0, so that many a step ends just at it.
limited() -> ["{3, ", pick(["-2", "-1", "0", "1", "2"]), ", ", pick(["-2", "-1", "0", "1", "2", fuzz_gen:small()]), ", ", fuzz_gen:small(), "}"].

element_() ->
    pick([["{", integer_to_list(r(5)), ", ", fuzz_gen:term(1), "}"], ["[{3, ", fuzz_gen:term(0), "}, {2, ", fuzz_gen:term(0), "}]"], "[]", "{0, 1}", "k1"]).

replace(T) ->
    case get({pos, T}) of
        1 -> pick(["{{'$1', k5, 0, k4}}", "{{'$1', '$1', 1}}", "'$_'", "{{0, '$1'}}"]);
        2 -> pick(["{{k5, '$1', 0}}", "'$_'", "{{'$1', 0}}"])
    end.
