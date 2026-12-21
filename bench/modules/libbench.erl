%% Library function benchmarks: one tail-recursive loop per case, each loop
%% calls one public library function the way user code calls it (a remote
%% call). Driven by run.py; see docs/benchmarks/README.md for the method.
%%
%% Loop kinds:
%%   fixed - the same input on every call: Case(N, A, B).
%%   walk  - inputs taken in turn from a pre-built list, restarting at its
%%           head: Case(N, Rest, All, B).
%% The loops carry only the counter: the call's result is dropped. The
%% first clause, Case(once, ...), returns the result of one call; it is used
%% outside any timing by the smoke check.
-module(libbench).
-compile([export_all, nowarn_export_all, nowarn_unused_vars]).

-define(FIXED(Name, Call),
        Name(once, A, B) -> Call;
        Name(0, _, _) -> ok;
        Name(N, A, B) -> _ = Call, Name(N - 1, A, B)).
-define(WALK(Name, Call),
        Name(once, [X | _], _, B) -> Call;
        Name(0, _, _, _) -> ok;
        Name(N, [], All, B) -> Name(N, All, All, B);
        Name(N, [X | T], All, B) -> _ = Call, Name(N - 1, T, All, B)).

-define(WALK_LEN, 10000).
%% Walk lists hold at most this many elements in total (inputs x input size).
-define(WALK_CELLS, 1000000).

