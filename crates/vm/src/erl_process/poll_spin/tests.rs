//! The rule and the spin with a clock that the test drives.

use super::*;

/// A wait whose clock and events the test sets.
#[derive(Default)]
struct Script {
    now: u64,
    /// What one round takes, and the yield after each hundred.
    round_ns: u64,
    yield_ns: u64,
    rounds: u32,
    looks: u32,
    clock_reads: u32,
    /// The wait ends so after this many rounds.
    ends: Option<(u32, Spun)>,
    /// The look with this number finds I/O.
    io_at_look: Option<u32>,
}

impl Waiting for Script {
    fn look(&mut self) -> bool {
        self.looks += 1;
        self.io_at_look == Some(self.looks)
    }
    fn rounds(&mut self, rounds: u32) -> Option<Spun> {
        self.rounds += rounds;
        self.now += self.round_ns * u64::from(rounds);
        if rounds == 100 {
            self.now += self.yield_ns;
        }
        self.ends
            .and_then(|(at, how)| (self.rounds >= at).then_some(how))
    }
    fn waited(&mut self) -> u64 {
        self.clock_reads += 1;
        self.now
    }
}

fn ticking() -> Script {
    Script {
        round_ns: 10,
        ..Default::default()
    }
}

const ALL: u32 = 10_000;

fn after(waits: &[(bool, u64)]) -> PollWakes {
    let wakes = PollWakes::default();
    for &(exchange, waited) in waits {
        wakes.poll_ended(exchange, waited);
    }
    wakes
}

const QUICK: (bool, u64) = (true, 2_000);

#[test]
fn the_fifth_wait_of_an_exchange_is_spun_for() {
    for (waits, spin_first) in [(0, false), (3, false), (4, true), (5, true), (300, true)] {
        let wakes = after(&vec![QUICK; waits]);
        assert_eq!(wakes.spin_first(), spin_first, "{waits}");
    }
}

#[test]
fn io_and_a_wait_past_the_limit_start_the_count_again() {
    let last_quick = (true, QUICK_WAKE_NS - 1);
    assert!(after(&[last_quick; 4]).spin_first());
    // The last one: a clock that jumped while the scheduler slept.
    for other in [(false, 2_000), (true, QUICK_WAKE_NS), (true, u64::MAX)] {
        let wakes = after(&[QUICK, QUICK, QUICK, other, QUICK, QUICK, QUICK]);
        assert!(!wakes.spin_first(), "{other:?}");
        wakes.poll_ended(true, 2_000);
        assert!(wakes.spin_first(), "{other:?}");
        // One that comes when the count is complete does so as well.
        wakes.poll_ended(other.0, other.1);
        assert!(!wakes.spin_first(), "{other:?}");
    }
}

#[test]
fn only_an_answer_keeps_the_state() {
    for how in [Spun::Expired, Spun::Woken, Spun::Io] {
        let wakes = after(&[QUICK; 9]);
        (0..1_000).for_each(|_| wakes.spun(Spun::Answered));
        assert!(wakes.spin_first());
        wakes.spun(how);
        (0..3).for_each(|_| wakes.poll_ended(true, 2_000));
        assert!(!wakes.spin_first(), "{how:?}");
        wakes.poll_ended(true, 2_000);
        assert!(wakes.spin_first(), "{how:?}");
    }
}

#[test]
fn a_wake_for_a_port_is_io() {
    let (waiting, port) = (ssi::ERTS_SSI_FLG_WAITING, balance::PORT_BIT);
    assert!(for_a_process(0, 0));
    assert!(for_a_process(0, !port));
    assert!(!for_a_process(0, port));
    assert!(!for_a_process(waiting, 0));
    assert!(!for_a_process(waiting, port));
}

/// What the scheduler's own poll found is I/O, whatever woke the scheduler meanwhile.
#[test]
fn a_poll_that_returned_events_was_not_ended_by_an_exchange() {
    assert_eq!(how_ended(false, true, 10, 2_010), (true, 2_000));
    assert_eq!(how_ended(true, true, 10, 2_010), (false, 2_000));
    assert_eq!(how_ended(false, false, 10, 2_010), (false, 2_000));
    assert_eq!(how_ended(true, false, 10, 2_010), (false, 2_000));
}

/// The four waits that lead to the spin are measured from their beginning to their end.
#[test]
fn a_poll_lasted_from_its_beginning_to_its_end() {
    let wakes = PollWakes::default();
    for (from, now, spin_first) in [
        (0, QUICK_WAKE_NS - 1, false),
        (7_000, 7_000 + QUICK_WAKE_NS - 1, false),
        (u64::MAX - QUICK_WAKE_NS, u64::MAX - 1, false),
        (500, 500, true),
        (500, 500 + QUICK_WAKE_NS, false),
        (500, 501, false),
    ] {
        let (exchange, waited) = how_ended(false, true, from, now);
        wakes.poll_ended(exchange, waited);
        assert_eq!(wakes.spin_first(), spin_first, "{from} to {now}");
    }
}

#[test]
fn an_answer_in_time_costs_one_look_and_no_clock() {
    let mut on = Script {
        ends: Some((20, Spun::Answered)),
        ..ticking()
    };
    assert_eq!(spin(&mut on, ALL), Spun::Answered);
    assert_eq!((on.looks, on.clock_reads), (1, 0));
}

/// The clock is read after each hundred rounds, which take 1 to 9,999 ns here.
#[test]
fn a_spin_ends_with_the_first_look_at_the_clock_past_the_limit() {
    for (round_ns, stretches) in [
        (1, 40),
        (10, 4),
        (13, 4),
        (14, 3),
        (39, 2),
        (40, 1),
        (99, 1),
    ] {
        let mut on = Script {
            round_ns,
            ..Default::default()
        };
        assert_eq!(spin(&mut on, ALL), Spun::Expired);
        assert_eq!(
            (on.rounds, on.looks, on.clock_reads),
            (100 * stretches, stretches, stretches),
            "{round_ns}"
        );
    }
}

#[test]
fn a_spin_ends_with_what_wakes_the_scheduler() {
    for how in [Spun::Answered, Spun::Woken] {
        let mut on = Script {
            ends: Some((230, how)),
            ..ticking()
        };
        assert_eq!(spin(&mut on, ALL), how);
        assert_eq!(on.rounds, 300);
    }
}

#[test]
fn io_is_looked_for_at_the_start_and_after_each_yield() {
    for look in 1..5 {
        let mut on = Script {
            io_at_look: Some(look),
            ..ticking()
        };
        assert_eq!(spin(&mut on, ALL), Spun::Io);
        assert_eq!((on.looks, on.rounds), (look, 100 * (look - 1)));
    }
}

#[test]
fn a_yield_that_lost_the_core_ends_the_spin() {
    let mut on = Script {
        yield_ns: 700_000,
        ..ticking()
    };
    assert_eq!(spin(&mut on, ALL), Spun::Expired);
    assert_eq!(on.rounds, 100);
}

/// With a clock that stands still the number of rounds ends the spin, as in the other schedulers.
#[test]
fn a_clock_that_stands_still_does_not_make_the_spin_endless() {
    for rounds in [1, 99, 100, 101, ALL] {
        let mut on = Script::default();
        assert_eq!(spin(&mut on, rounds), Spun::Expired);
        assert_eq!(on.rounds, rounds);
    }
}

#[test]
fn a_clock_that_jumps_ends_the_spin() {
    let mut on = Script {
        round_ns: u64::MAX / 100,
        ..Default::default()
    };
    assert_eq!(spin(&mut on, ALL), Spun::Expired);
    assert_eq!(on.clock_reads, 1);
}
