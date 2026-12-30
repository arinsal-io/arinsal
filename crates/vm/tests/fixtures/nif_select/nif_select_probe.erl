-module(nif_select_probe).
-export([run/0, migration_boundary/0, fallback_stop/0, select_error/0, select_msg_env/0]).
-export([make_pipe/0, select_fd/4, transfer/2, read_loop/3]). % for exchange_beside.erl
-nifs([make_pipe/0, open_file/0, stop_direct/0, select_fd/4, select_x/5, close_end/2, transfer/2, pollsets/1]).
-on_load(init/0).

init() -> erlang:load_nif(filename:rootname(code:which(?MODULE)), 0).
make_pipe() -> erlang:nif_error(not_loaded).
open_file() -> erlang:nif_error(not_loaded).
stop_direct() -> erlang:nif_error(not_loaded).
select_fd(_, _, _, _) -> erlang:nif_error(not_loaded).
select_x(_, _, _, _, _) -> erlang:nif_error(not_loaded).
close_end(_, _) -> erlang:nif_error(not_loaded).
transfer(_, _) -> erlang:nif_error(not_loaded).
pollsets(_) -> erlang:nif_error(not_loaded).

run() ->
    Pipe = make_pipe(),
    R = make_ref(),
    0 = select_fd(Pipe, 0, 1, R),
    Initial = pollsets(Pipe),
    Ready = read_loop(Pipe, R, 64),
    Rearmed = pollsets(Pipe),
    Cancel = select_fd(Pipe, 0, 9, undefined),
    WRef = make_ref(),
    0 = select_fd(Pipe, 1, 2, WRef),
    Write = receive {select, Pipe, WRef, ready_output} -> ready_output
            after 2000 -> exit(write_timeout) end,
    DeadRef = make_ref(),
    {Pid, MRef} = spawn_monitor(fun() -> 0 = select_fd(Pipe, 0, 1, DeadRef) end),
    receive {'DOWN', MRef, process, Pid, normal} -> ok
    after 2000 -> exit(waiting_for_recipient_exit) end,
    1 = transfer(Pipe, 1),
    LRef = make_ref(),
    0 = select_fd(Pipe, 0, 1, LRef),
    receive {select, Pipe, LRef, ready_input} -> ok
    after 2000 -> exit(read_after_recipient_exit_timeout) end,
    StopIn = select_fd(Pipe, 0, 4, undefined),
    StopOut = select_fd(Pipe, 1, 4, undefined),
    {Ready, Write, Cancel, StopIn, StopOut, {epoll_memberships, Initial, Rearmed}}.

migration_boundary() ->
    {reselect_memberships(11), reselect_memberships(12)}.

reselect_memberships(Count) ->
    Pipe = make_pipe(),
    Ref = make_ref(),
    0 = select_fd(Pipe, 0, 1, Ref),
    ready_input = read_loop(Pipe, Ref, Count),
    Memberships = pollsets(Pipe),
    17 = select_fd(Pipe, 0, 4, undefined),
    1 = select_fd(Pipe, 1, 4, undefined),
    Memberships.

read_loop(_, _, 0) -> ready_input;
read_loop(Pipe, Ref, N) ->
    1 = transfer(Pipe, 1),
    receive {select, Pipe, Ref, ready_input} -> ok
    after 2000 -> exit({read_timeout, N}) end,
    1 = transfer(Pipe, 0),
    Next = make_ref(),
    0 = select_fd(Pipe, 0, 1, Next),
    read_loop(Pipe, Next, N - 1).

%% A STOP of a descriptor in the fallback poll set is scheduled: the fallback poller calls
%% the stop callback (is_direct_call = 0) once it left poll(2), while the selection still
%% keeps the resource.
fallback_stop() ->
    File = open_file(),
    Ref = make_ref(),
    Select = select_fd(File, 0, 1, Ref),
    StopRaw = select_fd(File, 0, 4, undefined),
    if
        StopRaw band 16 == 0 ->
            receive {select, File, Ref, ready_input} -> ok
            after 2000 -> exit(missing_fallback_ready_input) end;
        true ->
            ok
    end,
    {Select, StopRaw band 3, wait_stop(200)}.

wait_stop(0) -> timeout;
wait_stop(N) ->
    case stop_direct() of
        -1 -> receive after 10 -> wait_stop(N - 1) end;
        Direct -> Direct
    end.

