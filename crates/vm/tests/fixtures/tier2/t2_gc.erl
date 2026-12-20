%% Garbage collection inside loops: max_heap_size kill, collection requested by another
%% process, and terms live in registers across collections. Every loop below is a shape the
%% install rule admits, so the collections happen while tier-2 code runs: the loops keep only
%% operations tier-2 compiles (no float arithmetic, binary matching, maps or length/1).
-module(t2_gc).
-export([max_heap/0, forced/0, registers/0]).

max_heap() ->
    [killed(Fun, Words) || {Fun, Words} <- [{fun() -> cons_forever([]) end, 100000},
                                            {fun() -> tuple_forever(0, []) end, 50000},
                                            {fun() -> deep(0) end, 100000},
                                            {fun() -> bin_forever(0, []) end, 50000}]]
        ++ [survives()].

killed(Fun, Words) ->
    {P, Mon} = spawn_opt(Fun, [monitor, {max_heap_size, #{size => Words, kill => true,
                                                          error_logger => false}}]),
    receive {'DOWN', Mon, process, P, Reason} -> Reason end.

cons_forever(L) -> cons_forever([1 | L]).

tuple_forever(N, L) -> tuple_forever(N + 1, [{N, N * 2, x} | L]).

%% Body recursion: the stack grows until the limit. The bound is never reached, and keeps the
%% compiler from turning a function that cannot return into a tail call.
deep(N) when N < 100000000 -> {N, deep(N + 1)};
deep(_) -> exit(unreachable).

bin_forever(N, L) -> bin_forever(N + 1, [<<N:64>> | L]).

%% A loop whose live data stays small survives a small limit through many collections.
survives() ->
    {P, Mon} = spawn_opt(fun() -> exit({done, churn(200000, [], 0, 0)}) end,
                         [monitor, {max_heap_size, #{size => 20000, kill => true,
                                                     error_logger => false}}]),
    receive {'DOWN', Mon, process, P, Reason} -> Reason end.

churn(0, _, _, S) -> S;
churn(N, L, C, S) when C < 100 -> churn(N - 1, [{N, <<N:32>>} | L], C + 1, S);
churn(N, [{K, _} | _], _, S) -> churn(N - 1, [], 0, S + K).

%% Another process forces collections, major and minor, while the loop runs.
forced() ->
    {P, Mon} = spawn_monitor(fun() ->
        receive go -> ok end,
        exit({done, verify(30000, data(), 0)})
    end),
    P ! go,
    force(P, Mon, 0).

force(P, Mon, N) ->
    Type = case N rem 2 of 0 -> major; 1 -> minor end,
    case erlang:garbage_collect(P, [{type, Type}]) of
        true -> force(P, Mon, N + 1);
        false ->
            receive {'DOWN', Mon, process, P, Reason} -> {Reason, N > 0} end
    end.

data() ->
    {lists:seq(1, 100),
     list_to_tuple([{I, I * 2} || I <- lists:seq(1, 100)]),
     binary:copy(<<"abcdefgh">>, 64),
     {1.5, 1 bsl 80, <<1, 2, 3>>, "string", make_ref()}}.

verify(0, D, S) -> {S, element(3, D)};
verify(N, {L, T, B, {F, Big, Small, Str, Ref}} = D, S) ->
    [1 | _] = L,
    {I, I2} = element(1 + N rem 100, T),
    I2 = I * 2,
    <<1, 2, 3>> = Small,
    "string" = Str,
    true = is_reference(Ref),
    true = is_binary(B),
    1.5 = F,
    1208925819614629174706176 = Big,
    Junk = [{N, B, F}, {N, I}, {Big + N}],
    verify(N - 1, D, S + I + tuple_size(hd(Junk))).

%% Many terms of every boxed kind live in X and Y registers while the heap is collected: the
%% small minimum heap makes the allocations in each loop collect many times.
registers() ->
    Old = process_flag(min_heap_size, 233),
    R = {x_regs(20000, <<"0123456789">>, {t, 1, 2}, [l], 0, 1.5, 1 bsl 100,
                fun lists:reverse/1, []),
         y_regs(20000, 0),
         churn(20000, [], 0, 0),
         grow_binary(5000, <<>>),
         update_record(5000, {r, 0, [], <<>>, 2.5})},
    process_flag(min_heap_size, Old),
    R.

x_regs(0, B, T, L, C, F, I, Fun, Acc) -> {B, T, L, C, F, I, Fun(Acc)};
x_regs(N, B, T, _, C, F, I, Fun, Acc) when C =:= 20 ->
    x_regs(N - 1, <<N:32>>, {t, N, element(2, T)}, [], 0, F, I + N, Fun, [B | Acc]);
x_regs(N, B, T, L, C, F, I, Fun, Acc) ->
    x_regs(N - 1, <<N:32>>, {t, N, element(2, T)}, [{N, B} | L], C + 1, F, I + N, Fun, Acc).

y_regs(0, Acc) -> Acc;
y_regs(N, Acc) ->
    A = {N, N},
    B = <<N:32>>,
    D = [N, A, B],
    F = (1 bsl 70) + N,
    G = [A, B, D, F],
    [A, B, D, F] = G,
    [N, A, B] = D,
    y_regs(N - 1, (Acc + F) rem 1000000007).

grow_binary(0, B) -> {byte_size(B), erlang:md5(B)};
grow_binary(N, B) -> grow_binary(N - 1, <<B/binary, N:16>>).

update_record(0, {r, N, L, B, F}) -> {r, N, hd(L), byte_size(B), F};
update_record(I, {r, N, L, _, F}) ->
    update_record(I - 1, {r, N + I, [I | L], <<I:64>>, F}).
