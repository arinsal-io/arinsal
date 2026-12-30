%% One random module with two versions of its NIF library: loading, calling, loading again,
%% upgrading from new and from old code, and purging. Every step's result goes into the answer.
-module(nif_load_random).
-export([run/2, tables/1]).

%% `Wait` milliseconds pass between a successful `load_nif` and the first calls: OTP 29.1.1 runs a
%% dirty NIF of the first moments through code that it frees (docs/runtime/code-changes.md).
run(Cases, Wait) ->
    Main = self(),
    Pids = [spawn(fun() -> Main ! {self(), one(Case, Wait)} end) || Case <- Cases],
    [receive {Pid, Result} -> Result end || Pid <- Pids].

one({M, Funs, So1, So2}, Wait) ->
    Calls = fun() -> receive after Wait -> ok end, [call(M, F, A) || {F, A} <- Funs] end,
    persistent_term:put({M, so}, So1),
    L0 = code:load_file(M),
    R1 = load(M, So1, 10),
    C1 = Calls(),
    R2 = load(M, So1, 20),
    C2 = Calls(),
    Main = self(),
    {Holder, Monitor} = spawn_monitor(fun() -> M:hold(Main) end),
    Held = receive {Holder, held} -> held; {'DOWN', Monitor, _, _, Why0} -> down(Why0) end,
    persistent_term:put({M, so}, So2),
    L1 = code:load_file(M),
    C3 = Calls(),
    ROld = case Held of
               held ->
                   Holder ! {load, So2, 30},
                   receive
                       {Holder, loaded, Value} -> receive {'DOWN', Monitor, _, _, _} -> Value end;
                       {'DOWN', Monitor, _, _, Why1} -> down(Why1)
                   end;
               _ ->
                   not_held
           end,
    C4 = Calls(),
    R3 = load(M, So2, 40),
    C5 = Calls(),
    Soft = code:soft_purge(M),
    C6 = Calls(),
    OnLoad = persistent_term:get({M, on_load}, none),
    End = {code:delete(M), code:purge(M), lists:member(M, erlang:system_info(taints))},
    {M, L0, R1, C1, R2, C2, Held, L1, C3, ROld, C4, R3, C5, Soft, C6, OnLoad, End}.

%% The first load of each module and nothing else: what `load_nif` says about its table.
tables(Cases) ->
    [{M, code:load_file(M), load(M, So, 10), code:delete(M), code:purge(M)} || {M, So} <- Cases].

load(M, So, Info) ->
    try M:load(So, Info) catch Class:Reason:_ -> {Class, Reason} end.

call(M, F, A) ->
    Plain = attempt(M, F, lists:duplicate(A, x)),
    case A of
        0 -> Plain;
        _ -> {Plain, attempt(M, F, [raise | lists:duplicate(A - 1, x)])}
    end.

attempt(M, F, Args) ->
    try apply(M, F, Args)
    catch Class:Reason:Stack ->
        [{TopM, TopF, TopA, _} | _] = Stack,
        {Class, Reason, TopM, TopF, TopA}
    end.

down({Reason, [{M, F, A, _} | _]}) when is_list(A) -> {down, Reason, M, F, length(A)};
down({Reason, [{M, F, A, _} | _]}) -> {down, Reason, M, F, A};
down(Reason) -> {down, Reason}.
