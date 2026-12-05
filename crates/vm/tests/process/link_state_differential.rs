use arinsal_difftest::{CallResult, RefErl};

const SOURCE: &str = r#"
-module(link_state_diff).
-export([run/0, peer/0]).

peer() ->
    receive
        {ping, From} -> From ! pong, peer();
        {link_peers, From, Peers} ->
            [true = link(Peer) || Peer <- Peers],
            true = link(From, [priority]),
            From ! linked,
            peer();
        stop -> ok
    end.

sync(T) ->
    T ! {ping, self()},
    receive pong -> ok after 2000 -> erlang:error(sync_timeout) end.

both(P, T) ->
    {has_link(erts_debug:get_internal_state({link_list, P}), T),
     has_link(erts_debug:get_internal_state({link_list, T}), P)}.

has_link(Links, Pid) ->
    lists:any(fun
        ({erl_link, process, Other, linked, _}) -> Other =:= Pid;
        (_) -> false
    end, Links).

run() ->
    _ = erts_debug:set_internal_state(available_internal_state, true),
    P = self(),
    T = spawn(link_state_diff, peer, []),
    true = link(T),
    true = link(T),
    sync(T),
    Twice = both(P, T),
    {links, I1} = process_info(P, links),
    true = unlink(T),
    true = link(T, [priority]),
    sync(T),
    Relinked = both(P, T),
    {priority_messages, HasPriority} = process_info(P, priority_messages),
    true = unlink(T),
    true = unlink(T),
    sync(T),
    Unlinked = both(P, T),
    {links, I2} = process_info(P, links),
    {priority_messages, NoPriority} = process_info(P, priority_messages),
    true = link(T),
    true = unlink(T),
    true = link(T),
    true = unlink(T),
    sync(T),
    Flapped = both(P, T),
    T ! stop,
    Mref = monitor(process, T),
    receive {'DOWN', Mref, _, _, _} -> ok end,
    NoProcError = try link(T) catch error:LinkError -> LinkError end,
    true = unlink(T),
    process_flag(trap_exit, true),
    true = link(T),
    NoProc = receive {'EXIT', T, R} -> R after 2000 -> timeout end,
    Peers = [spawn(link_state_diff, peer, []) || _ <- lists:seq(1, 8)],
    [true = link(Peer) || Peer <- Peers],
    [true = link(Peer) || Peer <- lists:reverse(Peers)],
    [sync(Peer) || Peer <- Peers],
    TreeLinked = [both(P, Peer) || Peer <- Peers],
    [true = unlink(Peer) || Peer <- Peers],
    [sync(Peer) || Peer <- Peers],
    TreeUnlinked = [both(P, Peer) || Peer <- Peers],
    Receiver = spawn(link_state_diff, peer, []),
    Receiver ! {link_peers, P, Peers},
    receive linked -> ok after 2000 -> erlang:error(link_timeout) end,
    ReceiverLinked = both(P, Receiver),
    {priority_messages, ReceiverPriority} = process_info(Receiver, priority_messages),
    true = unlink(Receiver),
    sync(Receiver),
    ReceiverUnlinked = both(P, Receiver),
    {priority_messages, ReceiverNoPriority} = process_info(Receiver, priority_messages),
    Remaining = [both(Receiver, Peer) || Peer <- Peers],
    Receiver ! stop,
    [Peer ! stop || Peer <- Peers],
    {Twice, lists:member(T, I1), Relinked, HasPriority, Unlinked, NoPriority,
     lists:member(T, I2), Flapped,
     NoProcError, NoProc, TreeLinked, TreeUnlinked,
     ReceiverLinked, ReceiverPriority, ReceiverUnlinked, ReceiverNoPriority, Remaining}.
"#;

#[test]
fn link_state_matches_erts() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping link state differential");
        return;
    };
    let beam = reference
        .compile_named("link_state_diff", SOURCE, &[])
        .expect("compile link state differential");
    reference
        .load("link_state_diff", &beam)
        .expect("load link state differential");
    let expected = reference.call("link_state_diff", "run", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load link state differential");
    let actual = vm
        .eval_scheduled("link_state_diff", "run", &[], 2)
        .expect("run link state differential")
        .term;
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual), "link state");
}