%% {Id, Section, Function, Input, Kind}
cases() ->
    [%% lists
     {lists_reverse_100, lists, "lists:reverse/1", "100", fixed},
     {lists_reverse_10000, lists, "lists:reverse/1", "10 000", fixed},
     {lists_sort_100, lists, "lists:sort/1", "100 random ints", walk},
     {lists_sort_10000, lists, "lists:sort/1", "10 000 random ints", walk},
     {lists_usort_100, lists, "lists:usort/1", "100 random ints", walk},
     {lists_keyfind_100, lists, "lists:keyfind/3", "100 tuples", walk},
     {lists_member_100, lists, "lists:member/2", "100", walk},
     {lists_map_100, lists, "lists:map/2", "100", fixed},
     {lists_foldl_100, lists, "lists:foldl/3", "100", fixed},
     {lists_foldl_stats_1000, lists, "lists:foldl/3", "1000, map accumulator (4 stats)", fixed},
     {lists_foldl_count_1000, lists, "lists:foldl/3", "1000, map of 8 counters", fixed},
     {lists_seq_1000, lists, "lists:seq/2", "1000", fixed},
     {lists_append_100, lists, "lists:append/2", "100 + 100", fixed},
     {lists_subtract_100, lists, "lists:subtract/2", "100 - 10", fixed},
     {lists_zip_100, lists, "lists:zip/2", "100", fixed},
     {lists_flatten_100, lists, "lists:flatten/1", "nested, 100 leaves", fixed},
     {lists_nth_100, lists, "lists:nth/2", "100", walk},
     %% maps
     {maps_get_8, maps, "maps:get/2", "8 keys", walk},
     {maps_get_1000, maps, "maps:get/2", "1000 keys", walk},
     {maps_find_8, maps, "maps:find/2", "8 keys", walk},
     {maps_find_1000, maps, "maps:find/2", "1000 keys", walk},
     {maps_is_key_8, maps, "maps:is_key/2", "8 keys", walk},
     {maps_is_key_1000, maps, "maps:is_key/2", "1000 keys", walk},
     {maps_put_new_8, maps, "maps:put/3", "8 keys, new key", walk},
     {maps_put_new_1000, maps, "maps:put/3", "1000 keys, new key", walk},
     {maps_put_existing_8, maps, "maps:put/3", "8 keys, existing key", walk},
     {maps_put_existing_1000, maps, "maps:put/3", "1000 keys, existing key", walk},
     {maps_update_8, maps, "maps:update/3", "8 keys", walk},
     {maps_update_1000, maps, "maps:update/3", "1000 keys", walk},
     {maps_remove_8, maps, "maps:remove/2", "8 keys", walk},
     {maps_remove_1000, maps, "maps:remove/2", "1000 keys", walk},
     {maps_from_list_8, maps, "maps:from_list/1", "8", fixed},
     {maps_from_list_32, maps, "maps:from_list/1", "32", fixed},
     {maps_from_list_1000, maps, "maps:from_list/1", "1000", fixed},
     {maps_to_list_8, maps, "maps:to_list/1", "8 keys", fixed},
     {maps_to_list_1000, maps, "maps:to_list/1", "1000 keys", fixed},
     {maps_keys_8, maps, "maps:keys/1", "8 keys", fixed},
     {maps_keys_1000, maps, "maps:keys/1", "1000 keys", fixed},
     {maps_fold_8, maps, "maps:fold/3", "8 keys", fixed},
     {maps_fold_1000, maps, "maps:fold/3", "1000 keys", fixed},
     {maps_fold_stats_1000, maps, "maps:fold/3", "1000 keys, map accumulator (4 stats)", fixed},
     {maps_merge_100, maps, "maps:merge/2", "100 + 100 keys", fixed},
     %% binary
     {binary_split_1k, binary, "binary:split/2", "1 KB", fixed},
     {binary_split_global_1k, binary, "binary:split/3 [global]", "1 KB", fixed},
     {binary_match_1k, binary, "binary:match/2", "1 KB", fixed},
     {binary_matches_1k, binary, "binary:matches/2", "1 KB", fixed},
     {binary_replace_global_1k, binary, "binary:replace/4 [global]", "1 KB", fixed},
     {binary_part_1k, binary, "binary:part/3", "200 of 1 KB", fixed},
     {binary_copy_1k, binary, "binary:copy/2", "1 KB x 4", fixed},
     {binary_encode_unsigned, binary, "binary:encode_unsigned/1", "56-bit integer", fixed},
     {binary_decode_unsigned, binary, "binary:decode_unsigned/1", "7 bytes", fixed},
     %% erlang
     {erlang_term_to_binary_small, erlang, "term_to_binary/2", "small tuple, options []", fixed},
     {erlang_term_to_binary_1k, erlang, "term_to_binary/2", "1 KB term, options []", fixed},
     {erlang_binary_to_term_small, erlang, "binary_to_term/1", "small tuple", walk},
     {erlang_binary_to_term_1k, erlang, "binary_to_term/1", "1 KB term", walk},
     {erlang_phash2_small, erlang, "phash2/1", "small tuple", fixed},
     {erlang_phash2_1k, erlang, "phash2/1", "1 KB term", fixed},
     {erlang_iolist_to_binary_1k, erlang, "iolist_to_binary/1", "nested 1 KB", fixed},
     {erlang_iolist_size_1k, erlang, "iolist_size/1", "nested 1 KB", fixed},
     {erlang_binary_to_list_1k, erlang, "binary_to_list/1", "1 KB", fixed},
     {erlang_list_to_binary_1k, erlang, "list_to_binary/1", "1 KB", fixed},
     {erlang_integer_to_binary_small, erlang, "integer_to_binary/1", "small", fixed},
     {erlang_integer_to_binary_200, erlang, "integer_to_binary/1", "200-bit", fixed},
     {erlang_binary_to_integer_small, erlang, "binary_to_integer/1", "small", walk},
     {erlang_binary_to_integer_200, erlang, "binary_to_integer/1", "200-bit", walk},
     {erlang_float_to_binary, erlang, "float_to_binary/2 [short]", "float", fixed},
     {erlang_binary_to_float, erlang, "binary_to_float/1", "float text", walk},
     {erlang_atom_to_binary, erlang, "atom_to_binary/1", "11-char atom", fixed},
     {erlang_binary_to_existing_atom, erlang, "binary_to_existing_atom/1", "100 atoms", walk},
     {erlang_tuple_to_list_10, erlang, "tuple_to_list/1", "10", fixed},
     {erlang_list_to_tuple_10, erlang, "list_to_tuple/1", "10", fixed},
     %% string, unicode
     {string_split, string, "string:split/2", "UTF-8 binary, 100 chars", fixed},
     {string_trim, string, "string:trim/1", "UTF-8 binary, 100 chars", fixed},
     {string_lowercase, string, "string:lowercase/1", "UTF-8 binary, 100 chars", fixed},
     {string_uppercase, string, "string:uppercase/1", "UTF-8 binary, 100 chars", fixed},
     {string_find, string, "string:find/2", "UTF-8 binary, 100 chars", fixed},
     {string_replace, string, "string:replace/3", "UTF-8 binary, 100 chars", fixed},
     {string_length, string, "string:length/1", "UTF-8 binary, 100 chars", fixed},
     {unicode_characters_to_binary, string, "unicode:characters_to_binary/1", "100 chars (list)", fixed},
     {unicode_characters_to_list, string, "unicode:characters_to_list/1", "100 chars (UTF-8 binary)", fixed},
     %% json, base64, re
     {json_encode_small, json, "json:encode/1", "small object", fixed},
     {json_encode_1k, json, "json:encode/1", "1 KB document", fixed},
     {json_decode_small, json, "json:decode/1", "small object", walk},
     {json_decode_1k, json, "json:decode/1", "1 KB document", walk},
     {base64_encode_1k, json, "base64:encode/1", "1 KB", fixed},
     {base64_decode_1k, json, "base64:decode/1", "1 KB", fixed},
     {re_run, json, "re:run/3", "100 bytes, compiled pattern", fixed},
     {re_replace, json, "re:replace/4 [global]", "100 bytes, compiled pattern", fixed},
     %% ets
     {ets_lookup_set_1000, ets, "ets:lookup/2", "set, 1000 rows", walk},
     {ets_lookup_oset_1000, ets, "ets:lookup/2", "ordered_set, 1000 rows", walk},
     {ets_insert_set_1000, ets, "ets:insert/2", "set, 1000 rows", walk},
     {ets_insert_oset_1000, ets, "ets:insert/2", "ordered_set, 1000 rows", walk},
     {ets_update_counter_1000, ets, "ets:update_counter/3", "set, 1000 rows", walk},
     {ets_select_100, ets, "ets:select/2", "set, 100 rows", fixed},
     {ets_match_object_100, ets, "ets:match_object/2", "set, 100 rows", fixed},
     {ets_tab2list_100, ets, "ets:tab2list/1", "set, 100 rows", fixed},
     %% data structures
     {queue_in_out, data, "queue:in/2 + queue:out/1", "100 items", fixed},
     {gb_trees_insert_1000, data, "gb_trees:insert/3", "1000 keys, new key", walk},
     {gb_trees_lookup_1000, data, "gb_trees:lookup/2", "1000 keys", walk},
     {sets_add_element_1000, data, "sets:add_element/2", "version 2, 1000, new element", walk},
     {sets_is_element_1000, data, "sets:is_element/2", "version 2, 1000", walk},
     {array_get_1000, data, "array:get/2", "1000", walk},
     {array_set_1000, data, "array:set/3", "1000", walk},
     %% other
     {persistent_term_get, other, "persistent_term:get/1", "small tuple", fixed},
     {atomics_add, other, "atomics:add/3", "1 atomic", fixed},
     {counters_add, other, "counters:add/3", "1 counter", fixed},
     {math_sqrt, other, "math:sqrt/1", "float", fixed},
     {math_pow, other, "math:pow/2", "float, float", fixed},
     {io_lib_format_p, other, "io_lib:format/2 \"~p\"", "small term", fixed},
     {io_lib_format_sbf, other, "io_lib:format/2 \"~s ~b ~.2f\"", "string, int, float", fixed},
     %% Elixir
     {ex_enum_map_100, elixir, "Enum.map/2", "100", fixed},
     {ex_enum_reduce_100, elixir, "Enum.reduce/3", "100", fixed},
     {ex_enum_reduce_stats_1000, elixir, "Enum.reduce/3", "1000, map accumulator (4 stats)", fixed},
     {ex_enum_sort_100, elixir, "Enum.sort/1", "100 random ints", walk},
     {ex_enum_join_100, elixir, "Enum.join/2", "100 strings", fixed},
     {ex_map_get_8, elixir, "Map.get/2", "8 keys", walk},
     {ex_map_get_1000, elixir, "Map.get/2", "1000 keys", walk},
     {ex_map_put_8, elixir, "Map.put/3", "8 keys, new key", walk},
     {ex_map_put_1000, elixir, "Map.put/3", "1000 keys, new key", walk},
     {ex_keyword_get_10, elixir, "Keyword.get/2", "10 keys", walk},
     {ex_string_split, elixir, "String.split/2", "UTF-8 binary, 100 chars", fixed},
     {ex_string_trim, elixir, "String.trim/1", "UTF-8 binary, 100 chars", fixed},
     {ex_string_downcase, elixir, "String.downcase/1", "UTF-8 binary, 100 chars", fixed},
     {ex_integer_to_string, elixir, "Integer.to_string/1", "small", fixed},
     {ex_json_encode_small, elixir, "JSON.encode!/1", "small object", fixed},
     {ex_json_encode_1k, elixir, "JSON.encode!/1", "1 KB document", fixed},
     {ex_json_decode_small, elixir, "JSON.decode!/1", "small object", walk},
     {ex_json_decode_1k, elixir, "JSON.decode!/1", "1 KB document", walk}].

