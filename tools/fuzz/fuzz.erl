%% Random programs on `erl` and on Arinsal (tools/fuzz/README.md).
%%
%% A program is a module made from a family and a seed. `fuzz_worker` runs it in a node of each
%% runtime; what the two say is compared: results, exceptions with their error_info, trace
%% messages and reductions. What differs between two runs of erl is dropped and counted. The rest
%% is shrunk to the smallest program with the same difference and written to a file.
%%
%% Runs in erl, by tools/fuzz/run.sh: `-run fuzz main Key=Value ...`
-module(fuzz).
-export([main/1, program/2]).

%% {Family, share of the time, module}. Without a module: fuzz_corpus.
families() ->
    [{bifs, 3, fuzz_bifs}, {bits, 3, fuzz_bits}, {maps, 2, fuzz_maps}, {ets, 3, fuzz_ets}, {procs, 4, fuzz_procs},
     {code, 2, fuzz_code}, {facts, 2, fuzz_facts}, {jit, 3, none}, {folds, 2, none}, {signals, 2, none}, {ports, 2, none}, {specs, 1, none},
     {shared_table, 1, none}, {equality, 1, none}, {identity, 1, none}, {order, 1, none}, {list_walks, 1, none},
     {queue, 1, none}, {exchange, 1, none}, {nifs, 1, none}].

%% Programs a pair of nodes runs before a new one takes its place.
-define(NODE_LIFE, 300).
%% How often a kind of difference is cut down in a run only to show what is known already.
-define(LOOKS, 10).
%% Milliseconds a stage of a case may take. Most take less than a tenth of a second, but on a machine
%% with ten times as much work as processors a program took 38 seconds, in erl: a limit that load
%% can reach finds hangs that are none.
-define(TIME, 180000).

