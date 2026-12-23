//! The parts of a table that hold nothing: ring blocks in short form and pages of empty slots.
// Beyond erts, whose tables stay in memory at full size (docs/runtime/resident-memory.md).

use super::{ErtsPTab, IX_PER_CACHE_LINE, PtabListWrite};
use crate::Term;
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

/// Positions of a ring block (64 KiB), the unit in which the ring changes its form.
pub(super) const RING_BLOCK: u32 = 8192;
/// Words of a block in short form at most. A block that needs more stays as it is.
const SHORT_MAX: usize = RING_BLOCK as usize / 2;
/// Table indexes one step of a release pass covers, and those it covers under one lock.
const STEP: u32 = 4 * RING_BLOCK;
const SLOTS: u32 = 2 * RING_BLOCK;
/// One in this many identifiers asks for a release pass when it is returned.
const RELEASE_IDS: u64 = 8192;

/// No position of the block was ever used: position `n` stands for identifier data `n` and
/// nothing is stored.
const UNUSED: u8 = 0;
/// Every position has its word, as in erts.
const OPEN: u8 = 1;
/// Every position holds free identifier data; the block starts with their short form and the
/// pages after it are given back.
const SHORT: u8 = 2;

/// What `ErtsPTab` keeps beside the erts structure.
pub struct ErtsPTabUnused {
    /// The form of each ring block, empty for a legacy table. Changed with `list.data.rwmtx`
    /// write-locked, read with it locked.
    ring: Box<[AtomicU8]>,
    /// A release pass is due and has not begun.
    release_due: AtomicBool,
}

impl ErtsPTabUnused {
    /// A table of `max` slots whose ring no one has used.
    pub(super) fn new(max: u32, legacy: bool) -> Self {
        let blocks = if legacy { 0 } else { max.div_ceil(RING_BLOCK) };
        Self {
            ring: (0..blocks).map(|_| AtomicU8::new(UNUSED)).collect(),
            release_due: AtomicBool::new(false),
        }
    }
}

/// One value of the short form: seven bits a byte, the lowest first.
fn put(out: &mut [u64], at: &mut usize, mut value: u64) -> bool {
    loop {
        let Some(word) = out.get_mut(*at / 8) else {
            return false;
        };
        let more = value > 0x7f;
        *word |= ((value & 0x7f) | u64::from(more) << 7) << (*at % 8 * 8);
        *at += 1;
        value >>= 7;
        if !more {
            return true;
        }
    }
}

fn get(from: &[u64], at: &mut usize) -> u64 {
    let (mut value, mut shift) = (0, 0);
    loop {
        let byte = from[*at / 8] >> (*at % 8 * 8) & 0xff;
        *at += 1;
        value |= (byte & 0x7f) << shift;
        shift += 7;
        if byte < 0x80 {
            return value;
        }
    }
}

impl ErtsPTab {
    fn ring_block(&self, ix: u32) -> u32 {
        (ix & (self.r.o.max - 1)) / RING_BLOCK
    }

    /// Whether the words of ring position `ix` exist. A block without them holds no
    /// `invalid_data`. The caller holds `list.data.rwmtx`.
    #[inline]
    pub(super) fn ring_is_open(&self, ix: u32) -> bool {
        self.unused.ring[self.ring_block(ix) as usize].load(Ordering::Relaxed) == OPEN
    }

    /// Positions of block `block`.
    fn ring_positions(&self, block: u32) -> std::ops::Range<u32> {
        let first = block * RING_BLOCK;
        first..first + RING_BLOCK.min(self.r.o.max)
    }

    /// Give the block of position `ix` its words.
    #[cold]
    #[inline(never)]
    pub(super) fn open_ring_block(&self, ix: u32, _locked: &mut PtabListWrite<'_>) {
        let block = self.ring_block(ix);
        let state = &self.unused.ring[block as usize];
        let positions = self.ring_positions(block);
        match state.load(Ordering::Relaxed) {
            OPEN => return,
            UNUSED => {
                for ix in positions {
                    self.r
                        .o
                        .free_id_word(ix)
                        .store(u64::from(ix), Ordering::Relaxed);
                }
            }
            _ => {
                let mut short = AllocBlock::new(ErtsAlcType::TMP, SHORT_MAX);
                for (word, dix) in short.as_mut_slice().iter_mut().zip(positions.clone()) {
                    *word = self.r.o.free_id_data(dix).load(Ordering::Relaxed);
                }
                let (mut at, mut data) = (0, 0_u64);
                for ix in positions {
                    let step = get(short.as_slice(), &mut at);
                    data = data
                        .wrapping_add(1)
                        .wrapping_add((step >> 1) ^ (step & 1).wrapping_neg());
                    self.r.o.free_id_word(ix).store(data, Ordering::Relaxed);
                }
            }
        }
        state.store(OPEN, Ordering::Relaxed);
    }

