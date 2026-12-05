use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use similar_asserts::assert_eq;

const MODULE: &str = "port_closing_ptab";
const SOURCE: &str = r#"
-module(port_closing_ptab).
-export([exit_signal/0, close_message/0]).

exit_signal() ->
    {_Port, Observed} = closing(shutdown, fun(P) -> exit(P, shutdown) end),
    Observed.

close_message() ->
    {Port, Observed} = closing(normal, fun(P) -> P ! {self(), close} end),
    Removed = receive {Port, closed} -> not lists:member(Port, erlang:ports())
              after 5000 -> error(port_did_not_terminate)
              end,
    {Observed, Removed}.

closing(Reason, ClosePort) ->
    process_flag(trap_exit, true),
    Cmd = "trap 'kill \"$reader_wait\"; exec cat >/dev/null' USR1; "
          "sleep 30 & reader_wait=$!; printf ready; wait \"$reader_wait\"",
    P = open_port({spawn_executable, "/bin/sh"}, [binary, {args, ["-c", Cmd]}]),
    {os_pid, Child} = erlang:port_info(P, os_pid),
    try
        receive {P, {data, <<"ready">>}} -> ok
        after 5000 -> error(child_not_ready)
        end,
        true = port_command(P, binary:copy(<<0>>, 2*1024*1024)),
        {queue_size, Queued} = erlang:port_info(P, queue_size),
        true = Queued > 0,
        Ref = monitor(port, P),
        ClosePort(P),
        receive {'DOWN', Ref, port, P, Reason} -> ok
        after 5000 -> error(exit_not_delivered)
        end,
        Listed = lists:member(P, erlang:ports()),
        Info = erlang:port_info(P),
        Close = try erlang:port_close(P) catch error:Error -> Error end,
        receive {P, closed} -> error(closed_during_flush) after 0 -> ok end,
        {P, {Listed, is_list(Info),
             is_list(Info) andalso proplists:get_value(links, Info) =:= [],
             is_list(Info) andalso proplists:get_value(os_pid, Info) =:= Child,
             erlang:port_info(P, queue_size) =:= {queue_size, Queued}, Close}}
    after
        os:cmd("kill -USR1 " ++ integer_to_list(Child))
    end.
"#;

#[test]
fn port_closing_ptab_matches_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let atom = |name: &str| OwnedTerm::Atom(name.into());
    let closing = OwnedTerm::Tuple(vec![
        atom("true"),
        atom("true"),
        atom("true"),
        atom("true"),
        atom("true"),
        atom("badarg"),
    ]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    for (function, result) in [
        ("exit_signal", closing.clone()),
        (
            "close_message",
            OwnedTerm::Tuple(vec![closing, atom("true")]),
        ),
    ] {
        let expected = match reference.call(MODULE, function, &[]) {
            CallResult::Ok(value) => value,
            other => panic!("{function} failed on OTP: {other:?}"),
        };
        assert_eq!(expected, result, "{function} on OTP");
        let actual = vm.eval_scheduled(MODULE, function, &[], 2).unwrap();
        assert_eq!(actual.term, expected, "{function} on Arinsal");
    }
}
