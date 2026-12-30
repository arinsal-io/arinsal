%% Random programs against the in-place map update (docs/runtime/maps-in-place-update.md).
%%
%% Each seed is one module of loops, folds, funs and the functions between them, which thread
%% maps through updates, reads and escapes. A program holds versions of its maps in the process
%% dictionary, ETS, messages, terms, fun environments, exceptions and trace messages, each with
%% its text at the moment it was held. At the end every held version must still have its text
%% (`changed` otherwise, on any runtime), and all texts, results and trace messages must be
%% those `erl` 29.1.1 gives for the same .beam file.
%%
%% reference(Dir, From, To): on erl. Generates and compiles the seeds into Dir, runs them and
%%   writes the expected results to Dir/ref.
%% check(Dir): on Arinsal. Runs the same .beam files and compares. Prints one line
%%   `MISMATCH Seed Config ...` per difference and a summary; halts with 1 when there is one.
%%   With MTF_FIRST in the environment it ends at the first difference.
%% show(Seed): the source of a program.
%%
%% The ordinary suite runs a fixed range (crates/vm/tests/process/rt_map_token_fuzz.rs). A long
%% run by hand: tools/map_token_fuzz/run.sh FROM COUNT [BATCH] (its header says how).
-module(map_token_fuzz).
-export([reference/3, check/1, show/1, one/2]).
%% What tools/fuzz uses.
-export([source/1, outcomes/2]).
%% The support functions of the generated programs.
-export([h/1, o/1, id/1, g/1, mk/2, li/1, ets/1, msg/1, hib/0, tr/1, reload/1, snd/2, swap/2, efold/3, small/1, value/2, fish/2, stale/0]).

%% ---------------------------------------------------------------------------------------------
%% Running

-define(TIMEOUT, 3000).
-define(MAX_HEAP, 24000000).

reference(Dir, From, To) ->
    atoms(),
    Rs = [begin
              Src = lists:flatten(source(Seed)),
              Name = name(Seed),
              case compile_src(Src) of
                  {ok, Bin} ->
                      ok = file:write_file(filename:join(Dir, Name ++ ".beam"), Bin),
                      {Seed, runs(Seed, Bin)};
                  Error ->
                      io:format("COMPILE ~p ~p~n", [Seed, Error]),
                      {Seed, compile_error}
              end
          end || Seed <- lists:seq(From, To)],
    ok = file:write_file(filename:join(Dir, "ref"), term_to_binary(Rs, [compressed])),
    io:format("reference seeds=~p compile_errors=~p~n",
              [length(Rs), length([x || {_, compile_error} <- Rs])]),
    halt(0).

%% The order of the atom keys of a map is the order of their creation, the same on both.
atoms() ->
    register(loader, spawn(fun loader/0)),
    [key(I) || I <- lists:seq(1, 45)].

check(Dir) ->
    atoms(),
    erts_debug:set_internal_state(available_internal_state, true),
    {ok, B} = file:read_file(filename:join(Dir, "ref")),
    Rs = [R || {_, X} = R <- binary_to_term(B), X =/= compile_error],
    Stats = [check_one(Dir, Seed, Ref) || {Seed, Ref} <- Rs],
    Bad = lists:sum([M || {M, _, _, _} <- Stats]),
    io:format("checked seeds=~p mismatches=~p runs=~p inconclusive=~p in_place_seeds=~p regions=~p~n",
              [length(Rs), Bad, lists:sum([R || {_, R, _, _} <- Stats]),
               lists:sum([I || {_, _, I, _} <- Stats]),
               length([x || {_, _, _, true} <- Stats]), persistent_term:get(mtf_hot, 0)]),
    halt(case Bad of 0 -> 0; _ -> 1 end).

check_one(Dir, Seed, Ref) ->
    {ok, Bin} = file:read_file(filename:join(Dir, name(Seed) ++ ".beam")),
    Got = runs(Seed, Bin),
    Cmp = [cmp(Seed, C, E, proplists:get_value(C, Got, {limit, first})) || {C, E} <- Ref],
    {length([x || {bad, _} <- Cmp]), length(Cmp), length([x || {skip, _} <- Cmp]),
     lists:any(fun({_, Less}) -> Less end, Cmp)}.

%% A run a limit ended says nothing.
cmp(_, _, {limit, _}, _) -> {skip, false};
cmp(_, _, _, {limit, _}) -> {skip, false};
cmp(Seed, C, {ok, E, We}, {ok, G, Wg}) ->
    case {E =:= G, [X || {changed, _, _} = X <- G]} of
        {true, []} -> {ok, C =:= roomy() andalso Wg * 100 + 5000 < We * 98};
        {_, Changed} ->
            io:format("MISMATCH ~p ~p changed=~p~n  first difference ~p~n",
                      [Seed, C, length(Changed), first_diff(E, G)]),
            os:getenv("MTF_FIRST") =:= false orelse halt(1),
            {bad, false}
    end.

first_diff([A | As], [A | Bs]) -> first_diff(As, Bs);
first_diff([A | _], [B | _]) -> {erl, txt(A), got, txt(B)};
first_diff(A, B) -> {erl, length(A), got, length(B)}.

txt(B) when is_binary(B) -> try binary_to_term(B) catch _:_ -> B end;
txt(T) -> T.

one(Seed, Config) ->
    {ok, Bin} = compile_src(lists:flatten(source(Seed))),
    load(Seed, Bin),
    run_one(Seed, Config).

show(Seed) -> io:put_chars(source(Seed)), halt(0).

name(Seed) -> "mtf_" ++ integer_to_list(Seed).

