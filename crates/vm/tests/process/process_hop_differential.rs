//! What a process hop does with less work than OTP 29.1.1, compared with it: messages copied to
//! the receiver's heap in one pass and those that have to be sized first
//! (docs/runtime/one-pass-message-copy.md), memory given back while processes wait to run
//! (docs/runtime/batched-aux-work.md), the order and share of the processes of one run queue,
//! and how soon a scheduler sees what another thread asks of it
//! (docs/runtime/scheduler-duties.md).

use arinsal_difftest::{CallOptions, CallResult, RefErl};

const MODULE: &str = "process_hop_test";

const SOURCE: &str = r#"-module(process_hop_test).
-compile([export_all, nowarn_export_all]).

waiting(Fun) -> waiting(Fun, []).
waiting(Fun, Opts) ->
    P = spawn_opt(Fun, Opts),
    until_waiting(P),
    P.

until_waiting(P) ->
    case process_info(P, status) of
        {status, waiting} -> ok;
        _ -> erlang:yield(), until_waiting(P)
    end.

rest() -> receive M -> [M | rest()] after 50 -> [] end.

%% Takes the messages and keeps them, so that garbage collections move them.
keep(Parent, Kept) ->
    receive
        {all, Ref} -> Parent ! {Ref, lists:reverse(Kept)}, keep(Parent, []);
        M -> keep(Parent, [M | Kept])
    end.

collect(P) -> R = make_ref(), P ! {all, R}, receive {R, L} -> L after 5000 -> timeout end.

