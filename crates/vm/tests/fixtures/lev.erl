%% Levenshtein distance, classic two-row DP over byte lists (idiomatic Erlang: rows are lists).
%% Same inputs (LCG) and loop counts as lev.go.
-module(lev).
-export([main/1, lev/2, lev_body/2, lev_bin/2]).

lev(A, B) ->
    lev_rows(A, B, lists:seq(0, length(B)), 1).

lev_rows([], _B, Row, _I) -> lists:last(Row);
lev_rows([Ca | As], B, [P0 | Prev], I) ->
    lev_rows(As, B, row(Ca, B, Prev, P0, I, [I]), I + 1).

row(_Ca, [], [], _Diag, _Left, Acc) -> lists:reverse(Acc);
row(Ca, [Cb | Bs], [Up | Prev], Diag, Left, Acc) ->
    Cost = if Ca =:= Cb -> 0; true -> 1 end,
    V = min(min(Up + 1, Left + 1), Diag + Cost),
    row(Ca, Bs, Prev, Up, V, [V | Acc]).

%% Variant 2: body recursion, the row comes out in order, no lists:reverse.
lev_body(A, B) ->
    lev_rows_body(A, B, lists:seq(0, length(B)), 1).

lev_rows_body([], _B, Row, _I) -> lists:last(Row);
lev_rows_body([Ca | As], B, [P0 | Prev], I) ->
    lev_rows_body(As, B, [I | row_body(Ca, B, Prev, P0, I)], I + 1).

row_body(_Ca, [], [], _Diag, _Left) -> [];
row_body(Ca, [Cb | Bs], [Up | Prev], Diag, Left) ->
    Cost = if Ca =:= Cb -> 0; true -> 1 end,
    V = min(min(Up + 1, Left + 1), Diag + Cost),
    [V | row_body(Ca, Bs, Prev, Up, V)].

%% Variant 3: inputs are binaries (bit-syntax matching), rows are lists, body recursion.
lev_bin(A, B) ->
    lev_rows_bin(A, B, lists:seq(0, byte_size(B)), 1).

lev_rows_bin(<<>>, _B, Row, _I) -> lists:last(Row);
lev_rows_bin(<<Ca, As/binary>>, B, [P0 | Prev], I) ->
    lev_rows_bin(As, B, [I | row_bin(Ca, B, Prev, P0, I)], I + 1).

row_bin(_Ca, <<>>, [], _Diag, _Left) -> [];
row_bin(Ca, <<Cb, Bs/binary>>, [Up | Prev], Diag, Left) ->
    Cost = if Ca =:= Cb -> 0; true -> 1 end,
    V = min(min(Up + 1, Left + 1), Diag + Cost),
    [V | row_bin(Ca, Bs, Prev, Up, V)].

gen(Seed, 0, Acc) -> {lists:reverse(Acc), Seed};
gen(Seed0, N, Acc) ->
    Seed = (Seed0 * 1103515245 + 12345) band 16#7fffffff,
    gen(Seed, N - 1, [97 + (Seed bsr 16) rem 26 | Acc]).


main([VS, NS, ItS, RS]) ->
    F = list_to_atom(VS), put(f, F),
    N = list_to_integer(NS), Iters = list_to_integer(ItS), Rounds = list_to_integer(RS),
    Pairs0 = mk_pairs(42, 16, N, []),
    Pairs = case F of lev_bin -> list_to_tuple([{list_to_binary(A), list_to_binary(B)} || {A, B} <- tuple_to_list(Pairs0)]); _ -> Pairs0 end,
    Ts = [round_(Pairs, Iters) || _ <- lists:seq(1, Rounds)],
    {_, Sum} = hd(Ts),
    Sorted = lists:sort([T || {T, _} <- Ts]),
    Med = lists:nth(length(Sorted) div 2 + 1, Sorted),
    io:format("~s ~s n=~p iters=~p checksum=~p median_ns_per_cell=~.3f us_per_call=~.3f~n",
              [erlang:system_info(otp_release), VS, N, Iters, Sum, Med / Iters / (N * N), Med / Iters / 1000]),
    halt().

mk_pairs(_Seed, 0, _N, Acc) -> list_to_tuple(lists:reverse(Acc));
mk_pairs(Seed0, K, N, Acc) ->
    {A, S1} = gen(Seed0, N, []),
    {B, S2} = gen(S1, N, []),
    mk_pairs(S2, K - 1, N, [{A, B} | Acc]).

round_(Pairs, Iters) ->
    T0 = erlang:monotonic_time(nanosecond),
    Sum = loop(get(f), Pairs, 0, Iters, 0),
    {erlang:monotonic_time(nanosecond) - T0, Sum}.

loop(_F, _Pairs, I, I, Sum) -> Sum;
loop(F, Pairs, I, Iters, Sum) ->
    {A, B} = element(I rem 16 + 1, Pairs),
    loop(F, Pairs, I + 1, Iters, Sum + ?MODULE:F(A, B)).