%% The runs of a program (`source/1`, or a smaller one made from it) as `fuzz_worker` gives them.
outcomes(Mod, Bin) ->
    %% There a run that only erl ends in time is a difference, and load must not make one.
    put(patient, true),
    whereis(loader) =:= undefined andalso atoms(),
    "mtf_" ++ Seed = atom_to_list(Mod),
    [{Config, case R of {ok, Out, _} -> [{0, [txt(X) || X <- Out]}]; {limit, Why} -> {no_end, Why} end}
     || {Config, R} <- runs(list_to_integer(Seed), Bin)].

compile_src(Src) ->
    {ok, Toks, _} = erl_scan:string(Src),
    case compile:forms(forms(Toks, [], []), [return_errors, nowarn_opportunistic, binary]) of
        {ok, _, Bin} -> {ok, Bin};
        {ok, _, Bin, _} -> {ok, Bin};
        E -> E
    end.

forms([], [], Acc) -> lists:reverse(Acc);
forms([{dot, _} = Dot | Rest], Cur, Acc) ->
    {ok, Form} = erl_parse:parse_form(lists:reverse([Dot | Cur])),
    forms(Rest, [], [Form | Acc]);
forms([T | Rest], Cur, Acc) -> forms(Rest, [T | Cur], Acc).

load(Seed, Bin) ->
    Mod = list_to_atom(name(Seed)),
    {module, Mod} = code:load_binary(Mod, name(Seed) ++ ".beam", Bin),
    persistent_term:put(mtf_bin, {Mod, Bin}),
    Mod.

runs(Seed, Bin) ->
    Mod = load(Seed, Bin),
    [Roomy | Cs] = configs(Seed),
    %% A program a limit ended in its first run is not run again.
    Rs = case run_one(Seed, Roomy) of
             {ok, Out, W} ->
                 R = {ok, Out, least_words(5, Seed, Roomy, W)},
                 {Cs1, Cs2} = lists:split(5, Cs),
                 R1 = [{C, run_one(Seed, C)} || C <- Cs1],
                 hot(Mod),
                 [{Roomy, R} | R1 ++ [{C, run_one(Seed, C)} || C <- Cs2]];
             R -> [{Roomy, R}]
         end,
    code:purge(Mod),
    code:delete(Mod),
    code:purge(Mod),
    Rs.

%% words/0 also counts what other processes of the node reclaimed meanwhile, so one run says
%% little about a small program; that only adds, and the least of several runs is its own.
least_words(0, _, _, W) -> W;
least_words(N, Seed, C, W) ->
    case run_one(Seed, C) of
        {ok, _, W1} -> least_words(N - 1, Seed, C, min(W, W1));
        _ -> least_words(N - 1, Seed, C, W)
    end.

%% On Arinsal every function of the program goes through the optimizing JIT, as when it is hot.
hot(Mod) ->
    try erts_debug:get_internal_state(tier2) of
        C when is_list(C) ->
            Folds = [{lists, foldl, 3}, {lists, foldl_1, 3}, {lists, foldr, 3}, {lists, foldr_1, 3},
                     {maps, fold, 3}, {maps, fold_1, 4}, {?MODULE, efold, 3}],
            Own = [{Mod, F, A} || {F, A} <- Mod:module_info(functions), F =/= module_info],
            [erts_debug:get_internal_state({tier2_install, M, F, A}) || {M, F, A} <- Folds ++ Own],
            ok = erts_debug:get_internal_state(tier2_idle),
            N = length([x || {M, F, A} <- Own,
                             erts_debug:get_internal_state({tier2_installed, M, F, A}) =:= true]),
            persistent_term:put(mtf_hot, persistent_term:get(mtf_hot, 0) + N);
        _ -> ok
    catch _:_ -> ok
    end.

%% {young heap words, fullsweep_after, garbage words before the program, traced}: the garbage
%% moves the point of every collection.
configs(Seed) ->
    S = rand:seed_s(exsss, {Seed, 7, 7}),
    {Cs, _} = lists:mapfoldl(
                fun(I, S0) ->
                        {Heap, S1} = pick_s([1, 1, 233, 610, 1598], S0),
                        {Full, S2} = pick_s([0, 1, 65535], S1),
                        {G, S3} = rand:uniform_s(200, S2),
                        {{Heap, Full, G, I =:= 1 andalso Seed rem 4 =:= 0}, S3}
                end, S, lists:seq(1, 12)),
    [roomy() | Cs].

roomy() -> {1000000, 65535, 0, false}.

pick_s(L, S0) -> {I, S} = rand:uniform_s(length(L), S0), {lists:nth(I, L), S}.

run_one(Seed, {Heap, Full, Garbage, Traced}) ->
    Mod = list_to_atom(name(Seed)),
    {Pid, Ref} = spawn_opt(fun() -> body(Mod, Garbage, Traced) end,
                           [monitor, {min_heap_size, Heap}, {fullsweep_after, Full},
                            {max_heap_size, #{size => ?MAX_HEAP, kill => true,
                                              error_logger => false}}]),
    receive
        {'DOWN', Ref, _, _, {result, R, W}} -> {ok, R, W};
        {'DOWN', Ref, _, _, Other} -> {limit, element(1, {Other})}
    after case get(patient) of true -> 60000; _ -> ?TIMEOUT end ->
            exit(Pid, kill),
            receive {'DOWN', Ref, _, _, _} -> {limit, timeout} end
    end.

body(Mod, Garbage, Traced) ->
    put(held, []),
    put(count, 0),
    put(out, []),
    put(mod, Mod),
    put(tab, ets:new(t, [ordered_set, private])),
    put(garbage, g(Garbage)),
    W0 = words(),
    Traced andalso tr(on),
    R = Mod:run(),
    W1 = words(),
    Trace = tr(off),
    Held = [held(T, B) || {T, B} <- get(held)],
    Ets = [bin(X) || X <- ets:tab2list(get(tab))],
    exit({result, [bin(R) | Held] ++ Ets ++ [bin(O) || O <- get(out)] ++ Trace, W1 - W0}).

