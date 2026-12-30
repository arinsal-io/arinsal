//! Puts the hash records of a new large map in the order of the map.
//!
//! In place of the first `erts_qsort` of `hashmap_from_unsorted_array`
//! (erts/emulator/beam/erl_map.c, OTP-29.1.1). A speed deviation: docs/runtime/map-building.md.

use crate::hamt::HxNode;
use crate::hamt_yield::{Qsort, SortKey};
use crate::raw::HxNodeArray;
use smallvec::SmallVec;

/// Records that are looked at, counted, copied or turned round for one reduction unit. Placing a
/// record, or finding its place among its neighbours, costs a unit, as one comparison of the
/// quicksort does.
const RECORDS_PER_RED: usize = 8;

/// A bucket of up to this many records is left to the last pass, which moves each record past at
/// most as many neighbours.
const SMALL_BUCKET: usize = 16;

/// A bucket of up to this many records goes to the quicksort, a larger one is divided again.
const QUICK_BUCKET: usize = 64;

/// Records of a part that are looked at before it is divided.
const LOOKS: u64 = 16;
/// Up to this many different hashes among them are few. Hashes without repeats have so few once in
/// 30,000 parts, and are then sorted as in erts.
const FEW_HASHES: u32 = 10;

/// Up to 2^16 records are divided at once into buckets of one or two. More are divided in steps:
/// the places that one step writes to must fit in the cache of the core.
const ONE_STEP_LOG: u32 = 16;
/// Buckets of one of several steps.
const STEP_BITS: u32 = 11;

/// How many bits of the hash divide `n` records.
fn bucket_bits(n: usize) -> u32 {
    let log = log2_up(n);
    if log <= ONE_STEP_LOG {
        (log - 1).max(1)
    } else {
        (log - 8).min(STEP_BITS)
    }
}

/// Room for the counters of `n` records and of every part of them that is divided again.
pub(crate) const fn max_buckets(n: usize) -> usize {
    let log = log2_up(n);
    1 << if log <= 2 {
        1
    } else if log <= ONE_STEP_LOG {
        log - 1
    } else {
        ONE_STEP_LOG - 1
    }
}

const fn log2_up(n: usize) -> u32 {
    usize::BITS - n.saturating_sub(1).leading_zeros()
}

/// Whether a few different hashes make up most of `nodes`. The quicksort passes each of them once
/// and is done, which is less work than to count, place and copy all records.
///
/// The records looked at lie at multiples of the golden ratio, so that a list in which the keys
/// come round after round shows as many of them as it has. The hashes are told apart by their last
/// bits: a part has the first bits in common.
fn few_hashes(nodes: &[HxNode]) -> bool {
    let mut seen = 0u128;
    for look in 1..=LOOKS {
        let ratio = look.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let at = (u128::from(ratio) * nodes.len() as u128) >> u64::BITS;
        let at = usize::try_from(at).expect("a part of the length");
        seen |= 1 << (nodes[at].hx % u64::from(u128::BITS));
    }
    seen.count_ones() <= FEW_HASHES
}

/// Records whose hashes agree in the first `known` bits.
#[derive(Clone, Copy)]
struct Part {
    start: usize,
    end: usize,
    known: u32,
}

#[derive(Clone, Copy)]
enum Phase {
    Look,
    Turn,
    Start,
    Count,
    Place,
    Next,
    CopyBack,
    Quick,
    Finish,
}

/// Sorts the records of a map by hash, the highest first, and yields.
///
/// 1. `Look`: a walk of a map yields its pairs with ascending hashes, or with descending ones if
///    a list was built from its end. Such records are not sorted, at most turned round (`Turn`).
///    Records in random order fail at one of the first comparisons.
///    Up to [`SMALL_BUCKET`] records go from here to `Finish`, as a bucket of that size does.
/// 2. `Quick`: if a few keys make up most of the list, its records are sorted as in erts.
/// 3. `Count`, `Place`: the top bits of the hash choose the bucket of a record. The hash spreads
///    the keys evenly, so a bucket holds one or two.
/// 4. `Next`: a bucket that is still large is sorted by `Quick` if it has few different hashes.
///    If there are many records, or keys chosen for similar hashes, it is divided by the next bits
///    that differ. Every step uses up bits of the hash, so chosen keys cannot make this slow.
/// 5. `Finish`: one insertion sort over all buckets, in which a record passes only records of its
///    own bucket.
pub(crate) struct HashSort {
    ph: Phase,
    part: Part,
    /// Buckets that are still to be divided or sorted.
    parts: SmallVec<[Part; 2]>,
    at: usize,
    bits: u32,
    /// The hashes counted, joined by "and" and by "or": where they agree, all are the same.
    seen: (u64, u64),
    quick: Option<Qsort>,
    /// Whether two records have the same hash.
    equal: bool,
}

impl HashSort {
    /// Sort `n` records.
    pub(crate) fn new(n: usize) -> Self {
        Self {
            ph: Phase::Look,
            part: Part {
                start: 0,
                end: n,
                known: 0,
            },
            parts: SmallVec::new(),
            at: 0,
            bits: 0,
            seen: (0, 0),
            quick: None,
            equal: false,
        }
    }

