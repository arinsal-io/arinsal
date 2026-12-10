-module(trace_toggle_flush).
-export([run/0]).

run() ->
    Receiver = self(),
    Senders = [spawn(fun() -> send_forever(Receiver) end) || _ <- lists:seq(1, 4)],
    try
        rounds(2000)
    after
        lists:foreach(fun(Sender) -> exit(Sender, kill) end, Senders)
    end.

rounds(0) -> ok;
rounds(N) ->
    1 = erlang:trace(self(), true, [call]),
    1 = erlang:trace(self(), false, [call]),
    flush(),
    rounds(N - 1).

send_forever(Receiver) ->
    Receiver ! x,
    send_forever(Receiver).

flush() ->
    receive x -> flush()
    after 0 -> ok
    end.