%% Loops


?FIXED(lists_reverse_100, lists:reverse(A)).
?FIXED(lists_reverse_10000, lists:reverse(A)).
?WALK(lists_sort_100, lists:sort(X)).
?WALK(lists_sort_10000, lists:sort(X)).
?WALK(lists_usort_100, lists:usort(X)).
?WALK(lists_keyfind_100, lists:keyfind(X, 1, B)).
?WALK(lists_member_100, lists:member(X, B)).
?FIXED(lists_map_100, lists:map(B, A)).
?FIXED(lists_foldl_100, lists:foldl(B, 0, A)).
?FIXED(lists_foldl_stats_1000, lists:foldl(stats_fun(), B, A)).
?FIXED(lists_foldl_count_1000, lists:foldl(count_fun(), B, A)).
?FIXED(lists_seq_1000, lists:seq(A, B)).
?FIXED(lists_append_100, lists:append(A, B)).
?FIXED(lists_subtract_100, lists:subtract(A, B)).
?FIXED(lists_zip_100, lists:zip(A, B)).
?FIXED(lists_flatten_100, lists:flatten(A)).
?WALK(lists_nth_100, lists:nth(X, B)).

?WALK(maps_get_8, maps:get(X, B)).
?WALK(maps_get_1000, maps:get(X, B)).
?WALK(maps_find_8, maps:find(X, B)).
?WALK(maps_find_1000, maps:find(X, B)).
?WALK(maps_is_key_8, maps:is_key(X, B)).
?WALK(maps_is_key_1000, maps:is_key(X, B)).
?WALK(maps_put_new_8, maps:put(X, X, B)).
?WALK(maps_put_new_1000, maps:put(X, X, B)).
?WALK(maps_put_existing_8, maps:put(X, X, B)).
?WALK(maps_put_existing_1000, maps:put(X, X, B)).
?WALK(maps_update_8, maps:update(X, X, B)).
?WALK(maps_update_1000, maps:update(X, X, B)).
?WALK(maps_remove_8, maps:remove(X, B)).
?WALK(maps_remove_1000, maps:remove(X, B)).
?FIXED(maps_from_list_8, maps:from_list(A)).
?FIXED(maps_from_list_32, maps:from_list(A)).
?FIXED(maps_from_list_1000, maps:from_list(A)).
?FIXED(maps_to_list_8, maps:to_list(A)).
?FIXED(maps_to_list_1000, maps:to_list(A)).
?FIXED(maps_keys_8, maps:keys(A)).
?FIXED(maps_keys_1000, maps:keys(A)).
?FIXED(maps_fold_8, maps:fold(B, 0, A)).
?FIXED(maps_fold_1000, maps:fold(B, 0, A)).
?FIXED(maps_fold_stats_1000, maps:fold(fun(_, V, Acc) -> stats_step(V, Acc) end, B, A)).
?FIXED(maps_merge_100, maps:merge(A, B)).

?FIXED(binary_split_1k, binary:split(A, B)).
?FIXED(binary_split_global_1k, binary:split(A, B, [global])).
?FIXED(binary_match_1k, binary:match(A, B)).
?FIXED(binary_matches_1k, binary:matches(A, B)).
?FIXED(binary_replace_global_1k, binary:replace(A, B, <<"__">>, [global])).
?FIXED(binary_part_1k, binary:part(A, B, 200)).
?FIXED(binary_copy_1k, binary:copy(A, B)).
?FIXED(binary_encode_unsigned, binary:encode_unsigned(A)).
?FIXED(binary_decode_unsigned, binary:decode_unsigned(A)).