main(Args) ->
    process_flag(trap_exit, true),
    O = maps:from_list([begin [K, V] = string:split(A, "="), {list_to_atom(K), V} end || A <- Args]),
    Out = maps:get(out, O),
    ok = filelib:ensure_path(Out),
    put(options, O),
    register(fuzz_silence, spawn_link(fun silence/0)),
    put(counts, #{}),
    put(spent, #{}),
    put(seen, known(maps:get(known, O, none))),
    Status = case O of
        #{show := F, from := S} -> {Src, _} = program(list_to_atom(F), list_to_integer(S)), io:put_chars([Src, "\n"]), 0;
        #{file := File} -> file(File);
        #{} -> run(O)
    end,
    [stop(N) || {{node, _}, N} <- get()],
    halt(Status).

%% The differences that are reported already, from a `failures.tsv`.
known(none) -> #{};
known(File) ->
    {ok, B} = file:read_file(File),
    maps:from_list([begin
                        [F, _, _, _, _, Key | _] = string:split(L, "\t", all),
                        {ok, Ts, _} = erl_scan:string(Key ++ "."),
                        {ok, T} = erl_parse:parse_term(Ts),
                        {{list_to_atom(F), T}, known}
                    end || L <- string:lexemes(unicode:characters_to_list(B), "\n")]).

%% The text of a program and how to run it.
program(Family, Seed) ->
    fuzz_gen:seed(Family, Seed),
    Name = name(Family, Seed),
    {Text, Options} = case lists:keyfind(Family, 1, families()) of
        {_, _, none} -> fuzz_corpus:program(Family, Seed, Name);
        {_, _, M} -> M:program(Seed, Name)
    end,
    {unicode:characters_to_list(iolist_to_binary(Text)), Options}.

name(jit, Seed) -> "fuzz_" ++ integer_to_list(Seed);
name(folds, Seed) -> "mtf_" ++ integer_to_list(Seed);
name(Family, Seed) -> "fz_" ++ atom_to_list(Family) ++ "_" ++ integer_to_list(Seed).

%% ---- the run --------------------------------------------------------------------------------

run(O) ->
    Names = [list_to_atom(F) || F <- string:lexemes(maps:get(families, O, ""), ",")],
    Families = [{F, W} || {F, W, _} <- families(), Names =:= [] orelse lists:member(F, Names)],
    length(Names) =< length(Families) orelse error({families, Names}),
    From = list_to_integer(maps:get(from, O, "1")),
    try
        case O of
            #{seconds := S} -> timed(Families, From, now_ms() + 1000 * list_to_integer(S));
            #{count := N} -> [one(F, Seed) || {F, _} <- Families, Seed <- lists:seq(From, From + list_to_integer(N) - 1), go_on()]
        end
    catch
        throw:stopped -> ok
    end,
    summary(From).

%% `first=1` ends the run at the first difference, and `stop=<file>` when there is such a file.
go_on() -> not (maps:is_key(first, get(options)) andalso count(different) > 0) andalso not stopped().

stopped() -> case get(options) of #{stop := File} -> filelib:is_regular(File); #{} -> false end.

%% The family that had the least time for its share comes next.
timed(Families, From, End) ->
    case now_ms() < End andalso go_on() of
        false -> ok;
        true ->
            {_, F} = lists:min([{maps:get(F, get(spent), 0) / W, F} || {F, W} <- Families]),
            T = now_ms(),
            one(F, From + count({F, programs})),
            put(spent, maps:update_with(F, fun(X) -> X + now_ms() - T end, now_ms() - T, get(spent))),
            timed(Families, From, End)
    end.

now_ms() -> erlang:monotonic_time(millisecond).
count(K) -> maps:get(K, get(counts), 0).
add(K) -> put(counts, maps:update_with(K, fun(N) -> N + 1 end, 1, get(counts))).

one(Family, Seed) ->
    add({Family, programs}),
    {Text, Options} = program(Family, Seed),
    P = #{family => Family, seed => Seed, options => maps:merge(#{timeout => ?TIME}, Options), module => list_to_atom(name(Family, Seed))},
    case forms(Text) of
        {ok, Forms} -> forms_(P, Forms, Text);
        {error, E} -> no_program(P, E)
    end.

forms_(P, Forms, Text) ->
    case beam(Forms) of
        {ok, Beam} ->
            [E, A] = both(P, Beam),
            case diffs(Forms, [E], A) of
                [] -> ok;
                none -> add({maps:get(family, P), erl_no_result}), say("~s ~p: erl gave no result: ~0P", [maps:get(family, P), maps:get(seed, P), E, 20]);
                Ds ->
                    try suspect(P, Forms, Text, Beam, E, A, Ds)
                    catch throw:stopped ->
                        add({maps:get(family, P), unchecked}),
                        say("~s ~p: stopped before it was checked: ~0P", [maps:get(family, P), maps:get(seed, P), hd(Ds), 40]),
                        throw(stopped)
                    end
            end;
        {error, E} -> no_program(P, E)
    end.

no_program(#{family := F, seed := S}, E) ->
    %% The compiler of OTP crashes on some programs of `jit`: no fault of the generator.
    add({F, case E of {error, [{_, [{none, compile, {crash, _, _, _}} | _]} | _], _} -> compiler_crash; _ -> no_program end}),
    say("~s ~p: no program: ~0p", [F, S, E]).

say(F, A) -> io:format(standard_error, F ++ "~n", A).

forms(Text) ->
    File = filename:join(maps:get(out, get(options)), "program." ++ os:getpid() ++ ".erl"),
    ok = file:write_file(File, unicode:characters_to_binary(Text)),
    {ok, All} = epp:parse_file(File, []),
    ok = file:delete(File),
    Forms = [F || F <- All, not is_file(F)],
    case [E || {error, E} <- Forms] of
        [] -> {ok, Forms};
        [E | _] -> {error, E}
    end.

is_file({attribute, _, file, _}) -> true;
is_file(_) -> false.

beam(Forms) ->
    %% The compiler prints which function it fails on; many a cut leaves one.
    Out = group_leader(),
    group_leader(whereis(fuzz_silence), self()),
    try compile:forms(Forms, [binary, return_errors, nowarn_opportunistic]) of
        {ok, _, B} -> {ok, B};
        {ok, _, B, _} -> {ok, B};
        E -> {error, E}
    catch
        %% The linter and the compiler do not expect every tree a cut leaves.
        _:E -> {error, E}
    after
        group_leader(Out, self())
    end.

%% An I/O server that prints nothing.
silence() ->
    receive {io_request, From, Ref, _} -> From ! {io_reply, Ref, ok} end,
    silence().

%% ---- a difference ---------------------------------------------------------------------------

%% Is it erl that varies? Runs on new nodes with one, two and four schedulers say. Then the same
%% program on a new node of Arinsal.
suspect(P, Forms, Text, Beam, E, A, [{{reductions, _, _}, _} | _] = Ds) ->
    case charged(P, Forms, Beam, [E], [A], 8) of
        true -> found(P, Forms, Text, [E], A, Ds, always);
        false -> varies(P, [E], A)
    end;
suspect(P, Forms, Text, Beam, E, A, _) ->
    [stop_node(R) || R <- [erl, arinsal]],
    Es = [E | [new(erl, S, P, Beam) || S <- [1, 2, 4]]],
    A1 = new(arinsal, 2, P, Beam),
    case diffs(Forms, Es, A1) of
        [_ | _] ->
            %% Where one place of a result is chance another one may be, and look the same four times.
            Es1 = case one_result(Es) of true -> Es; false -> Es ++ [new(erl, S, P, Beam) || S <- [1, 2, 4, 2, 4]] end,
            case diffs(Forms, Es1, A1) of
                [_ | _] = Ds -> found(P, Forms, Text, Es1, A1, Ds, always);
                _ -> varies(P, Es1, A1)
            end;
        _ ->
            As = [new(arinsal, S, P, Beam) || S <- [1, 2, 4, 2, 4]],
            %% As many runs of erl have had the time to show the same.
            Es2 = Es ++ [new(erl, S, P, Beam) || S <- [1, 2, 4, 2, 4]],
            case diffs(Forms, Es2, A) of
                [_ | _] = Ds -> found(P, Forms, Text, Es2, A, Ds, {1 + length([x || X <- As, [_ | _] <- [diffs(Forms, Es2, X)]]), 7});
                _ -> varies(P, Es2, A)
            end
    end.

%% On a node of its own: one that has run more than the other has other atoms.
new(Runtime, Schedulers, P, Beam) ->
    X = on(Runtime, Schedulers, P, Beam),
    stop_node(Runtime),
    X.

one_result(Es) -> length(lists:usort([[{S, [V || {_, V} <- Rs]} || {S, Rs} <- Stages, is_list(Rs)] || {ok, _, Stages} <- Es])) =< 1.

%% Dropped and counted; `varies.tsv` says where the runs of erl part, to make the generators better.
varies(#{family := Family, seed := Seed}, [E | Es], A) ->
    add({Family, erl_varies}),
    Where = case [X || X <- Es, X =/= E] ++ [A] of
        [{ok, _, S2} | _] when element(1, E) =:= ok ->
            hd([{At, hd(parts([V], V2))} || {Stage, Rs} <- element(3, E), is_list(Rs), {I, V} <- lists:enumerate(Rs), At <- [{Stage, I}],
                                     V2 <- [entry(S2, Stage, I)], V2 =/= V] ++ [none]);
        [X | _] -> X
    end,
    ok = file:write_file(filename:join(maps:get(out, get(options)), "varies.tsv"),
                         unicode:characters_to_binary(io_lib:format("~s\t~p\t~0P~n", [Family, Seed, Where, 80])), [append]).

%% What a large map costs differs between two nodes of either runtime. Only costs that stay apart
%% over many nodes are a difference.
charged(_, Forms, _, Es, As, 0) -> apart(Forms, Es, As);
charged(P, Forms, Beam, Es, As, N) ->
    apart(Forms, Es, As) andalso begin
        [stop_node(R) || R <- [erl, arinsal]],
        [E, A] = both(P, Beam),
        charged(P, Forms, Beam, [E | Es], [A | As], N - 1)
    end.

apart(Forms, Es, As) ->
    [Er, Ar] = [[Stages || {ok, _, Stages} <- Rs] || Rs <- [Es, As]],
    length(Er) =:= length(Es) andalso length(Ar) =:= length(As) andalso begin
        Exact = exact(Forms, Er),
        lists:any(fun({Stage, I}) ->
                          [Xs, Ys] = [[case entry(R, Stage, I) of {N, _} -> N; none -> 0 end || R <- Rs] || Rs <- [Er, Ar]],
                          not lists:member(0, Xs ++ Ys) andalso
                              (lists:min(Ys) > lists:max(Xs) orelse (Exact andalso Stage =:= cold andalso lists:max(Ys) < lists:min(Xs)))
                  end, [{Stage, I} || {Stage, Rs} <- hd(Er), is_list(Rs), I <- lists:seq(1, length(Rs))])
    end.

%% A difference that is known does not hide another one in the same program.
found(_, _, _, _, _, [], _) -> ok;
found(#{family := Family, seed := Seed} = P, Forms, Text, Es, A, [{Sig, D} | Ds], When) ->
    Kind = {looks, Family, Sig},
    case count(Kind) >= ?LOOKS of
        true ->
            add({Family, not_looked}),
            say("~s ~p: not looked at: ~0p", [Family, Seed, Sig]),
            found(P, Forms, Text, Es, A, Ds, When);
        false ->
            {Small, Tried} = case When of
                always ->
                    fuzz_shrink:shrink(Forms, kept(Family), fun(F) -> still(P, F, Sig) end,
                                       list_to_integer(maps:get(shrink, get(options), "120")));
                _ -> {Forms, 0}
            end,
            %% What the file says is what is run again, on new nodes.
            SmallText = [erl_pp:form(F) || F <- Small, not is_eof(F)],
            {Text1, Forms1, D1} = case When =:= always andalso again(P, SmallText, Sig) of
                false -> {[Text], Forms, D};
                Again -> {SmallText, Small, Again}
            end,
            Key = {key(Sig), print(Family, Forms1, D1)},
            %% Cut down in part only, it cannot be told from a known one.
            _ = stopped() andalso [throw(stopped) || {F, {K, _}} := _ <- get(seen), F =:= Family, K =:= key(Sig)],
            case maps:find({Family, Key}, get(seen)) of
                {ok, How} -> add({Family, How}), add(Kind), found(P, Forms, Text, Es, A, Ds, When);
                error ->
                    put(seen, (get(seen))#{{Family, Key} => repeated}),
                    report(P, Text, Text1, Sig, Key, D1, When, Tried)
            end
    end.

%% In which stage a cost is the first to differ is chance.
key({reductions, _, How}) -> {reductions, How};
key(Sig) -> Sig.

again(P, Text, Sig) ->
    [stop_node(R) || R <- [erl, arinsal]],
    try
        {ok, Forms} = forms(unicode:characters_to_list(iolist_to_binary(Text))),
        {ok, Beam} = beam(Forms),
        [E, A] = both(P, Beam),
        case diffs(Forms, [E], A) of none -> false; Ds -> proplists:get_value(Sig, Ds, false) end
    catch
        throw:stopped -> false;
        %% Not every tree has a text that gives the tree again.
        error:{badmatch, {error, _}} -> false
    end.

report(#{family := Family, seed := Seed} = P, Text, Small, Sig, Key, D, When, Tried) ->
    add({Family, different}), add(different),
    say("~s ~p: DIFFERENT after ~p programs of the family: ~0p", [Family, Seed, count({Family, programs}), Sig]),
    Dir = filename:join([maps:get(out, get(options)), "failures", io_lib:format("~s_~p", [Family, Seed])]),
    ok = filelib:ensure_path(Dir),
    #{erl := E1, arinsal := A1, at := At} = D,
    Often = case When of always -> "always"; {N, M} -> io_lib:format("~p of ~p", [N, M]) end,
    Head = io_lib:format("%% Family ~s, seed ~p (tools/fuzz). Differs: ~s.~n%%   erl:     ~0P~n%%   Arinsal: ~0P~n"
                         "%% At ~0p. ~s~n%% Again: tools/fuzz/run.sh file=<this file> options=~s~n",
                         [Family, Seed, kind(Sig), E1, 60, A1, 60, At,
                          case When of always -> "Each time."; _ -> [Often, " runs."] end, Family]),
    File = filename:join(Dir, atom_to_list(maps:get(module, P)) ++ ".erl"),
    ok = file:write_file(File, unicode:characters_to_binary([Head, Small])),
    ok = file:write_file(filename:join(Dir, "original.erl"), unicode:characters_to_binary(Text)),
    ok = file:write_file(filename:join(Dir, "difference.txt"),
                         io_lib:format("~p~n~n~p~n~ncuts tried: ~p, characters ~p -> ~p~n",
                                       [Key, D, Tried, length(Text), iolist_size(unicode:characters_to_binary(Small))])),
    Line = io_lib:format("~s\t~p\t~s\t~s\t~s\t~0p\t~0P | ~0P~n", [Family, Seed, kind(Sig), Often, File, Key, E1, 20, A1, 20]),
    ok = file:write_file(filename:join(maps:get(out, get(options)), "failures.tsv"), unicode:characters_to_binary(Line), [append]),
    say("  ~s (~p cuts tried)", [File, Tried]).

%% What tells a difference from others of its kind: the functions, operators and options in the
%% small program. One that is a call with a seed shows only what came out.
print(Family, Forms, #{erl := E, arinsal := A}) ->
    {_, _, M} = lists:keyfind(Family, 1, families()),
    case M =:= none andalso Family =/= jit andalso Family =/= folds of
        true -> {outline(E, 4), outline(A, 4)};
        false ->
            Kept = kept(Family),
            lists:usort(names([Cs || {function, _, N, _, Cs} <- Forms, N =/= fuzz_cases, not lists:member(N, Kept)], Kept))
    end.

%% Whether a list is written out or built says nothing either.
names({call, _, {remote, _, {atom, _, lists}, {atom, _, seq}}, _}, _) -> [];
names({call, _, {remote, _, {atom, _, M}, {atom, _, F}}, As}, Kept) -> [{M, F, length(As)} | names(As, Kept)];
names({call, _, {atom, _, F}, As}, Kept) ->
    [{F, length(As)} || lists:member(F, Kept) orelse erl_internal:bif(F, length(As))] ++ names(As, Kept);
names({op, _, Op, As}, Kept) -> [Op | names(As, Kept)];
names({op, _, Op, A, B}, Kept) -> [Op | names([A, B], Kept)];
names({bin_element, _, V, Size, Types}, Kept) ->
    [{bin, lists:sort(Types)} || is_list(Types)] ++ names([V, Size], Kept);
%% The values of the generators and the actors say nothing.
names({atom, _, A}, _) -> [A || not lists:member(A, [k0, k1, k2, k3, k4, k5, tag0, tag1, none, ok, true, false, fz1, fz2, fz3])];
names(T, Kept) when is_tuple(T), tuple_size(T) > 1 ->
    Tag = element(1, T),
    [Tag || lists:member(Tag, ['receive', 'try', bc, mc, map, map_field_exact])] ++ names(tuple_to_list(T), Kept);
names([H | T], Kept) -> names(H, Kept) ++ names(T, Kept);
names(_, _) -> [].

%% A term without its numbers.
outline(_, 0) -> '_';
outline(X, _) when is_number(X) -> number;
outline(X, _) when is_bitstring(X) -> bits;
outline(X, N) when is_list(X), length(X) >= 0 -> lists:usort([outline(Y, N - 1) || Y <- X]);
outline(X, N) when is_tuple(X) -> list_to_tuple([outline(Y, N - 1) || Y <- tuple_to_list(X)]);
outline(X, _) -> X.

is_eof({eof, _}) -> true;
is_eof(_) -> false.

kind(Sig) -> atom_to_list(element(1, Sig)).

%% The support functions of a family stay as they are.
kept(Family) ->
    Text = case Family of
        procs -> fuzz_procs:support();
        code -> fuzz_procs:support() ++ fuzz_code:support();
        _ -> ""
    end,
    {ok, Forms} = forms(unicode:characters_to_list(iolist_to_binary([fuzz_gen:support(), Text]))),
    %% `erl_only/0` tells sig_fuzz which runtime it is on (fuzz_corpus).
    [erl_only | [N || {function, _, N, _, _} <- Forms]].

still(P, Forms, Sig) ->
    case not stopped() andalso beam(Forms) of
        false -> false;
        {ok, Beam} ->
            Short = P#{options => maps:update_with(timeout, fun(T) -> min(T, 3000) end, 1500, maps:get(options, P))},
            %% When a benchmark begins, what is cut so far has to do.
            try
                [E, A] = both(Short, Beam),
                case diffs(Forms, [E], A) of none -> false; Ds -> lists:keymember(Sig, 1, Ds) end
            catch throw:stopped -> false
            end;
        {error, _} -> false
    end.

%% A program from a file. What differs between runs of erl on new nodes is no difference here either.
file(File) ->
    {ok, B} = file:read_file(File),
    Family = list_to_atom(maps:get(options, get(options), "bifs")),
    {ok, Forms} = forms(unicode:characters_to_list(B)),
    [Mod] = [M || {attribute, _, module, M} <- Forms],
    {_, Options} = program(Family, 1),
    {ok, Beam} = beam(Forms),
    P = #{module => Mod, options => maps:merge(#{timeout => ?TIME}, Options)},
    [E, A] = both(P, Beam),
    Es = [E | [begin stop_node(erl), on(erl, S, P, Beam) end || S <- [1, 4]]],
    case diffs(Forms, Es, A) of
        [] -> io:format("same~n"), 0;
        none -> io:format("erl_no_result~n"), 2;
        Ds -> [io:format("~p~n~p~n", [Sig, D]) || {Sig, D} <- Ds], 1
    end.

summary(From) ->
    C = get(counts),
    Fs = lists:usort([F || {F, _} := _ <- C]),
    [io:format("~-13s seeds from ~p: ~s~n",
               [F, From, lists:join(", ", [io_lib:format("~s ~p", [K, N]) || {F1, K} := N <- maps:iterator(C, ordered), F1 =:= F])]) || F <- Fs],
    io:format("programs=~p different=~p repeated=~p known=~p not_looked=~p erl_varies=~p erl_no_result=~p unchecked=~p no_program=~p~n",
              [sum(K) || K <- [programs, different, repeated, known, not_looked, erl_varies, erl_no_result, unchecked, no_program]]),
    case {sum(different), sum(no_program)} of {0, 0} -> 0; _ -> 1 end.

sum(K) -> lists:sum([N || {_, K1} := N <- get(counts), K1 =:= K]).

%% ---- what differs ---------------------------------------------------------------------------

%% The kinds of difference in a program, each with its first place, `[{Kind, what and where}]`.
%% `Es` are runs of erl: where they are not one, nothing is said. `none` when one had no result.
diffs(Forms, Es, A) ->
    Runs = [Stages || {ok, _, Stages} <- Es],
    case A of
        _ when length(Runs) < length(Es) ->
            %% A node that ends is a difference also where erl reaches a limit.
            case element(1, {A}) of
                {died, _, _} -> case [x || {died, _, _} <- Es] of [] -> whole(A); _ -> none end;
                _ -> none
            end;
        {ok, _, Stages} -> outcomes(Forms, Runs, Stages);
        _ -> whole(A)
    end.

whole(A) -> [{fatal(A), #{erl => "a result", arinsal => A, at => whole}}].

fatal({died, Status, Text}) -> {crash, Status, first_line(Text)};
fatal(hang) -> {hang};
fatal({none, 3, Text}) -> {no_end, case binary:match(Text, <<"timed out">>) of nomatch -> memory; _ -> time end};
fatal({none, Why, _}) -> {no_result, Why};
fatal({worker_crash, C, _, _}) -> {worker, C}.

%% Without the numbers, which change from run to run.
first_line(Text) ->
    Lines = [L || L <- string:lexemes(Text, "\n"), re:run(L, "panicked|abort|assert|SIG|Segm|fatal|allocate", [caseless]) =/= nomatch],
    re:replace(case Lines of [L | _] -> L; [] -> "" end, "0x[0-9a-f]+|[0-9]+", "N", [global, {return, list}]).

outcomes(Forms, Runs, Stages) ->
    %% A run that a limit of the generator ended on erl compares nothing.
    All = [{{Stage, I}, entry(Stages, Stage, I), Es} || {Stage, Rs} <- hd(Runs), is_list(Rs), I <- lists:seq(1, length(Rs)),
                                                Es <- [[entry(R, Stage, I) || R <- Runs]], not lists:member(none, Es)],
    Values = [{At, E1, V1, {E, V}} || {At, X, [{_, E} | _] = Es} <- All, V <- [case X of none -> {no_end, proplists:get_value(element(1, At), Stages)}; {_, Y} -> Y end],
                                      {E1, V1} <- parts([Y || {_, Y} <- Es], V)],
    Reds = [{At, R, E} || {At, {R, _}, [{E, _} | Es]} <- All, [] =:= [x || {E1, _} <- Es, E1 =/= E], R =/= E],
    %% Arinsal may charge less than erl where docs/runtime says so, and never more.
    Charged = [{At, R, E} || {At, R, E} <- Reds, counted(Forms), R > E orelse (Values =:= [] andalso element(1, At) =:= cold andalso exact(Forms, Runs))],
    case {Values, Charged} of
        {[_ | _], _} ->
            Kinds = [{{kind_of(At), class(E1), class(V1)}, {At, #{erl => E1, arinsal => V1, at => At, whole => Whole}}} || {At, E1, V1, Whole} <- Values],
            Groups = maps:groups_from_list(fun({K, _}) -> K end, fun({_, X}) -> X end, Kinds),
            [{{Kind, stage([At || {At, _} <- Of]), C1, C2}, D} || {{Kind, C1, C2} = K, D} <- first_of_each(Kinds), Of <- [map_get(K, Groups)]];
        {[], [{At, R, E} | _]} ->
            [{{reductions, stage([A || {A, _, _} <- Charged]), if R > E -> more; true -> less end}, #{erl => E, arinsal => R, at => At}}];
        _ -> []
    end.

first_of_each(Kinds) ->
    {First, _} = lists:foldl(fun({K, {_, D}}, {Acc, Seen}) ->
                                     case Seen of #{K := _} -> {Acc, Seen}; #{} -> {[{K, D} | Acc], Seen#{K => true}} end
                             end, {[], #{}}, Kinds),
    lists:reverse(First).

stage(Ats) -> case lists:keymember(cold, 1, Ats) of true -> cold; false -> hot end.

%% The cost of processes that race each other is no property of the program, and that of
%% ets_random_specs differs between any two nodes of erl.
counted(Forms) ->
    not lists:any(fun(M) -> mentions(M, Forms) end, [sig_fuzz, port_fuzz, exchange_random, ets_lock_free_reads, ets_random_specs]).

%% Whether the program does nothing that costs fewer reductions than in erl: messages and signals
%% (direct-signals.md), a call of a missing function, which asks the code server, and the walks of
%% binary-search.md, byte-list-building.md and utf8-to-list.md, which many modules of OTP call (so
%% does what explains a failed construction, the only result with `general`), the building of large
%% maps (map-building.md). Asked for the cold stage only: a compiled region may charge less
%% (tier2-jit.md).
exact(Forms, Runs) -> not cheaper(Forms) andalso not mentions(undef, Runs) andalso not mentions(general, Runs).

cheaper({'receive', _, _}) -> true;
cheaper({'receive', _, _, _, _}) -> true;
cheaper({op, _, '!', _, _}) -> true;
cheaper({mc, _, _, _}) -> true;
cheaper({call, _, {remote, _, {atom, _, M}, {atom, _, F}}, As}) ->
    cheaper(M, F) orelse cheaper(As);
cheaper({call, _, {atom, _, F}, As}) -> cheaper(erlang, F) orelse cheaper(As);
cheaper(T) when is_tuple(T) -> cheaper(tuple_to_list(T));
cheaper([H | T]) -> cheaper(H) orelse cheaper(T);
cheaper(_) -> false.

cheaper(erlang, F) ->
    lists:member(F, [send, send_after, start_timer, cancel_timer, read_timer, exit, link, unlink, monitor, demonitor, alias, unalias, spawn,
                     spawn_link, spawn_monitor, spawn_opt, register, process_info, group_leader, garbage_collect, trace, trace_pattern, system_flag,
                     process_flag, load_module, list_to_binary, iolist_to_binary, list_to_bitstring, iolist_to_iovec, md5, crc32, adler32,
                     binary_to_list, iolist_size, decode_packet, apply, make_fun]);
cheaper(maps, F) ->
    lists:member(F, [from_list, from_keys, with, map, filter, filtermap]);
cheaper(M, _) -> not lists:member(M, [lists, ets, math]).

mentions(X, X) -> true;
mentions(X, T) when is_tuple(T) -> mentions(X, tuple_to_list(T));
mentions(X, [H | T]) -> mentions(X, H) orelse mentions(X, T);
mentions(_, _) -> false.

entry(Run, Stage, I) ->
    case lists:keyfind(Stage, 1, Run) of
        {_, Rs} when is_list(Rs), length(Rs) >= I -> lists:nth(I, Rs);
        _ -> none
    end.

kind_of({traced, _}) -> trace;
kind_of(_) -> value.

%% The places where Arinsal says something that no run of erl says, `[{Erl, Arinsal}]`. Where the
%% runs of erl are not one, the rest of the result still counts.
parts([E | Es] = Runs, V) ->
    case lists:all(fun(X) -> X =:= E end, Es) of
        true when V =:= E -> [];
        One ->
            case columns([V | Runs]) of
                none when One -> [rest(E, V)];
                none ->
                    case lists:usort([shape(X) || X <- Runs]) of
                        [Shape] -> [{E, V} || shape(V) =/= Shape];
                        _ -> []
                    end;
                Columns -> lists:append([parts(Xs, X) || [X | Xs] <- Columns])
            end
    end.

%% What stands at each place of terms that have the same places. A tuple of `fuzz_worker:canonical/1`
%% is `{'__tuple', Elements}`.
columns([{'__tuple', _} | _] = Ts) -> case [L || {'__tuple', L} <- Ts] of Ls when length(Ls) =:= length(Ts) -> columns(Ls); _ -> none end;
columns([T | _] = Ts) when is_tuple(T), element(1, T) =/= '__float' ->
    case lists:all(fun(X) -> is_tuple(X) andalso tuple_size(X) =:= tuple_size(T) andalso element(1, X) =:= element(1, T) end, Ts) of
        true -> columns([tuple_to_list(X) || X <- Ts]);
        false -> none
    end;
columns([L | _] = Ls) when length(L) >= 0 ->
    case lists:all(fun(X) when length(X) =:= length(L) -> true; (_) -> false end, Ls) of
        true -> transpose(Ls);
        false -> none
    end;
columns(_) -> none.

transpose([[] | _]) -> [];
transpose(Ls) -> [[hd(L) || L <- Ls] | transpose([tl(L) || L <- Ls])].

%% Without what two lists begin with alike.
rest([A | As], [A | Bs]) -> rest(As, Bs);
rest(A, B) -> {A, B}.

shape({'__tuple', L}) -> {tuple, length(L), case L of [A | _] when is_atom(A) -> A; _ -> any end};
shape(X) when is_list(X) -> list;
shape(X) -> class(X).

class(X) when is_atom(X) -> X;
class(X) when is_integer(X) -> integer;
class(X) when is_bitstring(X) -> bits;
class([]) -> [];
class(X) when is_list(X) -> list;
class({'__tuple', [A | _]}) when is_atom(A) -> A;
class({'__tuple', _}) -> tuple;
class(X) when is_tuple(X), tuple_size(X) > 0, is_atom(element(1, X)) -> element(1, X);
class(_) -> tuple.

%% ---- nodes ----------------------------------------------------------------------------------

%% No core files, 1 GB for a file, 6 GB of addresses (of which a node reserves 2.6 when it starts):
%% a program that grows ends its node and not the run. macOS has no limit of the last kind.
-define(LIMITS, "ulimit -c 0; ulimit -f 2097152; ulimit -v 6000000 2>/dev/null; ").

%% What erl and Arinsal say, both at the same time.
both(P, Beam) ->
    S = maps:get(schedulers, maps:get(options, P), 2),
    Ns = [node_(R, S) || R <- [erl, arinsal]],
    [send(N, P, Beam) || N <- Ns],
    [answer(N, P) || N <- Ns].

on(Runtime, Schedulers, #{options := O} = P, Beam) ->
    start(Runtime, maps:get(schedulers, O, Schedulers)),
    N = get({node, Runtime}),
    send(N, P, Beam),
    answer(N, P).

node_(Runtime, Schedulers) ->
    case get({node, Runtime}) of
        undefined -> start(Runtime, Schedulers);
        #{runs := R, schedulers := S} when R >= ?NODE_LIFE; S =/= Schedulers -> stop_node(Runtime), start(Runtime, Schedulers);
        #{} -> ok
    end,
    get({node, Runtime}).

stop_node(Runtime) ->
    case erase({node, Runtime}) of undefined -> ok; N -> stop(N) end.

start(Runtime, Schedulers) ->
    O = get(options),
    Out = filename:absname(maps:get(out, O)),
    Errors = filename:join(Out, atom_to_list(Runtime) ++ "." ++ os:getpid() ++ ".stderr"),
    Program = case Runtime of erl -> "erl"; arinsal -> maps:get(arinsal, O) end,
    Paths = string:lexemes(maps:get(paths, O), ":"),
    %% All online, also where a quota gives the node fewer processors.
    Online = lists:concat([Schedulers, ":", Schedulers]),
    Port = open_port({spawn_executable, "/bin/sh"},
                     [{args, ["-c", ?LIMITS "exec \"$0\" \"$@\" 2>\"$FUZZ_STDERR\"", Program, "+S", Online, "-noshell",
                              "-hidden", "-pa" | Paths] ++ ["-s", "fuzz_worker", "main"]},
                      {env, [{"FUZZ_STDERR", Errors}, {"ERL_CRASH_DUMP", filename:join(Out, "crash_" ++ atom_to_list(Runtime) ++ ".dump")},
                             {"ERL_CRASH_DUMP_SECONDS", "0"}]},
                      {packet, 4}, binary, exit_status]),
    {os_pid, Os} = erlang:port_info(Port, os_pid),
    put({node, Runtime}, #{port => Port, os => Os, stderr => Errors, runtime => Runtime, schedulers => Schedulers, runs => 0}),
    port_command(Port, <<0>>),
    receive
        {Port, {data, <<0, "pong">>}} -> ok;
        {Port, {exit_status, S}} -> {ok, Text} = file:read_file(Errors), error({no_node, Runtime, S, Text})
    after 60000 -> error({no_node, Runtime})
    end.

stop(#{port := Port, os := Os, stderr := Errors}) ->
    _ = try port_close(Port) catch error:badarg -> closed end,
    %% The worker ends when its input does; one that hangs is killed.
    gone(Os, 200) orelse os:cmd("kill -9 " ++ integer_to_list(Os)),
    receive {'EXIT', Port, _} -> ok after 0 -> ok end,
    _ = file:delete(Errors),
    ok.

gone(_, 0) -> false;
gone(Os, N) ->
    case os:cmd("kill -0 " ++ integer_to_list(Os) ++ " 2>/dev/null && echo there") of
        "" -> true;
        _ -> timer:sleep(10), gone(Os, N - 1)
    end.

send(#{port := Port, runtime := Runtime} = N, #{module := Mod, options := Options}, Beam) ->
    put({node, Runtime}, N#{runs => maps:get(runs, N) + 1}),
    %% A node that is gone is seen by `answer/2`.
    try port_command(Port, <<4, (term_to_binary(Options#{module => Mod, beam => Beam}))/binary>>) catch error:badarg -> gone end.

answer(#{port := Port, runtime := Runtime, stderr := Errors} = N, #{options := Options} = P) ->
    %% Each stage of each case may take the time limit; the worker ends the module at the first.
    Limit = maps:get(limit, P, now_ms() + 60000 + 3 * maps:get(timeout, Options)),
    receive
        {Port, {data, Data}} ->
            case binary_to_term(Data) of
                %% What ran out of time or memory may have left processes behind.
                {none, _, _} = R -> stop_node(Runtime), R;
                R -> R
            end;
        {Port, {exit_status, Status}} ->
            Text = case file:read_file(Errors) of {ok, B} -> binary_to_list(binary:part(B, 0, min(20000, byte_size(B)))); _ -> "" end,
            stop_node(Runtime),
            {died, Status, Text};
        {'EXIT', Port, Why} -> stop_node(Runtime), {died, Why, ""}
    after 500 ->
        case {stopped(), now_ms() > Limit} of
            {false, false} -> answer(N, P#{limit => Limit});
            {Stopped, _} ->
                [kill(R) || R <- case Stopped of true -> [erl, arinsal]; false -> [Runtime] end],
                case Stopped of true -> throw(stopped); false -> hang end
        end
    end.

kill(Runtime) ->
    case get({node, Runtime}) of
        undefined -> ok;
        #{os := Os} -> os:cmd("kill -9 " ++ integer_to_list(Os)), stop_node(Runtime)
    end.