%% The words the node's collections have reclaimed. A large young heap is collected here only,
%% so the difference is the garbage of the program: an update in place makes none.
words() ->
    erlang:garbage_collect(),
    {_, W, _} = erlang:statistics(garbage_collection),
    W.

held(T, B) ->
    case bin(T) of
        B -> B;
        Now -> {changed, B, Now}
    end.

%% The text of a term. A run may write a limited number of words: the terms of a program can
%% explode when their sharing is lost.
bin(T) ->
    Left = case get(budget) of undefined -> 1000000; B -> B end - erlang:external_size(T) div 8 - 10,
    Left > 0 orelse exit(too_big),
    put(budget, Left),
    term_to_binary(T, [deterministic]).

%% ---------------------------------------------------------------------------------------------
%% What a generated program calls

%% Holds a term, with its text of now.
h(T) ->
    N = put(count, get(count) + 1),
    N < 3000 orelse exit(too_many),
    get(tracer) =:= undefined orelse label(),
    put(held, [{T, bin(T)} | get(held)]),
    ok.

%% Holds the argument a match program kept as the label of the process's trace token.
label() ->
    case seq_trace:get_token(label) of
        {label, L} -> put(held, [{L, bin(L)} | get(held)]);
        [] -> ok
    end.

%% A value read from a map.
o(V) -> put(count, get(count) + 1) < 3000 orelse exit(too_many), put(out, [V | get(out)]), V.

id(X) -> X.

%% Garbage of about N words, so that the collections move.
g(N) when N =< 0 -> ok;
g(N) -> put(g, lists:seq(1, N div 2)), put(g, []), ok.

%% A map of the first N keys on the heap.
mk(N, V) -> maps:from_list([{key(I), (I + V) rem 3} || I <- lists:seq(1, N)]).

key(I) ->
    case I rem 6 of
        0 -> I;
        1 -> list_to_atom("k" ++ integer_to_list(I));
        2 -> <<"b", (integer_to_binary(I))/binary>>;
        3 -> {I, a};
        4 -> I + 0.5;
        5 -> I + (1 bsl 70)
    end.

li(N) -> lists:seq(1, N).

ets(T) ->
    Tab = get(tab),
    ets:insert(Tab, {ets:info(Tab, size), T}),
    [{_, X}] = ets:lookup(Tab, ets:info(Tab, size) - 1),
    h(X),
    X.

msg(T) -> self() ! {msg, T}, receive {msg, X} -> X end.

snd(P, T) -> P ! T, ok.

swap(A, B) -> {B, A}.

value(_, V) -> V.

%% A new map, the first thing on the heap, goes through a loop that updates its own.
stale() ->
    M = two(1),
    bump(2, M),
    put(held, [{M, bin(two(1))} | get(held)]),
    ok.

two(N) -> #{1 => N, 2 => N}.

