//! Beyond erts: exit-storm control of tier-2 regions.
//!
//! Every region owns one [`TrapCounters`] block. The region's entry adds one to its entry word, and
//! each exit stub of a failed test (a speculation, a typed loop head's entry test, an overflow or
//! non-small arithmetic operand) adds one to the word of its re-execution point: one `inc qword
//! [mem]` from generated code, no call and no lock. Planned exits (reduction checks, heap checks,
//! uncovered operations, raises) are not traps and count nothing. A loop that builds a list front
//! to back also counts the erts frames it elided: those its loop end completes or returns itself,
//! and those its exits to the baseline rebuild (one `add qword [mem], reg` per loop end or rebuild,
//! not per frame).
//!
//! The decision is taken off the hot path, when a schedule-out sample of the function reaches
//! the scheduler's tier-2 aux work: over a window of [`TRAP_WINDOW`] entries, a region whose
//! traps exceed one in [`TRAP_RATIO`] entries, or whose exits rebuilt more elided frames than
//! its loop completed, is a storm. A storm unlinks the region and recompiles the function with
//! the next lower [`Speculation`]; a storm of a region that assumes nothing unlinks it for good.
// Anchors: HotSpot `share/runtime/deoptimization.cpp` (Deoptimization::uncommon_trap_inner:
// per-site trap counts in the MDO, PerBytecodeTrapLimit / PerMethodTrapLimit, make_not_entrant
// and recompile without the failing speculation), `share/opto/compile.cpp`
// (Compile::too_many_recompiles: a method recompiled past its limit stays in the interpreter);
// Graal `OptimisticOptimizations.java` (each kind of speculation disabled per method after
// deopts).

use std::sync::atomic::{AtomicU64, Ordering};

/// Entries per decision window.
pub const TRAP_WINDOW: u64 = 1024;
/// A region whose traps exceed `entries / TRAP_RATIO` over a window is a storm.
pub const TRAP_RATIO: u64 = 8;

/// Word index of the entry counter.
const ENTRIES: usize = 0;
/// Word indices of the erts frames a loop that builds a list front to back elided and completed
/// inside the region, and of those its exits rebuilt.
const FRAMES_KEPT: usize = 1;
const FRAMES_REBUILT: usize = 2;
/// First per-re-execution-point trap word.
const FIRST_EXIT: usize = 3;

/// The trap counters of one region, written by its generated code. Owned by the region and
/// retired with its memory, since a process may still run the unlinked region until its
/// scheduler makes thread progress.
pub struct TrapCounters {
    words: Box<[AtomicU64]>,
}

impl TrapCounters {
    /// Counters for a region with `reexecs` re-execution points.
    pub fn new(reexecs: usize) -> Self {
        Self {
            words: (0..FIRST_EXIT + reexecs)
                .map(|_| AtomicU64::new(0))
                .collect(),
        }
    }

    /// Address of the entry counter.
    pub fn entries_addr(&self) -> usize {
        self.words[ENTRIES].as_ptr() as usize
    }

    /// Address of the trap counter of re-execution point `reexec`.
    pub fn exit_addr(&self, reexec: usize) -> usize {
        self.words[FIRST_EXIT + reexec].as_ptr() as usize
    }

    /// Address of the count of elided frames the region's loop completed.
    pub fn frames_kept_addr(&self) -> usize {
        self.words[FRAMES_KEPT].as_ptr() as usize
    }

    /// Address of the count of elided frames the region's exits rebuilt.
    pub fn frames_rebuilt_addr(&self) -> usize {
        self.words[FRAMES_REBUILT].as_ptr() as usize
    }

    /// Elided frames completed and rebuilt so far.
    pub fn frames(&self) -> (u64, u64) {
        (
            self.words[FRAMES_KEPT].load(Ordering::Relaxed),
            self.words[FRAMES_REBUILT].load(Ordering::Relaxed),
        )
    }

    /// Entries so far.
    pub fn entries(&self) -> u64 {
        self.words[ENTRIES].load(Ordering::Relaxed)
    }

    /// Traps so far, by re-execution point.
    pub fn exits(&self) -> impl Iterator<Item = u64> + '_ {
        self.words[FIRST_EXIT..]
            .iter()
            .map(|w| w.load(Ordering::Relaxed))
    }

    /// Traps so far, all points.
    pub fn total_exits(&self) -> u64 {
        self.exits().sum()
    }
}

/// What a region assumes and tests once at its entry, from nothing to all. An assumption that
/// fails too often costs only itself and those above it: a wrong range does not take the types.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Speculation {
    /// Nothing.
    #[default]
    Off,
    /// The types of loop phis, and that a loop that builds a list ends inside the region.
    Types,
    /// Also the ranges in which the loop's own uses of a phi need no check, and that a phi is
    /// small that only an `element/2` reads.
    Ranges,
}

