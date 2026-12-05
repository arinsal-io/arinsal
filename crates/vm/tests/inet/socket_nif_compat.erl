-module(socket_nif_compat).
-compile([nowarn_unused_function, nowarn_export_var_subexpr, nowarn_unused_vars, nowarn_update_literal]).
-export([close_protocol/0, close_aborts_acceptors/0, close_with_pending_select/0,
         owner_exit_closes/0, controlling_process/0, controlling_process_dead/0,
         acceptor_exit_replaced/0, closer_exit_before_finalize/0, cancel_requestors/0,
         registry/0, otp_options/0, accepted_inherit/0, info_and_counters/0,
         selected_socket_released/0, socket_options/0, commands/0,
         connect_finalize/0, accept_queue/0, send_writers_cancel/0,
         send_failure_aborts_writers/0, sendv_iov/0, shutdown_closed/0, closing_ops/0,
         tcp_round_trip/0, udp_round_trip/0, local_stream/0, partial_send_large_recv/0,
         sendfile_loopback/0, sendfile_continuation/0, sendfile_closing/0,
         supports/0, ioctl_reads/0, ioctl_setters/0, address_normalization/0,
         invalid_options/0, select_owner_death/0, short_stream_read/0,
         readers_queue/0, eof_aborts_readers/0, recv_buffer_options/0,
         recv_arguments/0, mmsg/0, option_table/0, cmsg/0, fromfd_close/0]).

loop4() -> #{family => inet, addr => {127,0,0,1}, port => 0}.
loop6() -> #{family => inet6, addr => {0,0,0,0,0,0,0,1}, port => 0}.

%% ---------------------------------------------------------------- helpers

%% Replace references, pids and ports by their kind so erl and arinsal compare.
norm(R) when is_reference(R) -> ref;
norm(P) when is_pid(P) -> pid;
norm(T) when is_tuple(T) -> list_to_tuple([norm(E) || E <- tuple_to_list(T)]);
norm(L) when is_list(L) -> [norm(E) || E <- L];
norm(M) when is_map(M) -> maps:from_list([{norm(K), norm(V)} || {K, V} <- maps:to_list(M)]);
norm(T) -> T.

exc(F) -> try F() catch C:R -> {C, norm(R)} end.

%% A process that runs funs on request; other messages stay in its mailbox.
agent() ->
    Parent = self(),
    spawn(fun() -> agent_loop(Parent) end).
agent_loop(Parent) ->
    receive
        {'$run', From, F} -> From ! {'$res', self(), exc(F)}, agent_loop(Parent);
        '$stop' -> ok
    end.
run(A, F) ->
    A ! {'$run', self(), F},
    receive {'$res', A, R} -> R after 5000 -> {agent_timeout} end.
flush() -> receive M -> [M | flush()] after 0 -> [] end.
flush(A) -> run(A, fun flush/0).
kill(P) ->
    MRef = monitor(process, P),
    exit(P, kill),
    receive {'DOWN', MRef, _, _, _} -> ok end.
stop(A) -> kill(A).

%% Polls F until it returns Want or 2 s pass; returns the last value.
until(F, Want) -> until(F, Want, 200).
until(F, Want, 0) -> F();
until(F, Want, N) ->
    case F() of
        Want -> Want;
        _ -> timer:sleep(10), until(F, Want, N - 1)
    end.

mon_count() ->
    {monitored_by, L} = process_info(self(), monitored_by),
    length([M || M <- L, is_reference(M)]).

states(R) -> maps:with([rstates, wstates], prim_socket:info(R)).
counters(R, Keys) -> maps:with(Keys, maps:get(counters, prim_socket:info(R))).
gcounters(Keys) -> maps:with(Keys, maps:get(counters, prim_socket:info())).

fd_open(R) -> case prim_socket:getopt(R, {otp, fd}) of {ok, _} -> open; E -> E end.

