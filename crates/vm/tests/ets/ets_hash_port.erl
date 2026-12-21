-module(ets_hash_port_fixture).
-export([bag/0, duplicate_bag/0, compressed_lookup/1, iteration_set/0, iteration_bag/0,
         iteration_duplicate_bag/0]).

bag() ->
    T = ets:new(bag, [bag]),
    true = ets:insert(T, [{1, 10}, {1, 10}, {1, 20}]),
    {ets:lookup(T, 1), mixed_lookup(bag)}.

duplicate_bag() ->
    T = ets:new(duplicate_bag, [duplicate_bag]),
    true = ets:insert(T, [{1, 10}, {1, 10}, {1, 20}]),
    {ets:lookup(T, 1), mixed_lookup(duplicate_bag)}.

mixed_lookup(Type) ->
    T = ets:new(mixed_lookup, [Type, {keypos, 2}]),
    Bin = binary:copy(<<1, 2, 3>>, 80),
    Boxed = {second, key, {nested, [Bin]}},
    true = ets:insert(T, [{first, key, 1}, Boxed, {other, neighbor, 3}, {last, key, 4}]),
    Before = ets:lookup(T, key),
    true = ets:safe_fixtable(T, true),
    true = ets:delete_object(T, Boxed),
    true = ets:insert(T, {new, key, #{bin => Bin}}),
    Fixed = ets:lookup(T, key),
    true = ets:safe_fixtable(T, false),
    {Before, Fixed, ets:lookup(T, key), ets:lookup(T, missing)}.

compressed_lookup(Type) ->
    T = ets:new(compressed_lookup, [Type, compressed, {keypos, 2}]),
    Payload = fun(N) ->
        {payload, lists:seq(1, 40), #{nested => {N, <<N:16>>}}}
    end,
    true = ets:insert(T, [
        {Payload(1), lookup_key, 10},
        {Payload(2), lookup_key, 11},
        {Payload(1), lookup_key, 10}
    ]),
    ets:lookup(T, lookup_key).

iteration_set() -> iteration_order(set).
iteration_bag() -> iteration_order(bag).
iteration_duplicate_bag() -> iteration_order(duplicate_bag).

iteration_order(Type) ->
    T = ets:new(iteration, [Type]),
    Objects = [{mixed_key(I), I} || I <- lists:seq(1, 1000)],
    true = ets:insert(T, Objects),
    ets:tab2list(T).

mixed_key(I) ->
    case I rem 4 of
        0 -> I;
        1 -> {-I, I};
        2 -> list_to_atom("hash_key_" ++ integer_to_list(I));
        3 -> I + 0.5
    end.