?FIXED(erlang_term_to_binary_small, erlang:term_to_binary(A, [])).
?FIXED(erlang_term_to_binary_1k, erlang:term_to_binary(A, [])).
?WALK(erlang_binary_to_term_small, erlang:binary_to_term(X)).
?WALK(erlang_binary_to_term_1k, erlang:binary_to_term(X)).
?FIXED(erlang_phash2_small, erlang:phash2(A)).
?FIXED(erlang_phash2_1k, erlang:phash2(A)).
?FIXED(erlang_iolist_to_binary_1k, erlang:iolist_to_binary(A)).
?FIXED(erlang_iolist_size_1k, erlang:iolist_size(A)).
?FIXED(erlang_binary_to_list_1k, erlang:binary_to_list(A)).
?FIXED(erlang_list_to_binary_1k, erlang:list_to_binary(A)).
?FIXED(erlang_integer_to_binary_small, erlang:integer_to_binary(A)).
?FIXED(erlang_integer_to_binary_200, erlang:integer_to_binary(A)).
?WALK(erlang_binary_to_integer_small, erlang:binary_to_integer(X)).
?WALK(erlang_binary_to_integer_200, erlang:binary_to_integer(X)).
?FIXED(erlang_float_to_binary, erlang:float_to_binary(A, [short])).
?WALK(erlang_binary_to_float, erlang:binary_to_float(X)).
?FIXED(erlang_atom_to_binary, erlang:atom_to_binary(A)).
?WALK(erlang_binary_to_existing_atom, erlang:binary_to_existing_atom(X)).
?FIXED(erlang_tuple_to_list_10, erlang:tuple_to_list(A)).
?FIXED(erlang_list_to_tuple_10, erlang:list_to_tuple(A)).

?FIXED(string_split, string:split(A, B)).
?FIXED(string_trim, string:trim(A)).
?FIXED(string_lowercase, string:lowercase(A)).
?FIXED(string_uppercase, string:uppercase(A)).
?FIXED(string_find, string:find(A, B)).
?FIXED(string_replace, string:replace(A, B, <<"_">>)).
?FIXED(string_length, string:length(A)).
?FIXED(unicode_characters_to_binary, unicode:characters_to_binary(A)).
?FIXED(unicode_characters_to_list, unicode:characters_to_list(A)).

?FIXED(json_encode_small, json:encode(A)).
?FIXED(json_encode_1k, json:encode(A)).
?WALK(json_decode_small, json:decode(X)).
?WALK(json_decode_1k, json:decode(X)).
?FIXED(base64_encode_1k, base64:encode(A)).
?FIXED(base64_decode_1k, base64:decode(A)).
?FIXED(re_run, re:run(A, B, [{capture, all, binary}])).
?FIXED(re_replace, re:replace(A, B, <<"<\\1>">>, [global, {return, binary}])).

?WALK(ets_lookup_set_1000, ets:lookup(B, X)).
?WALK(ets_lookup_oset_1000, ets:lookup(B, X)).
?WALK(ets_insert_set_1000, ets:insert(B, X)).
?WALK(ets_insert_oset_1000, ets:insert(B, X)).
?WALK(ets_update_counter_1000, ets:update_counter(B, X, 1)).
?FIXED(ets_select_100, ets:select(B, A)).
?FIXED(ets_match_object_100, ets:match_object(B, A)).
?FIXED(ets_tab2list_100, ets:tab2list(A)).

?FIXED(queue_in_out, queue:out(queue:in(B, A))).
?WALK(gb_trees_insert_1000, gb_trees:insert(X, X, B)).
?WALK(gb_trees_lookup_1000, gb_trees:lookup(X, B)).
?WALK(sets_add_element_1000, sets:add_element(X, B)).
?WALK(sets_is_element_1000, sets:is_element(X, B)).
?WALK(array_get_1000, array:get(X, B)).
?WALK(array_set_1000, array:set(X, X, B)).

?FIXED(persistent_term_get, persistent_term:get(A)).
?FIXED(atomics_add, atomics:add(A, 1, 1)).
?FIXED(counters_add, counters:add(A, 1, 1)).
?FIXED(math_sqrt, math:sqrt(A)).
?FIXED(math_pow, math:pow(A, B)).
?FIXED(io_lib_format_p, io_lib:format("~p", [A])).
?FIXED(io_lib_format_sbf, io_lib:format("~s ~b ~.2f", [A, B, 3.14159])).

?FIXED(ex_enum_map_100, 'Elixir.Enum':map(A, B)).
?FIXED(ex_enum_reduce_100, 'Elixir.Enum':reduce(A, 0, B)).
?FIXED(ex_enum_reduce_stats_1000, 'Elixir.Enum':reduce(A, B, stats_fun())).
?WALK(ex_enum_sort_100, 'Elixir.Enum':sort(X)).
?FIXED(ex_enum_join_100, 'Elixir.Enum':join(A, B)).
?WALK(ex_map_get_8, 'Elixir.Map':get(B, X)).
?WALK(ex_map_get_1000, 'Elixir.Map':get(B, X)).
?WALK(ex_map_put_8, 'Elixir.Map':put(B, X, X)).
?WALK(ex_map_put_1000, 'Elixir.Map':put(B, X, X)).
?WALK(ex_keyword_get_10, 'Elixir.Keyword':get(B, X)).
?FIXED(ex_string_split, 'Elixir.String':split(A, B)).
?FIXED(ex_string_trim, 'Elixir.String':trim(A)).
?FIXED(ex_string_downcase, 'Elixir.String':downcase(A)).
?FIXED(ex_integer_to_string, 'Elixir.Integer':to_string(A)).
?FIXED(ex_json_encode_small, 'Elixir.JSON':'encode!'(A)).
?FIXED(ex_json_encode_1k, 'Elixir.JSON':'encode!'(A)).
?WALK(ex_json_decode_small, 'Elixir.JSON':'decode!'(X)).
?WALK(ex_json_decode_1k, 'Elixir.JSON':'decode!'(X)).

%% Accumulator cases: the common shape of a fold that keeps running totals
%% or per-key counters in a map and updates existing keys on every step.
stats_fun() -> fun stats_step/2.

