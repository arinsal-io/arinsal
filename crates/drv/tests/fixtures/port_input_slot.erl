%% Input events of an idle port that are cancelled, scheduled again, raced by other tasks and left
%% behind by a port that ends (slot_drv.c). Every result is a rule that holds in every legal order.
-module(port_input_slot).
-export([run/1]).

run(Dir) ->
    ok = erl_ddll:load_driver(Dir, "slot_drv"),
    process_flag(trap_exit, true),
    Res = [{cancelled, cancelled(300)}, {selected_again, selected_again(300)},
           {raced, [raced(200) || _ <- lists:seq(1, 4)]}, {ended, ended(100)}],
    ok = erl_ddll:unload_driver("slot_drv"),
    Res.

open() -> open_port({spawn_driver, "slot_drv"}, [binary]).

op(Port, Op, Us) -> port_control(Port, Op, <<Us:16>>).

counts(Port) ->
    <<Written:32, Callback:32, Control:32, Stray:32>> = port_control(Port, $Q, []),
    {Written, Callback, Control, Stray}.

%% How long a control waits for the event it is about to cancel: long enough for the poller to have
%% scheduled it, or about as long as the poller takes.
us(I) -> element(I rem 4 + 1, {200, 5, 20, 60}).

%% The control reads what the cancelled events announced, so no callback finds anything.
cancelled(N) ->
    Port = open(),
    [begin
         op(Port, $A, us(I)),
         [erlang:yield() || _ <- lists:seq(1, I rem 5)],
         op(Port, $E, 0)
     end || I <- lists:seq(1, N)],
    {Written, 0, Written, Stray} = counts(Port),
    true = port_close(Port),
    {Written, Stray}.

%% Cancelled and selected again in one control: the bytes come by later events, each once.
selected_again(N) ->
    Port = open(),
    [op(Port, $R, us(I)) || I <- lists:seq(1, N)],
    settled(Port).

%% The events of eight pipes, commands of four processes and cancelled events at the same time.
raced(N) ->
    Port = open(),
    Ps = [spawn_monitor(fun() ->
        [case (I + K) rem 4 of
             0 -> op(Port, $R, 0);
             1 -> port_command(Port, <<"c">>);
             _ -> op(Port, $S, I rem 3)
         end || I <- lists:seq(1, N)]
    end) || K <- lists:seq(1, 4)],
    [receive {'DOWN', M, _, _, R} -> normal = R end || {_, M} <- Ps],
    settled(Port).

settled(Port) -> settled(Port, 500).
settled(Port, N) ->
    case counts(Port) of
        {Written, Written, 0, Stray} -> true = port_close(Port), {Written, Stray};
        _ when N > 0 -> receive after 10 -> settled(Port, N - 1) end;
        Counts -> {lost, Counts, erlang:port_info(Port)}
    end.

%% A port that ends in a control with its events scheduled; the next one gets its descriptors.
ended(N) ->
    lists:usort([begin
        Port = open(),
        Ref = monitor(port, Port),
        op(Port, $X, us(I)),
        End = receive {'DOWN', Ref, port, Port, Why} -> Why after 5000 -> no_exit end,
        Next = open(),
        op(Next, $S, 0),
        {End, erlang:port_info(Port), settled(Next)}
    end || I <- lists:seq(1, N)]).
