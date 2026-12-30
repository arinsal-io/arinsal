%% What the links and monitors of a process, a port and a connection look like from the outside:
%% process_info/2, port_info/2, erts_debug:get_internal_state/1.
-module(links_monitors_shown).
-export([names/0, old_ids/0, lists/0, port_memory/0, dump_of_exiting/0]).

%% A name may belong to the other kind, or to nobody: the monitor shows whatever has the name.
names() ->
    {Pid, Port} = {spawn(fun wait/0), port()},
    register(lm_pid, Pid),
    register(lm_port, Port),
    R = [{Type, What, fresh(fun() -> named(Type, What, How) end)}
         || How <- [down, demonitor, alias],
            {Type, What} <- [{T, W} || T <- [process, port], N <- [lm_pid, lm_port, lm_nobody], W <- [N, {N, node()}]]],
    %% and the process ends while the DOWN is on its way
    [fresh(fun() -> monitor(T, N), exit(gone) end) || T <- [process, port], N <- [lm_pid, lm_port, lm_nobody]],
    R.

named(Type, What, How) ->
    Ref = monitor(Type, What, case How of alias -> [{alias, explicit_unalias}]; _ -> [] end),
    Shown = process_info(self(), monitors),
    case How of
        demonitor -> {Shown, demonitor(Ref, [flush, info]) , process_info(self(), monitors)};
        _ -> {Shown, receive {'DOWN', Ref, T, Object, Why} -> {T, name(Object), Why} after 100 -> alive end}
    end.

%% A pid and a port of an earlier life of this node with the same number.
old_ids() ->
    Id = fun(Tag, Pad) -> binary_to_term(<<131, Tag, 119, 13, "nonode@nohost", 77:32, 0:Pad, 9:32>>) end,
    {OldPid, OldPort} = {Id(88, 32), Id(89, 0)},
    Name = fun(X) when X =:= OldPid -> old_pid; (X) when X =:= OldPort -> old_port; (X) -> X end,
    Links = fun() -> {links, L} = process_info(self(), links), lists:map(Name, L) end,
    [fresh(fun() ->
         process_flag(trap_exit, true),
         [link(X) || X <- Order],
         Both = Links(),
         unlink(OldPid),  %% erl itself uses freed memory in the unlink of the old port
         {Both, Links()}
     end) || Order <- [[OldPid, OldPort], [OldPort, OldPid]]]
    ++ [fresh(fun() -> monitor(Type, X), {monitors, [{K, E}]} = process_info(self(), monitors), {K, Name(E)} end)
        || {Type, X} <- [{process, OldPid}, {port, OldPort}]].

%% Every type of link and monitor, of processes that are held, of a port and of no connection.
lists() ->
    erts_debug:set_internal_state(available_internal_state, true),
    Me = self(),
    Port = port(),
    Seen = spawn(fun wait/0),
    catch unregister(lm_seen),
    register(lm_seen, Seen),
    P = spawn(fun() ->
        link(Port), link(Seen),
        monitor(process, Seen), monitor(process, lm_seen), monitor(port, Port, [{tag, x}]),
        monitor(time_offset, clock_service),
        net_kernel:monitor_nodes(true), net_kernel:monitor_nodes(true),
        erlang:suspend_process(Seen),
        Me ! ready, wait()
    end),
    receive ready -> ok end,
    Q = spawn(fun() -> erlang:suspend_process(P), Me ! ready, wait() end),
    receive ready -> ok end,
    Names = #{P => p, Q => q, Seen => seen, Port => port, Me => me},
    [{Item, Who, shown(erts_debug:get_internal_state({Item, X}), Names)}
     || {Item, Who, X} <- [{link_list, p, P}, {link_list, seen, Seen}, {link_list, port, Port},
                           {monitor_list, p, P}, {monitor_list, seen, Seen}, {monitor_list, q, Q},
                           {link_list, node, 'nobody@nowhere'}, {monitor_list, node, 'nobody@nowhere'}]]
    ++ [bad(Item, X) || Item <- [link_list, monitor_list], X <- [17, not_a_node]].

bad(Item, X) -> try erts_debug:get_internal_state({Item, X}) catch C:R -> {C, R} end.
shown(L, Names) when is_list(L) -> lists:sort([shown1(T, Names) || T <- L]);
shown(X, _) -> X.
shown1({erl_link, Type, Other, State, Id}, Names) -> {Type, maps:get(Other, Names, Other), State, is_integer(Id)};
shown1({erl_monitor, Type, Dir, Ref, Other, Extra}, Names) ->
    {Type, Dir, case is_reference(Ref) of true -> ref; _ -> maps:get(Ref, Names, Ref) end, maps:get(Other, Names, Other), Extra}.

%% The last link or monitor that the walk visits counts, with its name and its tag.
port_memory() ->
    [begin
         Port = port(),
         catch unregister(lm_memory),
         register(lm_memory, Port),
         Me = self(),
         P = spawn(fun() -> Make(Port), Me ! made, wait() end),
         receive made -> ok end,
         {memory, With} = erlang:port_info(Port, memory),
         exit(P, kill),
         With - alone()
     end || Make <- [fun(_) -> ok end, fun(X) -> link(X) end, fun(X) -> monitor(port, X) end,
                     fun(_) -> monitor(port, lm_memory) end,
                     fun(X) -> monitor(port, X, [{tag, {a, [long, tag], <<"with a binary">>}}]) end]].
alone() ->
    {memory, M} = erlang:port_info(port(), memory), M.

%% A process of low priority ends at the priority of a request that another one sent it, while its
%% place in the queue of the low ones is still there. It has the data of its exit in the word of its
%% initial module; erl prints that word as a term and crashes.
dump_of_exiting() ->
    Kill = fun Kill() ->
        P = spawn_opt(fun wait/0, [{priority, low}]),
        exit(P, {a, reason}),  %% not an immediate: the exit blocks the release of literals
        _ = process_info(P, [links, messages]),
        Kill()
    end,
    Killers = [spawn(Kill) || _ <- lists:seq(1, 2 * erlang:system_info(schedulers_online))],
    process_flag(priority, high),
    End = erlang:monotonic_time(millisecond) + 2000,
    Print = fun Print(N) ->
        nomatch = binary:match(erlang:system_info(procs), <<"Spawned as: <">>),
        case erlang:monotonic_time(millisecond) < End of true -> Print(N + 1); false -> N end
    end,
    true = Print(0) > 0,
    [exit(K, kill) || K <- Killers],
    ok.

port() -> P = open_port({spawn_driver, "tcp_inet"}, [binary]), unlink(P), P.
wait() -> receive stop -> ok end.
name(X) when is_pid(X) -> pid;
name(X) when is_port(X) -> port;
name(X) -> X.
fresh(F) ->
    Me = self(),
    {P, M} = spawn_monitor(fun() -> Me ! {self(), F()} end),
    receive {P, X} -> demonitor(M, [flush]), X; {'DOWN', M, _, _, Why} -> {ended, Why} end.
