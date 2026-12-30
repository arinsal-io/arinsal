//! Two schedulers whose processes exchange messages do not sleep in the pollset between two
//! messages (`poll_spin.rs`; fixtures/exchange_sleep.erl). `+S 2:2`, so that no idle scheduler can
//! hold the pollset and one of the two has it at each wait; with more schedulers it depends on
//! the start.

use crate::exchange_beside::Fixtures;
use arinsal_etf::OwnedTerm;

/// The longest wait (ns) that the rule calls short: `QUICK_WAKE_NS` of `poll_spin.rs`.
const LIMIT_NS: i64 = 4_000;

/// The windows of 100 round trips that must count for a verdict, and for how long (ms) a start
/// makes windows to get them. A window counts when all its waits ended within the limit and the
/// kernel left both scheduler threads on their cores (fixtures/exchange_sleep.erl).
const ENOUGH: i64 = 100;
const WINDOW_MS: i64 = 3_000;

/// Of the windows that count, the share (1/n) in which no scheduler may have slept in the
/// kernel at all. Seen in 16 starts of 100 windows: 79 to 99 such windows (a spin that ends
/// without an answer is followed by four waits that block); without the spin 0 to 17.
const AWAKE_SHARE: i64 = 2;

/// A scheduler that other programs keep off its core does go to sleep (19 to 33 with 12 busy
/// threads on 4 CPUs), so one start of these must show it; without the spin none does.
const TRIES: usize = 10;

/// The least time (per cent) they sleep when they wait for each other's TCP data: such a wait is
/// not spun for, which would take half as much CPU time again. Seen in 5 starts: 25 to 29, as
/// without the spin (28 to 32); `erl` 27 to 35.
const LEAST_ASLEEP_IO: i64 = 12;

/// The least time (per cent) scheduler 1 sleeps when each answer takes 100 us of work on
/// scheduler 2, after round trips that were answered at once: a spin for such a wait costs 25
/// times the sleep. Seen in 6 starts: 45 to 78, as without the spin (42 to 70); `erl` 23 to 61.
/// With a spin of the full `+sbwt` length, which the answer always ends: 4 to 27.
const LEAST_ASLEEP_LATE: i64 = 40;

const STARTS: usize = 3;

/// Which build of the runtime a test starts.
#[derive(Clone, Copy)]
enum Build {
    /// `target/release/arinsal`, for the tests of how the time is spent: the limits of the rule
    /// are microseconds of optimized code. The unoptimized scheduler takes longer than that
    /// between two messages, so it never spins.
    Release,
    /// The build of the test run, with its assertions, for the tests of what arrives.
    Tested,
}

/// `call` in a node of its own for each of `starts` starts, or until `enough` says so.
fn results(
    build: Build,
    name: &str,
    call: &str,
    starts: usize,
    enough: fn(&OwnedTerm) -> bool,
) -> Vec<OwnedTerm> {
    let fixtures = Fixtures::new(name);
    let flags = ["+S", "2:2"];
    let mut results = Vec::new();
    while results.len() < starts && !results.last().is_some_and(enough) {
        results.push(match build {
            Build::Release => {
                crate::common::eval_once(&Fixtures::release(), &flags, &fixtures.0, call)
                    .unwrap_or_else(|| panic!("arinsal peer failed for {call}"))
            }
            Build::Tested => crate::common::peer_eval_dir(&flags, &fixtures.0, call),
        });
    }
    results
}

/// What the rule promises on any machine: a wait that ended within the limit is not slept
/// through in the kernel. How long the two sleep in all depends on what else the machine does
/// (a scheduler that is kept off its core answers late, and the other is right to sleep), so
/// the sleeps are counted, and only where every wait did end in time. Each start with enough
/// such windows must keep the rule: without the spin there are starts in which most answers
/// come just before the scheduler blocks, and these alone look like a spin. A machine on which
/// no wait ends in time (an emulated one, or one with far more work than cores) cannot show
/// the rule; `poll_spin.rs` tests it there.
#[test]
fn schedulers_that_exchange_messages_stay_awake() {
    let call = format!("exchange_sleep:windows({LIMIT_NS}, {ENOUGH}, {WINDOW_MS})");
    let starts = results(Build::Release, "exchange-sleep", &call, STARTS, |_| false);
    let mut verdicts = 0;
    for start in &starts {
        match start {
            OwnedTerm::Atom(unknown) if unknown == "unknown" => {}
            OwnedTerm::Tuple(window) => {
                let [
                    OwnedTerm::Int(counted),
                    OwnedTerm::Int(_),
                    OwnedTerm::Int(sleeps),
                    OwnedTerm::Int(awake),
                ] = window[..]
                else {
                    panic!("exchange_sleep:windows: {starts:?}");
                };
                if counted < ENOUGH {
                    continue;
                }
                verdicts += 1;
                assert!(
                    awake * AWAKE_SHARE >= counted,
                    "no scheduler slept in only {awake} of {counted} windows of 100 round trips \
                     whose waits all ended within {LIMIT_NS} ns, {sleeps} sleeps in all \
                     ({{counted, made, sleeps, awake}} of each start: {starts:?})"
                );
            }
            other => panic!("exchange_sleep:windows: {other:?}"),
        }
    }
    if verdicts == 0 {
        eprintln!(
            "no verdict: no start had {ENOUGH} windows of 100 round trips whose waits all ended \
             within {LIMIT_NS} ns and whose threads the kernel left on their cores \
             ({{counted, made, sleeps, awake}} or unknown: {starts:?}); poll_spin.rs alone tests \
             the rule here"
        );
    }
}

#[test]
fn a_scheduler_whose_exchange_slowed_down_sleeps() {
    let sleeps =
        |percent: &OwnedTerm| matches!(percent, OwnedTerm::Int(p) if *p >= LEAST_ASLEEP_LATE);
    let asleep = results(
        Build::Release,
        "exchange-sleep-late",
        "exchange_sleep:asleep_late(3000)",
        TRIES,
        sleeps,
    );
    assert!(
        asleep.iter().any(sleeps),
        "time asleep in each start: {asleep:?} %"
    );
}

#[test]
fn schedulers_that_wait_for_io_sleep() {
    let asleep = results(
        Build::Release,
        "exchange-sleep-io",
        "exchange_sleep:asleep_io(20000)",
        STARTS,
        |_| false,
    );
    assert!(
        asleep
            .iter()
            .all(|percent| matches!(percent, OwnedTerm::Int(p) if *p >= LEAST_ASLEEP_IO)),
        "time asleep in each start: {asleep:?} %"
    );
}

/// Data for a socket in active mode whose port waits for a busy scheduler, while the other
/// scheduler waits for an answer and looks at the pollset: all of it arrives, once.
#[test]
fn io_for_a_busy_scheduler_arrives_while_the_other_waits() {
    let bytes = results(
        Build::Tested,
        "exchange-io-late",
        "exchange_sleep:io_late(2000)",
        STARTS,
        |_| false,
    );
    assert!(
        bytes.iter().all(|got| *got == OwnedTerm::Int(4 * 2030)),
        "{bytes:?}"
    );
}

/// The one that spins still watches the pollset.
#[test]
fn io_is_answered_beside_an_exchange() {
    let answered = results(
        Build::Tested,
        "exchange-io",
        "exchange_sleep:io_beside(2000)",
        STARTS,
        |_| false,
    );
    assert!(
        answered
            .iter()
            .all(|ok| *ok == OwnedTerm::Atom("true".into())),
        "{answered:?}"
    );
}
