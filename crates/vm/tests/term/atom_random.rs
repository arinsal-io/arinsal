//! Atoms made and looked up on many threads while the index of their names grows
//! (docs/runtime/atom-lookup.md): schedulers read it without a lock, a thread that is no
//! scheduler under `atom_read_lock`, and a vector a growth replaced is freed behind their backs.
//!
//! A name has one atom for ever and for all threads, an atom one name, and a name nobody made
//! has none.

use crate::interrupt::{Interrupted, with_interruptions};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc, erts_free};
use arinsal_term::{Atom, AtomTable};
use arinsal_vm::nif_test_support::{run_on_scheduler, start_test_schedulers};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::time::Duration;

const SCHEDULERS: usize = 4;
/// Schedulers that only look up.
const SEARCHERS: usize = 3;
/// Names of a round: the first vector holds 16384 atoms, so the index grows three times.
const NAMES: usize = 150_000;

struct Run {
    table: AtomTable,
    /// The atom of each name plus one, once a thread has it.
    atoms: Vec<AtomicU32>,
    /// Names below it exist or are being made.
    front: AtomicUsize,
    missed: AtomicUsize,
    found: AtomicUsize,
}

/// Names of every length class of the hash; `n` is in the head, the middle or the tail.
fn name(round: u64, n: usize) -> String {
    match n % 4 {
        0 => format!("n{n:x}"),
        1 => format!("r{round}_{n}_a name longer than sixteen bytes"),
        2 => format!("a prefix many names share, {n}"),
        _ => format!("{n:09}é"),
    }
}

impl Run {
    fn agree(&self, n: usize, name: &str, atom: Atom) {
        let known = self.atoms[n].swap(atom.0 + 1, Ordering::AcqRel);
        assert!(
            known == 0 || known == atom.0 + 1,
            "{name}: atom {} and {}",
            known - 1,
            atom.0
        );
        assert_eq!(self.table.text(atom), name);
    }

    /// Nothing but searches for atoms that are there, by a thread that stands still time and
    /// again: in the middle of one most of the time, and so when a growth replaces the vector.
    fn search(&self, round: u64) {
        let front = self.front.load(Ordering::Relaxed);
        let made: Vec<_> = (front.saturating_sub(12)..front)
            .map(|n| (name(round, n), self.atoms[n].load(Ordering::Acquire)))
            .filter(|&(_, atom)| atom != 0)
            .collect();
        let _interrupted = Interrupted::here();
        for _ in 0..200 {
            for (name, atom) in &made {
                assert_eq!(self.table.get(name).map(|a| a.0 + 1), Some(*atom), "{name}");
            }
        }
    }

    /// Make the next names and look up old and coming ones.
    fn steps(&self, round: u64, state: &mut u64, steps: usize) {
        for _ in 0..steps {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            let random = (*state >> 20) as usize;
            let front = self.front.load(Ordering::Relaxed);
            if random.is_multiple_of(3) && front < NAMES {
                // Others make the same name at the same time.
                let n = (front + random / 3 % 3).min(NAMES - 1);
                let name = name(round, n);
                self.agree(n, &name, self.table.intern(&name).unwrap());
                self.front.fetch_max(n + 1, Ordering::Relaxed);
                continue;
            }
            let n = random / 3 % (front + 200).min(NAMES);
            let name = name(round, n);
            let made = self.atoms[n].load(Ordering::Acquire);
            match self.table.get(&name) {
                Some(atom) => {
                    self.agree(n, &name, atom);
                    self.found.fetch_add(1, Ordering::Relaxed);
                }
                None => {
                    assert_eq!(made, 0, "{name} is gone");
                    self.missed.fetch_add(1, Ordering::Relaxed);
                }
            }
            if random.is_multiple_of(16) {
                assert_eq!(self.table.get(&format!("never {random}")), None);
            }
        }
    }
}

/// Take blocks as large as the vectors are and fill them: a vector freed while a thread still
/// searches it leads that thread out of it.
fn wipe_freed_memory() {
    for places in [1 << 14, 1 << 15, 1 << 16, 1 << 17] {
        let size = (places + 1) * size_of::<u64>();
        let block = erts_alloc(ErtsAlcType::ATOM_TABLE, size);
        // SAFETY: the block has `size` bytes and is ours.
        unsafe { block.write_bytes(0xff, size) };
        erts_free(ErtsAlcType::ATOM_TABLE, block);
    }
}

#[test]
fn atoms_made_while_the_index_grows() {
    start_test_schedulers(SCHEDULERS);
    let ((), stops) = with_interruptions(Duration::from_micros(100), rounds);
    assert!(stops > 100, "{stops} stops");
}

fn rounds() {
    let seconds = std::env::var("SECONDS").map_or(0, |value| value.parse().unwrap());
    let end = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    let mut round = 0;
    // One round; by hand with SECONDS=1200 in the environment as many as fit.
    while round == 0 || std::time::Instant::now() < end {
        round += 1;
        let table = AtomTable::new(1 << 18);
        let old = table.len();
        let run = Arc::new(Run {
            table,
            atoms: (0..NAMES).map(|_| AtomicU32::new(0)).collect(),
            front: AtomicUsize::new(0),
            missed: AtomicUsize::new(0),
            found: AtomicUsize::new(0),
        });
        let threads: Vec<_> = (0..SCHEDULERS + 2)
            .map(|thread| {
                let run = Arc::clone(&run);
                std::thread::spawn(move || {
                    let mut state =
                        (round * 8 + thread as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                    while run.front.load(Ordering::Relaxed) < NAMES {
                        if thread < SCHEDULERS {
                            // Short jobs: thread progress passes between them.
                            let run = Arc::clone(&run);
                            state = run_on_scheduler(thread + 1, move || {
                                if thread < SEARCHERS {
                                    run.search(round);
                                } else {
                                    run.steps(round, &mut state, 100);
                                }
                                state
                            });
                        } else {
                            run.steps(round, &mut state, 100);
                        }
                    }
                })
            })
            .collect();
        while !threads.iter().all(|thread| thread.is_finished()) {
            wipe_freed_memory();
            std::thread::sleep(Duration::from_micros(200));
        }
        for thread in threads {
            thread.join().unwrap();
        }
        // Every atom counted belongs to one name.
        let mut atoms: Vec<u32> = Vec::new();
        for (n, atom) in run.atoms.iter().enumerate() {
            let atom = atom.load(Ordering::Relaxed);
            let found = run.table.get(&name(round, n)).map_or(0, |atom| atom.0 + 1);
            assert_eq!(found, atom, "{}", name(round, n));
            atoms.extend((atom != 0).then_some(atom));
        }
        let made = atoms.len();
        atoms.sort_unstable();
        atoms.dedup();
        assert_eq!((atoms.len(), run.table.len() - old), (made, made));
        assert!(
            old + made > 1 << 16,
            "{old} and {made} atoms: too few growths"
        );
        let looked = [&run.found, &run.missed].map(|n| n.load(Ordering::Relaxed));
        assert!(looked.iter().all(|&n| n > 1000), "{looked:?}");
    }
}
