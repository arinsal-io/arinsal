%% Body recursion a million frames deep and deep cons building, with the stack growing through
%% many collections. The recursions keep the shapes the install rule admits (one value computed
%% before the self call, a cons built after it, or a bottom that raises), so the frames are
%% tier-2 frames. mutual/1 and other/1 stay baseline: the rule admits no mutual recursion.
-module(t2_recur).
-export([body/0, cons/0, unwind/0]).
-compile(nowarn_deprecated_catch).

-define(N, 1000000).

body() ->
    Down = down(?N),
    {count(Down, 0), sum(Down, 0), measure(Down, 0), mutual(?N), sum(frames(?N), 0),
     sum(with_heap(pairs(100000, [])), 0)}.

down(0) -> [];
down(N) -> [N | down(N - 1)].

count([_ | T], C) -> count(T, C + 1);
count([], C) -> C.

sum([H | T], Acc) -> sum(T, Acc + H);
sum([], Acc) -> Acc.

measure([N | T], D) when N > 0 -> measure(T, D + 1);
measure([], D) -> D.

mutual(0) -> 0;
mutual(N) -> 1 + other(N - 1).

other(0) -> 0;
other(N) -> 1 + mutual(N - 1).

%% Two values computed before the call and one kept in a Y register across it.
frames(N) when N > 0 ->
    A = N * 2,
    B = N + 1,
    [A + B | frames(N - 1)];
frames(0) -> [].

%% A heap term per frame, built from the head the frame keeps.
with_heap([{A, B} | T]) -> [A + B | with_heap(T)];
with_heap([]) -> [].

pairs(0, Acc) -> Acc;
pairs(N, Acc) -> pairs(N - 1, [{N, N * 3} | Acc]).

cons() ->
    L = build(?N, []),
    M = map(L),
    F = filter(M),
    {length(L), length(M), length(F), lists:sum(F), lists:sublist(F, 5),
     erlang:phash2(nested(100000, [])), erlang:phash2(zip(L, M))}.

build(0, Acc) -> Acc;
build(N, Acc) -> build(N - 1, [N | Acc]).

map([H | T]) -> [H * 3 | map(T)];
map([]) -> [].

filter([H | T]) when H rem 2 =:= 0 -> [H | filter(T)];
filter([_ | T]) -> filter(T);
filter([]) -> [].

nested(0, Acc) -> Acc;
nested(N, Acc) -> nested(N - 1, [Acc, N]).

zip([A | As], [B | Bs]) -> [A + B | zip(As, Bs)];
zip([], []) -> [].

%% Deep stacks unwound by exceptions, and the truncated trace of a deep body recursion.
unwind() ->
    A = (catch throw_at(?N)),
    B = try fail_at(?N) catch error:R:S -> {R, length(S), lists:usort(strip(S))} end,
    C = process_stack(100000),
    {A, B, C, count(down(1000), 0)}.

throw_at(0) -> throw(bottom);
throw_at(N) -> 1 + throw_at(N - 1).

fail_at(0) -> erlang:error(bottom);
fail_at(N) -> 1 + fail_at(N - 1).

strip(S) -> [{M, F, A, proplists:get_value(line, I)} || {M, F, A, I} <- S, M =:= ?MODULE].

%% The stack of a process blocked at the bottom of a deep recursion, as another sees it.
process_stack(N) ->
    Self = self(),
    {P, Mon} = spawn_monitor(fun() -> exit({result, count(park(N, Self), 0)}) end),
    receive {P, parked} -> ok end,
    {current_stacktrace, S} = process_info(P, current_stacktrace),
    {message_queue_len, Q} = process_info(P, message_queue_len),
    {total_heap_size, H} = process_info(P, total_heap_size),
    P ! go,
    receive {'DOWN', Mon, process, P, Reason} -> ok end,
    {length(S), lists:usort(strip(S)), Q, H > 2 * N, Reason}.

park(0, Parent) -> wait(Parent);
park(N, Parent) -> [N | park(N - 1, Parent)].

wait(Parent) ->
    Parent ! {self(), parked},
    receive go -> [] end.