impl Speculation {
    /// The level of the compile that replaces a region of this one after an exit storm; none
    /// where the function stays in baseline code.
    pub fn after_storm(self) -> Option<Self> {
        match self {
            Self::Ranges => Some(Self::Types),
            Self::Types => Some(Self::Off),
            Self::Off => None,
        }
    }
}

/// The start of a region's current decision window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrapWindow {
    entries: u64,
    exits: u64,
    frames_kept: u64,
    frames_rebuilt: u64,
    /// A storm was reported: the region is being unlinked.
    stormed: bool,
}

/// Whether a region keeps running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrapVerdict {
    /// Window not full yet, or traps within the limit (a new window starts).
    Keep,
    /// Traps exceeded one in [`TRAP_RATIO`] entries over the window, or the exits rebuilt more
    /// elided frames than the loop completed.
    Storm,
}

impl TrapWindow {
    /// Reads `counters` against the window: a full window decides, and starts a new one when
    /// the region is kept. Counts come from unlocked increments on several schedulers, so a
    /// lost increment only shifts a decision by one.
    pub fn check(&mut self, counters: &TrapCounters) -> TrapVerdict {
        if self.stormed {
            return TrapVerdict::Keep;
        }
        let verdict = verdict(
            self,
            counters.entries(),
            counters.total_exits(),
            counters.frames(),
        );
        self.stormed = verdict == TrapVerdict::Storm;
        verdict
    }
}

/// A frame a loop elided costs nothing when the loop completes it, and when an exit to the baseline
/// rebuilds it costs its push again plus its return, which may be a mispredicted `ret` in the
/// baseline (its return address was never pushed by a `call`): about what a completed frame saves,
/// so past one rebuilt frame per completed one the loop loses to the baseline's frames. Frames
/// rebuilt for a schedule-out or a collection are not counted as rebuilt: the process resumes in
/// the region, whose return loop returns them, so they cost only their copy.
fn verdict(
    window: &mut TrapWindow,
    entries: u64,
    exits: u64,
    (frames_kept, frames_rebuilt): (u64, u64),
) -> TrapVerdict {
    let de = entries.wrapping_sub(window.entries);
    if de < TRAP_WINDOW {
        return TrapVerdict::Keep;
    }
    let dx = exits.wrapping_sub(window.exits);
    let dk = frames_kept.wrapping_sub(window.frames_kept);
    let dr = frames_rebuilt.wrapping_sub(window.frames_rebuilt);
    if dx * TRAP_RATIO > de || dr > dk {
        return TrapVerdict::Storm;
    }
    window.entries = entries;
    window.exits = exits;
    window.frames_kept = frames_kept;
    window.frames_rebuilt = frames_rebuilt;
    TrapVerdict::Keep
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_decides_only_when_full_and_restarts_when_kept() {
        let mut w = TrapWindow::default();
        assert_eq!(
            verdict(&mut w, TRAP_WINDOW - 1, TRAP_WINDOW, (0, 0)),
            TrapVerdict::Keep
        );
        // One trap in eight entries is the limit, not a storm.
        assert_eq!(
            verdict(&mut w, TRAP_WINDOW, TRAP_WINDOW / TRAP_RATIO, (0, 0)),
            TrapVerdict::Keep
        );
        assert_eq!(w.entries, TRAP_WINDOW);
        // The next window only sees its own traps.
        assert_eq!(
            verdict(
                &mut w,
                2 * TRAP_WINDOW,
                TRAP_WINDOW / TRAP_RATIO + 1,
                (0, 0)
            ),
            TrapVerdict::Keep
        );
        assert_eq!(
            verdict(&mut w, 3 * TRAP_WINDOW, TRAP_WINDOW, (0, 0)),
            TrapVerdict::Storm
        );
    }

    #[test]
    fn rebuilt_frames_past_completed_ones_are_a_storm() {
        let mut w = TrapWindow::default();
        // As many rebuilt as completed: the loop still breaks even.
        assert_eq!(
            verdict(&mut w, TRAP_WINDOW, 0, (4000, 4000)),
            TrapVerdict::Keep
        );
        // The next window counts only its own frames.
        assert_eq!(
            verdict(&mut w, 2 * TRAP_WINDOW, 0, (5000, 4999)),
            TrapVerdict::Keep
        );
        assert_eq!(
            verdict(&mut w, 3 * TRAP_WINDOW, 0, (6000, 6001)),
            TrapVerdict::Storm
        );
    }

    #[test]
    fn counters_lay_out_entries_frames_and_one_word_per_point() {
        let c = TrapCounters::new(3);
        assert_eq!(c.frames_kept_addr(), c.entries_addr() + 8);
        assert_eq!(c.frames_rebuilt_addr(), c.entries_addr() + 16);
        assert_eq!(c.exit_addr(0), c.entries_addr() + 24);
        assert_eq!(c.exit_addr(2), c.entries_addr() + 40);
        assert_eq!(c.frames(), (0, 0));
        assert_eq!(c.total_exits(), 0);
        assert_eq!(c.entries(), 0);
    }
}
