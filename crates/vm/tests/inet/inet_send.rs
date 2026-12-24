//! `prim_inet:send/3` as one operation, and as its steps when something observes them, against
//! OTP 29.1.1 (docs/runtime/inet-send.md).

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::{VecHeap, from_owned};
use similar_asserts::assert_eq;

fn load(reference: &RefErl) -> Vec<u8> {
    let beam = reference
        .compile_named("inet_send", include_str!("inet_send.erl"), &[])
        .expect("compile the fixture");
    reference.load("inet_send", &beam).expect("load");
    beam
}

fn on_arinsal(beam: &[u8], arg: &OwnedTerm) -> OwnedTerm {
    let mut vm = crate::common::node();
    let mut heap = VecHeap::new();
    let arg = from_owned(arg, &mut heap).expect("the case");
    crate::common::load_fresh(&mut vm, beam);
    vm.eval_scheduled("inet_send", "run", &[arg], 4)
        .expect("run the fixture")
        .term
}

fn on_erts(reference: &RefErl, arg: OwnedTerm) -> OwnedTerm {
    match reference.call("inet_send", "run", &[arg]) {
        CallResult::Ok(term) => term,
        other => panic!("OTP: {other:?}"),
    }
}

/// Both nodes give the same term, and the case ran to its end.
fn compare_arg(reference: &RefErl, arg: &OwnedTerm) {
    let beam = load(reference);
    let expected = on_erts(reference, arg.clone());
    let failed = [OwnedTerm::atom("timeout"), OwnedTerm::atom("down")];
    assert!(
        !failed.contains(&expected)
            && !matches!(&expected, OwnedTerm::Tuple(t) if t.first() == failed.last()),
        "OTP: {expected:?}"
    );
    assert_eq!(expected, on_arinsal(&beam, arg));
}

macro_rules! cases {
    ($($test:ident => $case:literal,)*) => {$(
        #[test]
        fn $test() {
            let reference = RefErl::start().expect("start OTP reference");
            compare_arg(&reference, &OwnedTerm::atom($case));
        }
    )*};
}

cases! {
    a_send_gives_the_result_and_the_bytes_of_erts => "results",
    bad_data_and_options_fail_as_in_erts => "bad_arguments",
    a_closed_or_reset_socket_answers_as_in_erts => "closed",
    the_exit_signal_of_a_failed_send_comes_before_its_result => "linked_exit",
    the_messages_of_a_port_a_send_ends_come_before_its_result => "active_exit",
    a_partial_write_queues_the_rest_and_later_sends_wait => "partial",
    socket_options_apply_to_the_send => "options",
    messages_like_the_answer_stay_in_the_queue => "mailbox",
    signals_to_the_port_before_a_send_are_done_first => "signal_order",
    an_exit_signal_before_the_send_ends_the_caller => "exit_order",
    a_traced_caller_reports_the_steps => "process_trace",
    a_traced_port_reports_the_command_and_the_answer => "port_trace",
    traced_functions_of_the_send_are_called => "call_trace",
    counted_functions_of_the_send_are_counted => "call_count",
    saved_calls_are_those_of_the_steps => "saved_calls",
    a_sequential_trace_sees_the_send => "seq_trace",
    a_long_message_queue_is_reported_in_the_send => "system_monitor",
    the_counters_of_the_port_and_socket_grow_as_in_erts => "counters",
    a_send_takes_one_reference => "references",
    sends_of_several_processes_stay_whole_and_in_order => "shared",
    a_datagram_socket_is_sent_to_by_the_steps => "datagram",
}

fn tuple(items: Vec<OwnedTerm>) -> OwnedTerm {
    OwnedTerm::tuple(items)
}

fn atom(name: &str) -> OwnedTerm {
    OwnedTerm::atom(name)
}

/// The steps run whenever something could see them, and one operation runs otherwise, again as
/// soon as the observer is gone.
#[test]
fn an_observed_send_runs_the_steps() {
    let reference = RefErl::start().expect("start OTP reference");
    let beam = load(&reference);
    let (steps, one) = (atom("steps"), atom("one_operation"));
    let mut expected = vec![
        tuple(vec![atom("plain"), one.clone()]),
        tuple(vec![atom("options"), steps.clone()]),
    ];
    for observer in [
        "trace_send",
        "trace_receive",
        "trace_call",
        "trace_running",
        "trace_port",
        "count_send",
        "count_monitor",
        "time_command",
        "meta",
        "last_calls",
        "seq_trace",
        "long_message_queue",
        "session",
        "session_function",
        "parallelism",
        "profile",
    ] {
        let ways = tuple(vec![steps.clone(), one.clone()]);
        expected.push(tuple(vec![atom(observer), ways]));
    }
    let ways = tuple(vec![one.clone(), one]);
    let seen = expected
        .iter()
        .position(|e| matches!(e, OwnedTerm::Tuple(t) if t[0] == atom("long_message_queue")));
    let below = tuple(vec![atom("below_the_limit"), ways.clone()]);
    expected.insert(seen.expect("the case") + 1, below);
    expected.push(tuple(vec![atom("queued"), ways]));
    expected.push(tuple(vec![atom("behind_a_queue"), steps]));
    assert_eq!(OwnedTerm::list(expected), on_arinsal(&beam, &atom("paths")));
}