stats_step(X, #{n := N, sum := S, min := Mi, max := Ma} = Acc) ->
    Acc#{n := N + 1, sum := S + X, min := min(Mi, X), max := max(Ma, X)}.

stats0() -> #{n => 0, sum => 0, min => infinity, max => 0}.

count_fun() -> fun(K, Acc) -> #{K := N} = Acc, Acc#{K := N + 1} end.

counter_keys() -> [get, put, post, delete, head, options, patch, trace].

%% Inputs. Every case seeds rand the same way, so both runtimes build
%% identical data. Fixed cases return {fixed, A, B}; walk cases return
%% {walk, Inputs, B}.

setup(Id) ->
    _ = rand:seed(exsss, {1, 2, 3}),
    input(Id).

input(lists_reverse_100) -> {fixed, ints(100), none};
input(lists_reverse_10000) -> {fixed, ints(10000), none};
input(lists_sort_100) -> {walk, walk(fun() -> ints(100) end, 100), none};
input(lists_sort_10000) -> {walk, walk(fun() -> ints(10000) end, 10000), none};
input(lists_usort_100) ->
    {walk, walk(fun() -> [rand:uniform(50) || _ <- lists:seq(1, 100)] end, 100), none};
input(lists_keyfind_100) ->
    Keys = ints(100),
    {walk, picks(Keys), [{K, K * 2} || K <- Keys]};
input(lists_member_100) ->
    L = ints(100),
    {walk, picks(L), L};
input(lists_map_100) -> {fixed, ints(100), fun(X) -> X + 1 end};
input(lists_foldl_100) -> {fixed, ints(100), fun(X, Acc) -> X + Acc end};
input(lists_foldl_stats_1000) -> {fixed, ints(1000), stats0()};
input(lists_foldl_count_1000) ->
    Keys = list_to_tuple(counter_keys()),
    {fixed, [element(rand:uniform(8), Keys) || _ <- lists:seq(1, 1000)],
     maps:from_list([{K, 0} || K <- counter_keys()])};
input(lists_seq_1000) -> {fixed, 1, 1000};
input(lists_append_100) -> {fixed, ints(100), ints(100)};
input(lists_subtract_100) ->
    L = ints(100),
    {fixed, L, [lists:nth(I, L) || I <- lists:seq(5, 100, 10)]};
input(lists_zip_100) -> {fixed, ints(100), ints(100)};
input(lists_flatten_100) -> {fixed, nested(100), none};
input(lists_nth_100) ->
    {walk, [rand:uniform(100) || _ <- lists:seq(1, ?WALK_LEN)], ints(100)};

input(maps_get_8) -> present(8);
input(maps_get_1000) -> present(1000);
input(maps_find_8) -> present(8);
input(maps_find_1000) -> present(1000);
input(maps_is_key_8) -> present(8);
input(maps_is_key_1000) -> present(1000);
input(maps_put_new_8) -> absent(8);
input(maps_put_new_1000) -> absent(1000);
input(maps_put_existing_8) -> present(8);
input(maps_put_existing_1000) -> present(1000);
input(maps_update_8) -> present(8);
input(maps_update_1000) -> present(1000);
input(maps_remove_8) -> present(8);
input(maps_remove_1000) -> present(1000);
input(maps_from_list_8) -> {fixed, kvs(8), none};
input(maps_from_list_32) -> {fixed, kvs(32), none};
input(maps_from_list_1000) -> {fixed, kvs(1000), none};
input(maps_to_list_8) -> {fixed, maps:from_list(kvs(8)), none};
input(maps_to_list_1000) -> {fixed, maps:from_list(kvs(1000)), none};
input(maps_keys_8) -> {fixed, maps:from_list(kvs(8)), none};
input(maps_keys_1000) -> {fixed, maps:from_list(kvs(1000)), none};
input(maps_fold_8) -> {fixed, maps:from_list(kvs(8)), fun(_, V, Acc) -> V + Acc end};
input(maps_fold_1000) -> {fixed, maps:from_list(kvs(1000)), fun(_, V, Acc) -> V + Acc end};
input(maps_fold_stats_1000) -> {fixed, maps:from_list(kvs(1000)), stats0()};
input(maps_merge_100) -> {fixed, maps:from_list(kvs(100)), maps:from_list(kvs(100))};

input(binary_split_1k) -> {fixed, text_1k(), <<", ">>};
input(binary_split_global_1k) -> {fixed, text_1k(), <<", ">>};
input(binary_match_1k) -> {fixed, text_1k(), <<"zq">>};
input(binary_matches_1k) -> {fixed, text_1k(), <<"an">>};
input(binary_replace_global_1k) -> {fixed, text_1k(), <<"an">>};
input(binary_part_1k) -> {fixed, text_1k(), 100};
input(binary_copy_1k) -> {fixed, text_1k(), 4};
input(binary_encode_unsigned) -> {fixed, (1 bsl 55) + rand:uniform(1 bsl 54), none};
input(binary_decode_unsigned) ->
    {fixed, binary:encode_unsigned((1 bsl 55) + rand:uniform(1 bsl 54)), none};

input(erlang_term_to_binary_small) -> {fixed, small_term(), none};
input(erlang_term_to_binary_1k) -> {fixed, term_1k(), none};
input(erlang_binary_to_term_small) ->
    {walk, walk(fun() -> term_to_binary(small_term()) end, 1), none};
input(erlang_binary_to_term_1k) ->
    {walk, walk(fun() -> term_to_binary(term_1k()) end, 100), none};
input(erlang_phash2_small) -> {fixed, small_term(), none};
input(erlang_phash2_1k) -> {fixed, term_1k(), none};
input(erlang_iolist_to_binary_1k) -> {fixed, iolist_1k(), none};
input(erlang_iolist_size_1k) -> {fixed, iolist_1k(), none};
input(erlang_binary_to_list_1k) -> {fixed, text_1k(), none};
input(erlang_list_to_binary_1k) -> {fixed, binary_to_list(text_1k()), none};
input(erlang_integer_to_binary_small) -> {fixed, rand:uniform(1000000), none};
input(erlang_integer_to_binary_200) -> {fixed, int_200(), none};
input(erlang_binary_to_integer_small) ->
    {walk, walk(fun() -> integer_to_binary(rand:uniform(1000000)) end, 1), none};
input(erlang_binary_to_integer_200) ->
    {walk, walk(fun() -> integer_to_binary(int_200()) end, 1), none};
input(erlang_float_to_binary) -> {fixed, float_val(), none};
input(erlang_binary_to_float) ->
    {walk, walk(fun() -> float_to_binary(float_val(), [short]) end, 1), none};
input(erlang_atom_to_binary) -> {fixed, hello_world, none};
input(erlang_binary_to_existing_atom) ->
    Names = [<<"libbench_atom_", (integer_to_binary(I))/binary>> || I <- lists:seq(1, 100)],
    _ = [binary_to_atom(N) || N <- Names],
    {walk, picks(Names), none};
input(erlang_tuple_to_list_10) -> {fixed, list_to_tuple(ints(10)), none};
input(erlang_list_to_tuple_10) -> {fixed, ints(10), none};

input(string_split) -> {fixed, utf8_100(), <<" ">>};
input(string_trim) -> {fixed, utf8_100(), none};
input(string_lowercase) -> {fixed, utf8_100(), none};
input(string_uppercase) -> {fixed, utf8_100(), none};
input(string_find) -> {fixed, utf8_100(), find_needle()};
input(string_replace) -> {fixed, utf8_100(), <<" ">>};
input(string_length) -> {fixed, utf8_100(), none};
input(unicode_characters_to_binary) ->
    {fixed, unicode:characters_to_list(utf8_100()), none};
input(unicode_characters_to_list) -> {fixed, utf8_100(), none};

input(json_encode_small) -> {fixed, json_small(), none};
input(json_encode_1k) -> {fixed, json_1k(), none};
input(json_decode_small) ->
    {walk, walk(fun() -> iolist_to_binary(json:encode(json_small())) end, 1), none};
input(json_decode_1k) ->
    {walk, walk(fun() -> iolist_to_binary(json:encode(json_1k())) end, 100), none};
input(base64_encode_1k) -> {fixed, rand:bytes(1024), none};
input(base64_decode_1k) -> {fixed, base64:encode(rand:bytes(768)), none};
input(re_run) -> {fixed, re_subject(), re_pattern()};
input(re_replace) -> {fixed, re_subject(), re_pattern()};

input(ets_lookup_set_1000) -> ets_keys(set, 1000);
input(ets_lookup_oset_1000) -> ets_keys(ordered_set, 1000);
input(ets_insert_set_1000) -> ets_rows(set, 1000);
input(ets_insert_oset_1000) -> ets_rows(ordered_set, 1000);
input(ets_update_counter_1000) -> ets_keys(set, 1000);
input(ets_select_100) ->
    {walk, _, T} = ets_keys(set, 100),
    {fixed, [{{'$1', '$2'}, [{'<', '$2', 10}], ['$1']}], T};
input(ets_match_object_100) ->
    {walk, _, T} = ets_keys(set, 100),
    {fixed, {'_', 7}, T};
input(ets_tab2list_100) ->
    {walk, _, T} = ets_keys(set, 100),
    {fixed, T, none};

input(queue_in_out) -> {fixed, queue:from_list(ints(100)), item};
input(gb_trees_insert_1000) ->
    {Keys, Absent} = keys_and_absent(1000),
    {walk, Absent, gb_trees:from_orddict(lists:sort([{K, K} || K <- Keys]))};
input(gb_trees_lookup_1000) ->
    Keys = ints(1000),
    {walk, picks(Keys), gb_trees:from_orddict(lists:sort([{K, K} || K <- Keys]))};
input(sets_add_element_1000) ->
    {Keys, Absent} = keys_and_absent(1000),
    {walk, Absent, sets:from_list(Keys, [{version, 2}])};
input(sets_is_element_1000) ->
    Keys = ints(1000),
    {walk, picks(Keys), sets:from_list(Keys, [{version, 2}])};
input(array_get_1000) ->
    {walk, [rand:uniform(1000) - 1 || _ <- lists:seq(1, ?WALK_LEN)], array:from_list(ints(1000))};
input(array_set_1000) ->
    {walk, [rand:uniform(1000) - 1 || _ <- lists:seq(1, ?WALK_LEN)], array:from_list(ints(1000))};

input(persistent_term_get) ->
    persistent_term:put({libbench, key}, small_term()),
    {fixed, {libbench, key}, none};
input(atomics_add) -> {fixed, atomics:new(1, []), none};
input(counters_add) -> {fixed, counters:new(1, []), none};
input(math_sqrt) -> {fixed, float_val(), none};
input(math_pow) -> {fixed, 1.5, 3.7};
input(io_lib_format_p) -> {fixed, small_term(), none};
input(io_lib_format_sbf) -> {fixed, "hello", 12345};

input(ex_enum_map_100) -> {fixed, ints(100), fun(X) -> X + 1 end};
input(ex_enum_reduce_100) -> {fixed, ints(100), fun(X, Acc) -> X + Acc end};
input(ex_enum_reduce_stats_1000) -> {fixed, ints(1000), stats0()};
input(ex_enum_sort_100) -> {walk, walk(fun() -> ints(100) end, 100), none};
input(ex_enum_join_100) ->
    {fixed, [integer_to_binary(I) || I <- ints(100)], <<",">>};
input(ex_map_get_8) -> present(8);
input(ex_map_get_1000) -> present(1000);
input(ex_map_put_8) -> absent(8);
input(ex_map_put_1000) -> absent(1000);
input(ex_keyword_get_10) ->
    Keys = [list_to_atom("key_" ++ integer_to_list(I)) || I <- lists:seq(1, 10)],
    {walk, picks(Keys), [{K, I} || {I, K} <- lists:enumerate(Keys)]};
input(ex_string_split) -> {fixed, utf8_100(), <<" ">>};
input(ex_string_trim) -> {fixed, utf8_100(), none};
input(ex_string_downcase) -> {fixed, utf8_100(), none};
input(ex_integer_to_string) -> {fixed, rand:uniform(1000000), none};
input(ex_json_encode_small) -> {fixed, json_small(), none};
input(ex_json_encode_1k) -> {fixed, json_1k(), none};
input(ex_json_decode_small) -> input(json_decode_small);
input(ex_json_decode_1k) -> input(json_decode_1k).

%% Input builders

ints(N) -> [rand:uniform(1000000) || _ <- lists:seq(1, N)].

%% ?WALK_LEN inputs, fewer when inputs x Size would exceed ?WALK_CELLS.
walk(Gen, Size) ->
    [Gen() || _ <- lists:seq(1, min(?WALK_LEN, ?WALK_CELLS div Size))].

%% ?WALK_LEN elements picked at random from L.
picks(L) ->
    T = list_to_tuple(L),
    [element(rand:uniform(tuple_size(T)), T) || _ <- lists:seq(1, ?WALK_LEN)].

keys_and_absent(N) ->
    Keys = ints(N),
    Set = sets:from_list(Keys, [{version, 2}]),
    Absent = [K || K <- [rand:uniform(1000000) || _ <- lists:seq(1, 2 * ?WALK_LEN)],
                   not sets:is_element(K, Set)],
    {Keys, lists:sublist(Absent, ?WALK_LEN)}.

kvs(N) -> [{K, K * 2} || K <- ints(N)].

present(N) ->
    Keys = ints(N),
    {walk, picks(Keys), maps:from_list([{K, K * 2} || K <- Keys])}.

absent(N) ->
    {Keys, Absent} = keys_and_absent(N),
    {walk, Absent, maps:from_list([{K, K * 2} || K <- Keys])}.

ets_table(Type, N) ->
    T = ets:new(libbench, [Type, public]),
    Keys = ints(N),
    ets:insert(T, [{K, rand:uniform(10)} || K <- Keys]),
    {T, Keys}.

ets_keys(Type, N) ->
    {T, Keys} = ets_table(Type, N),
    {walk, picks(Keys), T}.

ets_rows(Type, N) ->
    {T, Keys} = ets_table(Type, N),
    {walk, [{K, rand:uniform(10)} || K <- picks(Keys)], T}.

%% Nested list with N integer leaves: [1, [2, 3], [[4]], ...].
nested(N) -> nested(N, []).
nested(0, Acc) -> lists:reverse(Acc);
nested(N, Acc) ->
    Leaf = rand:uniform(1000),
    Item = case rand:uniform(3) of
               1 -> Leaf;
               2 -> [Leaf];
               3 -> [[Leaf], []]
           end,
    nested(N - 1, [Item | Acc]).

word() ->
    << <<($a + rand:uniform(26) - 1)>> || _ <- lists:seq(1, 2 + rand:uniform(6)) >>.

%% 1024 bytes of lowercase words separated by ", ".
text_1k() -> text_1k(<<>>).
text_1k(Acc) when byte_size(Acc) >= 1024 -> binary:part(Acc, 0, 1024);
text_1k(Acc) -> text_1k(<<Acc/binary, (word())/binary, ", ">>).

small_term() -> {ok, rand:uniform(100000), <<"abc">>, [a, b]}.

%% A term whose external format is 1 KB or a little more.
term_1k() -> term_1k([]).
term_1k(Acc) ->
    case byte_size(term_to_binary(Acc)) >= 1024 of
        true -> Acc;
        false -> term_1k([{item, rand:uniform(100000), word(), [rand:uniform(100)]} | Acc])
    end.

%% Nested iolist of 1024 bytes: chunks, bytes and sub-lists.
iolist_1k() -> iolist_1k(1024, []).
iolist_1k(0, Acc) -> Acc;
iolist_1k(Left, Acc) ->
    W = word(),
    Item = case rand:uniform(3) of
               1 -> W;
               2 -> [binary_to_list(W)];
               3 -> [W, []]
           end,
    case byte_size(W) > Left of
        true -> [Acc, binary:copy(<<"x">>, Left)];
        false -> iolist_1k(Left - byte_size(W), [Acc, Item])
    end.

int_200() -> (1 bsl 199) + rand:uniform(1 bsl 190).

float_val() -> rand:uniform() * 1000000.

%% 100 characters: words over a Latin and Cyrillic alphabet separated by
%% spaces, with two leading and two trailing spaces.
utf8_100() ->
    Alphabet = "abcdefghijklmnopqrstuvwxyzéèçüöABCDEFабвгдежзиклмнопрстЖЗИ",
    Body = utf8_body(96, Alphabet, []),
    unicode:characters_to_binary("  " ++ Body ++ "  ").
utf8_body(0, _, Acc) -> lists:reverse(Acc);
utf8_body(N, Alphabet, Acc) ->
    C = case rand:uniform(6) =:= 1 andalso N < 96 andalso hd(Acc) =/= $\s andalso N > 1 of
            true -> $\s;
            false -> lists:nth(rand:uniform(length(Alphabet)), Alphabet)
        end,
    utf8_body(N - 1, Alphabet, [C | Acc]).

find_needle() ->
    S = utf8_100(),
    string:slice(S, 70, 3).

json_small() -> #{<<"name">> => <<"Alice">>, <<"age">> => rand:uniform(100), <<"active">> => true}.

%% A document whose JSON text is 1 KB or a little more.
json_1k() -> json_1k([]).
json_1k(Items) ->
    Doc = #{<<"id">> => 42, <<"items">> => Items},
    case iolist_size(json:encode(Doc)) >= 1024 of
        true -> Doc;
        false ->
            Item = #{<<"name">> => word(), <<"count">> => rand:uniform(1000),
                     <<"price">> => rand:uniform(100000) / 100, <<"ok">> => rand:uniform(2) =:= 1,
                     <<"tags">> => [word(), word()]},
            json_1k([Item | Items])
    end.

