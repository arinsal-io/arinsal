-module(trace_toggle_flush).
-export([run/0]).

-define(ROUNDS, 2000).
-define(BURST, 512).

run() ->
    Receiver = self(),
    Senders = [spawn_link(fun() -> sender(Receiver) end) || _ <- lists:seq(1, 4)],
    Count = rounds(?ROUNDS, Senders, 0),
    lists:foreach(fun(Sender) -> Sender ! stop end, Senders),
    {ok, Count}.

rounds(0, _, Count) -> Count;
rounds(N, Senders, Count) ->
    %% Leave ordinary messages queued before enabling trace, then start the bursts with it on.
    lists:foreach(fun(Sender) -> Sender ! prime end, Senders),
    lists:foreach(fun(Sender) -> receive {primed, Sender} -> ok end end, Senders),
    1 = erlang:trace(self(), true, [call]),
    lists:foreach(fun(Sender) -> Sender ! send end, Senders),
    lists:foreach(fun(Sender) -> receive {started, Sender} -> ok end end, Senders),
    1 = erlang:trace(self(), false, [call]),
    Flushed = flush(0),
    true = Flushed >= 2 * length(Senders),
    BurstCount = length(Senders) * ?BURST,
    BurstCount = finish_bursts(length(Senders), Flushed),
    rounds(N - 1, Senders, Count + BurstCount).

sender(Receiver) ->
    receive
        prime ->
            Receiver ! x,
            Receiver ! {primed, self()},
            receive send -> ok end,
            Receiver ! x,
            Receiver ! {started, self()},
            send_burst(Receiver, ?BURST - 2),
            Receiver ! done,
            sender(Receiver);
        stop -> ok
    end.

send_burst(_, 0) -> ok;
send_burst(Receiver, N) ->
    Receiver ! x,
    send_burst(Receiver, N - 1).

flush(Count) ->
    receive x -> flush(Count + 1)
    after 0 -> Count
    end.

%% A sender's done signal follows every x in its burst, including any that arrived after flush.
finish_bursts(0, Count) -> Count;
finish_bursts(Pending, Count) ->
    receive
        x -> finish_bursts(Pending, Count + 1);
        done -> finish_bursts(Pending - 1, Count)
    end.
