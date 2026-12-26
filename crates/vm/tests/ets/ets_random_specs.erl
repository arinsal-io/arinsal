%% Random match specifications: every instruction of the match interpreter that a program for a
%% table can contain except the match of a reference (ets_match_refs), and some of those of a
%% trace pattern (erlang:match_spec_test/3).
-module(ets_random_specs).
-export([run/2]).

%% The results of the cases From..To. A case has its own process and collects its heap with the
%% result on it, so a term that was built wrong or outside of its memory does not stay unseen.
run(From, To) ->
    T = [{Type, table(Type, Opts)} || {Type, Opts} <- [{set, []}, {set, [compressed]},
         {ordered_set, []}, {bag, []}, {duplicate_bag, [compressed]}]],
    [{Seed, one(Seed, T)} || Seed <- lists:seq(From, To)].

one(Seed, Tables) ->
    {Pid, Ref} = spawn_monitor(fun() -> exit(guarded(Seed, Tables)) end),
    receive {'DOWN', Ref, process, Pid, Result} -> Result end.

guarded(Seed, Tables) ->
    _ = rand:seed(exsss, Seed),
    {_, T} = pick(Tables),
    Spec = [clause() || _ <- lists:seq(1, 1 + r(3))],
    Op = r(8),
    Result = try op(Op, T, Spec) catch C:R -> {C, R} end,
    _ = erlang:garbage_collect(),
    {Op, by_key(Result)}.

%% The order of the keys of a large map depends on the indexes of the atoms in them, and those
%% differ between two starts of the same erl. It decides which errors of a specification are
%% found first, so only their number is kept (db_match_spec_errors has the texts). The only pid
%% is that of {self}.
by_key({error, Errors}) when is_list(Errors) -> {error, length(Errors)};
by_key(M) when is_map(M) ->
    {map_size(M), lists:sort([{by_key(K), by_key(V)} || {K, V} <- maps:to_list(M)])};
by_key(T) when is_tuple(T) -> list_to_tuple(by_key(tuple_to_list(T)));
by_key([H | T]) -> [by_key(H) | by_key(T)];
by_key(P) when is_pid(P) -> {self, P =:= self()};
by_key(X) -> X.

op(0, T, S) -> ets:select_count(T, S);
op(1, T, S) -> page(ets:select(T, S, 1 + r(7)), []);
op(2, T, S) -> [ets:test_ms(Row, S) || Row <- lists:sublist(ets:tab2list(T), 5)];
op(3, T, S) ->
    Match = ets:match_spec_compile(S),
    ets:match_spec_run(ets:tab2list(T), Match);
op(4, _, S) ->
    %% The head of a trace pattern is the list of the arguments.
    Trace = [{case H of _ when is_tuple(H) -> tuple_to_list(H); _ -> H end, G, trace_body(B)}
             || {H, G, B} <- S],
    [erlang:match_spec_test(tuple_to_list(Row), Trace, trace) || Row <- lists:sublist(rows(), 6)];
op(_, T, S) -> ets:select(T, S).

page('$end_of_table', Acc) -> Acc;
page({Rows, Next}, Acc) -> page(ets:select(Next), [Rows | Acc]).

trace_body(B) ->
    B ++ [{message, pick(['$_', '$$', true, false, {{self, a}}, {is_seq_trace},
                               {{{is_seq_trace}, {get_seq_token}}}])} || r(2) =:= 0]
      ++ [{return_trace} || r(4) =:= 0] ++ [{exception_trace} || r(6) =:= 0]
      ++ [{silent, true} || r(6) =:= 0] ++ [{is_seq_trace} || r(6) =:= 0]
      ++ [{get_seq_token} || r(6) =:= 0] ++ [{set_seq_token, label, 4} || r(6) =:= 0].

table(Type, Opts) ->
    T = ets:new(ets_random_specs, [Type, public | Opts]),
    true = ets:insert(T, rows()),
    T.

%% Rows of three elements, most with a part that some heads take apart.
rows() ->
    [{I rem 40, field(I rem 13), field(I * 7 rem 13)} || I <- lists:seq(1, 60)].

field(0) -> 0;
field(1) -> 1.5;
field(2) -> 1 bsl 80;
field(3) -> <<"binary">>;
field(4) -> {a, {b, 3}, [c]};
field(5) -> [1, 2 | tail];
field(6) -> #{k => 1, {t, 2} => [x]};
field(7) -> maps:from_list([{N, N * 2} || N <- lists:seq(1, 40)]);
field(8) -> -1 bsl 90;
field(9) -> {};
field(10) -> [];
field(11) -> atom;
field(12) -> {p, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10}.

