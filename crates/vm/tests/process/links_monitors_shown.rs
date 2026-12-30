//! What links and monitors look like from the outside, against `erl`: process_info/2, port_info/2,
//! erts_debug:get_internal_state/1 and the list of all processes.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;

const MODULE: &str = "links_monitors_shown";

fn compiled(reference: &RefErl) -> Vec<u8> {
    let source = include_str!("links_monitors_shown.erl");
    reference
        .compile_named(MODULE, source, &[])
        .expect("compile links_monitors_shown")
}

/// `function` gives the same in both runtimes; `erl` answers with something that holds `sample`.
fn same_as_erl(function: &str, sample: &str) {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping links_monitors_shown:{function}");
        return;
    };
    let beam = compiled(&reference);
    reference.load(MODULE, &beam).expect("load the module");
    let expected = reference.call(MODULE, function, &[]);
    let text = format!("{expected:?}");
    assert!(
        matches!(expected, CallResult::Ok(_)) && text.contains(sample),
        "erl: {text}"
    );
    let actual = crate::common::peer_eval(&[], &[&beam], &format!("{MODULE}:{function}()"));
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual), "{function}");
}

/// The name of a port given to `monitor(process, _)` and the reverse, a name that nobody has, by
/// atom and by `{Name, Node}`: shown before the `DOWN`, then the `DOWN`, a demonitor or an exit.
#[test]
fn a_monitor_by_name_shows_what_has_the_name() {
    same_as_erl("names", "lm_nobody");
}

/// A pid and a port of an earlier life of this node with the same number are two links.
#[test]
fn links_of_an_old_pid_and_an_old_port_are_two() {
    same_as_erl("old_ids", "old_port");
}

/// All types of `erl_link` and `erl_monitor`, also of a process that another one holds suspended.
#[test]
fn internal_state_lists_every_link_and_monitor() {
    same_as_erl("lists", "time_offset");
}

/// `port_info(P, memory)` counts the name and the tag of a monitor.
#[test]
fn port_memory_counts_the_last_monitor_visited() {
    same_as_erl("port_memory", "80");
}

/// `erl` itself crashes here, so it is not asked.
#[test]
fn all_processes_are_printed_while_some_end() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping links_monitors_shown:dump_of_exiting");
        return;
    };
    let beam = compiled(&reference);
    let done = crate::common::peer_eval(
        &["+S", "4"],
        &[&beam],
        "links_monitors_shown:dump_of_exiting()",
    );
    assert_eq!(done, OwnedTerm::atom("ok"));
}
