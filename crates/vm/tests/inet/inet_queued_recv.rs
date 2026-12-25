//! A receive in the driver's queue while the socket's mode changes, a send times out or the
//! peer closes (docs/runtime/inet-port-protocol.md). `erl` 29.1.1 loses the receive or the
//! socket in each of these cases, so what is expected is written down here; only `quiet`, where
//! no receive is queued, is compared with it.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::{VecHeap, from_owned};

const SOURCE: &str = include_str!("inet_queued_recv.erl");

fn run(case: &str) -> (RefErl, CallResult) {
    let reference = RefErl::start().expect("start OTP reference");
    let beam = reference
        .compile_named("inet_queued_recv", SOURCE, &[])
        .expect("compile the fixture");
    reference
        .load("inet_queued_recv", &beam)
        .expect("load the fixture");
    let mut vm = crate::common::node();
    let mut heap = VecHeap::new();
    let arg = from_owned(&OwnedTerm::atom(case), &mut heap).expect("case name");
    crate::common::load_fresh(&mut vm, &beam);
    let actual = vm
        .eval_scheduled("inet_queued_recv", "run", &[arg], 4)
        .expect("run the fixture");
    (reference, CallResult::Ok(actual.term))
}

fn expect(case: &str, expected: &str) {
    let (reference, actual) = run(case);
    let expected = reference.eval(expected).expect("the expected term");
    similar_asserts::assert_eq!(CallResult::Ok(expected), actual);
}

macro_rules! cases {
    ($($test:ident: $case:literal => $expected:literal,)*) => {$(
        #[test]
        fn $test() {
            expect($case, $expected);
        }
    )*};
}

cases! {
    a_failed_udp_receive_leaves_no_timer: "udp_stale_timer" =>
        "{{error,econnrefused},waits}",
    a_failed_udp_receive_does_not_stop_an_active_socket: "udp_stale_timer_active" =>
        "{{error,econnrefused},{udp,<<\"one\">>},{udp,<<\"two\">>}}",
    a_udp_receive_timeout_does_not_stop_an_active_socket: "udp_active" =>
        "{{error,timeout},{udp,<<\"one\">>}}",
    a_tcp_receive_timeout_does_not_stop_an_active_socket: "tcp_active" =>
        "{{error,timeout},{tcp,<<\"one\">>}}",
    active_once_leaves_the_tcp_receive_waiting: "tcp_once" =>
        "{{tcp,<<\"one\">>},{error,timeout},{tcp,<<\"two\">>},{ok,<<\"three\">>},{error,timeout}}",
    an_active_count_leaves_the_tcp_receive_waiting: "tcp_count" =>
        "{{tcp,<<\"a\">>},{tcp,<<\"b\">>},tcp_passive,{ok,<<\"c\">>},{ok,<<\"d\">>}}",
    active_once_leaves_the_udp_receive_waiting: "udp_once" =>
        "{{udp,<<\"one\">>},{error,timeout},{udp,<<\"two\">>},<<\"three\">>,{error,timeout}}",
    active_on_and_off_leaves_the_tcp_receive_waiting: "tcp_on_off" =>
        "{{ok,<<\"one\">>},{error,timeout}}",
    active_on_and_off_leaves_the_udp_receive_waiting: "udp_on_off" =>
        "{<<\"one\">>,{error,timeout}}",
    a_zero_timeout_leaves_no_length: "tcp_zero_timeout" =>
        "{{error,timeout},{ok,<<\"0123456789\">>}}",
    an_active_socket_gets_what_a_receive_collected: "tcp_buffered" =>
        "{{tcp,<<\"0123456789\">>},{tcp,<<\"abc\">>},{error,closed}}",
    a_waiting_receive_keeps_its_length: "tcp_length" =>
        "{{tcp,<<\"ab\">>},true,{ok,<<\"cdefg\">>},{ok,<<\"hijk\">>}}",
    a_waiting_receive_gets_the_next_packet_of_the_same_read: "tcp_packets" =>
        "{{tcp,<<\"one\\n\">>},{ok,<<\"two\\n\">>},{ok,<<\"three\\n\">>}}",
    a_peer_close_ends_the_receive_of_an_active_socket: "tcp_peer_closed" =>
        "[{tcp_closed,{error,closed}},{tcp_closed,{error,closed}}]",
    a_reset_ends_the_receive_of_an_active_socket: "tcp_reset" =>
        "{{tcp_error,econnreset},tcp_closed,{error,econnreset}}",
    a_send_timeout_that_closes_ends_the_receive: "send_timeout_close" =>
        "[{{error,timeout},{error,closed}},{{error,timeout},{error,closed}}]",
    a_send_timeout_that_closes_ends_the_receive_of_an_active_socket: "send_timeout_close_active" =>
        "{{error,timeout},{error,closed}}",
}

#[test]
fn modes_without_a_queued_receive_match_erts() {
    let (reference, actual) = run("quiet");
    let expected = reference.call("inet_queued_recv", "run", &[OwnedTerm::atom("quiet")]);
    similar_asserts::assert_eq!(expected, actual);
}
