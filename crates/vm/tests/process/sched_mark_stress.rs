//! Work queued on a run queue while its scheduler looks for work elsewhere, marks the queue empty
//! and goes to sleep is not lost, with a fixed and with a changing number of schedulers online
//! (`try_steal_task`, `end_try_steal_task`, `scheduler_wait`; fixtures/sched_mark_stress.erl).
//!
//! The node of the test is the debug build: its `erts_schedule` and `scheduler_wait` assert that
//! a queue with work is marked non-empty and that a scheduler waits beside an empty queue that is
//! marked empty. A fault in the order of lock, look and mark ends the node there; one that leaves
//! an entry beside a sleeping scheduler ends the program with `{stuck, _}`.

use arinsal_difftest::RefErl;
use arinsal_etf::OwnedTerm;

/// Round trips of each chain: 3 to 8 s for the four starts together.
const TRIPS: u32 = 100_000;

#[test]
fn work_queued_beside_a_scheduler_that_goes_to_sleep_runs() {
    let dir = std::env::temp_dir().join(format!("arinsal-sched-mark-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(&dir).expect("test directory");
    let reference = RefErl::start().expect("erl reference node");
    let beam = reference
        .compile_named(
            "sched_mark_stress",
            include_str!("../fixtures/sched_mark_stress.erl"),
            &[],
        )
        .unwrap_or_else(|error| panic!("compile sched_mark_stress: {error}"));
    drop(reference);
    std::fs::write(dir.join("sched_mark_stress.beam"), beam).expect("write beam");
    let starts = [
        (&["+S", "4:4"][..], false),
        (&["+S", "4:4"][..], true),
        (&["+S", "4:4", "+sub", "true"][..], false),
        (&["+S", "4:4", "+sub", "true"][..], true),
    ];
    let results: Vec<OwnedTerm> = starts
        .iter()
        .map(|(flags, online)| {
            let call = format!("sched_mark_stress:run({TRIPS}, {online})");
            crate::common::peer_eval_dir(flags, &dir, &call)
        })
        .collect();
    drop(std::fs::remove_dir_all(&dir));
    for ((flags, online), result) in starts.iter().zip(&results) {
        assert!(
            matches!(result, OwnedTerm::Atom(ok) if ok == "ok"),
            "{flags:?}, changing schedulers_online: {online}: {result:?}"
        );
    }
}