literal() -> {a, [1, 2, {b, "text"}], #{k => [v]}, <<"bits">>}.

%% Terms of every kind, first those copied in one pass, then those that hold something else.
plain() ->
    L = [1, 2, 3],
    [atom, 17, [], {}, [{}], {{}, {}}, {1}, {a, b, c}, L, {L, L, [L | L]}, [a | b],
     [[[x] | y] | {z}], 1 bsl 70, -(1 bsl 200), {1 bsl 64, [1 bsl 65]}, 1.5, [2.5, {3.5}],
     self(), {self(), [self()]}, make_ref(), #{}, #{a => 1}, #{a => [1, #{b => {2}}], "k" => 3.0},
     maps:from_list([{I, {I}} || I <- lists:seq(1, 32)]), literal(), {literal(), [literal()]},
     lists:seq(1, 100), [{I, [I]} || I <- lists:seq(1, 50)], list_to_tuple(lists:seq(1, 63)),
     list_to_tuple([{I} || I <- lists:seq(1, 64)]),
     lists:foldl(fun(I, A) -> {I, A} end, end_of_nest, lists:seq(1, 80)),
     lists:foldl(fun(I, A) -> [A, I] end, [], lists:seq(1, 80))].

other() ->
    Big = binary:copy(<<"0123456789">>, 20),
    <<_:3, Bits:77/bitstring, _/bitstring>> = Big,
    X = {captured, [1, 2]},
    [<<"heap">>, Big, Bits, {ok, Big, [Big, Bits]}, fun() -> X end, fun lists:map/2,
     {fun() -> Big end}, [I || I <- lists:seq(1, 50)] ++ [Big],
     maps:from_list([{I, {I, Big}} || I <- lists:seq(1, 100)]),
     {deep, [{I, <<I>>} || I <- lists:seq(1, 40)]},
     list_to_tuple([{I} || I <- lists:seq(1, 65)]), list_to_tuple([[I] || I <- lists:seq(1, 300)]),
     lists:seq(1, 5000), {lists:seq(1, 3000), Big}].

%% What of a term can be compared between nodes.
view(T) -> {erts_debug:flat_size(T), erts_debug:size(T)}.

same(Sent, Got) -> {Sent =:= Got, length(Got), [view(T) || T <- Got]}.

send_all(Opts, Terms) ->
    Me = self(),
    P = waiting(fun() -> keep(Me, []) end, Opts),
    [begin P ! T, until_waiting(P) end || T <- Terms],
    One = collect(P),
    true = erlang:garbage_collect(P),
    %% Without waiting in between: the receiver runs, or its queue is not empty.
    [P ! T || T <- Terms],
    Two = collect(P),
    {same(Terms, One), same(Terms, Two)}.

copies() -> [send_all([], T) || T <- [plain(), other()]].
copies_off_heap() -> [send_all([{message_queue_data, off_heap}], T) || T <- [plain(), other()]].
copies_large_heap() -> [send_all([{min_heap_size, 100000}], T) || T <- [plain(), other()]].
copies_small_heap() ->
    [send_all([{min_heap_size, 0}, {fullsweep_after, 0}], T) || T <- [plain(), other()]].

copies_to_self() ->
    Terms = plain() ++ other(),
    One = [begin self() ! T, receive M -> M end end || T <- Terms],
    [self() ! T || T <- Terms],
    Two = [receive M -> M end || _ <- Terms],
    {same(Terms, One), same(Terms, Two)}.

hibernated() ->
    Me = self(),
    P = spawn(fun() -> erlang:hibernate(process_hop_test, woken, [Me]) end),
    until_waiting(P),
    [begin P ! {again, T}, until_waiting(P) end || T <- plain()],
    [view(T) || {got, T} <- rest()].
woken(Parent) ->
    receive {again, T} -> Parent ! {got, T} end,
    erlang:hibernate(process_hop_test, woken, [Parent]).

%% Random terms, the same on both nodes.
random_terms() ->
    rand:seed(exsss, {29, 1, 1}),
    Me = self(),
    P = waiting(fun() -> keep(Me, []) end),
    Terms = [term(rand:uniform(7)) || _ <- lists:seq(1, 3000)],
    [begin P ! T, case rand:uniform(3) of 1 -> until_waiting(P); _ -> ok end end || T <- Terms],
    Got = collect(P),
    {Got =:= Terms, erlang:phash2(Got), lists:sum([erts_debug:flat_size(T) || T <- Got])}.

term(0) -> leaf(rand:uniform(9));
term(D) ->
    case rand:uniform(6) of
        1 -> leaf(rand:uniform(9));
        2 -> list_to_tuple(terms(D));
        3 -> terms(D);
        4 -> maps:from_list([{term(0), term(D - 1)} || _ <- lists:seq(1, rand:uniform(4))]);
        5 -> [term(D - 1) | term(D - 1)];
        6 -> S = term(D - 1), {S, S}
    end.
terms(D) -> [term(D - 1) || _ <- lists:seq(1, rand:uniform(5) - 1)].
leaf(1) -> a; leaf(2) -> rand:uniform(100); leaf(3) -> rand:uniform(1 bsl 90);
leaf(4) -> rand:uniform(); leaf(5) -> []; leaf(6) -> {}; leaf(7) -> "str";
leaf(8) -> <<(rand:uniform(255))>>; leaf(9) -> #{}.

%% The reductions a send charges for the size of its message.
reductions() ->
    Me = self(),
    P = waiting(fun() -> keep(Me, []) end, [{min_heap_size, 100000}]),
    B = binary:copy(<<"x">>, 100),
    [begin
         until_waiting(P),
         {reductions, R0} = process_info(self(), reductions),
         P ! T,
         {reductions, R1} = process_info(self(), reductions),
         R1 - R0
     end || N <- [0, 1, 31, 32, 33, 100, 1000, 5000], T <- [lists:seq(1, N), [B | lists:seq(1, N)]]].

%% A traced, sequence-traced and suspended receiver.
traced() ->
    Me = self(),
    P = waiting(fun() -> keep(Me, []) end),
    1 = erlang:trace(P, true, ['receive', running]),
    [begin P ! T, until_waiting(P) end || T <- [{x, [1]}, "abc", <<"b">>]],
    1 = erlang:trace(P, false, [all]),
    Trace = [case M of {trace, P, W, X} -> {W, X} end || M <- rest()],
    seq_trace:set_token(label, 7),
    seq_trace:set_token(send, true),
    P2 = waiting(fun() -> receive M -> Me ! {M, seq_trace:get_token(label)} end end),
    P2 ! {tok, [1, 2]},
    Tok = receive {{tok, _}, _} = G -> G after 5000 -> timeout end,
    seq_trace:set_token([]),
    true = erlang:suspend_process(P),
    P ! {while, [suspended]},
    true = erlang:resume_process(P),
    {Trace, Tok, collect(P)}.

%% Processes that keep every scheduler busy with short runs until they are told to stop.
busy() ->
    N = erlang:system_info(schedulers_online),
    [spawn_opt(fun() -> pair(S) end, [{scheduler, S}]) || S <- lists:seq(1, N), _ <- [1, 2, 3]].
pair(S) ->
    Me = self(),
    process_flag(trap_exit, true),
    P = spawn_opt(fun() -> pong() end, [link, {scheduler, S}]),
    P ! {ping, Me},
    ping(P).
ping(P) ->
    receive
        pong -> P ! {ping, self()}, ping(P);
        stop -> exit(P, kill)
    end.
pong() -> receive {ping, P} -> P ! pong, pong() end.
stop(Ps) -> [P ! stop || P <- Ps].

on(S, Fun) ->
    {P, R} = spawn_opt(fun() -> exit({ok, Fun()}) end, [monitor, {scheduler, S}]),
    receive {'DOWN', R, process, P, {ok, V}} -> V after 60000 -> timeout end.

%% Memory allocated on one scheduler and freed on another comes back while all are busy.
memory_returns() ->
    N = erlang:system_info(schedulers_online),
    Busy = busy(),
    Me = self(),
    Round = fun(I) ->
        T = on(1 + I rem N, fun() -> [{I, binary:copy(<<I>>, 5000)} || _ <- lists:seq(1, 100)] end),
        on(1 + (I + 1) rem N, fun() -> length(T) end)
    end,
    [Round(I) || I <- lists:seq(1, 100)],
    erlang:garbage_collect(Me),
    M0 = erlang:memory(total),
    Lens = lists:usort([Round(I) || I <- lists:seq(1, 1000)]),
    erlang:garbage_collect(Me),
    M1 = erlang:memory(total),
    stop(Busy),
    {Lens, M1 - M0 < 100000000}.

%% Operations that wait for the other schedulers complete while all are busy.
waits_complete() ->
    N = erlang:system_info(schedulers_online),
    Busy = busy(),
    [begin persistent_term:put(process_hop, {I, lists:seq(1, 50)}),
           {I, _} = persistent_term:get(process_hop) end || I <- lists:seq(1, 50)],
    true = persistent_term:erase(process_hop),
    Ts = on(1, fun() -> [erlang:start_timer(3600000, self(), x) || _ <- lists:seq(1, 1000)] end),
    Cancelled = on(N, fun() ->
        Rs = [erlang:start_timer(3600000, self(), x) || _ <- lists:seq(1, 1000)],
        on(1, fun() -> length([1 || R <- Rs, is_integer(erlang:cancel_timer(R))]) end)
    end),
    Tabs = [begin T = ets:new(t, [set, public]), ets:insert(T, [{I} || I <- lists:seq(1, 500)]),
                  ets:delete(T) end || _ <- lists:seq(1, 50)],
    Fires = [begin R = erlang:start_timer(5, self(), fire),
                   receive {timeout, R, fire} -> ok after 5000 -> late end end || _ <- lists:seq(1, 20)],
    stop(Busy),
    {length(Ts), Cancelled, lists:usort(Tabs), lists:usort(Fires)}.

%% The order in which processes of the four priorities, all made runnable while the only
%% scheduler is held, get to run.
priorities() ->
    Me = self(),
    Ps = [waiting(fun() -> receive go -> Me ! {ran, Prio, I} end end, [{priority, Prio}])
          || Prio <- [normal, high, max], I <- [1, 2, 3]],
    process_flag(priority, max),
    [P ! go || P <- Ps],
    [receive {ran, Prio, I} -> {Prio, I} after 5000 -> timeout end || _ <- Ps].

%% Pairs that exchange messages without end starve neither each other nor a process that
%% computes, nor one of low priority.
fairness() ->
    Me = self(),
    Counters = [begin C = counters:new(1, []), {C, spawn_opt(fun() -> count(C) end, [{priority, Pr}])} end
                || Pr <- [normal, normal, low]],
    Pairs = [begin C = counters:new(1, []),
                   P = spawn(fun() -> pong() end),
                   {C, spawn(fun() -> count_pings(P, C) end), P} end || _ <- lists:seq(1, 4)],
    erlang:send_after(500, Me, done),
    receive done -> ok end,
    [exit(P, kill) || {_, P} <- Counters],
    [begin exit(P, kill), exit(Q, kill) end || {_, P, Q} <- Pairs],
    Cs = [counters:get(C, 1) || {C, _} <- Counters],
    Hs = [counters:get(C, 1) || {C, _, _} <- Pairs],
    {[C > 1000 || C <- Cs], lists:max(Hs) < 4 * lists:min(Hs)}.
count(C) -> counters:add(C, 1, 1), count(C).
count_pings(P, C) -> P ! {ping, self()}, receive pong -> counters:add(C, 1, 1), count_pings(P, C) end.

%% One process makes many runnable, and they run until each scheduler has had one of them. How
%% soon that is depends on the machine: in a short round erts, too, leaves a scheduler out.
spread() ->
    C = counters:new(erlang:system_info(schedulers_online), []),
    Ps = [spawn_monitor(fun() -> spread_out(C) end) || _ <- lists:seq(1, 200)],
    lists:all(fun({P, M}) ->
                  receive {'DOWN', M, process, P, Reason} -> Reason =:= normal after 60000 -> false end
              end, Ps).
spread_out(C) ->
    burn(100000),
    counters:add(C, erlang:system_info(scheduler_id), 1),
    case [S || S <- lists:seq(1, erlang:system_info(schedulers_online)), counters:get(C, S) =:= 0] of
        [] -> ok;
        _ -> spread_out(C)
    end.
burn(0) -> ok;
burn(N) -> burn(N - 1).

%% A request that all schedulers stand still is seen by a scheduler at its next switch, however
%% few reductions its processes execute. Each run here stays in a BIF for 100 ms and counts one;
%% a stop asked for in the middle of a run waits for the end of it, and of the next one when
%% that began before the request.
stops_soon() ->
    erts_debug:set_internal_state(available_internal_state, true),
    C = counters:new(1, [atomics]),
    P = spawn_opt(fun() -> long_runs(C) end, [{scheduler, 2}]),
    Runs = on(1, fun() -> [runs_in_a_stop(C, 70 * I) || I <- lists:seq(1, 8)] end),
    exit(P, kill),
    [R =< 2 || R <- Runs].
runs_in_a_stop(C, Ms) ->
    receive after Ms -> ok end,
    Before = counters:get(C, 1),
    true = erts_debug:set_internal_state(block, 1),
    counters:get(C, 1) - Before.
long_runs(C) ->
    true = erts_debug:set_internal_state(sleep, 100),
    counters:add(C, 1, 1),
    erlang:yield(),
    long_runs(C).
"#;

fn compare(function: &str, schedulers: usize) {
    let reference =
        RefErl::start_with_erl_args(&["+S", &format!("{schedulers}:{schedulers}")]).expect("OTP");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    // With all schedulers busy OTP itself needs more than the default 5 s on a slow machine.
    let opts = CallOptions {
        timeout_ms: Some(120_000),
        ..CallOptions::default()
    };
    let expected = reference.call_opts(MODULE, function, &[], &opts).result;
    assert!(
        matches!(expected, CallResult::Ok(_)),
        "{function}: {expected:?}"
    );
    crate::common::Vm::request_eval_plus_s(schedulers);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled(MODULE, function, &[], schedulers)
        .unwrap();
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term), "{function}");
}

macro_rules! cases {
    ($($name:ident: $schedulers:expr;)*) => {$(
        #[test]
        fn $name() {
            compare(stringify!($name), $schedulers);
        }
    )*};
}

cases! {
    copies: 1;
    copies_off_heap: 1;
    copies_large_heap: 1;
    copies_small_heap: 1;
    copies_to_self: 1;
    hibernated: 1;
    random_terms: 2;
    reductions: 1;
    traced: 1;
    memory_returns: 3;
    waits_complete: 3;
    priorities: 1;
    fairness: 1;
    spread: 4;
    stops_soon: 2;
}
