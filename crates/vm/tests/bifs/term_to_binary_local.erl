-module(term_to_binary_local).
-export([names/0, small/2, small_binaries/0, large_binaries/0, refused/1, large/2, changed/0, iovec/0, id/1]).

%% `reference` runs in erl, whose own encoding of a fun with the option `local` has one more
%% `LOCAL_EXT` in front of each integer of the fun (external.c, enc_term_int, FUN_DEF), and stops the
%% node for a short one. So erl makes the bytes of a term with a fun without the option, and
%% local/1 gives them the form of the option. For a term without a fun it gives both, and this
%% proves local/1.

%% {Name, has a fun, term}. The last bytes behind a binary are 12 or more: erl does not read what
%% term_to_iovec/2 makes when the last 12 bytes of it are in more than one binary.
terms() ->
    Big = binary:copy(<<"0123456789abcdef">>, 20),
    <<_:5/binary, Sub:200/binary, _/binary>> = Big,
    <<_:3, Bits:1001/bits, _/bits>> = Big,
    Pid = list_to_pid("<0.1.0>"),
    Ref = list_to_ref("#Ref<0.1.2.3>"),
    Port = list_to_port("#Port<0.3>"),
    Ids = {Pid, Ref, Port,
           binary_to_term(<<131, 88, 119, 4, "a@hh", 1:32, 2:32, 3:32>>),
           binary_to_term(<<131, 120, 119, 4, "a@hh", 7:64, 3:32>>),
           binary_to_term(<<131, 90, 3:16, 119, 4, "a@hh", 3:32, 1:32, 2:32, 3:32>>)},
    Record = fun(V) -> records:create(term_to_binary_local, point, [{x, V}, {y, [V, 3]}], #{is_exported => true}) end,
    Large = [I * 7 || I <- lists:seq(1, 300)],
    Map = maps:from_list([{I, [I]} || I <- lists:seq(1, 100)]),
    None = fun() -> 1 end,
    One = fun() -> Pid end,
    Many = fun(X) -> {X, Pid, Ref, Port, Big, Bits, Large, Map} end,
    Nested = fun() -> {None, One, fun lists:map/2, [Many]} end,
    Export = fun lists:map/2,
    Absent = fun no_such_module:no_such_function/255,
    Utf8 = fun 'ünï':'ね'/0,
    [{integers, false, [0, 255, 256, -1, 1 bsl 31, -(1 bsl 31), -(1 bsl 31) - 1, 1 bsl 59, 1 bsl 64,
                        -(1 bsl 200), 1 bsl 2039, 1 bsl 2100]},
     {integer, false, 1},
     {floats, false, [1.0, -0.0, 5.0e-324, 1.0e308]},
     {atoms, false, [a, '', 'ünï', list_to_atom(lists:duplicate(255, $x))]},
     {utf8_atoms, false, ['ね', list_to_atom(lists:duplicate(200, 16#306d))]},
     {atom, false, a},
     {lists, false, [[], "abc", [1 | b], Large, lists:duplicate(70000, 1)]},
     {tuples, false, {{}, {a}, list_to_tuple(Large)}},
     {maps, false, [#{}, #{a => 1}, Map]},
     {binaries, false, [<<>>, <<1>>, binary:copy(<<1>>, 64), binary:copy(<<1>>, 65), Big, Sub, end_of_the_list]},
     {bitstrings, false, [<<1:1>>, <<5:63>>, Bits, end_of_the_list]},
     {ids, false, Ids},
     {pid, false, Pid},
     {record, false, Record(7)},
     {fun_no_environment, true, None},
     {fun_one, true, One},
     {fun_many, true, Many},
     {fun_in_fun, true, Nested},
     {fun_255, true, fun(_, _, _, _, _, _, _, _, _, _) -> Ids end},
     {fun_exported, true, Export},
     {fun_shortest, true, fun a:a/3},
     {fun_absent, true, Absent},
     {fun_utf8, true, Utf8},
     {fun_exported_by_this_module, true, fun term_to_binary_local:id/1},
     {in_tuple, true, {None, Export, 1, Ids, Export, None}},
     {in_list, true, [None, Export | Export]},
     {in_map, true, #{1 => Export, 2 => None, Export => 3}},
     {in_large_map, true, maps:from_list([{I, {Export, One}} || I <- lists:seq(1, 100)])},
     {in_record, true, Record(Nested)},
     {before_a_binary, true, [None, Big, Export, Sub, Bits, One, end_of_the_list]},
     {after_a_binary, true, [Big, Nested, Export]}].

names() -> [Name || {Name, _, _} <- terms()].

options() ->
    [[local], [{minor_version, 0}, local], [local, {minor_version, 1}], [{minor_version, 2}, local],
     [local, compressed], [{compressed, 1}, local], [local, {compressed, 0}],
     [{minor_version, 1}, {compressed, 9}, local],
     [local, deterministic], [deterministic, local], [deterministic, {minor_version, 1}, local]].

%% What each option gives for a term that is encoded in one time slice.
small(Side, Name) ->
    {Name, HasFun, T} = lists:keyfind(Name, 1, terms()),
    {[{Opts, encoded(Side, HasFun, T, Opts)} || Opts <- options()],
     [begin
          Size = erlang:external_size(T, Opts),
          %% The version, the tag and the hash are in front of the body.
          {Opts, Size, Size - 6 =:= byte_size(local(term_to_binary(T, lists:delete(local, Opts))))}
      end || Opts <- [[local], [local, {minor_version, 1}]]],
     is_read(Side, HasFun, T)}.

encoded(Side, HasFun, T, Opts) ->
    case Side =:= reference andalso HasFun andalso not lists:member(deterministic, Opts) of
        true ->
            Body = local(term_to_binary(T, lists:delete(local, Opts))),
            {size(Body), Body, same};
        false ->
            try term_to_binary(T, Opts) of
                B ->
                    Body = body(B),
                    Same = iolist_to_binary(term_to_iovec(T, Opts)) =:= B
                        orelse not lists:member(compressed, Opts) andalso
                               body(iolist_to_binary(term_to_iovec(T, Opts))) =:= Body,
                    %% local/1 is right where erl is.
                    Body = local(term_to_binary(T, lists:delete(local, Opts))),
                    {size(Body), Body, case Same of true -> same; false -> iovec_differs end}
            catch error:Reason -> {Reason, try term_to_iovec(T, Opts) catch error:R -> R end}
            end
    end.

%% The body of LOCAL_EXT, after the check of the header and without its hash.
body(<<131, 80, Size:32, Z/binary>>) ->
    B = zlib:uncompress(Z),
    Size = byte_size(B),
    body(<<131, B/binary>>);
body(<<131, 121, _Hash:32, Body/binary>>) -> Body.

%% A term is read back by the node that wrote it, and not after a change of one bit.
is_read(reference, true, _) -> {[ok || _ <- read_options()], ok, [], refused};
is_read(_, _, T) ->
    B = term_to_binary(T, [local]),
    {[read(T, term_to_binary(T, O)) || O <- read_options()],
     read(T, iolist_to_binary(term_to_iovec(T, [local]))), changed_bits_read(B),
     read(T, binary:part(B, 0, byte_size(B) - 1))}.

read_options() -> [O || O <- options(), not lists:member(deterministic, O)].

read(T, B) ->
    %% With a time slice of its own: OTP takes a changed term when the check of its hash yields.
    erlang:yield(),
    Size = byte_size(B),
    try {binary_to_term(B), binary_to_term(B, [safe]), binary_to_term(<<B/binary, 1>>, [used])} of
        {T, T, {T, Size}} -> ok;
        Other -> {other, Other}
    catch error:badarg -> refused
    end.

changed_bits_read(B) ->
    N = bit_size(B),
    Bits = lists:usort([16 + (I * 7919) rem (N - 16) || I <- lists:seq(1, 300)]),
    [Bit || Bit <- Bits, begin
        <<A:Bit/bits, X:1, Z/bits>> = B,
        erlang:yield(),
        try binary_to_term(<<A/bits, (1 - X):1, Z/bits>>) of _ -> true catch error:badarg -> false end
    end].

small_binaries() ->
    [term_to_binary(T, Opts) || {_, _, T} <- terms(), Opts <- read_options()]
        ++ [iolist_to_binary(term_to_iovec(T, [local])) || {_, _, T} <- terms()].

%% The check of their hash takes one, two and several time slices.
large_binaries() -> [term_to_binary(binary:copy(<<1>>, N), [local]) || N <- [400000, 600000, 3000000]].

%% How many of them a node refuses.
refused(Binaries) ->
    length([B || B <- Binaries, begin
        erlang:yield(),
        try binary_to_term(B) of _ -> false catch error:badarg -> true end
    end]).

%% A changed term is refused wherever the time slice ends in the check of its hash: with 1 to 8
%% reductions left at the call, of 128 bytes each, and with a whole slice for the large ones.
%% (OTP takes it when the check does not end in the slice of the call.)
%% The place of the changed byte, the reductions left and the size of what was taken or not read.
changed() ->
    Small = [{Left, T} || Left <- [1, 2, 3, 5, 8],
                T <- [binary:copy(<<7>>, N) || N <- [100, 128, 250, 600, 1000]]
                    ++ [lists:seq(1, 300), {fun lists:map/2, binary:copy(<<7>>, 300), fun id/1}]],
    Large = [{4000, binary:copy(<<7>>, N)} || N <- [400000, 511990, 512000, 512010, 600000, 5000000]]
        ++ [{4000, lists:seq(1, 300000)}],
    [{What, Left, byte_size(B)} || {Left, T} <- Small ++ Large, B <- [term_to_binary(T, [local])],
        {What, Changed, Expected} <-
            [{unchanged, B, {ok, T}}]
            ++ [{At, change(B, At), badarg} || At <- [2, 5, 7 + (byte_size(B) - 7) div 2, byte_size(B) - 1]],
        begin
            erlang:yield(),
            erlang:bump_reductions(4000 - Left),
            Expected =/= try {ok, binary_to_term(Changed)} catch error:badarg -> badarg end
        end].

change(B, At) ->
    <<A:At/binary, X, Z/binary>> = B,
    <<A/binary, (X bxor 1), Z/binary>>.

%% The I/O vector has the bytes of the binary, its hash too, and is read back. The last bytes, fewer
%% than 12, lie in one to four of its elements. (OTP refuses its own bytes where they lie in several.)
iovec() ->
    [{Name, N, [byte_size(X) || X <- V]} || N <- lists:seq(65, 130),
        {Name, T} <- iovec_terms(binary:copy(<<7>>, N), binary:copy(<<8>>, 65 + N rem 12)),
        V <- [term_to_iovec(T, [local])],
        begin
            B = iolist_to_binary(V),
            erlang:yield(),
            length(V) < 2 orelse B =/= term_to_binary(T, [local]) orelse
                T =/= try binary_to_term(B) catch error:badarg -> refused end
        end].

iovec_terms(A, B) ->
    Bits = <<A/binary, 5:3>>,
    [{alone, A}, {behind, {A, a}}, {two, [A, B]}, {tail, [A | B]}, {next_to_each_other, {A, B, A, 1.5}},
     {bits, Bits}, {bits_behind, {Bits, []}}, {map, #{A => B}}, {environment, fun() -> {A, B} end},
     {environment_behind, {fun() -> A end, fun lists:map/2, B}},
     {several_slices, [lists:duplicate(300, {A, B}), A, 1]}].

%% Terms whose size, bytes and hash take several time slices each.
large_term(exported) -> {true, [fun lists:map/2 || _ <- lists:seq(1, 300000)]};
large_term(local) -> {true, [fun() -> {I, a, "bc"} end || I <- lists:seq(1, 150000)]};
large_term(nested) ->
    Deep = lists:foldl(fun(I, F) -> fun() -> {I, F, fun lists:map/2} end end, fun id/1, lists:seq(1, 200)),
    {true, lists:duplicate(500, Deep)};
large_term(environment) ->
    L = lists:seq(1, 600000),
    {true, fun() -> L end};
large_term(binaries) ->
    B = binary:copy(<<"0123456789abcdef">>, 20),
    {true, [{fun lists:map/2, B, fun() -> {I, B} end} || I <- lists:seq(1, 60000)] ++ [end_of_the_list]};
large_term(integers) -> {false, lists:seq(1, 600000)};
large_term(map) -> {false, maps:from_list([{N, [N]} || N <- lists:seq(1, 100000)])}.

large(Side, Name) ->
    {HasFun, T} = large_term(Name),
    {Slices, B, V} =
        case Side =:= reference andalso HasFun of
            true ->
                Local = <<131, 121, 0:32, (local(term_to_binary(T)))/binary>>,
                {several, Local, Local};
            false ->
                {N, {Bin, Vec}} = sliced(fun() -> {term_to_binary(T, [local]), term_to_iovec(T, [local])} end),
                {case N > 6 of true -> several; false -> N end, Bin, iolist_to_binary(Vec)}
        end,
    Body = body(B),
    true = Side =:= reference orelse B =:= V,
    Body = body(V),
    Read = case Side of
        reference -> {ok, ok, ok, refused, refused};
        _ ->
            %% With a term behind it the hash is compared also when its check took several slices.
            <<_:16, Hash:32, _/binary>> = B,
            Pair = fun(H) -> <<131, 104, 2, 121, H:32, Body/binary, 97, 42>> end,
            Back = fun(X, Expected) ->
                try binary_to_term(X) =:= Expected of true -> ok; false -> other
                catch error:badarg -> refused end
            end,
            {Back(B, T), Back(V, T), Back(Pair(Hash), {T, 42}), Back(Pair(Hash bxor 1), {T, 42}),
             Back(change(B, byte_size(B) - 1), T)}
    end,
    {Slices, byte_size(Body), erlang:md5(Body), erlang:external_size(T, [local]) - byte_size(B), Read}.

%% The number of time slices that F takes, and its result.
sliced(F) ->
    Parent = self(),
    Pid = spawn_opt(fun() -> receive start -> Parent ! {result, self(), F()} end end, [link]),
    1 = erlang:trace(Pid, true, [running]),
    Pid ! start,
    receive {result, Pid, Result} -> {slices(Pid, 0), Result} end.

slices(Pid, N) ->
    receive {trace, Pid, in, _} -> slices(Pid, N + 1); {trace, Pid, out, _} -> slices(Pid, N)
    after 200 -> N end.

%% The external format of a term in the form of the option `local`: the pids, ports and references
%% of this node have `NIL_EXT` for the node and 0 for its creation.
local(<<131, 80, _:32, Z/binary>>) -> local(<<131, (zlib:uncompress(Z))/binary>>);
local(<<131, B/binary>>) ->
    {Term, <<>>} = loc(B),
    iolist_to_binary(Term).

loc(<<T, B:1/binary, R/binary>>) when T =:= 97 -> {[T, B], R};
loc(<<98, B:4/binary, R/binary>>) -> {[98, B], R};
loc(<<99, B:31/binary, R/binary>>) -> {[99, B], R};
loc(<<70, B:8/binary, R/binary>>) -> {[70, B], R};
loc(<<T, N:16, B:N/binary, R/binary>>) when T =:= 100; T =:= 118; T =:= 107 -> {[<<T, N:16>>, B], R};
loc(<<T, N, B:N/binary, R/binary>>) when T =:= 115; T =:= 119 -> {[T, N, B], R};
loc(<<110, N, B:(N + 1)/binary, R/binary>>) -> {[110, N, B], R};
loc(<<111, N:32, B:(N + 1)/binary, R/binary>>) -> {[<<111, N:32>>, B], R};
loc(<<109, N:32, B:N/binary, R/binary>>) -> {[<<109, N:32>>, B], R};
loc(<<77, N:32, B:(N + 1)/binary, R/binary>>) -> {[<<77, N:32>>, B], R};
loc(<<106, R/binary>>) -> {106, R};
loc(<<104, N, R/binary>>) -> locs(N, R, [<<104, N>>]);
loc(<<105, N:32, R/binary>>) -> locs(N, R, [<<105, N:32>>]);
loc(<<108, N:32, R/binary>>) -> locs(N + 1, R, [<<108, N:32>>]);
loc(<<116, N:32, R/binary>>) -> locs(2 * N, R, [<<116, N:32>>]);
loc(<<67, N:32, F, R/binary>>) -> locs(2 + 2 * N, R, [<<67, N:32, F>>]);
loc(<<88, R/binary>>) -> id(88, <<>>, 8, R);
loc(<<120, R/binary>>) -> id(120, <<>>, 8, R);
loc(<<90, N:16, R/binary>>) ->
    {Node, <<Creation:4/binary, Id:(4 * N)/binary, Rest/binary>>} = loc(R),
    {case own(Node) of true -> [<<90, N:16, 106, 0:32>>, Id]; false -> [<<90, N:16>>, Node, Creation, Id] end, Rest};
loc(<<113, R/binary>>) -> locs(3, R, [113]);
loc(<<112, _Size:32, Head:21/binary, Free:32, R/binary>>) ->
    {Terms, Rest} = locs(4 + Free, R, []),
    Body = iolist_to_binary([Head, <<Free:32>>, Terms]),
    {[<<112, (byte_size(Body) + 4):32>>, Body], Rest}.

id(Tag, <<>>, Size, R) ->
    {Node, <<Id:Size/binary, Creation:4/binary, Rest/binary>>} = loc(R),
    {case own(Node) of true -> [Tag, 106, Id, <<0:32>>]; false -> [Tag, Node, Id, Creation] end, Rest}.

own(Node) -> iolist_to_binary(Node) =:= iolist_to_binary(element(1, loc(tl_bin(term_to_binary(node(), [{minor_version, 1}])))))
                 orelse iolist_to_binary(Node) =:= tl_bin(term_to_binary(node())).

tl_bin(<<131, B/binary>>) -> B.

locs(0, R, Acc) -> {lists:reverse(Acc), R};
locs(N, R, Acc) ->
    {T, Rest} = loc(R),
    locs(N - 1, Rest, [T | Acc]).

id(X) -> X.
