%% `port_control/3` and `port_command/3` as the caller sees them: every form of control data,
%% both forms of a reply, controls that run at once and controls that are queued, and what
%% tracing and `system_monitor` report of them.
-module(inet_port_control).
-export([run/1]).

%% The control operations of prim_inet: INET_REQ_SETOPTS, a list of an option byte and 32 bits
%% of value each, and INET_REQ_GETOPTS, a list of option bytes. 21 is the option `header`, whose
%% value any control may change, and 22 is `active`.
setopts() -> 16#03f1a300 + 7.
getopts() -> 16#03f1a300 + 8.

run(Case) ->
    Self = self(),
    {Pid, Ref} = spawn_monitor(fun() -> Self ! {self(), result(Case)} end),
    receive
        {Pid, Result} -> demonitor(Ref, [flush]), Result;
        {'DOWN', Ref, process, Pid, Reason} -> {down, Reason}
    after 60000 -> timeout
    end.

result(control_data) -> control_data();
result(control_replies) -> control_replies();
result(control_queued) -> control_queued();
result(control_long_schedule) -> control_long_schedule();
result(command_options) -> command_options().

pair() ->
    Opts = [{inet_backend, inet}, binary, {active, false}],
    {ok, L} = gen_tcp:listen(0, Opts ++ [{ip, {127,0,0,1}}]),
    {ok, Port} = inet:port(L),
    {ok, C} = gen_tcp:connect({127,0,0,1}, Port, Opts, 5000),
    {ok, S} = gen_tcp:accept(L, 5000),
    gen_tcp:close(L),
    {C, S}.

close({C, S}) ->
    gen_tcp:close(C),
    gen_tcp:close(S).

control(P, Op, Data) ->
    try erlang:port_control(P, Op, Data)
    catch Class:Reason -> {Class, Reason}
    end.

flush(Acc) ->
    receive Msg -> flush([Msg | Acc]) after 100 -> lists:reverse(Acc) end.

header(N) -> <<21, N:32>>.

unaligned(Bin) ->
    <<_:3, Rest/bitstring>> = <<5:3, Bin/binary>>,
    Rest.

%% The iodata forms, with the bytes the driver got from the receive trace of the port.
forms() ->
    Sub = binary:part(binary:copy(header(3), 40), 5, 100),
    Big = fun(N) -> [binary_to_list(header(I)) || I <- lists:seq(1, N)] end,
    [[], <<>>, [[], [[]] | <<>>],
     binary_to_list(header(1)), header(2), Sub, unaligned(header(4)),
     unaligned(binary:copy(header(5), 30)),
     [21, [0, [0 | <<0>>] | <<6>>]],
     [21 | <<7:32>>],
     [unaligned(<<21>>), <<>>, [unaligned(<<8:16>>), 0], 8],
     lists:sublist(lists:append(Big(13)), 60), lists:append(Big(13)),
     [Big(12), 21, 0, 0, 0], [Big(12), 21, 0, 0, 0, 9],
     [Big(12) | <<21, 10:32>>],
     Big(1638), Big(1639), [Big(5000), binary:copy(header(11), 5000)],
     binary:copy(header(12), 20000),
     %% Not iodata.
     <<1:7>>, [<<1:1>>], [21, 0 | <<1:9>>], [256], [-1], [1 | 2], [1 | a], [a], a, 1, 1.0, {},
     #{}, self(), [1 bsl 70], [lists:duplicate(100, 0), 256], [lists:duplicate(9000, 0) | a],
     [lists:duplicate(9000, 0), <<1:3>>]].

control_data() ->
    {C, _} = Pair = pair(),
    Header = fun() -> {ok, [{header, H}]} = inet:getopts(C, [header]), H end,
    Plain = [begin
        ok = inet:setopts(C, [{header, 0}]),
        {control(C, setopts(), D), Header()}
     end || D <- forms()],
    1 = erlang:trace(C, true, [send, 'receive']),
    Traced = [begin
        R = control(C, setopts(), D),
        {R, [case E of
                {trace, C, 'receive', {P, Msg}} -> {'receive', P =:= self(), Msg};
                {trace, C, send, {C, Msg}, To} -> {send, Msg, To =:= self()};
                _ -> other
             end || E <- flush([])]}
     end || D <- forms()],
    1 = erlang:trace(C, false, [all]),
    close(Pair),
    [{Plain, Traced}, [control(C, setopts(), D) || D <- forms()]].

%% Replies below, at and above the buffer of the caller, from ports by id and by name, and the
%% arguments that are no control at all.
control_replies() ->
    {C, S} = Pair = pair(),
    register(control_port, C),
    register(control_pid, self()),
    Ask = fun(P, N) -> control(P, getopts(), lists:duplicate(N, 22)) end,
    Replies = [Ask(P, N) || P <- [C, control_port], N <- [0, 1, 2, 12, 13, 14, 51, 52, 1000]],
    Same = [erlang:port_control(control_port, getopts(), [22]) =:= Ask(S, 1)
            || _ <- lists:seq(1, 3)],
    Bad = [control(P, Op, D) || P <- [no_such_port, control_pid, self(), 1, "p", make_ref()],
                                Op <- [getopts(), a], D <- [[22], [a]]],
    Ops = [control(C, Op, []) || Op <- [-1, 1 bsl 32, 1 bsl 64, a, 1.0, 0, 9999]],
    unregister(control_port),
    Gone = Ask(control_port, 1),
    close(Pair),
    {Replies, Same, Bad, Ops, Gone, Ask(C, 1)}.

