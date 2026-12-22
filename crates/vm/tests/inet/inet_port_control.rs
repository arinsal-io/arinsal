//! `port_control/3` and `port_command/3` against OTP 29.1.1: all forms of data and replies,
//! immediate and queued calls, and what tracing and `system_monitor` see
//! (docs/runtime/immediate-port-calls.md).

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::{VecHeap, from_owned};

fn compare(case: &str) {
    let reference = RefErl::start().expect("start OTP reference");
    let source = include_str!("inet_port_control.erl");
    let beam = reference
        .compile_named("inet_port_control", source, &[])
        .expect("compile the fixture");
    reference
        .load("inet_port_control", &beam)
        .expect("load the fixture");
    let args = [OwnedTerm::atom(case)];
    let expected = reference.call("inet_port_control", "run", &args);
    assert!(matches!(expected, CallResult::Ok(_)), "OTP: {expected:?}");
    let mut vm = crate::common::node();
    let mut heap = VecHeap::new();
    let arg = from_owned(&args[0], &mut heap).expect("case name");
    crate::common::load_fresh(&mut vm, &beam);
    let actual = vm
        .eval_scheduled("inet_port_control", "run", &[arg], 4)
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
    control_data_forms_match_erts => "control_data",
    control_replies_match_erts => "control_replies",
    controls_of_a_busy_port_are_queued => "control_queued",
    only_a_queued_control_is_a_long_schedule_of_the_port => "control_long_schedule",
    port_command_options_match_erts => "command_options",
}
