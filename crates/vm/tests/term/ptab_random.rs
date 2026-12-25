//! Random use of an identifier table (`arinsal_term::ptab`) from many threads: elements enter
//! and leave, are looked up and listed, while release passes give back the memory of its slots
//! and of the ring of identifiers (docs/runtime/resident-memory.md).
//!
//! The rules hold for every order the threads can run in: an identifier is handed out once, and
//! after it the next one of its slot; an element stays in its slot until its owner takes it out;
//! a slot names an element of its own; no slot and no identifier is lost, also when the table is
//! full most of the time and an identifier is taken as soon as it is back. The order of the
//! identifiers of a slot holds for the ring only: in the search `+P legacy` and `+Q legacy` ask
//! for, a creator that stops between reading `last_data` and taking a slot goes on from an old
//! value and may hand out an identifier again, there as in erts.
//!
//! By hand, for as long as wanted, with a new seed per round:
//!
//! ```text
//! SEED=1 SECONDS=2700 cargo nextest run --release -p arinsal_vm --test term \
//!     random_use_of_a_table_for_long --run-ignored only --no-capture
//! ```

use super::unit_ptab::{delete, release, table};
use crate::interrupt::{Interrupted, with_interruptions};
use arinsal_term::Term;
use arinsal_term::ptab::{ErtsPTab, ErtsPTabElementCommon, with_element_common};
use similar_asserts::assert_eq;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

struct Element {
    common: *mut ErtsPTabElementCommon,
    data: u64,
}

// SAFETY: the element is a heap block its holder alone deletes and frees.
unsafe impl Send for Element {}

struct Run {
    table: ErtsPTab,
    legacy: bool,
    /// The identifier data last handed out for each slot, plus one; 0 before the first.
    last: Vec<AtomicU64>,
    /// Identifier data (plus one) others look up.
    board: Vec<AtomicU64>,
    full: AtomicUsize,
    found: AtomicUsize,
    gone: AtomicUsize,
}

fn id(table: &ErtsPTab, data: u64) -> Term {
    Term::pid_from_pixdata(table.r.o.data2pixdata(data))
}

/// The identifier of the element in the slot of `data`, as a lookup reads it.
fn in_slot(table: &ErtsPTab, data: u64) -> Option<Term> {
    let slot = table.erts_ptab_pix2intptr(table.r.o.data2pix(data));
    with_element_common(slot, table.r.o.invalid_element(), |common| {
        common.map(|common| common.id())
    })
}

impl Run {
    fn enter(&self) -> Option<Element> {
        let common = Box::into_raw(Box::new(ErtsPTabElementCommon::new()));
        let mut data = None;
        let init = |d| {
            data = Some(d);
            // SAFETY: the element is still unpublished.
            unsafe { ErtsPTabElementCommon::init_id(common, id(&self.table, d).tagged_word()) };
        };
        // SAFETY: the element is ours until it is deleted.
        let entered = unsafe { self.table.erts_ptab_new_element(common, init) };
        assert_eq!(entered, data.is_some());
        let Some(data) = data else {
            self.full.fetch_add(1, Ordering::Relaxed);
            // SAFETY: the table did not take the element.
            drop(unsafe { Box::from_raw(common) });
            return None;
        };
        let size = self.last.len() as u64;
        let pix = self.table.r.o.data2pix(data) as usize;
        let before = self.last[pix].swap(data + 1, Ordering::Relaxed);
        if !self.legacy {
            // The ring starts with the first `size` identifiers.
            let next = if before == 0 {
                data % size
            } else {
                before - 1 + size
            };
            assert_eq!(data, next, "identifier of slot {pix}");
        }
        let element = Element { common, data };
        self.holds(&element);
        Some(element)
    }

    fn holds(&self, element: &Element) {
        let slot = self
            .table
            .erts_ptab_pix2intptr(self.table.r.o.data2pix(element.data));
        assert_eq!(
            slot.load(Ordering::Relaxed),
            element.common.cast(),
            "slot of the live identifier {}",
            element.data
        );
    }

    /// Take the element out; its memory goes to `retired`, as lookups may still read it.
    fn leave(&self, element: Element, retired: &mut Vec<Element>) {
        self.holds(&element);
        delete(&self.table, element.data);
        retired.push(element);
    }

    /// Look up what others entered: the slot holds the element of the identifier, a later one
    /// of the same slot, or none.
    fn look_up(&self, ix: usize) {
        let data = self.board[ix].load(Ordering::Acquire);
        if data == 0 {
            return;
        }
        let data = data - 1;
        match in_slot(&self.table, data) {
            None => self.gone.fetch_add(1, Ordering::Relaxed),
            Some(found) => {
                let later = self.table.erts_ptab_id2data(found);
                assert_eq!(
                    self.table.r.o.data2pix(later),
                    self.table.r.o.data2pix(data)
                );
                assert!(
                    self.legacy || later >= data,
                    "{later} in the slot of {data} came before it"
                );
                self.found.fetch_add(1, Ordering::Relaxed)
            }
        };
    }

    /// Every slot names an element of its own; how many there are.
    fn list(&self) -> usize {
        let mut seen = 0;
        let _list = self.table.list().write();
        self.table
            .scan_ptab_list_locked(0, u32::MAX, |id: Term, _started| {
                let data = self.table.erts_ptab_id2data(id);
                assert_eq!(in_slot(&self.table, data), Some(id));
                seen += 1;
            });
        seen
    }
}