    /// Run until sorted, or out of reductions (`None`). If the result is `false`, no two records
    /// have the same hash.
    pub(crate) fn step(
        &mut self,
        hxns: &mut HxNodeArray,
        reds: &mut i64,
        random: &mut impl FnMut() -> u32,
    ) -> Option<bool> {
        loop {
            let Part { start, end, known } = self.part;
            match self.ph {
                Phase::Look => {
                    let last = end - 1;
                    let ascending = hxns[0].hx < hxns[last].hx;
                    let to = last.min(self.reach(*reds, RECORDS_PER_RED));
                    let pairs = hxns[self.at..=to].windows(2);
                    let sorted = if ascending {
                        pairs.take_while(|w| w[0].hx < w[1].hx).count()
                    } else {
                        pairs.take_while(|w| w[0].hx > w[1].hx).count()
                    };
                    self.pass(self.at + sorted, reds, RECORDS_PER_RED);
                    if self.at < to {
                        if end <= SMALL_BUCKET {
                            // One small bucket: the look at 16 hashes would cost more than its
                            // sort.
                            self.at = 1;
                            self.ph = Phase::Finish;
                        } else if few_hashes(hxns) {
                            self.quick = Some(Qsort::new(SortKey::Hash, end, random));
                            self.ph = Phase::Quick;
                        } else {
                            self.ph = Phase::Start;
                        }
                    } else if to < last {
                        return None;
                    } else if ascending {
                        self.at = 0;
                        self.ph = Phase::Turn;
                    } else {
                        return Some(false);
                    }
                }
                Phase::Turn => {
                    let to = (end / 2).min(self.reach(*reds, RECORDS_PER_RED / 2));
                    for i in self.at..to {
                        hxns.swap(i, end - 1 - i);
                    }
                    self.pass(to, reds, RECORDS_PER_RED / 2);
                    return (to == end / 2).then_some(false);
                }
                Phase::Start => {
                    self.bits = bucket_bits(end - start).min(u64::BITS - known);
                    hxns.clear_counts(1 << self.bits);
                    *reds -= ((1 << self.bits) / RECORDS_PER_RED) as i64;
                    self.at = start;
                    self.seen = (u64::MAX, 0);
                    self.ph = Phase::Count;
                }
                Phase::Count => {
                    let to = end.min(self.reach(*reds, RECORDS_PER_RED));
                    let shift = u64::BITS - known - self.bits;
                    hxns.count(self.at..to, shift, 1 << self.bits, &mut self.seen);
                    self.pass(to, reds, RECORDS_PER_RED);
                    if to < end {
                        return None;
                    }
                    let agree = (self.seen.0 ^ self.seen.1).leading_zeros();
                    if agree >= known + self.bits {
                        // All are in one bucket: count them by bits that divide them. There are
                        // such bits, since equal hashes are few.
                        debug_assert!(agree < u64::BITS);
                        self.part.known = agree;
                        self.ph = Phase::Start;
                    } else {
                        let known = known + self.bits;
                        let parts = &mut self.parts;
                        hxns.counts_to_starts(1 << self.bits, start, |bucket| {
                            if bucket.len() > SMALL_BUCKET && known < u64::BITS {
                                parts.push(Part {
                                    start: bucket.start,
                                    end: bucket.end,
                                    known,
                                });
                            }
                        });
                        self.at = start;
                        self.ph = Phase::Place;
                    }
                }
                Phase::Place => {
                    let to = end.min(self.reach(*reds, 1));
                    let shift = u64::BITS - known - self.bits;
                    hxns.place(self.at..to, shift, 1 << self.bits);
                    self.pass(to, reds, 1);
                    if to < end {
                        return None;
                    }
                    hxns.use_placed();
                    self.ph = Phase::Next;
                }
                Phase::Next => {
                    if let Some(part) = self.parts.pop() {
                        self.part = part;
                        self.at = part.start;
                        let len = part.end - part.start;
                        if len <= QUICK_BUCKET || few_hashes(&hxns[part.start..part.end]) {
                            self.quick = Some(Qsort::new(SortKey::Hash, len, random));
                            self.ph = Phase::Quick;
                        } else {
                            self.ph = Phase::CopyBack;
                        }
                    } else {
                        self.at = 1;
                        self.ph = Phase::Finish;
                    }
                }
                Phase::CopyBack => {
                    let to = end.min(self.reach(*reds, RECORDS_PER_RED));
                    hxns.copy_back(self.at..to);
                    self.pass(to, reds, RECORDS_PER_RED);
                    if to < end {
                        return None;
                    }
                    self.ph = Phase::Start;
                }
                Phase::Quick => {
                    let quick = self.quick.as_mut().expect("quicksort of a bucket");
                    if !quick.step(&mut hxns[start..end], reds) {
                        return None;
                    }
                    if known == 0 {
                        // The whole array, not a bucket, as in erts from here on: the next pass
                        // looks for equal hashes, of which there are most certainly some.
                        return Some(true);
                    }
                    self.ph = Phase::Next;
                }
                Phase::Finish => {
                    let nodes = &mut hxns[..];
                    let to = nodes.len().min(self.reach(*reds, 1));
                    for i in self.at..to {
                        let node = nodes[i];
                        if nodes[i - 1].hx > node.hx {
                            continue;
                        }
                        let mut place = i;
                        while place > 0 && nodes[place - 1].hx < node.hx {
                            nodes[place] = nodes[place - 1];
                            place -= 1;
                        }
                        debug_assert!(i - place < SMALL_BUCKET, "a record left its bucket");
                        self.equal |= place > 0 && nodes[place - 1].hx == node.hx;
                        nodes[place] = node;
                    }
                    self.pass(to, reds, 1);
                    return (to == nodes.len()).then_some(self.equal);
                }
            }
        }
    }

    /// How far `reds` units go at `per_red` records for one.
    fn reach(&self, reds: i64, per_red: usize) -> usize {
        let records = usize::try_from(reds).unwrap_or(0).saturating_mul(per_red);
        self.at.saturating_add(records)
    }

    /// Go on to record `to` and pay for the way.
    fn pass(&mut self, to: usize, reds: &mut i64, per_red: usize) {
        *reds -= ((to - self.at) / per_red) as i64;
        self.at = to;
    }
}