/// A send costs the reductions of its steps, never more than in erts, and a process that only
/// sends is scheduled out.
#[test]
fn a_send_costs_the_reductions_of_its_steps() {
    let reference = RefErl::start().expect("start OTP reference");
    let beam = load(&reference);
    let pair = |term: OwnedTerm| match &term {
        OwnedTerm::Tuple(items) => match items.as_slice() {
            [OwnedTerm::Int(one), OwnedTerm::Int(steps)] => (*one, *steps),
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    };
    let erts = pair(on_erts(&reference, atom("reductions")));
    let ours = pair(on_arinsal(&beam, &atom("reductions")));
    assert_eq!(ours.0, ours.1);
    // The reply reaches the caller directly, without the trap in `port_command/3` for it.
    assert_eq!(erts.0, ours.0 + 1);
}

#[test]
fn a_sending_process_is_preempted() {
    let reference = RefErl::start().expect("start OTP reference");
    let beam = load(&reference);
    let yes = || atom("true");
    assert_eq!(
        tuple(vec![atom("one_operation"), yes(), yes()]),
        on_arinsal(&beam, &atom("preempted"))
    );
}

/// The release's `prim_inet`, compiled with `from` replaced by `to` in its source.
fn changed_prim_inet(from: &str, to: &str) -> OwnedTerm {
    changed_preloaded("prim_inet", from, to)
}

/// The same for any preloaded `module`.
fn changed_preloaded(module: &str, from: &str, to: &str) -> OwnedTerm {
    let otp = concat!(env!("CARGO_MANIFEST_DIR"), "/../../third_party/otp");
    let source = std::fs::read_to_string(format!("{otp}/erts/preloaded/src/{module}.erl"))
        .expect("the source of the module");
    assert_eq!(1, source.matches(from).count(), "{from}");
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("{module}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create the scratch directory");
    let file = dir.join(format!("{module}.erl"));
    std::fs::write(&file, source.replace(from, to)).expect("write the source");
    let compiled = std::process::Command::new("erlc")
        .args(["-I", &format!("{otp}/lib/kernel/src")])
        .args(["-I", &format!("{otp}/lib/kernel/include")])
        .arg("-o")
        .arg(&dir)
        .arg(&file)
        .output()
        .expect("run erlc");
    assert!(compiled.status.success(), "{compiled:?}");
    let beam = std::fs::read(file.with_extension("beam")).expect("the compiled module");
    drop(std::fs::remove_dir_all(&dir));
    OwnedTerm::Binary(beam)
}

/// A `prim_inet` whose `send/4` returns something else, as a user's own may, is loaded as it is and
/// called as in erts; the release's one is sent by one operation again once it is back.
#[test]
fn a_changed_prim_inet_runs_its_own_send() {
    let reference = RefErl::start().expect("start OTP reference");
    let changed = changed_prim_inet(
        "[flush]),\n                    Status;",
        "[flush]),\n                    {mine, Status};",
    );
    let run = tuple(vec![atom("own_module"), changed.clone()]);
    compare_arg(&reference, &run);

    let beam = load(&reference);
    let paths = tuple(vec![atom("other_module_paths"), changed]);
    assert_eq!(
        tuple(vec![
            atom("one_operation"),
            tuple(vec![atom("steps"), tuple(vec![atom("mine"), atom("ok")])])
        ]),
        on_arinsal(&beam, &paths)
    );
}

/// Compiled again from its unchanged source, `prim_inet` is still the release's: only the code
/// counts, not the file it came from.
#[test]
fn a_rebuilt_prim_inet_sends_by_one_operation() {
    let reference = RefErl::start().expect("start OTP reference");
    let rebuilt = changed_prim_inet("-module(prim_inet).", "-module(prim_inet). ");
    let beam = load(&reference);
    let paths = tuple(vec![atom("other_module_paths"), rebuilt]);
    assert_eq!(
        tuple(vec![
            atom("one_operation"),
            tuple(vec![atom("one_operation"), atom("ok")])
        ]),
        on_arinsal(&beam, &paths)
    );
}

/// A module that counts coverage runs the steps, so that `send/4` is counted.
#[test]
fn a_prim_inet_with_coverage_counts_its_send() {
    let reference = RefErl::start().expect("start OTP reference");
    let shipped = changed_prim_inet("-module(prim_inet).", "-module(prim_inet). ");
    compare_arg(&reference, &tuple(vec![atom("covered"), shipped]));
}

/// The `port_command/3` of a user's `erlang` is called by every send, as in erts.
#[test]
fn a_replaced_port_command_is_called() {
    let reference = RefErl::start().expect("start OTP reference");
    let changed = changed_preloaded(
        "erlang",
        "port_command(Port, Data, Flags) ->\n",
        "port_command(Port, Data, Flags) ->\n    erlang:put(port_command, Flags),\n",
    );
    compare_arg(&reference, &tuple(vec![atom("own_erlang"), changed]));
}