re_subject() ->
    <<"contact: alice.smith@example.com, bob@test.org; phone +1 555 0100; ref #A-1234-XY end">>.

re_pattern() ->
    {ok, MP} = re:compile(<<"([a-z.]+)@([a-z]+)\\.(com|org)">>),
    MP.

%% Driver, one case per VM:
%%   -run libbench main list
%%   -run libbench main calibrate Case TargetNs
%%   -run libbench main run Case K Warmup Samples ClkTck
%% run prints the result of one call (outside timing), the per-sample times
%% of the case loop, CPU time and memory. Between the warm-up and the measured
%% samples it prints READY and waits for "go" on stdin; after them it prints
%% DONE and waits for "stop" (the runner counts instructions in between).

main([Mode | Args]) ->
    try
        main(list_to_atom(Mode), Args)
    catch
        Class:Reason:Stack ->
            io:format("ERROR ~0P~n", [{Class, Reason, lists:sublist(Stack, 3)}, 30]),
            erlang:halt(1)
    end,
    erlang:halt(0).

main(list, []) ->
    lists:foreach(fun({Id, Section, Fun, Input, Kind}) ->
                          io:format("CASE ~s\t~s\t~s\t~s\t~s~n", [Id, Section, Fun, Input, Kind])
                  end, cases());