%% Several processes control one port: most calls find it taken and are queued, with data on
%% the heap of the caller, in a binary of its own, and too large for the first buffers.
control_queued() ->
    {C, S} = Pair = pair(),
    Self = self(),
    Datas = [[22], <<22>>, binary:copy(<<22>>, 200),
             lists:duplicate(100, 22), unaligned(binary:copy(<<22>>, 100)),
             [lists:duplicate(4500, 22), lists:duplicate(4500, 22)]],
    One = binary_to_list(<<22, 0:32>>),
    Pids = [spawn_link(fun() ->
        Rs = [begin
            D = lists:nth(1 + (I + K) rem 6, Datas),
            R = erlang:port_control(C, getopts(), D),
            I rem 50 =:= 0 andalso garbage_collect(),
            [1 | Values] = R,
            Values =:= lists:append(lists:duplicate(iolist_size(D), One))
         end || I <- lists:seq(1, 300)],
        Bad = [control(C, getopts(), [a]) || _ <- lists:seq(1, 50)],
        Self ! {self(), lists:usort(Rs), lists:usort(Bad)}
    end) || K <- lists:seq(1, 8)],
    Rs = [receive {P, R, B} -> {R, B} end || P <- Pids],
    %% The port closes under its callers: a queued control fails like any other.
    Callers = [spawn_link(fun() ->
        Self ! {self(), ready},
        Self ! {self(), (fun Loop() ->
            case control(C, getopts(), <<22>>) of
                [1 | _] -> Loop();
                Error -> Error
            end
        end)()}
    end) || _ <- lists:seq(1, 8)],
    [receive {P, ready} -> ok end || P <- Callers],
    true = erlang:port_close(C),
    Ends = [receive {P, E} -> E end || P <- Callers],
    gen_tcp:close(S),
    close(Pair),
    {lists:usort(Rs), lists:usort(Ends)}.

%% `long_schedule` reports a port for a slow task of the port. A control that runs at once is
%% a part of its caller; one that had to wait is a task.
control_long_schedule() ->
    {C, _} = Pair = pair(),
    Data = slow(C, binary:copy(header(0), 100000)),
    Self = self(),
    Ports = fun(Run) ->
        M = spawn_link(fun() -> receive get -> Self ! {self(), flush([])} end end),
        erlang:system_monitor(M, [{long_schedule, 50}]),
        Run(),
        receive after 100 -> ok end,
        erlang:system_monitor(undefined),
        M ! get,
        receive {M, Events} ->
            [{Type, lists:keydelete(timeout, 1, Info)}
             || {monitor, P, Type, Info} <- Events, P =:= C]
        end
    end,
    AtOnce = Ports(fun() -> [1] = erlang:port_control(C, setopts(), Data) end),
    Queued = Ports(fun() ->
        %% On a scheduler of its own, or the first control would keep this process waiting.
        Other = erlang:system_info(scheduler_id) rem erlang:system_info(schedulers_online) + 1,
        First = spawn_opt(fun() ->
            Self ! first,
            [1] = erlang:port_control(C, setopts(), Data)
        end, [monitor, {scheduler, Other}]),
        receive first -> ok end,
        Until = erlang:monotonic_time(millisecond) + 20,
        (fun Wait() -> erlang:monotonic_time(millisecond) < Until andalso Wait() end)(),
        [1] = erlang:port_control(C, setopts(), Data),
        {P, R} = First,
        receive {'DOWN', R, process, P, normal} -> ok end
    end),
    close(Pair),
    {AtOnce, Queued}.

%% Control data that keeps the driver busy for 200 ms or more.
slow(C, Data) ->
    {Us, [1]} = timer:tc(fun() -> erlang:port_control(C, setopts(), Data) end),
    if Us >= 200000 -> Data;
       true -> slow(C, binary:copy(Data, 2))
    end.

command_options() ->
    process_flag(trap_exit, true),
    {C, S} = Pair = pair(),
    register(command_port, C),
    register(command_pid, self()),
    Opts = [[], [force], [nosuspend], [force, nosuspend], [nosuspend, force, force], [a],
            [force, a], [force | a], force, {}, [[]]],
    Rs = [command(P, <<"ab">>, O) || P <- [C, command_port], O <- Opts],
    Bad = [command(P, <<"ab">>, O)
           || P <- [no_such_port, command_pid, self(), 1, []], O <- [[], [force], [a]]],
    Data = [command(C, D, []) || D <- [[], "c", ["d" | <<"e">>]]],
    {ok, Got} = gen_tcp:recv(S, 23, 5000),
    Cat = open_port({spawn, "cat"}, []),
    Forced = [command(Cat, <<"x">>, O) || O <- [[force], [force, nosuspend], [force, a]]],
    port_close(Cat),
    close(Pair),
    %% Data that is no iodata, and data the driver refuses.
    NoData = [begin
        {C1, _} = P1 = pair(),
        R = command(C1, D, O),
        Exit = receive {'EXIT', C1, Why} -> Why after 50 -> none end,
        close(P1),
        {R, Exit}
     end || D <- [[a], a, [256], <<1:7>>, ["d" | <<1:1>>]], O <- [[], [force]]],
    {Rs, Bad, Data, Got, Forced, NoData, command(C, <<"z">>, []), command(C, <<"z">>, [force])}.

%% A send as prim_inet does it, and the reply of the driver.
command(P, Data, Opts) ->
    Ref = make_ref(),
    Bin = term_to_binary(Ref, [local]),
    R = try erlang:port_command(P, [<<(byte_size(Bin)):16, Bin/binary>>, Data], Opts)
        catch Class:Reason -> {Class, Reason}
        end,
    {R, receive {inet_reply, _, Status, Ref} -> Status after 50 -> none end}.