select_error() ->
    RefBin = list_to_binary(lists:duplicate(100, $x)),
    CustomMsg = [a, "list", RefBin],
    %% Allocate distinct pipes upfront so Linux epoll cannot deliver a delayed
    %% cancelled-fd EPOLLERR from one sub-case onto a reused fd number in the next.
    Pipes = [{make_pipe(), make_pipe()} || _ <- [1, 2, 3, 4]],
    [{P1a, P2a}, {P1b, P2b}, {P1c, P2c}, {P1d, P2d}] = Pipes,
    PStop = make_pipe(),
    R1 = select_error_case(P1a, P2a, 0, make_ref(), 0),
    R2 = select_error_case(P1b, P2b, 16, CustomMsg, 0),
    R3 = select_error_case(P1c, P2c, 16, CustomMsg, 1),
    R4 = select_error_case(P1d, P2d, 16, CustomMsg, 2),
    %% STOP while ERL_NIF_SELECT_ERROR is still armed (without cancelling first).
    0 = select_x(PStop, 1, 32, make_ref(), 0),
    StopWhileArmed = select_x(PStop, 1, 4, undefined, 0),
    0 = close_end(PStop, 0),
    {R1, R2, R3, R4, StopWhileArmed}.

select_error_case(P1, P2, CustomFlag, Msg, UseEnv) ->
    %% 1. Arm ERROR, close read end, receive ready_error / custom msg.
    1 = transfer(P1, 1),
    1 = transfer(P1, 0),
    0 = select_x(P1, 1, 32 bor CustomFlag, Msg, UseEnv),
    none = receive M0 -> M0 after 20 -> none end,
    0 = close_end(P1, 0),
    Got1 = expect_error_msg(P1, CustomFlag, Msg),
    true = erlang:garbage_collect(),
    1 = select_x(P1, 1, 4, undefined, 0),
    %% 2. Arm ERROR, cancel ERROR, close read end (no msg), re-arm ERROR (msg arrives).
    1 = transfer(P2, 1),
    1 = transfer(P2, 0),
    0 = select_x(P2, 1, 32 bor CustomFlag, Msg, UseEnv),
    Cancelled = select_x(P2, 1, 32 bor 8, undefined, 0),
    0 = close_end(P2, 0),
    none = receive M1 -> M1 after 30 -> none end,
    0 = select_x(P2, 1, 32 bor CustomFlag, Msg, UseEnv),
    Got2 = expect_error_msg(P2, CustomFlag, Msg),
    true = erlang:garbage_collect(),
    Stop2 = select_x(P2, 1, 4, undefined, 0),
    {Got1, Cancelled, Got2, Stop2}.

expect_error_msg(Pipe, 0, Ref) ->
    receive {select, Pipe, Ref, ready_error} -> ready_error
    after 2000 -> exit(error_timeout) end;
expect_error_msg(_Pipe, 16, Expected) ->
    receive Msg ->
        true = erlang:garbage_collect(),
        case Msg =:= Expected of
            true -> custom_ok;
            false -> exit({custom_mismatch, Msg})
        end
    after 2000 -> exit(custom_error_timeout) end.

select_msg_env() ->
    RefBin = list_to_binary(lists:duplicate(100, $y)),
    CustomMsg = {custom, [1, 2, 3], RefBin},
    %% 1. READ + CUSTOM_MSG with msg_env (tests Signal::NifSelect + hfrag.next).
    P1 = make_pipe(),
    0 = select_x(P1, 0, 1 bor 16, CustomMsg, 1),
    1 = transfer(P1, 1),
    GotRead = receive M1 ->
        true = erlang:garbage_collect(),
        M1 =:= CustomMsg
    after 2000 -> exit(read_msg_env_timeout) end,
    1 = transfer(P1, 0),
    1 = select_x(P1, 0, 4, undefined, 0),
    1 = select_x(P1, 1, 4, undefined, 0),
    %% 2. READ | WRITE + CUSTOM_MSG with msg_env (consumed on READ, copied for WRITE).
    P2 = make_pipe(),
    0 = select_x(P2, 0, 1 bor 16, CustomMsg, 2),
    %% Pipe write end is immediately writable; test READ | WRITE on read_fd after write,
    %% or test two directions via write_fd (WRITE ready immediately, ERROR on close_end).
    0 = select_x(P2, 1, 2 bor 32 bor 16, CustomMsg, 1),
    GotWrite = receive M2 ->
        true = erlang:garbage_collect(),
        M2 =:= CustomMsg
    after 2000 -> exit(write_msg_env_timeout) end,
    1 = transfer(P2, 1),
    GotRead2 = receive M3 ->
        true = erlang:garbage_collect(),
        M3 =:= CustomMsg
    after 2000 -> exit(read2_msg_env_timeout) end,
    0 = close_end(P2, 0),
    GotErr = receive M4 ->
        true = erlang:garbage_collect(),
        M4 =:= CustomMsg
    after 2000 -> exit(err_msg_env_timeout) end,
    1 = select_x(P2, 1, 4, undefined, 0),
    %% 3. Invalid fd (-1) with msg_env: must fail without crashing on free.
    P3 = make_pipe(),
    InvalidRet = select_x(P3, -1, 1 bor 16, CustomMsg, 1),
    1 = select_x(P3, 0, 4, undefined, 0),
    1 = select_x(P3, 1, 4, undefined, 0),
    {GotRead, GotWrite, GotRead2, GotErr, InvalidRet}.