main(calibrate, [CaseS, TargetS]) ->
    Id = list_to_atom(CaseS),
    Target = list_to_integer(TargetS),
    In = setup(Id),
    K = calibrate(Id, In, 1, Target),
    io:format("K ~w~n", [K]);
main(run, [CaseS, KS, WarmS, SamplesS, ClkTckS]) ->
    Id = list_to_atom(CaseS),
    K = list_to_integer(KS),
    Warm = list_to_integer(WarmS),
    Samples = list_to_integer(SamplesS),
    ClkTck = list_to_integer(ClkTckS),
    In = setup(Id),
    io:format("RESULT ~w~n", [loop(Id, In, once)]),
    _ = samples(Id, In, K, Warm),
    %% The runner counts instructions and cycles only between READY and DONE.
    io:format("READY~n"),
    "go\n" = io:get_line(""),
    Cpu0 = cpu_ns(ClkTck),
    Work = samples(Id, In, K, Samples),
    Cpu1 = cpu_ns(ClkTck),
    io:format("DONE~n"),
    "stop\n" = io:get_line(""),
    {Hwm, Rss} = rss_kb(),
    io:format("WORK ~s~nCPU ~w~nRSS ~w ~w~n",
              [ints_text(Work), sub(Cpu1, Cpu0), Hwm, Rss]).

