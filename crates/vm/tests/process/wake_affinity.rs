//! Placement of woken processes and ports (beyond erts, docs/runtime/wake-affinity.md;
//! fixtures/wake_affinity.erl): each rule of `erl_process/wake_affinity.rs` in 100 rounds on a
//! node of its own, and progress under scheduler changes. `erl` places by the home run queue
//! only, so the expected values are the documented rules, not erl's.

use arinsal_difftest::RefErl;
use arinsal_etf::OwnedTerm;

/// Rounds (of 100) that must follow the rule: balancing may move a process between two rounds,
/// and more often when the machine is overloaded (59 seen). Without the rule a round fails by
/// design. How long a scheduler waits for a core does not matter: only the queue a process is
/// put on decides where it can run (fixtures/wake_affinity.erl).
const RULE_HOLDS: i64 = 40;

/// The same with one queue in use and the others empty: there is nothing to balance (100 seen
/// with 0, 1 and 4 busy threads per core; at most 80 without the rule).
const IDLE_RULE_HOLDS: i64 = 90;

fn run(schedulers: &str, function: &str) -> i64 {
    let dir = std::env::temp_dir().join(format!(
        "arinsal-wake-affinity-{function}-{}",
        std::process::id()
    ));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(&dir).expect("test directory");
    let reference = RefErl::start().expect("erl reference node");
    let beam = reference
        .compile_named(
            "wake_affinity",
            include_str!("../fixtures/wake_affinity.erl"),
            &[],
        )
        .unwrap_or_else(|error| panic!("compile wake_affinity: {error}"));
    drop(reference);
    std::fs::write(dir.join("wake_affinity.beam"), beam).expect("write beam");
    // Compaction of load (+scl) would leave the second scheduler inactive.
    let flags = ["+S", schedulers, "+scl", "false"];
    let result = crate::common::peer_eval_dir(&flags, &dir, &format!("wake_affinity:{function}()"));
    drop(std::fs::remove_dir_all(&dir));
    match result {
        OwnedTerm::Int(rounds) => rounds,
        other => panic!("{function}: {other:?}"),
    }
}

#[track_caller]
fn assert_rounds(schedulers: &str, function: &str, holds: i64) {
    let rounds = run(schedulers, function);
    assert!(rounds >= holds, "{function}: {rounds} of 100 rounds");
}

#[track_caller]
fn assert_rule(schedulers: &str, function: &str) {
    assert_rounds(schedulers, function, RULE_HOLDS);
}

#[test]
fn wake_short_run_follows_the_waker() {
    assert_rule("2:2", "short_run");
}

#[test]
fn wake_long_run_joins_the_shorter_queue() {
    assert_rule("2:2", "long_run");
}

#[test]
fn wake_run_of_several_slices_is_long() {
    assert_rule("2:2", "long_last_slice");
}

#[test]
fn wake_by_a_process_with_queued_messages_stays_home() {
    assert_rule("2:2", "busy_waker");
}

#[test]
fn wake_with_idle_home_scheduler_stays_home() {
    assert_rounds("2:2", "idle_home", IDLE_RULE_HOLDS);
}

#[test]
fn wake_bound_process_stays_on_its_scheduler() {
    assert_eq!(run("2:2", "bound"), 100);
}

#[test]
fn wake_port_input_runs_where_its_process_runs() {
    assert_rule("2:2", "port");
}

/// Three idle schedulers each get the process that lives there: none waits in the queue of the
/// scheduler that woke them.
#[test]
fn wake_burst_spreads_over_the_schedulers() {
    assert_rounds("4:4", "burst", IDLE_RULE_HOLDS);
}

/// No wakeup is lost, and message order holds, while schedulers go offline and online,
/// multi-scheduling is blocked and processes bind and unbind.
#[test]
fn wake_chains_progress_while_schedulers_change() {
    assert_eq!(run("4:4", "churn"), 24);
}
