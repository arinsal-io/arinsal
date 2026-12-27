//! No scheduler sleeps on beside full run queues (`end_try_steal_task`; fixtures/sched_asleep.erl).
//! `erl` 29.1.1 can fail this, more often the fewer CPUs its schedulers share: the scheduler it
//! leaves asleep is found by neither `wake_scheduler_on_empty_runq` nor, with `+sub true`, by
//! emigration, until an entry of its own queue wakes it.

use arinsal_difftest::RefErl;
use arinsal_etf::OwnedTerm;

/// The least use (per cent) of a scheduler while the others have processes waiting. Seen in 12
/// starts: 92 to 97; in 20 starts of the release build with 16 CPUs at a load of 50 to 95: 77 to
/// 94. Without the second `empty_runq` 0 to 35 in 10 of 20 starts.
const LEAST_USE: i64 = 60;

/// Whether a scheduler falls asleep is decided soon after the start, so each start is a new try.
const STARTS: usize = 6;

/// The round trips (per cent) that a process may make on another scheduler than the bound one it
/// takes turns with. Seen: 0 and 1; 10 to 12 when `+sub true` moves it away and it is stolen back.
const MOST_AWAY: i64 = 5;

/// `call` in a node of its own for each start, with `+S 4:4 +sub true`.
fn starts(name: &str, call: &str) -> Vec<i64> {
    let dir = std::env::temp_dir().join(format!("arinsal-{name}-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(&dir).expect("test directory");
    let reference = RefErl::start().expect("erl reference node");
    let beam = reference
        .compile_named(
            "sched_asleep",
            include_str!("../fixtures/sched_asleep.erl"),
            &[],
        )
        .unwrap_or_else(|error| panic!("compile sched_asleep: {error}"));
    drop(reference);
    std::fs::write(dir.join("sched_asleep.beam"), beam).expect("write beam");
    let flags = ["+S", "4:4", "+sub", "true"];
    let percent = (0..STARTS)
        .map(|_| match crate::common::peer_eval_dir(&flags, &dir, call) {
            OwnedTerm::Int(percent) => percent,
            other => panic!("{call}: {other:?}"),
        })
        .collect();
    drop(std::fs::remove_dir_all(&dir));
    percent
}

#[test]
fn no_scheduler_sleeps_beside_waiting_processes() {
    let use_of_laziest = starts("sched-asleep", "sched_asleep:asleep(1000)");
    assert!(
        use_of_laziest.iter().all(|&percent| percent >= LEAST_USE),
        "least use of a scheduler in each start: {use_of_laziest:?} %"
    );
}

/// `takes_turns_with_waker` (wake_affinity.rs): `+sub true` does not separate the two.
#[test]
fn processes_that_take_turns_stay_on_one_scheduler() {
    let away = starts("sched-turns", "sched_asleep:turns(200000)");
    assert!(
        away.iter().all(|&percent| percent <= MOST_AWAY),
        "round trips on another scheduler in each start: {away:?} %"
    );
}
