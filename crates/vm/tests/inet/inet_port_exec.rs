//! The shorter ways a port operation runs and the cases that take the ordinary one, against
//! OTP 29.1.1: immediate calls, signals that only change the port's lists, and input events of
//! an idle port (docs/runtime/immediate-port-calls.md, docs/runtime/port-input-slot.md).

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::{VecHeap, from_owned};

fn compare(case: &str) {
    let reference = RefErl::start().expect("start OTP reference");
    let source = include_str!("inet_port_exec.erl");
    let beam = reference
        .compile_named("inet_port_exec", source, &[])
        .expect("compile the fixture");
    reference
        .load("inet_port_exec", &beam)
        .expect("load the fixture");
    let args = [OwnedTerm::atom(case)];
    let expected = reference.call("inet_port_exec", "run", &args);
    assert!(matches!(expected, CallResult::Ok(_)), "OTP: {expected:?}");
    let mut vm = crate::common::node();
    let mut heap = VecHeap::new();
    let arg = from_owned(&args[0], &mut heap).expect("case name");
    crate::common::load_fresh(&mut vm, &beam);
    let actual = vm
        .eval_scheduled("inet_port_exec", "run", &[arg], 4)
        .expect("run the fixture");
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

macro_rules! cases {
    ($($test:ident => $case:literal,)*) => {$(
        #[test]
        fn $test() {
            compare($case);
        }
    )*};
}

cases! {
    profiled_port_is_active_once_per_operation => "profiled",
    traced_port_list_signals_match_erts => "traced_lists",
    untraced_port_list_signals_match_erts => "untraced_lists",
    port_signals_after_close_match_erts => "exiting_port",
    port_input_is_traced_as_ready_input => "input_traced",
    port_input_keeps_order_behind_other_tasks => "input_and_tasks",
    port_closes_with_an_input_event_under_way => "input_then_close",
    passive_port_keeps_data_of_a_cancelled_input_event => "input_deselected",
    partial_vectored_send_queues_the_rest => "partial_send",
    vectored_send_errors_match_erts => "send_errors",
    received_data_has_the_form_the_socket_asks_for => "received_data",
    short_and_long_commands_match_erts => "send_shapes",
    commands_behind_a_queue_keep_their_data => "send_shapes_queued",
    commands_of_a_traced_port_match_erts => "send_shapes_traced",
    commands_to_a_busy_port_keep_their_data => "send_shapes_busy",
    list_signals_of_a_traced_caller_match_erts => "caller_traced_lists",
    list_signals_of_a_profiled_caller_match_erts => "caller_profiled_lists",
    local_terms_are_read_back_or_refused => "local_terms",
}
