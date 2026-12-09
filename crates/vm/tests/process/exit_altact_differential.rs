//! A process that exits with an alias message it has not handled yet drops it: the
//! `ERTS_SIG_Q_OP_ALTACT_MSG` signal still in its signal queue is `erts_cleanup_messages` in the
//! exit signal walk (erl_proc_sig_queue.c, erts_proc_sig_handle_exit), as are NIF select and
//! persistent monitor messages. A node that accepted connections set up and taken down in a
//! loop (process_SUITE spawn_request_link_parent_exit_nodedown) aborted here: a connection
//! setup process exited with the `inet_gethost_native` reply to its alias still queued.

use crate::common::EvalError;
use arinsal_difftest::{CallResult, CompareMode, RefErl, compare};
use arinsal_etf::OwnedTerm;
use arinsal_term::{Term, global_atoms};

const MODULE: &str = "exit_altact";
const CASES: &[&str] = &[
    "self_alias",
    "self_alias_reply",
    "self_alias_off_heap",
    "self_alias_large",
    "self_priority_alias",
    "monitor_alias",
    "spinning_receiver",
    "spinning_receiver_off_heap",
];

const SOURCE: &str = r#"-module(exit_altact).
-export([run/1]).

%% The fun sends to its own alias and exits before it receives: the alias message is still a
%% signal in its queue when it exits.
down(Fun) ->
    {P, M} = spawn_monitor(Fun),
    receive {'DOWN', M, process, P, R} -> R after 5000 -> timeout end.

%% Another process sends to the alias while the owner spins without receiving, and the owner
%% exits as soon as it sees the flag set after the send, before it handles the signal.
spinning(MsgqData) ->
    Tester = self(),
    T = ets:new(senyal, [public]),
    Results =
        [begin
             {P, M} = spawn_monitor(
                        fun() ->
                                process_flag(message_queue_data, MsgqData),
                                A = alias(),
                                Tester ! {alias, self(), A},
                                spin(T, erlang:monotonic_time(millisecond) + 5000),
                                exit(adeu)
                        end),
             receive
                 {alias, P, A} ->
                     A ! {hola, lists:seq(1, N rem 50)},
                     true = ets:insert(T, {go})
             after 5000 -> no_alias
             end,
             receive
                 {'DOWN', M, process, P, Reason} ->
                     true = ets:delete(T, go),
                     Reason
             after 5000 -> timeout
             end
         end || N <- lists:seq(1, 200)],
    true = ets:delete(T),
    lists:usort(Results).

spin(T, Deadline) ->
    case ets:member(T, go) orelse erlang:monotonic_time(millisecond) > Deadline of
        true -> ok;
        false -> spin(T, Deadline)
    end.

run(self_alias) ->
    down(fun() -> A = alias(), A ! hola, exit(adeu) end);
run(self_alias_reply) ->
    down(fun() -> A = alias([reply]), A ! hola, exit(adeu) end);
run(self_alias_off_heap) ->
    down(fun() ->
                 process_flag(message_queue_data, off_heap),
                 A = alias(),
                 A ! {hola, lists:seq(1, 100)},
                 exit(adeu)
         end);
run(self_alias_large) ->
    down(fun() -> A = alias(), A ! {<<"Grüße"/utf8>>, lists:seq(1, 10000)}, exit(adeu) end);
run(self_priority_alias) ->
    down(fun() ->
                 A = alias([priority]),
                 erlang:send(A, hola, [priority]),
                 A ! adeu,
                 exit(adeu)
         end);
run(monitor_alias) ->
    Target = spawn(fun() -> receive stop -> ok after 5000 -> ok end end),
    R = down(fun() ->
                     M = monitor(process, Target, [{alias, explicit_unalias}]),
                     M ! hola,
                     error(adeu)
             end),
    Target ! stop,
    element(1, R);
run(spinning_receiver) ->
    spinning(on_heap);
run(spinning_receiver_off_heap) ->
    spinning(off_heap).
"#;

#[test]
fn exit_with_unhandled_alias_message_matches_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1");
    let beam = reference
        .compile_named(MODULE, SOURCE, &[])
        .expect("compile exit_altact");
    reference.load(MODULE, &beam).expect("load into erl");
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load into arinsal");
    for case in CASES {
        let expected = reference.call(MODULE, "run", &[OwnedTerm::Atom((*case).into())]);
        let arg = Term::atom(global_atoms().intern(case).unwrap());
        for workers in [1, 4] {
            let actual = match vm.eval_scheduled(MODULE, "run", &[arg], workers) {
                Ok(outcome) => CallResult::Ok(outcome.term),
                Err(EvalError::Raised(raised)) => CallResult::Exception {
                    class: format!("{:?}", raised.class).to_lowercase(),
                    reason: raised.reason,
                    stack_top: Some(raised.stack),
                },
                Err(error) => CallResult::TransportError(error.to_string()),
            };
            compare(&expected, &actual, CompareMode::Exact).unwrap_or_else(|diff| {
                panic!("{MODULE}:run({case}) differs with {workers} schedulers: {diff}")
            });
        }
    }
}