    /// Give every block its words.
    pub(super) fn open_ring(&self, locked: &mut PtabListWrite<'_>) {
        for ix in (0..self.r.o.max).step_by(RING_BLOCK as usize) {
            self.open_ring_block(ix, locked);
        }
    }

    /// Put a block whose positions all hold free identifiers into its short form: for each
    /// position the distance of its data from the one after its predecessor's.
    fn shorten_ring_block(&self, block: u32) {
        let _locked = self.list.data.write();
        let state = &self.unused.ring[block as usize];
        let positions = self.ring_positions(block);
        let words = positions.len();
        if state.load(Ordering::Relaxed) != OPEN || words < RING_BLOCK as usize {
            return;
        }
        let mut short = AllocBlock::new(ErtsAlcType::TMP, SHORT_MAX);
        short.as_mut_slice().fill(0);
        let (mut at, mut before) = (0, 0_u64);
        for ix in positions.clone() {
            let data = self.r.o.free_id_word(ix).load(Ordering::Relaxed);
            let step = data.wrapping_sub(before).wrapping_sub(1);
            if data == self.r.o.invalid_data
                || !put(
                    short.as_mut_slice(),
                    &mut at,
                    (step << 1) ^ ((step as i64 >> 63) as u64),
                )
            {
                return;
            }
            before = data;
        }
        let used = at.div_ceil(8);
        for (word, dix) in short.as_slice()[..used].iter().zip(positions.clone()) {
            self.r.o.free_id_data(dix).store(*word, Ordering::Relaxed);
        }
        let first = positions.start as usize;
        self.r.o.discard_ring(first + used..first + words);
        state.store(SHORT, Ordering::Relaxed);
    }

    /// Give back the pages that begin in slots `first..last` and hold only empty slots. The
    /// write lock keeps out every store to a slot; a reader finds null before and after.
    fn discard_empty_slots(&self, first: usize, last: usize) {
        let _locked = self.list.data.write();
        let tab = self.r.o.tab();
        let slots = arinsal_alloc::raw::page_size() / size_of_val(&tab[0]);
        let mut from = first
            + tab[first..]
                .as_ptr()
                .align_offset(slots * size_of_val(&tab[0]));
        if from >= last {
            return;
        }
        let mut to = from;
        while to < last && to + slots <= tab.len() {
            let empty = tab[to..to + slots]
                .iter()
                .all(|slot| slot.load(Ordering::Relaxed).is_null());
            if !empty {
                self.r.o.discard_slots(from..to);
                from = to + slots;
            }
            to += slots;
        }
        self.r.o.discard_slots(from..to);
    }

    /// One step of a release pass from table index `first`: the index of the next step, `None`
    /// at the end of the table.
    pub fn release_unused(&self, first: u32) -> Option<u32> {
        if first == 0 {
            self.unused.release_due.store(false, Ordering::Relaxed);
        }
        let max = self.r.o.max;
        let last = first.saturating_add(STEP).min(max);
        for from in (first..last).step_by(SLOTS as usize) {
            self.discard_empty_slots(from as usize, (from + SLOTS).min(last) as usize);
        }
        if !self.r.o.is_legacy() {
            for block in first / RING_BLOCK..last.div_ceil(RING_BLOCK) {
                self.shorten_ring_block(block);
            }
        }
        (last < max).then_some(last)
    }

    /// Whether the return of identifier `id` calls for a release pass that is not due already;
    /// the caller then starts one.
    #[inline]
    pub fn release_due(&self, id: Term) -> bool {
        self.erts_ptab_id2data(id) % RELEASE_IDS == RELEASE_IDS - 1
            && !self.unused.release_due.swap(true, Ordering::Relaxed)
    }
}

const _: () = assert!(RING_BLOCK.is_multiple_of(IX_PER_CACHE_LINE) && RING_BLOCK.is_power_of_two());