clause() ->
    Head = head(),
    put(bound, [V || V <- ['$1', '$2', '$3', '$4', '$5'], string:find(io_lib:write(Head), atom_to_list(V)) =/= nomatch]),
    {Head, [guard(3) || _ <- lists:seq(1, r(3))],
     [body(4) || _ <- lists:seq(1, pick([1, 1, 1, 2]))]}.

head() ->
    pick([{'$1', '$2', '$3'}, {'$1', '$2', '_'}, {'$1', '_', '$3'}, {'$1', '$2', '$2'}, '_', '$1',
          {'$1', pattern(), '$2'}, {'$2', '$1', pattern()}, {r(40), '$1', '$2'},
          {'$1', pattern(), pattern()}, {'$1', '$2'}]).

pattern() ->
    pick(['$3', '_', {'$3', '_', ['$4']}, {'$3', {'$4', 3}, '_'}, ['$3', '$4' | '$5'], ['$3' | '_'],
          #{k => '$3'}, #{k => '$3', {t, 2} => ['$4']}, #{3 => '$3', 40 => '$4'}, field(r(13))]).

%% A variable of the head; one in a hundred is not bound there, which is an error.
variable() ->
    case r(100) of
        0 -> '$6';
        _ -> pick(get(bound) ++ get(bound) ++ ['$_', '$$'])
    end.

value() ->
    pick([variable(), variable(), variable(), r(40), r(1 bsl 70), 2.5, atom, <<"bits">>, [], {{}},
          {const, {a, ['$1'], #{x => {}}}}, {self}, {const, field(r(13))}]).

guard(0) -> pick([true, false, value()]);
guard(D) ->
    case r(9) of
        0 -> {pick(['and', 'or', 'xor']), guard(D - 1), guard(D - 1)};
        1 -> {pick(['andalso', 'orelse']), guard(D - 1), guard(D - 1)};
        2 -> list_to_tuple([pick(['and', 'or', 'andalso', 'orelse'])
                            | [guard(D - 1) || _ <- lists:seq(1, 2 + r(3))]]);
        3 -> {'not', guard(D - 1)};
        4 -> {pick([is_atom, is_integer, is_float, is_list, is_map, is_tuple, is_binary, is_number,
                    is_reference, is_pid]), expression(D - 1)};
        _ -> {pick(['<', '>', '=<', '>=', '==', '=:=', '/=', '=/=']), expression(D - 1),
              expression(D - 1)}
    end.

expression(D) when D =< 0 -> value();
expression(D) ->
    case r(9) of
        0 -> {pick(['+', '-', '*', 'div', 'rem', 'band', 'bor', 'bxor']), expression(D - 1),
              expression(D - 1)};
        1 -> {pick([abs, round, trunc, float, size, hd, tl, length, map_size, tuple_size,
                    byte_size, bit_size, 'bnot', '-', '+']), expression(D - 1)};
        2 -> {element, 1 + r(4), expression(D - 1)};
        3 -> {map_get, pick([k, 3, '$1']), expression(D - 1)};
        4 -> {is_map_key, pick([k, 3, '$1']), expression(D - 1)};
        5 -> {binary_part, expression(D - 1), r(3), r(4)};
        _ -> value()
    end.

%% What a program builds: tuples and lists of any size, proper or not, maps on both sides of the
%% limit of small maps, and parts that are constants. Equal keys occur in large maps only: erl
%% 29.1.1 leaves a hole in the heap fragment of a small map with equal keys and stops when the
%% process collects.
body(D) when D =< 0 -> value();
body(D) ->
    case r(12) of
        0 -> {list_to_tuple([body(D - 1) || _ <- lists:seq(1, r(5))])};
        1 -> {list_to_tuple([body(0) || _ <- lists:seq(1, r(24))])};
        2 -> [body(D - 1) || _ <- lists:seq(1, r(5))];
        3 -> [body(D - 1), body(D - 1) | body(D - 1)];
        4 -> [body(0) || _ <- lists:seq(1, r(24))];
        5 -> maps:from_list([{{{K, body(0)}}, body(D - 1)} || K <- lists:seq(1, 1 + r(5))]);
        6 -> maps:from_list([{{{K, '$1'}}, body(0)} || K <- lists:seq(1, pick([3, 31, 32, 33, 50]))]);
        7 -> maps:from_list([{{element, 1, {{K rem 7, K}}}, K} || K <- lists:seq(1, pick([5, 40]))]);
        8 -> {{element, 1 + r(3), '$_'}, body(D - 1)};
        9 -> {{{body(D - 1)}}};
        10 -> guard(2);
        _ -> expression(D)
    end.

r(0) -> 0;
r(N) -> rand:uniform(N) - 1.
pick(L) -> lists:nth(rand:uniform(length(L)), L).