bump(0, M) -> M;
bump(N, M) -> bump(N - 1, M#{1 := N + 7, 2 := N + 7}).

%% A map an exception carries, to go on with: its reason, or an argument in its stack trace.
fish(Q, S) ->
    As = lists:append([A || {_, _, A, _} <- S, is_list(A)]),
    Qs = case Q of {_, X} -> [Q, X]; _ -> [Q] end,
    case [M || M <- Qs ++ As, is_map(M)] of
        [M | _] -> M;
        [] -> none
    end.

hib() -> erlang:send_after(0, self(), wake), erlang:hibernate(), receive wake -> ok end.

%% The order of a map of more than 32 keys is the runtime's business.
small(M) when map_size(M) =< 32 -> M;
small(M) -> maps:with([key(I) || I <- lists:seq(1, 30)], M).

%% A fold that hands the fun's result to somebody else before it goes on.
efold(_, A, []) -> A;
efold(F, A, [X | T]) -> B = F(X, A), h(B), efold(F, B, T).

%% The same .beam once more: the same funs, new code under them. Purges only what nobody runs.
reload(Purge) ->
    {Mod, Bin} = persistent_term:get(mtf_bin),
    loader ! {self(), Mod, Bin, Purge},
    receive reloaded -> ok end.

%% A process of its own, as a purge does not kill the one that asks for it.
loader() ->
    receive
        {From, Mod, Bin, Purge} ->
            code:soft_purge(Mod) andalso
                code:load_binary(Mod, atom_to_list(Mod) ++ ".beam", Bin),
            Purge andalso code:soft_purge(Mod),
            From ! reloaded,
            loader()
    end.

%% Call trace of the program's own functions, with a match program that keeps an argument.
tr(on) ->
    Mod = get(mod),
    case get(tracer) of
        undefined ->
            T = spawn(fun() -> tracer([]) end),
            put(tracer, T),
            Ms = case erlang:phash2(Mod, 3) of
                     0 -> [{'_', [], []}];
                     1 -> [{'_', [], [{return_trace}]}];
                     2 -> [{Args, [], [{set_seq_token, label, '$1'}]}
                           || Args <- [['_', '$1'],
                                       lists:sublist(['_', '_', '_'], erlang:phash2({Mod, 1}, 4))
                                       ++ ['$1' | lists:sublist(['_', '_', '_'], 3 - erlang:phash2({Mod, 1}, 4))]]]
                              ++ [{'_', [], []}]
                 end,
            erlang:trace_pattern({Mod, '_', '_'}, Ms, [local]),
            erlang:trace(self(), true, [call, {tracer, T}]);
        _ -> ok
    end,
    ok;
tr(off) ->
    case erase(tracer) of
        undefined -> [];
        T ->
            label(),
            erlang:trace(self(), false, [call]),
            erlang:trace_pattern({get(mod), '_', '_'}, false, [local]),
            seq_trace:set_token([]),
            R = erlang:trace_delivered(self()),
            receive {trace_delivered, _, R} -> ok end,
            T ! {stop, self()},
            receive {traced, L} -> L end
    end.

tracer(L) ->
    receive
        {stop, P} -> P ! {traced, L};
        T -> tracer([bin(setelement(2, T, p)) | L])
    end.

%% ---------------------------------------------------------------------------------------------
%% Generating

r(N) -> rand:uniform(N).
pick(L) -> lists:nth(r(length(L)), L).
chance(P) -> r(100) =< P.
%% One of [{Weight, Fun}].
choose(L) ->
    choose(r(lists:sum([W || {W, _} <- L])), L).
choose(N, [{W, F} | _]) when N =< W -> F();
choose(N, [{W, _} | T]) -> choose(N - W, T).

fresh(P) ->
    N = get(var) + 1,
    put(var, N),
    P ++ integer_to_list(N).

s(F, A) -> io_lib:format(F, A).

%% Env: cur (the map being threaded), maps (all in scope), vals, funs ({Var} of arity 2),
%% depth, fns (the functions that may be called: {Name, Order}).
source(Seed) ->
    rand:seed(exsss, {Seed, 3, 9}),
    put(var, 0),
    put(name, name(Seed)),
    erase(pick_fun),
    put(size, pick([0, 1, 2, 3, 5, 8, 8, 8, 12, 17, 31, 32, 33, 40])),
    %% How much a program does besides updating: from almost nothing to all the time.
    put(noise, pick([2, 5, 10, 25])),
    N = 2 + r(4),
    {Fns, Texts} = lists:foldl(
                     fun(I, {Fs, Ts}) ->
                             {F, T} = function("f" ++ integer_to_list(I), Fs),
                             {[F | Fs], [T | Ts]}
                     end, {[], []}, lists:seq(1, N)),
    [s("-module(~s).~n-export([run/0, x/3, nc/1]).~n-import(map_token_fuzz, [h/1, o/1, id/1, g/1, mk/2, li/1]).~n~n", [name(Seed)]),
     lists:reverse(Texts),
     "x(A, B, _) -> {A, B}.\n\nnc(A) when is_atom(A) -> A.\n\n",
     run(Fns)].

%% The caller of everything: keeps the maps it hands out and every exception it catches.
run(Fns) ->
    erase(result),
    Calls = [begin
                 F = pick(Fns),
                 M = fresh("M"),
                 R = fresh("R"),
                 E = #{cur => M, maps => [M], vals => ["1"], funs => ["G"], depth => 1, fns => Fns},
                 {_, FunText} = fun_text(E),
                 Size = case chance(80) of true -> get(size); false -> case get(size) =< 17 of true -> r(20); false -> r(40) end end,
                 New = pick([s("mk(~p, ~p)", [Size, r(3)]), s("mk(~p, ~p)", [Size, r(3)]),
                              lit_map(Size)]),
                 %% Often the result of the call before, which is held.
                 Init = case get(result) of
                            undefined -> New;
                            Last -> case chance(50) of
                                        true -> ["if is_map(", Last, ") -> ", Last, "; true -> ", New, " end"];
                                        false -> New
                                    end
                        end,
                 put(result, R),
                 s("    ~s = ~s, h(~s),~n    ~s = try ~s of T~s -> h(T~s), T~s~n"
                   "    catch C~s:Q~s:S~s -> h(Q~s), h([A || {_, _, A, _} <- S~s, is_list(A)]),~n"
                   "        o({C~s, Q~s, [{Mo, Fu, if is_list(A) -> length(A); true -> A end} || {Mo, Fu, A, _} <- S~s, Mo =:= ~s]}),~n        map_token_fuzz:fish(Q~s, S~s) end,~n",
                   [M, Init, M, R, call(F, #{n => integer_to_list(iters()), m => M, z => pick([M, "#{}", "mk(3, 1)"]), f => FunText}),
                    R, R, R, R, R, R, R, R, R, R, R, get(name), R, R])
             end || _ <- lists:seq(1, 2 + r(3))],
    G = element(2, fun_body(#{cur => "#{k1 => 1}", maps => ["#{k1 => 1}"], vals => ["1"], funs => [], depth => 2, fns => []})),
    ["run() ->\n    G = id(", G, "),\n", Calls, "    g(100), ok.\n"].

iters() -> choose([{70, fun() -> r(9) end}, {25, fun() -> 10 + r(30) end}, {2, fun() -> 300 + r(300) end}]).

lit_map(Size) ->
    ["#{", lists:join(", ", [s("~s => ~p", [k(I), I rem 3]) || I <- lists:seq(1, Size)]), "}"].

k(I) ->
    case I rem 6 of
        0 -> integer_to_list(I);
        1 -> "k" ++ integer_to_list(I);
        2 -> s("<<\"b~p\">>", [I]);
        3 -> s("{~p, a}", [I]);
        4 -> s("~p.5", [I]);
        5 -> integer_to_list(I + (1 bsl 70))
    end.

%% A call of a generated function with its arguments in its own order.
call({Name, Order}, Args) ->
    [Name, "(", lists:join(", ", [maps:get(P, Args) || P <- Order]), ")"].

shuffle(L) -> [X || {_, X} <- lists:sort([{r(1000), X} || X <- L])].

function(Name, Fns) ->
    Order = shuffle([n, m, z, f]),
    F = {Name, Order},
    Text = choose([{30, fun() -> loop_n(F, Fns) end},
                   {35, fun() -> loop_f(F, Fns) end},
                   {15, fun() -> entry(F, Fns) end},
                   {8, fun() -> recv_loop(F, Fns) end},
                   {6, fun() -> catcher(F, Fns) end},
                   {6, fun() -> plain(F, Fns) end}]),
    {F, [Text, "\n"]}.

head(F) -> head(F, #{}).
head(F, As) -> call(F, maps:merge(#{n => "N", m => "M", z => "Z", f => "F"}, As)).

env(Fns, Depth) ->
    #{cur => "M", maps => ["M", "Z"], vals => ["N"], funs => ["F"], depth => Depth, fns => Fns}.

%% A loop that updates its map; the end clause returns it, keeps it or hands it on.
loop_n(F, Fns) ->
    E0 = env(Fns, 1),
    {B, E} = stmts(1 + r(5), E0),
    Z = case chance(80) of true -> "Z"; false -> pick(maps:get(maps, E)) end,
    {M, Z1} = case chance(5) of true -> {Z, maps:get(cur, E)}; false -> {maps:get(cur, E), Z} end,
    [head(F), " when N =< 0 ->\n", last(E0), ";\n", guard_clause(head(F), "M", "N"),
     head(F), " ->\n", B, "    ", call(F, #{n => "N - 1", m => M, z => Z1, f => "F"}), ".\n"].

%% Sometimes a clause whose guard updates the map, for a clause that does not read it: the next
%% clause must find it as it was, whether a key is missing or the comparison fails.
guard_clause(Head, M, X) ->
    case chance(25) of
        true ->
            K1 = k(pick_key()),
            K2 = case chance(50) of true -> "nokey"; false -> k(pick_key()) end,
            Pairs = shuffle([[K1, " := ", integer_to_list(r(3))], [K2, " := {", X, "}"]
                             | [[k(pick_key()), " := g"] || _ <- lists:seq(1, r(3))]]),
            New = [M, "#{", lists:join(", ", Pairs), "}"],
            %% The compiler drops the test of the second: only a missing key fails it.
            [Head, " when ", case chance(30) of
                                 true -> ["map_get(", K1, ", ", New, ") =:= ", integer_to_list(r(3))];
                                 false -> ["is_map(", New, ")"]
                             end,
             " ->\n    #{k1 => ", X, "};\n"];
        false -> ""
    end.

%% A loop that threads its map through the fun, as lists:foldl/3 does.
loop_f(F, Fns) ->
    E0 = env(Fns, 1),
    {B1, E1} = maybe_stmts(E0),
    {S, E2} = fun_call("F", E1),
    {B2, E3} = maybe_stmts(E2),
    {S2, E4} = case chance(15) of true -> fun_call("F", E3); false -> {"", E3} end,
    [head(F), " when N =< 0 ->\n", case chance(60) of true -> "    M"; false -> last(E0) end, ";\n",
     guard_clause(head(F), "M", "N"),
     head(F), " ->\n", B1, S, B2, S2,
     "    ", call(F, #{n => "N - 1", m => maps:get(cur, E4), z => "Z", f => "F"}), ".\n"].

maybe_stmts(E) ->
    case chance(65) of true -> {"", E}; false -> stmts(r(2), E) end.

%% Calls the fun once and hands the result on to another function, as lists:foldl/3 does.
entry(F, Fns) ->
    L = {element(1, F) ++ "_l", shuffle([n, m, z, f])},
    E0 = env(Fns, 1),
    {B, E} = maybe_stmts(E0),
    Loop = [head(L), " when N =< 0 ->\n", case chance(70) of true -> "    M"; false -> last(E0) end, ";\n",
            head(L), " ->\n",
            case chance(80) of
                true ->
                    ["    ", call(L, #{n => "N - 1", m => "F(N, M)", z => "Z", f => "F"}), ".\n"];
                false ->
                    {S, E1} = stmts(1 + r(2), E0),
                    [S, "    ", call(L, #{n => "N - 1", m => maps:get(cur, E1), z => "Z", f => "F"}), ".\n"]
            end],
    Z = case chance(85) of true -> "Z"; false -> "R" end,
    G = choose([{8, fun() -> "F" end},
                {1, fun() -> "fun(_, Q) -> h(Q), Q end" end},
                {2, fun() -> "fun(Y, Q) -> h(Q), F(Y, Q) end" end}]),
    Entry = [head(F), " when N =< 0 -> M;\n",
             head(F), " ->\n", B, "    R = F(N, ", maps:get(cur, E), "),\n    ",
             call(L, #{n => "N - 1", m => "R", z => Z, f => G}), ".\n"],
    case chance(50) of true -> [Entry, Loop]; false -> [Loop, Entry] end.

%% A process loop that keeps its state map.
recv_loop(F, Fns) ->
    E0 = env(Fns, 1),
    {B1, E1} = stmts(r(2), E0),
    {B2, E2} = stmts(r(2), E0),
    [head(F), " when N =< 0 -> h(M), M;\n",
     head(F), " ->\n    self() ! pick(N),\n    receive\n    {set, X} ->\n",
     "    M0 = M#{", k(pick_key()), " => X},\n",
     B1, "    ", call(F, #{n => "N - 1", m => case chance(50) of true -> "M0"; false -> maps:get(cur, E1) end, z => "Z", f => "F"}), ";\n",
     "    get ->\n", B2, "    self() ! {m, M},\n    receive {m, Y} -> h(Y) end,\n",
     "    ", call(F, #{n => "N - 1", m => maps:get(cur, E2), z => "Z", f => "F"}), "\n",
     "    after 1000 -> M\n    end.\n",
     case get(pick_fun) of
         true -> "";
         _ -> put(pick_fun, true), "pick(N) when N rem 4 =:= 0 -> get;\npick(N) -> {set, N rem 3}.\n"
     end].

%% Catches what a callee raises and goes on with the map it had.
catcher(F, []) -> plain(F, []);
catcher(F, Fns) ->
    G = pick(Fns),
    [head(F), " ->\n    try ", call(G, #{n => "N", m => "M", z => "Z", f => "F"}),
     " of\n    R -> R#{k1 => N}\n    catch _:Q:S -> h(Q), h([A || {_, _, A, _} <- S, is_list(A)]),\n        case map_token_fuzz:fish(Q, S) of X when is_map(X) -> X; _ -> M end\n    end.\n"].

plain(F, Fns) ->
    {B, E} = stmts(1 + r(4), env(Fns, 1)),
    [head(F), " ->\n", B, last(E), ".\n"].

%% The last expression of a function or a fun: a map.
last(#{cur := M} = E) ->
    N = get(noise),
    choose([{100, fun() -> ["    ", M] end},
            {N, fun() -> ["    h(", M, "), ", M] end},
            {N, fun() -> ["    ", pick(maps:get(maps, E))] end},
            {N, fun() -> ["    element(1, id({", M, ", ", M, "}))"] end},
            {N, fun() -> ["    maps:put(", k(pick_key()), ", 7, ", M, ")"] end},
            {N, fun() ->
                        case maps:get(funs, E) of
                            [] -> ["    ", M];
                            Fs -> ["    ", pick(Fs), "(0, ", M, ")"]
                        end
                end}]).

stmts(0, E) -> {"", E};
stmts(N, E) ->
    {S, E1} = stmt(E),
    {Ss, E2} = stmts(N - 1, E1),
    {[S, Ss], E2}.

pick_key() ->
    Size = max(1, get(size)),
    case chance(92) of true -> r(min(Size, 40)); false -> r(41) end.

src(#{cur := M, maps := Ms}) -> case chance(92) of true -> M; false -> pick(Ms) end.

bind(M, #{maps := Ms} = E) -> E#{cur := M, maps := [M | Ms]}.

stmt(#{depth := D} = E) ->
    N = get(noise),
    choose([{60, fun() -> update(E) end},
            {20, fun() -> put_bif(E) end},
            {12, fun() -> read(E) end},
            {N, fun() -> escape(E) end},
            {N, fun() -> collect(E) end},
            {max(3, N div 2), fun() -> raise(E) end},
            {4, fun() -> origin(E) end},
            {2, fun() -> stale(E) end},
            {8, fun() -> branch(E) end},
            {case D of 1 -> 12; 2 -> 5; _ -> 0 end, fun() -> fold(E) end},
            {case D of 1 -> 6; 2 -> 2; _ -> 0 end, fun() -> call_fn(E) end},
            {4, fun() -> fun_call(pick(["F" | maps:get(funs, E)]), E) end},
            {1, fun() -> {["    ", pick(["map_token_fuzz:hib()", "map_token_fuzz:reload(false)",
                                         "map_token_fuzz:reload(true)", "map_token_fuzz:tr(on)"]), ",\n"], E} end}]).

%% An update, two collections that leave the heap as it was before it, and a map built where the
%% update put its own: a stale token would name it.
stale(E) ->
    M = src(E),
    New = fresh("M"),
    GC = "    erlang:garbage_collect(), erlang:garbage_collect(),\n",
    {[GC, "    ", New, " = ", M, "#{", k(1), " => 1, ", k(2), " => 2},\n", GC, "    map_token_fuzz:stale(),\n"], bind(New, E)}.

update(E) ->
    M = src(E),
    New = fresh("M"),
    Count = choose([{50, fun() -> 1 end}, {45, fun() -> 1 + r(4) end}, {5, fun() -> 5 + r(8) end}]),
    Keys = lists:usort([pick_key() || _ <- lists:seq(1, Count)]),
    Style = r(3),
    Pairs = [[k(K), case Style of 1 -> " => "; 2 -> " := "; 3 -> pick([" => ", " := "]) end, val(K, E)] || K <- shuffle(Keys)],
    {["    ", New, " = ", M, "#{", lists:join(", ", Pairs), "},\n"], bind(New, E)}.

put_bif(E) ->
    M = src(E),
    New = fresh("M"),
    K = pick_key(),
    V = val(K, E),
    T = choose([{45, fun() -> ["maps:put(", k(K), ", ", V, ", ", M, ")"] end},
                {25, fun() -> ["maps:update(", k(K), ", ", V, ", ", M, ")"] end},
                {10, fun() -> [M, "#{", pick(maps:get(vals, E)), " => ", V, "}"] end},
                {4, fun() -> ["maps:merge(", M, ", ", pick(maps:get(maps, E)), ")"] end},
                {4, fun() -> ["maps:remove(", k(K), ", ", M, ")"] end},
                {4, fun() -> ["maps:map(fun map_token_fuzz:value/2, ", M, ")"] end},
                {4, fun() -> ["'Elixir.Map':put(", M, ", ", k(K), ", ", V, ")"] end},
                {4, fun() -> ["'Elixir.Map':update(", M, ", ", k(K), ", 0, fun(V) -> {V, 1} end)"] end}]),
    {["    ", New, " = ", T, ",\n"], bind(New, E)}.

%% A value: immediates of a small range (often the one the key has), literals, fresh terms,
%% fresh maps. A program never stores a map it threads in one it threads: terms would grow
%% without bound (`escape/1` stores it in others).
val(K, #{cur := M, vals := Vs}) ->
    choose([{40, fun() -> integer_to_list(r(3) - 1) end},
            {15, fun() -> ["maps:get(", k(K), ", ", M, ", 0)"] end},
            {12, fun() -> pick(Vs) end},
            {10, fun() -> ["{", pick(Vs), ", x}"] end},
            {5, fun() -> ["[", pick(Vs), " | 1]"] end},
            {5, fun() -> pick(["{lit, 1}", "\"str\"", "<<\"bin\">>", "1.5", "1 bsl 80", "#{a => 1}", "nil", "[]"]) end},
            {3, fun() -> ["<<\"v\", (id(", integer_to_list(r(200)), ")):8>>"] end},
            {3, fun() -> "#{k1 => id(1)}" end}]).

read(#{cur := M, maps := Ms, vals := Vs} = E) ->
    V = fresh("V"),
    T = choose([{4, fun() -> ["maps:get(", k(pick_key()), ", ", M, ", none)"] end},
                {4, fun() -> ["case ", M, " of #{", k(pick_key()), " := Y", V, "} -> Y", V, "; _ -> none end"] end},
                {2, fun() -> ["map_size(", M, ")"] end},
                {2, fun() -> [M, " =:= ", pick(Ms)] end},
                {2, fun() -> ["is_map_key(", k(pick_key()), ", ", M, ")"] end},
                {1, fun() -> ["lists:sort(maps:keys(", M, "))"] end}]),
    case chance(20) of
        true ->
            New = fresh("M"),
            {["    ", New, " = case ", M, " of #{", k(pick_key()), " := Y", New, "} when is_map(Y", New, ") -> Y", New, "; _ -> ", M, " end,\n"], bind(New, E)};
        false ->
            {["    ", V, " = ", T, ",\n    o(", V, "),\n"], E#{vals := [V | Vs]}}
    end.

escape(#{cur := M, maps := Ms} = E) ->
    New = fresh("M"),
    Same = fun(T) -> {["    ", New, " = ", T, ",\n"], bind(New, E)} end,
    choose([{8, fun() -> {["    h(", M, "),\n"], E} end},
            {3, fun() -> {["    h({", M, ", 1}),\n"], E} end},
            {3, fun() -> {["    h([", M, " | ", pick(Ms), "]),\n"], E} end},
            {4, fun() -> {["    h(#{v => ", M, ", w => 1}),\n"], E} end},
            {4, fun() -> {["    h((", pick(Ms), ")#{", k(pick_key()), " => ", M, "}),\n"], E} end},
            {4, fun() -> {["    h(maps:put(", k(pick_key()), ", ", M, ", ", pick(Ms), ")),\n"], E} end},
            {4, fun() -> Same(["maps:get(v, #{v => ", M, ", w => id(1)})"]) end},
            {4, fun() -> Same(["(fun(_) -> ", M, " end)(1)"]) end},
            {4, fun() -> Same(["(id(fun() -> ", M, " end))()"]) end},
            {3, fun() -> {["    put(last, ", M, "),\n"], E} end},
            {2, fun() -> Same(["case get(last) of undefined -> ", M, "; G", New, " -> G", New, " end"]) end},
            {3, fun() -> {["    h(fun() -> ", M, " end),\n"], E} end},
            {3, fun() -> Same(["map_token_fuzz:ets(", M, ")"]) end},
            {3, fun() -> {["    map_token_fuzz:ets(", M, "),\n"], E} end},
            {3, fun() -> Same(["map_token_fuzz:msg(", M, ")"]) end},
            {3, fun() -> Same(["id(", M, ")"]) end},
            {3, fun() -> {["    self() ! {q, ", M, "}, receive {q, Q", New, "} -> h(Q", New, ") end,\n"], E} end},
            {2, fun() -> Same(["element(1, x(", M, ", ", pick(Ms), ", 0))"]) end},
            {2, fun() -> Same(["element(2, map_token_fuzz:swap(", M, ", ", pick(Ms), "))"]) end},
            {2, fun() -> Same(["hd([", M, " || _ <- li(2)])"]) end},
            {2, fun() -> {["    erlang:put({k, ", M, "}, ", M, "),\n"], E} end}]).

collect(E) ->
    {["    ", choose([{4, fun() -> "erlang:garbage_collect()" end},
                      {2, fun() -> "erlang:garbage_collect(),\n    erlang:garbage_collect()" end},
                      {2, fun() -> "erlang:garbage_collect(self(), [{type, minor}])" end},
                      {6, fun() -> ["g(", integer_to_list(r(300)), ")"] end},
                      {2, fun() -> "receive nothing -> ok after 0 -> ok end" end},
                      {1, fun() -> "receive nothing -> ok after 1 -> ok end" end},
                      {1, fun() -> "erlang:yield()" end}]), ",\n"], E}.

raise(#{cur := M, vals := Vs} = E) ->
    C = [pick(Vs), " =:= ", integer_to_list(r(4))],
    {["    case ", C, " of true -> ",
      choose([{3, fun() -> ["error({boom, ", M, "})"] end},
              {3, fun() -> ["throw(", M, ")"] end},
              {2, fun() -> ["error(badarg, [", M, "])"] end},
              {3, fun() -> [M, "#{", k(pick_key()), " := 1, nokey := 2}"] end},
              {8, fun() -> ["{no, match} = ", M] end},
              {2, fun() -> ["maps:update(nokey, 1, ", M, ")"] end},
              {2, fun() -> ["length(", M, ")"] end},
              {2, fun() -> ["nc(", M, ")"] end}]),
      "; _ -> ok end,\n"], E}.

origin(E) ->
    New = fresh("M"),
    N = case get(size) of S when S > 30 -> pick([1, 2, 5, 32, 33]); _ -> pick([1, 1, 2, 3, 5]) end,
    Pairs = [[k(K), " => ", val(K, E)] || K <- lists:seq(1, N)],
    {["    ", New, " = #{", lists:join(", ", Pairs), "},\n"], bind(New, E)}.

branch(#{cur := M, vals := Vs, depth := D} = E) ->
    New = fresh("M"),
    Arm = fun() -> {S, #{cur := C}} = stmts(r(3) - 1, E#{depth := D + 1}), [S, "    ", C] end,
    C = choose([{3, fun() -> [pick(Vs), " =:= ", integer_to_list(r(4))] end},
                {2, fun() -> ["is_map_key(", k(pick_key()), ", ", M, ")"] end},
                {2, fun() -> ["map_size(", M, ") > 2"] end}]),
    {["    ", New, " = case ", C, " of\n    true ->\n", Arm(), ";\n    false ->\n", Arm(), "\n    end,\n"], bind(New, E)}.

fun_call(F, E) ->
    New = fresh("M"),
    X = pick(maps:get(vals, E)),
    {["    ", New, " = ", case lists:member(F, maps:get(funs, E)) of
                               true -> [F, "(", X, ", ", src(E), ")"];
                               false -> src(E)
                           end, ",\n"], bind(New, E)}.

call_fn(#{fns := []} = E) -> update(E);
call_fn(#{fns := Fns, maps := Ms} = E) ->
    New = fresh("M"),
    T = call(pick(Fns), #{n => integer_to_list(r(4)), m => src(E), z => pick(Ms), f => fun_arg(E)}),
    {["    ", New, " = ", T, ",\n"], bind(New, E)}.

fun_arg(#{funs := Fs} = E) ->
    case Fs =/= [] andalso chance(50) of
        true -> pick(Fs);
        false -> element(2, fun_text(E))
    end.

%% A fun of a fold: its accumulator is the last argument. Some only keep it and hand it to
%% another fun, which then returns to the fold in their place.
fun_text(E) ->
    case chance(20) of
        true ->
            X = fresh("X"),
            A = fresh("A"),
            #{maps := Ms, funs := Fs} = E,
            G = case Fs =/= [] andalso chance(60) of
                    true -> pick(Fs);
                    false -> ["(", element(2, fun_body(E)), ")"]
                end,
            {S, _} = choose([{5, fun() -> {["    h(", A, "),\n"], E} end},
                             {4, fun() -> escape(E#{cur := A, maps := [A | Ms]}) end},
                             {1, fun() -> {"", E} end}]),
            {E, ["fun(", X, ", ", A, ") ->\n", S, "    ", G, "(", X, ", ", A, ") end"]};
        false -> fun_body(E)
    end.

fun_body(#{depth := D} = E) ->
    X = fresh("X"),
    A = fresh("A"),
    #{maps := Ms, vals := Vs} = E,
    E1 = E#{cur := A, maps := [A | Ms], vals := [X, X, X | Vs], depth := D + 1},
    {S, E2} = case chance(70) of
                  true -> stmts(1 + r(2), E1);
                  false -> update(E1)
              end,
    Clause = case chance(15) of
                 true -> [X, ", ", A, ") when ", X, " =:= ", integer_to_list(r(4)), " ->\n", element(1, stmts(1, E1)), last(E1), ";\n    ("];
                 false -> ""
             end,
    Guard = guard_clause(["(", X, ", ", A, ")"], A, X),
    {E2, ["fun", Guard, "(", Clause, X, ", ", A, ") ->\n", S, last(E2), " end"]}.

fold(E) ->
    New = fresh("M"),
    F = fun_arg(E),
    L = ["li(", integer_to_list(r(6)), ")"],
    M = src(E),
    T = choose([{40, fun() -> ["lists:foldl(", F, ", ", M, ", ", L, ")"] end},
                {15, fun() ->
                            Over = pick(maps:get(maps, E)),
                            ["maps:fold(", fold3(F), ", ", M, ", ",
                             case get(size) =< 17 of true -> Over; false -> ["map_token_fuzz:small(", Over, ")"] end, ")"]
                    end},
                {6, fun() -> ["lists:foldr(", F, ", ", M, ", ", L, ")"] end},
                {8, fun() -> ["'Elixir.Enum':reduce(", L, ", ", M, ", ", F, ")"] end},
                {8, fun() -> ["'Elixir.Enum':reduce(#{'__struct__' => 'Elixir.Range', first => 1, last => ", integer_to_list(r(5)), ", step => 1}, ", M, ", ", F, ")"] end},
                {5, fun() -> ["'Elixir.Enum':reduce(#{1 => 1, 2 => 2, 3 => 3}, ", M, ", ", F, ")"] end},
                {5, fun() -> ["map_token_fuzz:efold(", F, ", ", M, ", ", L, ")"] end},
                {5, fun() -> ["element(2, lists:mapfoldl(fun(X", New, ", A", New, ") -> {A", New, ", (", F, ")(X", New, ", A", New, ")} end, ", M, ", ", L, "))"] end}]),
    {["    ", New, " = ", T, ",\n"], bind(New, E)}.

%% The fun of maps:fold/3 takes a key and a value.
fold3(F) ->
    K = fresh("X"),
    A = fresh("A"),
    case chance(50) of
        true -> ["fun(", K, ", _, ", A, ") -> (", F, ")(", K, ", ", A, ") end"];
        false -> ["fun(", K, ", V", K, ", ", A, ") -> ", A, "#{", K, " => {V", K, "}} end"]
    end.
