-module(nif_select_probe).
-export([run/0, migration_boundary/0, fallback_stop/0]).
-nifs([make_pipe/0, open_file/0, stop_direct/0, select_fd/4, transfer/2, pollsets/1]).
-on_load(init/0).

init() -> erlang:load_nif(filename:rootname(code:which(?MODULE)), 0).
make_pipe() -> erlang:nif_error(not_loaded).
open_file() -> erlang:nif_error(not_loaded).
stop_direct() -> erlang:nif_error(not_loaded).
select_fd(_, _, _, _) -> erlang:nif_error(not_loaded).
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
    Select = select_fd(File, 0, 1, make_ref()),
    Stop = select_fd(File, 0, 4, undefined) band 3,
    {Select, Stop, wait_stop(200)}.

wait_stop(0) -> timeout;
wait_stop(N) ->
    case stop_direct() of
        -1 -> receive after 10 -> wait_stop(N - 1) end;
        Direct -> Direct
    end.