fn random_round(seed: u64, steps: u32) -> [usize; 3] {
    const THREADS: usize = 4;
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state >> 20
    };
    let size = [1_u32 << 10, 1 << 13, 1 << 14, 1 << 16][next() as usize % 4];
    let legacy = next().is_multiple_of(4);
    // Elements each thread holds: few, or so many that the table is full time and again.
    let few = next().is_multiple_of(2);
    let most = if few { 90 } else { size as usize / THREADS + 8 };
    eprintln!("seed {seed}: {size} slots, legacy {legacy}, up to {most} elements a thread");
    let run = &Run {
        table: table(size, legacy),
        legacy,
        last: (0..size).map(|_| AtomicU64::new(0)).collect(),
        board: (0..64).map(|_| AtomicU64::new(0)).collect(),
        full: AtomicUsize::new(0),
        found: AtomicUsize::new(0),
        gone: AtomicUsize::new(0),
    };
    let mut held: Vec<Vec<Element>> = (0..THREADS).map(|_| Vec::new()).collect();
    for phase in 0..4 {
        let done = &AtomicBool::new(false);
        let mut retired = Vec::new();
        std::thread::scope(|scope| {
            let workers: Vec<_> = held
                .drain(..)
                .map(|mut live| {
                    let mut state = next() | 1;
                    scope.spawn(move || {
                        let mut below = |below: usize| {
                            state ^= state << 13;
                            state ^= state >> 7;
                            state ^= state << 17;
                            (state >> 20) as usize % below
                        };
                        let mut retired = Vec::new();
                        let _interrupted = Interrupted::here();
                        for _ in 0..steps {
                            let op = below(16);
                            if live.is_empty() || live.len() < most && op < 8 {
                                if let Some(element) = run.enter() {
                                    let at = &run.board[below(64)];
                                    at.store(element.data + 1, Ordering::Release);
                                    live.push(element);
                                }
                            } else if op < 14 {
                                let element = live.swap_remove(below(live.len()));
                                run.leave(element, &mut retired);
                            } else {
                                run.holds(&live[below(live.len())]);
                                run.look_up(below(64));
                            }
                        }
                        // Every second phase starts with an almost empty table.
                        if phase % 2 == 0 {
                            for element in live.drain(..) {
                                run.leave(element, &mut retired);
                            }
                        }
                        (live, retired)
                    })
                })
                .collect();
            let passes = scope.spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    release(&run.table);
                }
            });
            let lists = scope.spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    assert!(run.list() <= size as usize);
                    std::thread::sleep(Duration::from_micros(200));
                }
            });
            let ended: Vec<_> = workers.into_iter().map(|worker| worker.join()).collect();
            done.store(true, Ordering::Relaxed);
            for (live, mut out) in ended.into_iter().map(Result::unwrap) {
                held.push(live);
                retired.append(&mut out);
            }
            passes.join().unwrap();
            lists.join().unwrap();
        });
        let live: usize = held.iter().map(Vec::len).sum();
        assert_eq!((run.table.erts_ptab_count(), run.list()), (live, live));
        for element in held.iter().flatten() {
            run.holds(element);
        }
        for element in retired {
            // SAFETY: no thread looks at the table now, which holds the element no more.
            drop(unsafe { Box::from_raw(element.common) });
        }
    }
    // Every slot can be used, once.
    let mut rest: Vec<_> = held.into_iter().flatten().collect();
    while let Some(element) = run.enter() {
        rest.push(element);
    }
    assert_eq!((rest.len(), run.list()), (size as usize, size as usize));
    let mut retired = Vec::new();
    for element in rest {
        run.leave(element, &mut retired);
    }
    release(&run.table);
    assert_eq!((run.table.erts_ptab_count(), run.list()), (0, 0));
    for element in retired {
        // SAFETY: as above.
        drop(unsafe { Box::from_raw(element.common) });
    }
    [&run.full, &run.found, &run.gone].map(|n| n.load(Ordering::Relaxed))
}

#[test]
fn random_use_of_a_table() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut seen = [0; 3];
    let ((), stops) = with_interruptions(Duration::from_micros(50), || {
        for seed in 1..=16 {
            let round = random_round(seed, 40_000);
            for (sum, n) in seen.iter_mut().zip(round) {
                *sum += n;
            }
        }
    });
    eprintln!("{stops} stops, [refused by a full table, found, gone]: {seen:?}");
    assert!(stops > 100, "{stops} stops");
    assert!(seen.iter().all(|&n| n > 100), "{seen:?}");
}

#[test]
#[ignore = "long run by hand, see the module"]
fn random_use_of_a_table_for_long() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let number = |name: &str, default| {
        std::env::var(name).map_or(default, |value| value.parse::<u64>().unwrap())
    };
    let seed = number("SEED", 1).wrapping_mul(1_000_000);
    let end = Instant::now() + Duration::from_secs(number("SECONDS", 600));
    let mut rounds = 0;
    let ((), stops) = with_interruptions(Duration::from_micros(50), || {
        while Instant::now() < end {
            random_round(seed + rounds, 100_000);
            rounds += 1;
        }
    });
    eprintln!("{rounds} rounds, {stops} stops");
}
