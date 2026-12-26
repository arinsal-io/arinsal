%% Hot loops under a trace of the functions around them (tier2_trace.rs).
-module(tier2_trace).
-export([run/0, calls/2, tuples/2, bins/3, sends/2, sum/2, bifs/2, walk/2, outer/2, leaf/2]).

%% The hot functions are not traced: they call, collect, send and raise under a trace of others.
calls(0, Acc) -> Acc;
calls(N, Acc) ->
    X = leaf(N, Acc),
    calls(N - 1, [{N, X} | Acc]).
tuples(0, Acc) -> Acc;
tuples(N, Acc) -> tuples(N - 1, [{N, N + 1, [N]} | Acc]).
bins(0, _, Acc) -> Acc;
bins(N, X, Acc) -> bins(N - 1, X, [<<N:16, X:8>> | Acc]).
sends(0, Pid) -> Pid;
sends(N, Pid) -> Pid ! {n, N, [N]}, sends(N - 1, Pid).
sum([X | Xs], S) -> sum(Xs, S + X);
sum([], S) -> S.
bifs(0, Acc) -> Acc;
bifs(N, Acc) -> bifs(N - 1, [erlang:phash2({N, Acc}, 100) | Acc]).
walk([X | Xs], Acc) -> walk(Xs, [X + 1 | Acc]);
walk([], Acc) -> length(Acc).

leaf(N, _) when N rem 5 =:= 0 -> [N];
leaf(N, Acc) -> {N, length(Acc)}.
outer(F, Args) -> {ok, apply(?MODULE, F, Args)}.

program(calls) -> outer(calls, [40, []]);
program(tuples) -> length(element(2, outer(tuples, [900, []])));
program(bins) -> length(element(2, outer(bins, [900, 7, []])));
program(sends) -> outer(sends, [40, self()]), ok;
program(sum) -> [catch outer(sum, [lists:seq(1, 50) ++ L, 0]) || L <- [[], [a], [1 bsl 70, 3]]];
program(bifs) -> outer(bifs, [60, []]);
program(walk) -> [catch outer(walk, [lists:seq(1, 600) ++ L, []]) || L <- [[], [x], improper]].

run() -> [{P, M, traced(P, M)} || P <- [calls, tuples, bins, sends, sum, bifs, walk],
                                  M <- [caller, stack, return, exception, meta, gc, messages, flags]].
traced(P, M) ->
    Me = self(),
    Pid = spawn_opt(fun() -> receive go -> ok end, exit({result, catch program(P)}) end, [{min_heap_size, 233}, monitor]),
    {Tracee, Ref} = Pid,
    Session = trace:session_create(?MODULE, Me, []),
    setup(M, Session),
    1 = trace:process(Session, Tracee, true, flags(M)),
    Tracee ! go,
    Result = receive {'DOWN', Ref, process, _, R} -> R end,
    D = trace:delivered(Session, Tracee),
    receive {trace_delivered, _, D} -> ok end,
    trace:session_destroy(Session),
    {Result, events(Tracee, Me)}.
flags(gc) -> [garbage_collection];
flags(messages) -> [garbage_collection, send, 'receive', call];
flags(flags) -> [call, garbage_collection, return_to];
flags(return) -> [call, return_to];
flags(_) -> [call].
setup(gc, _) -> ok;
setup(M, S) ->
    Act = case M of
              caller -> [{message, {{{caller}, {caller_line}}}}];
              stack -> [{message, {current_stacktrace}}];
              return -> [{return_trace}, {message, {{{caller}, {caller_line}}}}];
              exception -> [{exception_trace}, {message, {{{caller}, {current_stacktrace}}}}];
              meta -> [{return_trace}, {message, {{{caller}, {current_stacktrace}}}}];
              messages -> [{return_trace}];
              flags -> [{exception_trace}, {message, {{{caller}, {current_stacktrace}}}}]
          end,
    Kind = case M of meta -> [meta]; _ -> [local] end,
    [trace:function(S, MFA, [{'_', [], Act}], Kind)
     || MFA <- [{?MODULE, leaf, '_'}, {?MODULE, outer, '_'}, {erlang, phash2, '_'}, {erlang, '!', '_'}, {erlang, length, '_'}]].
events(P, Me) -> receive M when is_tuple(M) -> [norm(M, P, Me) | events(P, Me)] after 0 -> [] end.
norm(P, P, _) -> tracee; norm(Me, _, Me) -> me;
norm({A, B, C}, _, _) when is_integer(A), A > 1000, is_integer(B), is_integer(C) -> ts;
norm(T, P, Me) when is_tuple(T) -> list_to_tuple(norm(tuple_to_list(T), P, Me));
norm([H | T], P, Me) -> [norm(H, P, Me) | norm(T, P, Me)];
norm(X, _, _) -> X.