listener() ->
    {ok, L} = socket:open(inet, stream, tcp),
    ok = socket:bind(L, loop4()),
    ok = socket:listen(L, 8),
    {ok, #{port := Port}} = socket:sockname(L),
    {L, Port}.

%% Connected pair, small kernel buffers when Small.
pair(Small) ->
    {L, Port} = listener(),
    {ok, C} = socket:open(inet, stream, tcp),
    ok = socket:connect(C, (loop4())#{port := Port}),
    {ok, A} = socket:accept(L, 2000),
    ok = socket:close(L),
    case Small of
        true ->
            ok = socket:setopt(C, {socket, sndbuf}, 8192),
            ok = socket:setopt(A, {socket, rcvbuf}, 8192);
        false -> ok
    end,
    {C, A}.

sref({'$socket', R}) -> R.

%% Fills the send buffer of C: the current writer waits on Ref.
fill(C, Ref) ->
    case prim_socket:send(sref(C), binary:copy(<<7>>, 8 * 1024 * 1024), [], Ref) of
        {select, Rest, _} -> {select_partial, byte_size(Rest) > 0};
        Other -> norm(Other)
    end.

drain(S, Want) -> drain(S, Want, <<>>).
drain(_S, Want, Acc) when byte_size(Acc) >= Want -> Acc;
drain(S, Want, Acc) ->
    case socket:recv(S, 0, 5000) of
        {ok, B} -> drain(S, Want, <<Acc/binary, B/binary>>);
        E -> {E, byte_size(Acc)}
    end.

sel_msg(S, Ref) ->
    receive {'$socket', S, select, Ref} -> select after 2000 -> no_select end.

%% ---------------------------------------------------------------- lifecycle

close_protocol() ->
    Before = gcounters([num_sockets, num_tstreams, num_ptcp]),
    {ok, S} = socket:open(inet, stream, tcp),
    R = sref(S),
    Opened = gcounters([num_sockets, num_tstreams, num_ptcp]),
    M0 = mon_count(),
    F0 = exc(fun() -> prim_socket:finalize_close(R) end),
    C1 = prim_socket:close(R),
    M1 = mon_count(),
    C2 = prim_socket:close(R),
    Fd = prim_socket:getopt(R, {otp, fd}),
    A = agent(),
    Other = run(A, fun() -> prim_socket:finalize_close(R) end),
    stop(A),
    F1 = prim_socket:finalize_close(R),
    F2 = prim_socket:finalize_close(R),
    M2 = mon_count(),
    Closed = gcounters([num_sockets, num_tstreams, num_ptcp]),
    {maps:map(fun(K, V) -> V - maps:get(K, Before) end, Opened),
     maps:map(fun(K, V) -> V - maps:get(K, Before) end, Closed),
     M0, F0, norm(C1), M1, C2, Fd, Other, F1, F2, M2, states(R)}.

close_aborts_acceptors() ->
    {L, _} = listener(),
    R = sref(L),
    Ref1 = make_ref(),
    A1 = prim_socket:accept(R, Ref1),
    A = agent(),
    Ref2 = make_ref(),
    A2 = run(A, fun() -> prim_socket:accept(R, Ref2) end),
    St = states(R),
    C = prim_socket:close(R),
    Mine = receive {'$socket', L, abort, {Ref1, Reason1}} -> Reason1 after 2000 -> none end,
    Theirs = run(A, fun() ->
                        receive {'$socket', L, abort, {Ref2, Why}} -> Why
                        after 2000 -> none end
                    end),
    Info = maps:with([num_acceptors], prim_socket:info(R)),
    stop(A),
    Close = close_tail(L, R, C),
    {norm(A1), norm(A2), St, Mine, Theirs, Info, Close, flush()}.

%% Waits for the close message when close/1 returned a close reference.
close_tail(S, R, ok) -> {ok, prim_socket:finalize_close(R)};
close_tail(S, R, {ok, CloseRef}) ->
    Msg = receive {'$socket', S, close, CloseRef} -> close_msg after 2000 -> none end,
    {close_ref, Msg, prim_socket:finalize_close(R)};
close_tail(_, _, Other) -> {other, Other}.

close_with_pending_select() ->
    {L, _} = listener(),
    R = sref(L),
    Ref1 = make_ref(),
    A1 = prim_socket:accept(R, Ref1),
    C = prim_socket:close(R),
    Abort = receive {'$socket', L, abort, {Ref1, Why}} -> Why after 2000 -> none end,
    Tail = close_tail(L, R, C),
    {norm(A1), Abort, Tail, states(R), flush()}.

owner_exit_closes() ->
    Self = self(),
    P = spawn(fun() ->
                  {ok, S} = socket:open(inet, stream, tcp),
                  Self ! {sock, S},
                  receive _ -> ok end
              end),
    S = receive {sock, S0} -> S0 end,
    R = sref(S),
    Before = fd_open(R),
    kill(P),
    After = until(fun() -> fd_open(R) end, {error, closed}),
    {Before, After, states(R), prim_socket:close(R)}.

controlling_process() ->
    Self = self(),
    New = agent(),
    Old = spawn(fun() ->
                    {ok, S} = socket:open(inet, stream, tcp),
                    Self ! {sock, S},
                    receive {give, To} -> Self ! {gave, socket:setopt(S, {otp, controlling_process}, To)} end,
                    receive _ -> ok end
                end),
    S = receive {sock, S0} -> S0 end,
    R = sref(S),
    NotOwner = socket:setopt(S, {otp, controlling_process}, New),
    NotOwnerMeta = socket:setopt(S, {otp, meta}, meta),
    NotAPid = exc(fun() -> prim_socket:setopt(R, {otp, controlling_process}, not_a_pid) end),
    Old ! {give, New},
    Gave = receive {gave, G} -> G end,
    {ok, Owner} = socket:getopt(S, {otp, controlling_process}),
    Back = run(New, fun() -> socket:setopt(S, {otp, controlling_process}, Old) end),
    BackSelf = run(New, fun() -> socket:getopt(S, {otp, controlling_process}) end),
    kill(Old),
    timer:sleep(50),
    StillOpen = fd_open(R),
    kill(New),
    Closed = until(fun() -> fd_open(R) end, {error, closed}),
    {NotOwner, NotOwnerMeta, NotAPid, Gave, Owner =:= New, norm(Back),
     norm(BackSelf), StillOpen, Closed}.

controlling_process_dead() ->
    Dead = spawn(fun() -> ok end),
    kill(Dead),
    {ok, S} = socket:open(inet, stream, tcp),
    R = sref(S),
    Set = socket:setopt(S, {otp, controlling_process}, Dead),
    Closed = until(fun() -> fd_open(R) end, {error, closed}),
    {Set, Closed, states(R)}.

acceptor_exit_replaced() ->
    {L, Port} = listener(),
    R = sref(L),
    [A5, A6, A7] = As = [agent() || _ <- [5, 6, 7]],
    Refs = [make_ref() || _ <- As],
    Sel = [run(A, fun() -> prim_socket:accept(R, Ref) end) || {A, Ref} <- lists:zip(As, Refs)],
    N = fun() -> maps:get(num_acceptors, prim_socket:info(R)) end,
    N3 = N(),
    kill(A6),
    N2 = until(N, 2),
    kill(A5),
    N1 = until(N, 1),
    {ok, C} = socket:open(inet, stream, tcp),
    ok = socket:connect(C, (loop4())#{port := Port}),
    Ref7 = lists:nth(3, Refs),
    Got7 = run(A7, fun() ->
                       receive {'$socket', L, select, Ref7} -> select
                       after 2000 -> no_select end
                   end),
    Accepted = run(A7, fun() -> element(1, prim_socket:accept(R, Ref7)) end),
    kill(A7),
    N0 = until(N, 0),
    Accepting = lists:member(accepting, maps:get(rstates, prim_socket:info(R))),
    socket:close(C),
    socket:close(L),
    {norm(Sel), N3, N2, N1, Got7, Accepted, N0, Accepting}.

closer_exit_before_finalize() ->
    {ok, S} = socket:open(inet, stream, tcp),
    R = sref(S),
    A = agent(),
    M0 = mon_count(),
    C = run(A, fun() -> prim_socket:close(R) end),
    kill(A),
    St = until(fun() -> states(R) end, #{rstates => [closing, closed], wstates => []}),
    {M0, norm(C), St, prim_socket:finalize_close(R), mon_count()}.

cancel_requestors() ->
    {L, _} = listener(),
    R = sref(L),
    Ref1 = make_ref(),
    Ref2 = make_ref(),
    NF = prim_socket:cancel(R, accept, Ref1),
    S1 = prim_socket:accept(R, Ref1),
    A6 = agent(),
    A7 = agent(),
    S2 = run(A6, fun() -> prim_socket:accept(R, Ref2) end),
    C2 = run(A6, fun() -> prim_socket:cancel(R, accept, Ref2) end),
    C1Other = run(A7, fun() -> prim_socket:cancel(R, accept, Ref1) end),
    C1 = prim_socket:cancel(R, accept, Ref1),
    CRecv = prim_socket:cancel(R, recv, Ref1),
    CSend = prim_socket:cancel(R, send, Ref1),
    CAll = [{Op, exc(fun() -> prim_socket:cancel(R, Op, Ref1) end)}
            || Op <- [connect, recvfrom, recvmmsg, recvmsg, sendfile, sendmmsg, sendmsg,
                      sendto, sendv, aaa, recva, recvz, sendn, zzz]],
    Bogus = exc(fun() -> prim_socket:cancel(R, bogus, Ref1) end),
    NotRef = exc(fun() -> prim_socket:cancel(R, recv, x) end),
    ok = prim_socket:close(R),
    Closed1 = prim_socket:cancel(R, recv, Ref1),
    Closed2 = exc(fun() -> prim_socket:cancel(R, bogus, Ref1) end),
    stop(A6), stop(A7),
    {NF, norm(S1), norm(S2), C2, C1Other, C1, CRecv, CSend, CAll, Bogus, NotRef,
     Closed1, Closed2, flush()}.

registry() ->
    {ok, S} = socket:open(inet, stream, tcp),
    InReg = lists:member(S, socket:which_sockets()),
    {ok, U} = socket:open(inet, stream, tcp, #{use_registry => false}),
    UReg0 = {socket:getopt(U, {otp, use_registry}), lists:member(U, socket:which_sockets())},
    SetOn = socket:setopt(U, {otp, use_registry}, true),
    UReg1 = {socket:getopt(U, {otp, use_registry}), lists:member(U, socket:which_sockets())},
    SetOff = socket:setopt(U, {otp, use_registry}, false),
    ok = socket:close(S),
    ok = socket:close(U),
    Gone = until(fun() -> [X || X <- socket:which_sockets(), X =:= S orelse X =:= U] end, []),
    {InReg, UReg0, SetOn, UReg1, norm(SetOff), Gone}.

otp_options() ->
    {ok, S} = socket:open(inet, stream, tcp),
    R = sref(S),
    G = fun(O) -> prim_socket:getopt(R, {otp, O}) end,
    Set = fun(O, V) -> exc(fun() -> prim_socket:setopt(R, {otp, O}, V) end) end,
    Defaults = [{O, G(O)} || O <- [debug, iow, rcvbuf, rcvctrlbuf, sndctrlbuf, meta,
                                   select_read, domain, use_registry]],
    Owner = G(controlling_process) =:= {ok, self()},
    Rcv = [{V, Set(rcvbuf, V), G(rcvbuf)} || V <- [4096, default, {3, 100}, {3, default}]],
    Bad = [{V, Set(rcvbuf, V)} || V <- [0, -1, foo, {0, 10}, {2, 0}, {1, 2, 3}]],
    Big = [{O, V, Set(O, V), G(O)}
           || {O, V} <- [{rcvbuf, 1 bsl 63}, {rcvbuf, {(1 bsl 31) + 1, 10}},
                         {rcvbuf, {1 bsl 32, 10}}, {rcvbuf, 1 bsl 64},
                         {rcvctrlbuf, 1 bsl 63}, {rcvctrlbuf, (1 bsl 64) - 1},
                         {sndctrlbuf, 1 bsl 63}, {sndctrlbuf, 1 bsl 64},
                         {use_registry, false}, {use_registry, true}]],
    Other = [Set(rcvctrlbuf, 0), Set(sndctrlbuf, bad), Set(iow, 1),
             Set(select_read, true), G(select_read), Set(meta, hello), G(meta)],
    Fd = exc(fun() -> prim_socket:setopt(R, {otp, fd}, 1) end),
    Native = exc(fun() -> prim_socket:setopt_native(R, {otp, debug}, true) end),
    ok = prim_socket:close(R),
    AfterClose = [{O, G(O)} || O <- [debug, iow, controlling_process, rcvbuf, rcvctrlbuf,
                                     sndctrlbuf, fd, meta, select_read, domain]],
    SetClosed = Set(debug, true),
    Reg = G(use_registry),
    prim_socket:finalize_close(R),
    {Defaults, Owner, Rcv, Bad, Big, Other, Fd, Native, AfterClose, SetClosed, Reg}.

accepted_inherit() ->
    {L, Port} = listener(),
    ok = socket:setopt(L, {otp, rcvbuf}, {2, 4096}),
    ok = socket:setopt(L, {otp, rcvctrlbuf}, 33),
    ok = socket:setopt(L, {otp, meta}, meta),
    ok = socket:setopt(L, {otp, select_read}, true),
    {ok, C} = socket:open(inet, stream, tcp),
    ok = socket:connect(C, (loop4())#{port := Port}),
    {ok, A} = socket:accept(L, 2000),
    Got = [socket:getopt(A, {otp, O}) || O <- [rcvbuf, rcvctrlbuf, meta, select_read]],
    Owner = socket:getopt(A, {otp, controlling_process}) =:= {ok, self()},
    [socket:close(X) || X <- [A, C, L]],
    {Got, Owner}.

info_and_counters() ->
    {ok, S} = socket:open(inet, stream, tcp),
    R = sref(S),
    I = prim_socket:info(R),
    Basic = {maps:get(owner, I) =:= self(), maps:get(ctype, I), maps:get(rstates, I),
             maps:get(wstates, I), maps:get(num_acceptors, I), maps:get(num_readers, I),
             maps:get(num_writers, I), maps:get(domain, I), maps:get(type, I),
             maps:get(protocol, I), lists:sort(maps:keys(I)),
             lists:sort(maps:keys(maps:get(counters, I)))},
    ok = socket:bind(S, loop4()),
    Bound = states(R),
    Global = maps:get(num_sockets, maps:get(counters, prim_socket:info())) >= 1,
    GKeys = lists:sort(maps:keys(maps:get(counters, prim_socket:info()))),
    socket:close(S),
    {Basic, Bound, Global, GKeys}.

selected_socket_released() ->
    Before = gcounters([num_sockets]),
    {L, _} = listener(),
    R = sref(L),
    {ok, Fd} = prim_socket:getopt(R, {otp, fd}),
    Sel = prim_socket:accept(R, make_ref()),
    M = mon_count(),
    C = prim_socket:close(R),
    Tail = close_tail(L, R, C),
    After = gcounters([num_sockets]),
    %% The descriptor number is free again once the stop callback closed it.
    {ok, S2} = socket:open(inet, stream, tcp),
    {ok, Fd2} = socket:getopt(S2, {otp, fd}),
    socket:close(S2),
    flush(),
    {norm(Sel), M, Tail, maps:get(num_sockets, After) - maps:get(num_sockets, Before),
     Fd2 =:= Fd, mon_count()}.

socket_options() ->
    {ok, S} = socket:open(inet, stream, tcp),
    R = sref(S),
    Res = [socket:setopt(S, {ip, ttl}, 33),
           socket:getopt(S, {ip, ttl}),
           socket:setopt(S, {socket, reuseaddr}, 1),
           socket:setopt(S, {socket, rcvbuf}, true),
           socket:setopt(S, {socket, type}, stream),
           socket:getopt(S, {socket, type}),
           socket:setopt(S, {socket, linger}, #{onoff => true, linger => -1}),
           socket:setopt(S, {socket, linger}, abort),
           socket:getopt(S, {socket, linger}),
           socket:setopt(S, {ip, tos}, lowdelay),
           socket:getopt(S, {ip, tos}),
           prim_socket:getopt(R, {socket, type}),
           socket:getopt_native(S, {ip, tos}, integer),
           socket:getopt_native(S, {socket, reuseaddr}, integer),
           socket:getopt_native(S, {socket, keepalive}, boolean),
           socket:getopt_native(S, {socket, reuseaddr}, 0),
           socket:getopt_native(S, {socket, reuseaddr}, 4),
           socket:getopt_native(S, {socket, reuseaddr}, 2),
           socket:getopt_native(S, {socket, reuseaddr}, 64),
           socket:getopt_native(S, {socket, reuseaddr}, <<7:32>>),
           socket:getopt_native(S, {socket, reuseaddr}, <<>>),
           socket:getopt_native(S, {socket, reuseaddr}, foo),
           socket:getopt_native(S, {socket, reuseaddr}, 1 bsl 40)],
    socket:close(S),
    Res.

commands() ->
    [exc(fun() -> prim_socket:debug(1) end),
     exc(fun() -> prim_socket:socket_debug(1) end),
     exc(fun() -> prim_socket:use_registry(1) end),
     exc(fun() -> socket:use_registry(1) end)].

%% ---------------------------------------------------------------- connect/accept

connect_finalize() ->
    {L, Port} = listener(),
    {ok, C} = socket:open(inet, stream, tcp),
    R = sref(C),
    Addr = (loop4())#{port => Port},
    NoArg = exc(fun() -> prim_socket:connect(R) end),
    Ref7 = make_ref(),
    First = prim_socket:connect(R, Ref7, Addr),
    A = agent(),
    Rest = case First of
               select ->
                   Sel = sel_msg(C, Ref7),
                   Already = run(A, fun() -> prim_socket:connect(R, make_ref(), Addr) end),
                   OtherFinal = run(A, fun() -> exc(fun() -> prim_socket:connect(R) end) end),
                   OtherCancel = run(A, fun() -> prim_socket:cancel(R, connect, Ref7) end),
                   Final = prim_socket:connect(R),
                   Cancel = prim_socket:cancel(R, connect, Ref7),
                   {Sel, Already, OtherFinal, OtherCancel, Final, Cancel};
               _ -> First
           end,
    stop(A),
    Again = prim_socket:connect(R, make_ref(), Addr),
    socket:close(C),
    socket:close(L),
    {NoArg, norm(First), norm(Rest), norm(Again)}.

accept_queue() ->
    {L, Port} = listener(),
    R = sref(L),
    Ref1 = make_ref(),
    S1 = prim_socket:accept(R, Ref1),
    A6 = agent(),
    Ref2 = make_ref(),
    S2 = run(A6, fun() -> prim_socket:accept(R, Ref2) end),
    Twice = exc(fun() -> prim_socket:accept(R, make_ref()) end),
    NF = prim_socket:cancel(R, accept, make_ref()),
    {ok, C} = socket:open(inet, stream, tcp),
    ok = socket:connect(C, (loop4())#{port := Port}),
    Sel = sel_msg(L, Ref1),
    {ok, AR} = prim_socket:accept(R, Ref1),
    Owner = prim_socket:getopt(AR, {otp, controlling_process}) =:= {ok, self()},
    Theirs = flush(A6),
    Cancel2 = prim_socket:cancel(R, accept, Ref2),
    Cancel2Own = run(A6, fun() -> prim_socket:cancel(R, accept, Ref2) end),
    stop(A6),
    prim_socket:close(AR), prim_socket:finalize_close(AR),
    socket:close(C), socket:close(L),
    {norm(S1), norm(S2), Twice, NF, Sel, Owner, norm(Theirs), Cancel2, Cancel2Own}.

%% ---------------------------------------------------------------- send

send_writers_cancel() ->
    {C, A} = pair(true),
    R = sref(C),
    W = fill(C, Ref1 = make_ref()),
    Cnt0 = counters(R, [write_tries, write_waits, write_pkg]),
    %% The peer's ACKs free send-buffer space: wait for that select before queueing, so
    %% cancelling the current writer below always finds its select sent.
    Sel1 = sel_msg(C, Ref1),
    A6 = agent(),
    Small = fun(Ref) -> fun() -> prim_socket:send(R, <<"b">>, [], Ref) end end,
    S2 = run(A6, Small(Ref2 = make_ref())),
    S3 = run(A6, Small(make_ref())),
    W1 = maps:get(num_writers, prim_socket:info(R)),
    NF = prim_socket:cancel(R, send, make_ref()),
    C2 = run(A6, fun() -> prim_socket:cancel(R, sendto, Ref2) end),
    W2 = maps:get(num_writers, prim_socket:info(R)),
    Ref7 = make_ref(),
    S7 = run(A6, Small(Ref7)),
    NF8 = prim_socket:cancel(R, send, make_ref()),
    C1 = prim_socket:cancel(R, sendmsg, Ref1),
    Activated = run(A6, fun() -> receive {'$socket', C, select, Ref7} -> select after 1000 -> none end end),
    W3 = maps:get(num_writers, prim_socket:info(R)),
    C7 = run(A6, fun() -> prim_socket:cancel(R, sendv, Ref7) end),
    W4 = maps:get(num_writers, prim_socket:info(R)),
    C7b = run(A6, fun() -> prim_socket:cancel(R, send, Ref7) end),
    ok = prim_socket:close(R),
    Closed = run(A6, fun() -> prim_socket:cancel(R, send, Ref7) end),
    stop(A6),
    prim_socket:finalize_close(R),
    socket:close(A),
    {W, Cnt0, Sel1, norm(S2), S3, W1, NF, C2, W2, norm(S7), NF8, C1, Activated, W3, C7, W4,
     C7b, Closed, norm(flush())}.

send_failure_aborts_writers() ->
    {C, A} = pair(true),
    R = sref(C),
    W = fill(C, Ref1 = make_ref()),
    A6 = agent(), A7 = agent(),
    S2 = run(A6, fun() -> prim_socket:send(R, <<"b">>, [], Ref2 = make_ref()), Ref2 end),
    S3 = run(A7, fun() -> prim_socket:send(R, <<"b">>, [], Ref3 = make_ref()), Ref3 end),
    ok = socket:setopt(A, {socket, linger}, #{onoff => true, linger => 0}),
    ok = socket:close(A),
    Sel = sel_msg(C, Ref1),
    Failed = prim_socket:send(R, binary:copy(<<1>>, 1024), [], make_ref()),
    Reason = case Failed of {error, E} -> E; _ -> Failed end,
    Kind = case Reason of epipe -> reset; econnreset -> reset; _ -> Reason end,
    Abort = fun(Ref) ->
                fun() ->
                    receive {'$socket', C, abort, {Ref, Why}} -> Why =:= Reason
                    after 2000 -> none end
                end
            end,
    Ab6 = run(A6, Abort(S2)),
    Ab7 = run(A7, Abort(S3)),
    Info = prim_socket:info(R),
    Cnt = maps:with([write_fails], maps:get(counters, Info)),
    stop(A6), stop(A7),
    socket:close(C),
    {W, Sel, Kind, Ab6, Ab7, maps:get(num_writers, Info), Cnt}.

sendv_iov() ->
    {C, A} = pair(false),
    R = sref(C),
    Items = [<<"x">> || _ <- lists:seq(1, 1030)],
    First = prim_socket:sendv(R, Items, make_ref()),
    Cnt = counters(R, [write_pkg, write_byte, write_waits]),
    Bad = [exc(fun() -> prim_socket:sendv(R, V, make_ref()) end)
           || V <- [[<<"a">>, 1], [<<"a">> | tail], [<<1:3>>], nolist]],
    Ok = prim_socket:sendv(R, [<<>>, <<"ab">>, <<>>, <<"c">>], make_ref()),
    Got = drain(A, 1033),
    socket:close(C), socket:close(A),
    {norm(First), Cnt, norm(Bad), Ok, Got =:= <<(binary:copy(<<"x">>, 1030))/binary, "abc">>}.

shutdown_closed() ->
    {C, A} = pair(false),
    R = sref(C),
    Bad = exc(fun() -> prim_socket:shutdown(R, bad) end),
    Wr = socket:shutdown(C, write),
    Send = socket:send(C, <<"x">>),
    ok = socket:close(C),
    After = [socket:shutdown(C, H) || H <- [read, write, read_write]],
    socket:close(A),
    {Bad, Wr, Send, After}.

closing_ops() ->
    {ok, S} = socket:open(inet, stream, tcp),
    R = sref(S),
    ok = prim_socket:close(R),
    Res = [prim_socket:bind(R, loop4()), prim_socket:listen(R, 4),
           prim_socket:sockname(R), prim_socket:peername(R),
           exc(fun() -> prim_socket:ioctl(R, nread) end)],
    prim_socket:finalize_close(R),
    Res.

%% ---------------------------------------------------------------- data paths

tcp_round_trip() -> [tcp_family(inet, loop4()), tcp_family(inet6, loop6())].

tcp_family(Domain, Addr) ->
    {ok, L} = socket:open(Domain, stream, tcp),
    ok = socket:bind(L, Addr),
    ok = socket:listen(L, 16),
    {ok, #{port := Port}} = socket:sockname(L),
    {ok, C} = socket:open(Domain, stream, tcp),
    Connect = socket:connect(C, Addr#{port := Port}, nowait),
    Connected = case Connect of
                    ok -> ok;
                    {select, {select_info, connect, H}} ->
                        receive {'$socket', C, select, H} -> socket:connect(C) after 2000 -> timeout end
                end,
    {ok, A} = socket:accept(L, 2000),
    {ok, #{family := PeerFamily}} = socket:peername(A),
    Payload = binary:copy(<<"X">>, 131072),
    Sent = socket:send(C, Payload),
    timer:sleep(50),
    Peek = socket:recv(A, 4, [peek], 2000),
    Got = drain(A, byte_size(Payload)),
    SendV = socket:sendv(C, [<<"a">>, <<"b">>]),
    RecvV = socket:recv(A, 2, 2000),
    Opts = [{O, socket:setopt(C, O, V), socket:getopt(C, O)}
            || {O, V} <- [{{socket, reuseaddr}, true}, {{socket, keepalive}, true},
                          {{tcp, nodelay}, true},
                          {{socket, linger}, #{onoff => true, linger => 2}}]],
    {ok, NativeReuse} = socket:getopt_native(C, {socket, reuseaddr}, <<0:32>>),
    ok = socket:send(C, <<"abc">>),
    timer:sleep(50),
    NRead = socket:ioctl(A, nread),
    [socket:close(X) || X <- [A, C, L]],
    {Domain, Connected, PeerFamily, Sent, Peek, Got =:= Payload, SendV, RecvV, Opts,
     NativeReuse =/= <<0,0,0,0>>, NRead}.

udp_round_trip() -> [udp_family(inet, loop4()), udp_family(inet6, loop6())].

udp_family(Domain, Addr) ->
    {ok, Rcv} = socket:open(Domain, dgram, udp),
    ok = socket:bind(Rcv, Addr),
    {ok, To} = socket:sockname(Rcv),
    {ok, Snd} = socket:open(Domain, dgram, udp),
    T1 = socket:sendto(Snd, <<"abc">>, To),
    {ok, {From, Data}} = socket:recvfrom(Rcv, 0, 2000),
    T2 = socket:sendmsg(Snd, #{addr => To, iov => [<<"x">>, <<"yz">>]}),
    {ok, Msg} = socket:recvmsg(Rcv, 2000),
    T3 = socket:sendto(Snd, <<"truncated">>, To),
    {ok, Trunc} = socket:recvmsg(Rcv, 4, 0, [], 2000),
    socket:close(Snd), socket:close(Rcv),
    {Domain, T1, maps:get(family, From), Data, T2, maps:get(iov, Msg), maps:get(ctrl, Msg),
     maps:get(flags, Msg), maps:get(iov, Trunc), maps:get(flags, Trunc)}.

local_stream() ->
    Path = filename:join("/tmp", "arinsal_snc_" ++ os:getpid()),
    file:delete(Path),
    Addr = #{family => local, path => Path},
    {ok, L} = socket:open(local, stream, default),
    ok = socket:bind(L, Addr),
    ok = socket:listen(L, 4),
    {ok, C} = socket:open(local, stream, default),
    Conn = socket:connect(C, Addr),
    {ok, A} = socket:accept(L, 2000),
    Sent = socket:send(C, <<"local">>),
    Got = socket:recv(A, 5, 2000),
    [socket:close(X) || X <- [A, C, L]],
    file:delete(Path),
    {Conn, Sent, Got}.

partial_send_large_recv() ->
    {C, A} = pair(true),
    R = sref(C),
    Payload = list_to_binary([N rem 251 || N <- lists:seq(1, 4 * 1024 * 1024)]),
    First = prim_socket:send(R, Payload, [], Ref = make_ref()),
    {Partial, Rest} = case First of
                          {select, Rest0, _} -> {byte_size(Rest0) < byte_size(Payload), Rest0};
                          Other -> {norm(Other), <<>>}
                      end,
    Self = self(),
    spawn(fun() -> Self ! {got, drain(A, byte_size(Payload))} end),
    Done = send_rest(C, R, Rest, Ref),
    Got = receive {got, G} -> G =:= Payload after 20000 -> timeout end,
    socket:close(C), socket:close(A),
    {Partial, Done, Got}.

send_rest(_C, _R, <<>>, _Ref) -> ok;
send_rest(C, R, Rest, Ref) ->
    receive {'$socket', C, select, Ref} -> ok after 5000 -> exit(no_select) end,
    case prim_socket:send(R, Rest, [], Ref) of
        ok -> ok;
        {select, Rest1, _} -> send_rest(C, R, Rest1, Ref);
        Other -> Other
    end.

tmpfile(Name, Bytes) ->
    Path = filename:join("/tmp", Name ++ "_" ++ os:getpid()),
    ok = file:write_file(Path, Bytes),
    Path.

sendfile_loopback() ->
    {C, A} = pair(false),
    Bytes = list_to_binary([N rem 251 || N <- lists:seq(1, 100000)]),
    Path = tmpfile("arinsal_snc_sf", Bytes),
    {ok, F} = file:open(Path, [read, raw, binary]),
    Sent = socket:sendfile(C, F, 0, 0, infinity),
    Got = drain(A, byte_size(Bytes)),
    file:close(F), file:delete(Path),
    socket:close(C), socket:close(A),
    {Sent, Got =:= Bytes}.

sendfile_continuation() ->
    {C, A} = pair(true),
    ok = socket:setopt(C, {socket, sndbuf}, 4096),
    Bytes = list_to_binary([N rem 251 || N <- lists:seq(1, 3000000)]),
    Path = tmpfile("arinsal_snc_sfc", Bytes),
    {ok, F} = file:open(Path, [read, raw, binary]),
    Self = self(),
    spawn(fun() -> Self ! {got, drain(A, byte_size(Bytes))} end),
    Sent = socket:sendfile(C, F, 0, 0, 20000),
    Got = receive {got, G} -> G =:= Bytes after 20000 -> timeout end,
    file:close(F), file:delete(Path),
    socket:close(C), socket:close(A),
    {Sent, Got}.

sendfile_closing() ->
    {C, A} = pair(false),
    R = sref(C),
    Path = tmpfile("arinsal_snc_sfx", binary:copy(<<1>>, 100000)),
    {ok, F} = file:open(Path, [read, raw, binary]),
    ok = prim_socket:close(R),
    Sent = socket:sendfile(C, F, 0, 0, 1000),
    Fin = prim_socket:finalize_close(R),
    file:close(F), file:delete(Path),
    socket:close(A),
    {Sent, Fin, flush()}.

%% ---------------------------------------------------------------- support, ioctl, options

supports() ->
    Keys = [protocols, options, ioctl_requests, ioctl_flags, msg_flags, unknown],
    Levels = [socket, ip, ipv6, tcp, udp, sctp, unknown],
    {ok, S} = socket:open(inet, stream, tcp),
    BadAddr = exc(fun() -> prim_socket:bind(sref(S), #{family => bogus}) end),
    socket:close(S),
    {lists:sort(socket:supports()),
     [{K, lists:sort(socket:supports(K))} || K <- Keys],
     [{L, lists:sort(socket:supports(options, L))} || L <- Levels],
     [socket:is_supported(K) || K <- Keys],
     BadAddr}.

lo() -> case os:type() of {unix, darwin} -> "lo0"; _ -> "lo" end.
sifnetmask() -> case os:type() of {unix, darwin} -> 16#80206916; _ -> 16#891c end.

sortmaps(M) when is_map(M) -> lists:sort([{K, sortmaps(V)} || {K, V} <- maps:to_list(M)]);
sortmaps(T) when is_tuple(T) -> list_to_tuple([sortmaps(E) || E <- tuple_to_list(T)]);
sortmaps(L) when is_list(L) -> [sortmaps(E) || E <- L];
sortmaps(X) -> X.

ioctl_reads() ->
    {ok, S} = socket:open(inet, dgram, udp),
    N = lo(),
    R = [{gifconf, socket:ioctl(S, gifconf)},
         {gifaddr, socket:ioctl(S, gifaddr, N)},
         {gifnetmask, socket:ioctl(S, gifnetmask, N)},
         {gifmtu, socket:ioctl(S, gifmtu, N)},
         {gifflags, socket:ioctl(S, gifflags, N)}],
    socket:close(S),
    sortmaps(R).

ioctl_setters() ->
    {ok, S} = socket:open(inet, dgram, udp),
    SRef = sref(S),
    Name = "arinsal_noif0",
    Addr = loop4(),
    Absent = [{sifflags, socket:ioctl(S, sifflags, Name, #{})},
              {sifaddr, socket:ioctl(S, sifaddr, Name, Addr)},
              {sifdstaddr, socket:ioctl(S, sifdstaddr, Name, Addr)},
              {sifbrdaddr, socket:ioctl(S, sifbrdaddr, Name, Addr)},
              {sifnetmask, prim_socket:ioctl(SRef, sifnetmask(), Name, Addr)},
              {sifmtu, socket:ioctl(S, sifmtu, Name, -1)}],
    N = lo(),
    {ok, M} = socket:ioctl(S, gifmtu, N),
    Same = [{sifflags, socket:ioctl(S, sifflags, N, #{})},
            {sifmtu, socket:ioctl(S, sifmtu, N, M)}],
    Decode = [{sifaddr, exc(fun() -> prim_socket:ioctl(SRef, sifaddr, N, #{family => inet, port => 0}) end)},
              {sifmtu, exc(fun() -> prim_socket:ioctl(SRef, sifmtu, N, not_an_integer) end)}],
    socket:close(S),
    {Absent, Same, Decode}.

address_normalization() ->
    Cases = [{inet, any}, {inet, loopback}, {inet, {127,0,0,1}},
             {inet6, any}, {inet6, loopback}, {inet6, {0,0,0,0,0,0,0,1}}],
    [begin
         {ok, S} = socket:open(D, dgram, default),
         ok = socket:bind(S, #{family => D, addr => A, port => 0}),
         {ok, N} = socket:sockname(S),
         socket:close(S),
         sortmaps(N#{port := 0})
     end || {D, A} <- Cases].

invalid_options() ->
    {ok, S} = socket:open(inet, stream, tcp),
    Opts = [{socket, reuseaddr}, {tcp, nodelay}, {socket, keepalive}, {socket, rcvbuf},
            {socket, sndbuf}, {socket, linger}],
    Names = [list_to_atom("bad_" ++ integer_to_list(I)) || I <- lists:seq(0, 99)],
    R1 = [socket:setopt(S, {socket, N}, true) || N <- Names],
    R2 = [socket:setopt(S, {N, reuseaddr}, true) || N <- Names],
    R3 = [socket:setopt(S, Opt, list_to_atom("bad_" ++ integer_to_list(I)))
          || Opt <- Opts, I <- lists:seq(0, 83)],
    socket:close(S),
    {length(R1 ++ R2 ++ R3), R1 ++ R2 ++ R3}.

%% ---------------------------------------------------------------- select/recv

select_owner_death() ->
    Self = self(),
    Owner = spawn(fun() ->
        {ok, S} = socket:open(inet, dgram, udp),
        ok = socket:bind(S, loop4()),
        {ok, To} = socket:sockname(S),
        R = sref(S),
        Ref = make_ref(),
        Sel = prim_socket:recvfrom(R, 10, [], Ref),
        Self ! {ready, S, To},
        Msg = receive {'$socket', S, select, Ref} = M -> norm(M) after 2000 -> none end,
        Cancel = prim_socket:cancel(R, recvfrom, Ref),
        Self ! {done, norm(Sel), Msg, Cancel},
        receive _ -> ok end
    end),
    {S, To} = receive {ready, S0, To0} -> {S0, To0} end,
    {ok, Snd} = socket:open(inet, dgram, udp),
    ok = socket:sendto(Snd, <<"ready">>, To),
    Done = receive {done, A, B, C} -> {A, B, C} after 3000 -> timeout end,
    socket:close(Snd),
    kill(Owner),
    Closed = until(fun() -> fd_open(sref(S)) end, {error, closed}),
    {Done, Closed}.

recv(S, Len, Ref) -> prim_socket:recv(sref(S), Len, [], Ref).
send_sleep(C, Data) -> ok = socket:send(C, Data), timer:sleep(30).

short_stream_read() ->
    {C, A} = pair(false),
    R1 = norm(recv(A, 4, Ref1 = make_ref())),
    Cn1 = prim_socket:cancel(sref(A), recv, Ref1),
    Cn2 = prim_socket:cancel(sref(A), recv, Ref1),
    send_sleep(C, <<"ab">>),
    R2 = recv(A, 4, Ref2 = make_ref()),
    NoSel = receive {'$socket', A, select, Ref2} -> early after 100 -> none end,
    send_sleep(C, <<"cd">>),
    Sel = sel_msg(A, Ref2),
    R3 = recv(A, 2, make_ref()),
    R4 = recv(A, 0, zero),
    send_sleep(C, <<"xyz">>),
    R5 = recv(A, 5, zero),
    send_sleep(C, <<"ab">>),
    R6 = recv(A, 0, make_ref()),
    send_sleep(C, <<"abcd">>),
    R7 = recv(A, 4, make_ref()),
    ok = socket:close(C),
    timer:sleep(30),
    R8 = recv(A, 4, make_ref()),
    Cnt = counters(sref(A), [read_waits, read_fails, read_byte, read_pkg, read_tries]),
    socket:close(A),
    {R1, Cn1, Cn2, R2, NoSel, Sel, R3, R4, R5, R6, R7, R8, Cnt}.

readers_queue() ->
    {C, A} = pair(false),
    R1 = norm(recv(A, 0, Ref1 = make_ref())),
    A6 = agent(), A7 = agent(), A8 = agent(),
    R2 = run(A6, fun() -> norm(recv(A, 0, make_ref())) end),
    Twice = run(A6, fun() -> recv(A, 0, make_ref()) end),
    TwiceZero = run(A6, fun() -> recv(A, 0, zero) end),
    Zero7 = run(A7, fun() -> recv(A, 0, zero) end),
    NR = maps:get(num_readers, prim_socket:info(sref(A))),
    %% A6 cancels its first request through the ref it saw in its select reply.
    C9 = run(A6, fun() -> prim_socket:cancel(sref(A), recv, make_ref()) end),
    Ref4 = make_ref(),
    R4 = run(A6, fun() -> recv(A, 0, Ref4) end),
    Ref5 = make_ref(),
    R5 = run(A8, fun() -> recv(A, 0, Ref5) end),
    send_sleep(C, <<"hello">>),
    Sel1 = sel_msg(A, Ref1),
    Got1 = recv(A, 0, make_ref()),
    Sel6 = run(A6, fun() -> receive {'$socket', A, select, Ref4} -> early after 100 -> none end end),
    send_sleep(C, <<"x">>),
    Sel6b = run(A6, fun() -> receive {'$socket', A, select, _} -> select after 1000 -> none end end),
    Got6 = run(A6, fun() -> recv(A, 0, make_ref()) end),
    C5 = run(A8, fun() -> prim_socket:cancel(sref(A), recv, Ref5) end),
    C5b = run(A8, fun() -> prim_socket:cancel(sref(A), recv, Ref5) end),
    [stop(X) || X <- [A6, A7, A8]],
    socket:close(C), socket:close(A),
    {R1, R2, Twice, TwiceZero, Zero7, NR, C9, norm(R4), norm(R5), Sel1, Got1, Sel6, Sel6b,
     Got6, C5, C5b}.

eof_aborts_readers() ->
    {C, A} = pair(false),
    R1 = norm(recv(A, 0, Ref1 = make_ref())),
    A6 = agent(),
    Ref2 = make_ref(),
    R2 = run(A6, fun() -> norm(recv(A, 0, Ref2)) end),
    ok = socket:close(C),
    Sel = sel_msg(A, Ref1),
    R3 = recv(A, 0, make_ref()),
    Ab6 = run(A6, fun() -> receive {'$socket', A, abort, {Ref2, Why}} -> Why after 1000 -> none end end),
    C2 = run(A6, fun() -> prim_socket:cancel(sref(A), recv, Ref2) end),
    stop(A6),
    Cl = socket:close(A),
    {R1, R2, Sel, R3, Ab6, C2, Cl, norm(flush())}.

recv_buffer_options() ->
    {C, A} = pair(false),
    ok = socket:setopt(A, {otp, rcvbuf}, {2, 4}),
    send_sleep(C, <<"abcdefghijkl">>),
    Rs1 = [recv(A, 0, make_ref()) || _ <- [1, 2, 3]],
    R4 = norm(recv(A, 0, make_ref())),
    ok = socket:setopt(A, {otp, rcvbuf}, 3),
    flush(),
    send_sleep(C, <<"abcdef">>),
    R5 = recv(A, 0, make_ref()),
    ok = socket:setopt(A, {otp, select_read}, true),
    R6 = norm(recv(A, 3, Ref6 = make_ref())),
    R7 = recv(A, 3, zero),
    socket:close(C),
    %% The peer's EOF makes the socket readable: the pending select of R6 fires.
    %% Wait for it, else close(A) races the poller (in erl as well).
    Sel6 = receive {'$socket', A, select, Ref6} -> select after 2000 -> timeout end,
    socket:close(A),
    {Rs1, R4, R5, R6, R7, Sel6, norm(flush())}.

recv_arguments() ->
    {C, A} = pair(false),
    R = sref(A),
    Res = [exc(fun() -> prim_socket:recv(R, 0, [], 1) end),
           exc(fun() -> prim_socket:recv(R, x, [], make_ref()) end),
           exc(fun() -> prim_socket:recv(R, 0, [x], make_ref()) end),
           exc(fun() -> prim_socket:recv(R, -1, [], make_ref()) end),
           exc(fun() -> prim_socket:recv(R, 0, 1 bsl 40, make_ref()) end),
           exc(fun() -> prim_socket:recv(R, 0, [], zero) end)],
    ok = socket:close(C),
    ok = socket:close(A),
    {Res, prim_socket:recv(R, 0, [], make_ref())}.

%% ---------------------------------------------------------------- sendmmsg/recvmmsg

%% sendmmsg/recvmmsg on loopback UDP, above ESOCK_MMSG_DIRTY_THRESHOLD (dirty reschedule)
%% too, with the argument and state errors.
mmsg() ->
    P = fun(#{port := _} = M) -> M#{port := port}; (X) -> X end,
    Np = fun Np(M) when is_map(M) -> maps:map(fun(_, V) -> Np(P(V)) end, P(M));
             Np(L) when is_list(L) -> [Np(X) || X <- L];
             Np(T) when is_tuple(T) -> list_to_tuple(Np(tuple_to_list(T)));
             Np(X) -> X end,
    R = fun(F) -> Np(norm(try F() catch C:E -> {C, E} end)) end,
    {ok, A} = socket:open(inet, dgram, udp),
    {ok, B} = socket:open(inet, dgram, udp),
    ok = socket:bind(A, loop4()),
    ok = socket:bind(B, loop4()),
    {ok, BA} = socket:sockname(B),
    {ok, AA} = socket:sockname(A),
    Msg = fun(Bin) -> #{addr => BA, iov => [Bin]} end,
    R1 = R(fun() -> socket:sendmmsg(A, [Msg(<<"one">>), Msg(<<"two">>),
                                        #{addr => BA, iov => [<<"thr">>, <<"ee">>]}],
                                    [], infinity) end),
    timer:sleep(50),
    R2 = R(fun() -> socket:recvmmsg(B, 8, 0, 0, [], infinity) end),
    R3 = R(fun() -> socket:recvmmsg(B, 8, 0, 0, [], 0) end),
    R4 = R(fun() -> socket:sendmmsg(A, [Msg(integer_to_binary(I)) || I <- lists:seq(1, 100)],
                                    [], infinity) end),
    timer:sleep(50),
    R5 = R(fun() -> socket:recvmmsg(B, 100, 16, 0, [], infinity) end),
    R6 = [R(F) || F <- [fun() -> socket:sendmmsg(A, [], [], infinity) end,
                        fun() -> socket:sendmmsg(A, [foo], [], infinity) end,
                        fun() -> socket:sendmmsg(A, [#{addr => BA}], [], infinity) end,
                        fun() -> socket:sendmmsg(A, [#{addr => bad, iov => [<<1>>]}], [],
                                                 infinity) end,
                        fun() -> socket:recvmmsg(B, 0, 0, 0, [], 0) end,
                        fun() -> prim_socket:recvmmsg(sref(B), 1 bsl 40, 0, 0, [], zero) end,
                        fun() -> prim_socket:recvmmsg(sref(B), foo, 0, 0, [], zero) end]],
    R7 = R(fun() -> socket:sendto(A, <<"truncated-data">>, BA) end),
    timer:sleep(20),
    R8 = R(fun() -> socket:recvmmsg(B, 4, 4, 0, [trunc], 0) end),
    R9 = R(fun() -> socket:sendmmsg(B, [#{addr => AA, iov => [<<"x">>]}], [], infinity) end),
    timer:sleep(20),
    R10 = R(fun() -> socket:recvmmsg(A, 2, 0, 64, [], 0) end),
    Counters = maps:get(counters, socket:info(B)),
    socket:close(A),
    R11 = [R(fun() -> socket:sendmmsg(A, [Msg(<<"z">>)], [], infinity) end),
           R(fun() -> socket:recvmmsg(A, 1, 0, 0, [], 0) end)],
    socket:close(B),
    {R1, R2, R3, R4, R5, R6, R7, R8, R9, R10, lists:sort(maps:to_list(Counters)), R11}.

%% ---------------------------------------------------------------- optLevels

%% Every compiled-in option (optLevels) read, written with a spread of values and read
%% again, on inet/inet6 stream/dgram and local sockets, plus native get/set and the
%% level/option number errors. tcp congestion is set only from strings: erts reads a
%% binary value past its end (esock_strnlen).
option_table() ->
    R = fun(F) -> norm(try F() catch C:E -> {C, E} end) end,
    Vals = [true, false, 1, 0, -1, 300, 1 bsl 40, abort, #{onoff => true, linger => 2},
            #{onoff => true, linger => -1}, "lo", <<"lo">>, "cubic", default, 64,
            do, want, dont, probe,
            #{multiaddr => {224,0,0,1}, interface => {127,0,0,1}},
            #{multiaddr => {224,0,0,1}, interface => {127,0,0,1}, sourceaddr => {127,0,0,1}},
            #{multiaddr => {16#ff02,0,0,0,0,0,0,1}, interface => 0},
            #{multiaddr => {224,0,0,1}, interface => {127,0,0,1}, mode => include,
              slist => [{127,0,0,1}]},
            null, {127,0,0,1}, any, inet, inet6, lowdelay, cs1,
            #{precedence => flash, tos => mincost}, foo],
    Opts = lists:sort([K || {K, true} <- socket:supports(options)]),
    [begin
         {ok, S} = socket:open(D, T, Pr),
         %% One digest per option keeps the output small; a mismatch names the option.
         PerOpt = [{O, erlang:phash2(
                         {R(fun() -> socket:getopt(S, O) end),
                          [R(fun() -> socket:setopt(S, O, V) end)
                           || O =/= {socket, bindtodevice}, V <- Vals,
                              not (O =:= {tcp, congestion} andalso is_binary(V))],
                          R(fun() -> socket:getopt(S, O) end)})}
                   || O <- Opts],
         N = [R(fun() -> socket:getopt_native(S, {L, N0}, VS) end)
              || {L, N0} <- [{socket, 2}, {ip, 1}, {tcp, 1}, {6, 13}],
                 VS <- [integer, boolean, 4, 0, <<0:64>>, foo]],
         Ns = [R(fun() -> socket:setopt_native(S, {L, N0}, V) end)
               || {L, N0} <- [{socket, 2}, {socket, 7}, {6, 1}],
                  V <- [true, 3, <<1:32/native>>, foo]],
         Bad = [R(fun() -> prim_socket:getopt(sref(S), foo, 1) end),
                R(fun() -> prim_socket:getopt(sref(S), 1 bsl 40, 1) end),
                R(fun() -> prim_socket:setopt(sref(S), 1 bsl 40, 1, 1) end),
                R(fun() -> socket:getopt(S, {socket, 99999}) end)],
         socket:close(S),
         Cl = [R(fun() -> socket:getopt(S, {socket, reuseaddr}) end),
               R(fun() -> socket:setopt(S, {socket, reuseaddr}, true) end)],
         {D, T, PerOpt, N, Ns, Bad, Cl}
     end || {D, T, Pr} <- [{inet, stream, tcp}, {inet, dgram, udp}, {inet6, stream, tcp},
                           {inet6, dgram, udp}, {local, stream, default}]].

%% ---------------------------------------------------------------- control messages

%% recvmsg control messages (ip recvtos/recvttl/pktinfo/origdstaddr, ipv6
%% recvtclass/recvhoplimit/recvpktinfo, socket timestamp, ip recverr from the error queue),
%% sendmsg/sendmmsg control messages (value and data forms, integer and atom types) and
%% the invalid ctrl cases, on loopback UDP.
cmsg() ->
    Np = fun Np(#{sec := _, usec := _} = M) -> M#{sec := sec, usec := usec};
             Np(M) when is_map(M) ->
                 maps:map(fun(port, _) -> port; (_, V) -> Np(V) end, M);
             Np(L) when is_list(L) -> [Np(X) || X <- L];
             Np(T) when is_tuple(T) -> list_to_tuple(Np(tuple_to_list(T)));
             Np(X) -> X end,
    %% The data binary of a timestamp or an address with a port varies: drop it.
    Nd = fun Nd(#{type := Ty, data := _} = M) when Ty =:= timestamp; Ty =:= origdstaddr;
                                                   Ty =:= recverr ->
                 maps:remove(data, M);
             Nd(L) when is_list(L) -> [Nd(X) || X <- L];
             Nd(M) when is_map(M) -> maps:map(fun(_, V) -> Nd(V) end, M);
             Nd(T) when is_tuple(T) -> list_to_tuple(Nd(tuple_to_list(T)));
             Nd(X) -> X end,
    R = fun(F) -> Nd(Np(norm(try F() catch C:E -> {C, E} end))) end,
    Pair = fun(D, Loop) ->
                   {ok, A} = socket:open(D, dgram, udp),
                   {ok, B} = socket:open(D, dgram, udp),
                   ok = socket:bind(A, Loop),
                   ok = socket:bind(B, Loop),
                   {ok, BA} = socket:sockname(B),
                   {A, B, BA}
           end,
    {A4, B4, BA4} = Pair(inet, loop4()),
    Set4 = [R(fun() -> socket:setopt(B4, O, true) end)
            || O <- [{ip, recvtos}, {ip, recvttl}, {ip, pktinfo}, {ip, recvorigdstaddr},
                     {socket, timestamp}]],
    Send4 = fun(Ctrl) ->
                    S = R(fun() -> socket:sendmsg(A4, #{addr => BA4, iov => [<<"m">>],
                                                       ctrl => Ctrl}, infinity) end),
                    Rv = R(fun() -> socket:recvmsg(B4, 0, 0, [], 1000) end),
                    {S, Rv}
            end,
    V4 = [Send4(C) || C <- [[],
                            [#{level => ip, type => tos, value => 16}],
                            [#{level => ip, type => ttl, value => 7}],
                            [#{level => ip, type => tos, value => lowdelay},
                             #{level => ip, type => ttl, value => 9}],
                            [#{level => ip, type => tos, data => <<8:32/native>>}],
                            [#{level => ip, type => 2, data => <<5:32/native>>}],
                            [#{level => ip, type => ttl, data => 3}],
                            [#{level => ip, type => ttl, data => true}],
                            [#{level => socket, type => timestamp,
                               value => #{sec => 1, usec => 2}}]]],
    Bad4 = [R(fun() -> socket:sendmsg(A4, #{addr => BA4, iov => [<<"x">>], ctrl => C},
                                      infinity) end)
            || C <- [[#{level => ip, type => recvtos, value => 1}],
                     [#{level => ip, type => foo, value => 1}],
                     [#{level => ip, type => foo, data => <<1>>}],
                     [#{level => ip, type => ttl, value => 1, data => <<1>>}],
                     [#{level => ip, type => ttl}],
                     [#{type => ttl, value => 1}],
                     [#{level => 99, type => ttl, value => 1}],
                     [#{level => ip, type => ttl, value => foo}],
                     [#{level => ip, type => ttl, data => foo}],
                     [#{level => ip, type => "ttl", value => 1}],
                     [foo],
                     [#{level => ip, type => ttl, data => binary:copy(<<0>>, 4096)}]]],
    %% A small ctrl buffer on each side: ctrunc on receive, no room on send.
    Small = [R(fun() -> socket:setopt(B4, {otp, rcvctrlbuf}, 16) end),
             Send4([]),
             R(fun() -> socket:setopt(B4, {otp, rcvctrlbuf}, 0) end),
             R(fun() -> socket:setopt(A4, {otp, sndctrlbuf}, 20) end),
             Send4([#{level => ip, type => ttl, value => 7}]),
             R(fun() -> socket:setopt(A4, {otp, sndctrlbuf}, 0) end)],
    Mmsg = [R(fun() -> socket:sendmmsg(A4, [#{addr => BA4, iov => [<<"a">>],
                                              ctrl => [#{level => ip, type => ttl,
                                                         value => 11}]},
                                            #{addr => BA4, iov => [<<"b">>]}],
                                       [], infinity) end),
            begin timer:sleep(20), R(fun() -> socket:recvmmsg(B4, 4, 0, 0, [], 0) end) end,
            R(fun() -> socket:sendmmsg(A4, [#{addr => BA4, iov => [<<"c">>],
                                              ctrl => [#{level => ip, type => foo,
                                                         value => 1}]}],
                                       [], infinity) end)],
    [socket:close(S) || S <- [A4, B4]],
    {A6, B6, BA6} = Pair(inet6, loop6()),
    Set6 = [R(fun() -> socket:setopt(B6, O, true) end)
            || O <- [{ipv6, recvtclass}, {ipv6, recvhoplimit}, {ipv6, recvpktinfo}]],
    V6 = [begin
              S = R(fun() -> socket:sendmsg(A6, #{addr => BA6, iov => [<<"m">>], ctrl => C},
                                            infinity) end),
              {S, R(fun() -> socket:recvmsg(B6, 0, 0, [], 1000) end)}
          end || C <- [[],
                       [#{level => ipv6, type => tclass, value => 32}],
                       [#{level => ipv6, type => hoplimit, value => 5}],
                       [#{level => ipv6, type => recvtclass, value => 5}]]],
    [socket:close(S) || S <- [A6, B6]],
    %% ip recverr: an ICMP port unreachable on the error queue.
    {ok, E} = socket:open(inet, dgram, udp),
    ok = socket:bind(E, loop4()),
    {ok, Dead} = socket:open(inet, dgram, udp),
    ok = socket:bind(Dead, loop4()),
    {ok, DeadAddr} = socket:sockname(Dead),
    ok = socket:close(Dead),
    Err = [R(fun() -> socket:setopt(E, {ip, recverr}, true) end),
           R(fun() -> socket:sendto(E, <<"x">>, DeadAddr) end),
           begin timer:sleep(50), R(fun() -> socket:recvmsg(E, 0, 0, [errqueue], 0) end) end],
    socket:close(E),
    {Set4, V4, Bad4, Small, Mmsg, Set6, V6, Err}.

%% esock_close_socket closes the descriptor only when closeOnClose: a socket opened on an
%% fd with dup => false leaves that fd open, a dup'ed one closes only its copy.
fromfd_close() ->
    {ok, A} = socket:open(inet, dgram, udp),
    ok = socket:bind(A, loop4()),
    {ok, Fd} = socket:getopt(A, {otp, fd}),
    %% Without SO_DOMAIN (Darwin) prim_socket_nif.c needs the domain of an fd socket given.
    Domain = case os:type() of
                 {unix, darwin} -> #{domain => inet};
                 _ -> #{}
             end,
    {ok, N} = socket:open(Fd, Domain#{dup => false}),
    {ok, D} = socket:open(Fd, Domain#{dup => true}),
    Types = [maps:get(ctype, socket:info(X)) =:= normal || X <- [A, N, D]],
    C1 = socket:close(N),
    After1 = element(1, socket:sockname(A)),
    C2 = socket:close(D),
    After2 = element(1, socket:sockname(A)),
    ok = socket:close(A),
    {Types, C1, After1, C2, After2}.