ints_text(L) -> lists:join(" ", [integer_to_list(I) || I <- L]).

sub(A, B) when is_integer(A), is_integer(B) -> A - B;
sub(_, _) -> na.

calibrate(Id, In, K, Target) ->
    case median(samples(Id, In, K, 3)) of
        T when T < Target div 10, K < 1 bsl 40 -> calibrate(Id, In, K * 2, Target);
        T ->
            K1 = max(1, K * Target div max(T, 1)),
            T1 = median(samples(Id, In, K1, 5)),
            round2(max(1, K1 * Target div max(T1, 1)))
    end.

%% Two significant digits.
round2(K) when K < 100 -> K;
round2(K) -> round2(K, 1).
round2(K, P) when K div P >= 100 -> round2(K, P * 10);
round2(K, P) -> (K + P div 2) div P * P.

median(L) -> lists:nth((length(L) + 1) div 2, lists:sort(L)).

samples(Id, In, K, Count) -> [sample(Id, In, K) || _ <- lists:seq(1, Count)].

sample(Id, In, K) ->
    T0 = erlang:monotonic_time(nanosecond),
    _ = loop(Id, In, K),
    T1 = erlang:monotonic_time(nanosecond),
    T1 - T0.

loop(Id, {fixed, A, B}, K) -> ?MODULE:Id(K, A, B);
loop(Id, {walk, All, B}, K) -> ?MODULE:Id(K, All, All, B).

%% utime + stime of all threads of this OS process, in nanoseconds.
cpu_ns(ClkTck) ->
    case file:read_file("/proc/self/stat") of
        {ok, Bin} ->
            %% Fields after the parenthesised command name; utime and stime are
            %% fields 14 and 15 of the whole line.
            [_, After] = string:split(Bin, <<") ">>, trailing),
            Fields = string:lexemes(After, " "),
            Ticks = binary_to_integer(lists:nth(12, Fields)) +
                binary_to_integer(lists:nth(13, Fields)),
            Ticks * 1000000000 div ClkTck;
        {error, _} -> na
    end.

rss_kb() ->
    case file:read_file("/proc/self/status") of
        {ok, Bin} -> {status_kb(Bin, <<"VmHWM:">>), status_kb(Bin, <<"VmRSS:">>)};
        {error, _} -> {na, na}
    end.

status_kb(Bin, Key) ->
    case binary:match(Bin, Key) of
        {Pos, Len} ->
            Rest = binary:part(Bin, Pos + Len, byte_size(Bin) - Pos - Len),
            [Line | _] = binary:split(Rest, <<"\n">>),
            [Num | _] = string:lexemes(Line, " \tk"),
            binary_to_integer(Num);
        nomatch -> na
    end.
