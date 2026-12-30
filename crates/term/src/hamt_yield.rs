//! Yielding HAMT constructors and the reverse map iterator behind `maps:from_list/1`,
//! `maps:from_keys/2`, `maps:keys/1` and `maps:values/1`.
//!
//! erts builds these with functions transformed by YCF (Yielding C Fun,
//! erts/lib_src/yielding_c_fun): every loop body costs one unit of the `ycf_nr_of_reductions`
//! counter and the function yields when the counter reaches zero or below. Rust has no stackful
//! coroutines, so each YCF function is an explicit state machine whose phases are the loop
//! tests and bodies; each consume site is the generated `YCF_CONSUME_REDS(1)` plus yield check.
// Port of erts/emulator/beam/erl_map.c, OTP-29.1.1.

use crate::hamt::{
    HAMT_MAX_LEVEL, HEAD_ARRAY_HEADER, HxNode, cdepth, head_bitmap_header, leaf_key, maskval,
    node_bitmap_header, one_item_head, stack_bitmap,
};
use crate::hamt_sort::HashSort;
use crate::raw::estack::{ErtsEStack, ErtsSavedEStack};
use crate::raw::{Cons, HashMapNode, boxed_word, hxnode};
use crate::{HeapBlockBuilder, HeapFactory, ProcessHeap, Term, TermKind};
use arinsal_alloc::typed::ErtsAlcType;
use arinsal_erts_process::sched_random::erts_sched_local_random_hash_64_to_32_shift as random_hash_64_to_32;
use smallvec::{SmallVec, smallvec};
use std::mem::MaybeUninit;

/// Reductions YCF charges per iteration of a loop nested `depth` loops deep in its function: the
/// transform wraps every enclosing loop body once more (ycf_yield_fun.c, loop consume
/// insertion), so a nested loop pays twice as much per level. Read off the generated
/// erl_map.ycf.h (hashmap_from_unsorted_array, _sorted_unique_array, _chunked_array).
const LOOP_DEPTH_2: i64 = 2;
const LOOP_DEPTH_3: i64 = 4;

/// Pay `weight` consume sites one unit at a time, as the generated code does: the counter stops
/// at zero on the unit that exhausts it (`true`, yield) and the sites not yet reached are carried
/// in `debt`, paid first when the call resumes.
fn consume(reds: &mut i64, debt: &mut i64, weight: i64) -> bool {
    if weight < *reds {
        *reds -= weight;
        false
    } else {
        *debt = weight - *reds;
        *reds = 0;
        true
    }
}

/// Pay the sites left over from the previous yield; `true` when they exhaust the new budget.
fn pay_debt(reds: &mut i64, debt: &mut i64) -> bool {
    let owed = std::mem::take(debt);
    owed > 0 && consume(reds, debt, owed)
}

// Port of HALLOC_EXTRA in erts/emulator/beam/erl_map.c:112, OTP-29.1.1.
const HALLOC_EXTRA: usize = 200;

/// Which `erts_qsort` comparison a sort uses.
#[derive(Clone, Copy)]
pub(crate) enum SortKey {
    /// `hxnodecmp`: descending swizzled hash.
    Hash,
    /// `hxnodecmpkey`: `CMP_TERM` order of the leaf keys.
    Key,
}

impl SortKey {
    /// Address of the comparison, from which erts takes a part of the pivot's seed.
    fn compare_address(self) -> usize {
        let compare: fn(&HxNode, &HxNode) -> i32 = match self {
            Self::Hash => node_cmp_hash,
            Self::Key => node_cmp_key,
        };
        compare as *const () as usize
    }
}

// Port of erts/emulator/beam/erl_map.c (hxnodecmp), OTP-29.1.1.
fn node_cmp_hash(a: &HxNode, b: &HxNode) -> i32 {
    b.hx.cmp(&a.hx) as i32
}

// Port of erts/emulator/beam/erl_map.c (hxnodecmpkey), OTP-29.1.1.
fn node_cmp_key(a: &HxNode, b: &HxNode) -> i32 {
    crate::cmp_exact(leaf_key(a.val), leaf_key(b.val)).cmp(&0) as i32
}

/// One pending `erts_qsort_helper(base, n, seed)` call.
#[derive(Clone, Copy)]
struct Frame {
    base: usize,
    n: usize,
    seed: u32,
}

#[derive(Clone, Copy)]
enum PartPhase {
    FastTest,
    FastCompare,
    SlowTest,
    SlowCompare,
}

/// `erts_qsort_partion_array` in flight.
#[derive(Clone, Copy)]
struct Partition {
    frame: Frame,
    /// Absolute index of the first item of the greater-than-pivot part.
    second_part_start: usize,
    curr: usize,
    pivot_part_start: usize,
    pivot_part_end: usize,
    last_part_start: usize,
    ph: PartPhase,
}

/// Yielding `erts_qsort` over the hash records.
///
/// Port of erts/emulator/beam/utils.c:3459-3690 (erts_qsort, erts_qsort_helper,
/// erts_qsort_partion_array, erts_qsort_insertion_sort), OTP-29.1.1, as yielded by YCF
/// (erts/emulator/Makefile.in UTILS_YCF_FLAGS: `-f` on erts_qsort, erts_qsort_helper and
/// erts_qsort_partion_array; the swap and the insertion sort do not yield).
///
/// Recursion is an explicit stack of pending helper calls, run depth first in the order of the
/// two recursive calls.
pub(crate) struct Qsort {
    key: SortKey,
    stack: SmallVec<[Frame; 8]>,
    part: Option<Partition>,
}

impl Qsort {
    pub(crate) fn new(key: SortKey, n: usize, random: &mut impl FnMut() -> u32) -> Self {
        // utils.c:3687: the improved seed is only worth its cost for big arrays.
        let seed = if n > 128 { random() } else { 1 };
        Self {
            key,
            stack: smallvec![Frame { base: 0, n, seed }],
            part: None,
        }
    }

    /// Run until sorted (`true`) or out of reductions (`false`).
    pub(crate) fn step(&mut self, nodes: &mut [HxNode], reds: &mut i64) -> bool {
        // One copy of the loops for each comparison, which is a few instructions long.
        match self.key {
            SortKey::Hash => self.run(node_cmp_hash, nodes, reds),
            SortKey::Key => self.run(node_cmp_key, nodes, reds),
        }
    }

    fn run(
        &mut self,
        compare: impl Fn(&HxNode, &HxNode) -> i32 + Copy,
        nodes: &mut [HxNode],
        reds: &mut i64,
    ) -> bool {
        loop {
            if let Some(part) = self.part.take() {
                match partition_step(compare, part, nodes, reds) {
                    Ok((start, end)) => {
                        let first = Frame {
                            base: part.frame.base,
                            n: start - part.frame.base,
                            seed: part.frame.seed.wrapping_add(1),
                        };
                        let second = Frame {
                            base: end,
                            n: part.frame.base + part.frame.n - end,
                            seed: part.frame.seed.wrapping_add(1),
                        };
                        // The first recursive call runs first.
                        self.stack.push(second);
                        self.stack.push(first);
                    }
                    Err(part) => {
                        self.part = Some(part);
                        return false;
                    }
                }
                continue;
            }
            let Some(frame) = self.stack.pop() else {
                return true;
            };
            if frame.n <= 16 {
                insertion_sort(compare, &mut nodes[frame.base..frame.base + frame.n]);
                // YCF_CONSUME_REDS(nr_of_items * erts_fit_in_bits_int64(nr_of_items) * 2)
                let bits = (u64::BITS - (frame.n as u64).leading_zeros()) as i64;
                *reds -= frame.n as i64 * bits * 2;
                if *reds <= 0 {
                    return false;
                }
                continue;
            }
            self.part = Some(self.partition_start(nodes, frame));
        }
    }

    // Port of erts/emulator/beam/utils.c:3495-3530 (erts_qsort_partion_array), OTP-29.1.1.
    fn partition_start(&self, nodes: &mut [HxNode], frame: Frame) -> Partition {
        let base = nodes[frame.base..].as_ptr();
        let pivot_index = (random_hash_64_to_32(
            u64::from(frame.seed)
                .wrapping_add(self.key.compare_address() as u64)
                .wrapping_add(base.addr() as u64)
                .wrapping_sub(frame.n as u64),
        ) as usize)
            % frame.n;
        nodes.swap(frame.base, frame.base + pivot_index);
        Partition {
            frame,
            second_part_start: frame.base + frame.n,
            curr: frame.base + 1,
            pivot_part_start: 0,
            pivot_part_end: 0,
            last_part_start: 0,
            ph: PartPhase::FastTest,
        }
    }
}

/// Divide the records of a frame. Returns the range of those equal to the pivot, or where to go
/// on after a yield. A function for itself that takes the state by value, so that all of it stays
/// in registers.
// Port of erts/emulator/beam/utils.c:3495-3587 (erts_qsort_partion_array), OTP-29.1.1.
#[inline(never)]
fn partition_step(
    compare: impl Fn(&HxNode, &HxNode) -> i32,
    mut p: Partition,
    nodes: &mut [HxNode],
    reds: &mut i64,
) -> Result<(usize, usize), Partition> {
    let base = p.frame.base;
    let mut left = *reds;
    if matches!(p.ph, PartPhase::FastTest | PartPhase::FastCompare) {
        loop {
            if p.curr == p.second_part_start {
                // Port of the successful fast path in utils.c:3521-3527.
                let start = p.second_part_start - 1;
                nodes.swap(base, start);
                *reds = left;
                return Ok((start, p.second_part_start));
            }
            if matches!(p.ph, PartPhase::FastTest) {
                left -= 1;
                if left <= 0 {
                    // YCF resumes after the consume check, before this comparison.
                    p.ph = PartPhase::FastCompare;
                    *reds = left;
                    return Err(p);
                }
            }
            p.ph = PartPhase::FastTest;

            // Port of the fast loop in utils.c:3511-3520.
            let c = compare(&nodes[p.curr], &nodes[base]);
            if c < 0 {
                p.curr += 1;
            } else if c == 0 {
                p.pivot_part_start = p.curr - 1;
                p.pivot_part_end = p.curr + 1;
                p.last_part_start = p.second_part_start;
                nodes.swap(base, p.pivot_part_start);
                p.ph = PartPhase::SlowTest;
                break;
            } else {
                p.second_part_start -= 1;
                nodes.swap(p.curr, p.second_part_start);
            }
        }
    }

    loop {
        if p.pivot_part_end == p.last_part_start {
            *reds = left;
            return Ok((p.pivot_part_start, p.pivot_part_end));
        }
        if matches!(p.ph, PartPhase::SlowTest) {
            left -= 1;
            if left <= 0 {
                // YCF resumes after the consume check, before this comparison.
                p.ph = PartPhase::SlowCompare;
                *reds = left;
                return Err(p);
            }
        }
        p.ph = PartPhase::SlowTest;

        // Port of the duplicate-pivot loop in utils.c:3555-3572.
        let c = compare(&nodes[p.pivot_part_end], &nodes[p.pivot_part_end - 1]);
        if c == 0 {
            p.pivot_part_end += 1;
        } else if c < 0 {
            nodes.swap(p.pivot_part_start, p.pivot_part_end);
            p.pivot_part_start += 1;
            p.pivot_part_end += 1;
        } else {
            p.last_part_start -= 1;
            nodes.swap(p.pivot_part_end, p.last_part_start);
        }
    }
}

// Port of erts/emulator/beam/utils.c:3590-3618 (erts_qsort_insertion_sort), OTP-29.1.1.
fn insertion_sort(compare: impl Fn(&HxNode, &HxNode) -> i32, nodes: &mut [HxNode]) {
    for unsorted_start in 0..nodes.len() {
        let mut smallest_so_far = unsorted_start;
        for curr in unsorted_start + 1..nodes.len() {
            if compare(&nodes[curr], &nodes[smallest_so_far]) < 0 {
                smallest_so_far = curr;
            }
        }
        if smallest_so_far != unsorted_start {
            nodes.swap(unsorted_start, smallest_so_far);
        }
    }
}

/// Phases of `hashmap_from_unsorted_array` (loop tests and bodies).
#[derive(Clone, Copy)]
enum UnsortedPhase {
    OuterTest,
    OuterBody,
    JxTest,
    JxBody,
    Sort2,
    RegionTest,
    RegionBody,
    DupTest,
    DupBody,
    RegionEnd,
}

/// `hashmap_from_unsorted_array` after its first sort and with `reject_dupkeys == 0`, the only
/// form the yielding constructors use. Runs only if [`HashSort`] found equal hashes.
///
/// Port of erts/emulator/beam/erl_map.c:774-855 (hashmap_from_unsorted_array), OTP-29.1.1.
struct Unsorted {
    ph: UnsortedPhase,
    sort: Option<Qsort>,
    ix: usize,
    jx: usize,
    lx: usize,
    cx: usize,
    /// Consume sites left unpaid at the last yield.
    debt: i64,
}

impl Unsorted {
    fn new() -> Self {
        Self {
            ph: UnsortedPhase::OuterTest,
            sort: None,
            ix: 0,
            jx: 0,
            lx: 0,
            cx: 0,
            debt: 0,
        }
    }

    /// Returns how many records are left, one for each key.
    fn step(
        &mut self,
        hxns: &mut [HxNode],
        reds: &mut i64,
        random: &mut impl FnMut() -> u32,
    ) -> Option<usize> {
        let n = hxns.len();
        if pay_debt(reds, &mut self.debt) {
            return None;
        }
        loop {
            match self.ph {
                UnsortedPhase::OuterTest => {
                    // Port the local `ix`/`cx` state in erl_map.c's outer
                    // compaction loop; persist it only at a YCF reduction yield.
                    let (mut ix, mut cx) = (self.ix, self.cx);
                    while ix < n - 1 {
                        *reds -= 1;
                        if *reds <= 0 {
                            self.ix = ix;
                            self.cx = cx;
                            self.ph = UnsortedPhase::OuterBody;
                            return None;
                        }
                        if hxns[ix].hx == hxns[ix + 1].hx {
                            self.ix = ix;
                            self.jx = ix + 2;
                            self.cx = cx;
                            self.ph = UnsortedPhase::JxTest;
                            break;
                        }
                        if ix > cx {
                            hxns[cx] = hxns[ix];
                        }
                        cx += 1;
                        ix += 1;
                    }
                    if matches!(self.ph, UnsortedPhase::OuterTest) {
                        if ix < n {
                            hxns[cx] = hxns[ix];
                            cx += 1;
                        }
                        return Some(cx);
                    }
                }
                UnsortedPhase::OuterBody => {
                    let ix = self.ix;
                    if hxns[ix].hx == hxns[ix + 1].hx {
                        // Find the region of equal hash values.
                        self.jx = ix + 2;
                        self.ph = UnsortedPhase::JxTest;
                    } else {
                        if ix > self.cx {
                            hxns[self.cx] = hxns[ix];
                        }
                        self.cx += 1;
                        self.ix += 1;
                        self.ph = UnsortedPhase::OuterTest;
                    }
                }
                UnsortedPhase::JxTest => {
                    let hx = hxns[self.ix].hx;
                    while self.jx < n && hxns[self.jx].hx == hx {
                        if consume(reds, &mut self.debt, LOOP_DEPTH_2) {
                            self.ph = UnsortedPhase::JxBody;
                            return None;
                        }
                        self.jx += 1;
                    }
                    self.ph = UnsortedPhase::Sort2;
                }
                UnsortedPhase::JxBody => {
                    self.jx += 1;
                    self.ph = UnsortedPhase::JxTest;
                }
                UnsortedPhase::Sort2 => {
                    // Resort the region by key instead of hash value.
                    let (ix, jx) = (self.ix, self.jx);
                    let sort = self
                        .sort
                        .get_or_insert_with(|| Qsort::new(SortKey::Key, jx - ix, random));
                    if !sort.step(&mut hxns[ix..jx], reds) {
                        return None;
                    }
                    self.sort = None;
                    self.ph = UnsortedPhase::RegionTest;
                }
                UnsortedPhase::RegionTest => {
                    if self.ix < self.jx {
                        self.ph = UnsortedPhase::RegionBody;
                        if consume(reds, &mut self.debt, LOOP_DEPTH_2) {
                            return None;
                        }
                    } else {
                        self.ix = self.jx;
                        self.ph = UnsortedPhase::OuterTest;
                    }
                }
                UnsortedPhase::RegionBody => {
                    self.lx = self.ix;
                    self.ph = UnsortedPhase::DupTest;
                }
                UnsortedPhase::DupTest => {
                    let (mut ix, mut lx) = (self.ix, self.lx);
                    loop {
                        ix += 1;
                        if ix == self.jx
                            || !crate::exact_eq(leaf_key(hxns[ix].val), leaf_key(hxns[lx].val))
                        {
                            self.ph = UnsortedPhase::RegionEnd;
                            break;
                        }
                        if consume(reds, &mut self.debt, LOOP_DEPTH_3) {
                            self.ph = UnsortedPhase::DupBody;
                            break;
                        }
                        if hxns[ix].is_later(&hxns[lx]) {
                            lx = ix;
                        }
                    }
                    (self.ix, self.lx) = (ix, lx);
                    if matches!(self.ph, UnsortedPhase::DupBody) {
                        return None;
                    }
                }
                UnsortedPhase::DupBody => {
                    if hxns[self.ix].is_later(&hxns[self.lx]) {
                        self.lx = self.ix;
                    }
                    self.ph = UnsortedPhase::DupTest;
                }
                UnsortedPhase::RegionEnd => {
                    hxns[self.cx] = hxns[self.lx];
                    self.cx += 1;
                    self.ph = UnsortedPhase::RegionTest;
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum SortedPhase {
    OutTest,
    OutBody,
    JTest,
    JBody,
    ForTest,
    ForBody,
    ForEnd,
}

/// `hashmap_from_sorted_unique_array`: collision nodes, each with one record. erts leaves the
/// records of the run in the array and keeps their number to skip them.
///
/// Port of erts/emulator/beam/erl_map.c:857-911, OTP-29.1.1.
struct SortedUnique {
    ph: SortedPhase,
    ix: usize,
    jx: usize,
    elems: usize,
    i: usize,
    n_colliders: usize,
    pending: Option<HeapBlockBuilder>,
    debt: i64,
}

impl SortedUnique {
    fn new() -> Self {
        Self {
            ph: SortedPhase::OutTest,
            ix: 0,
            jx: 0,
            elems: 0,
            i: 0,
            n_colliders: 0,
            pending: None,
            debt: 0,
        }
    }

    /// Returns the record count for the chunked stage once every run is one record.
    fn step(
        &mut self,
        hxns: &mut [HxNode],
        reds: &mut i64,
        heap: &mut ProcessHeap,
        factory: &mut HeapFactory,
    ) -> Option<usize> {
        let n = hxns.len();
        if pay_debt(reds, &mut self.debt) {
            return None;
        }
        loop {
            match self.ph {
                SortedPhase::OutTest => {
                    if self.ix < n - 1 {
                        self.ph = SortedPhase::OutBody;
                        *reds -= 1;
                        if *reds <= 0 {
                            return None;
                        }
                    } else {
                        if self.ix < n {
                            hxns[self.elems] = hxns[self.ix];
                            self.elems += 1;
                        }
                        return Some(self.elems);
                    }
                }
                SortedPhase::OutBody => {
                    let ix = self.ix;
                    if hxns[ix].hx == hxns[ix + 1].hx {
                        self.jx = ix + 2;
                        self.ph = SortedPhase::JTest;
                    } else {
                        hxns[self.elems] = hxns[ix];
                        self.elems += 1;
                        self.ix += 1;
                        self.ph = SortedPhase::OutTest;
                    }
                }
                SortedPhase::JTest => {
                    if self.jx < n && hxns[self.ix].hx == hxns[self.jx].hx {
                        self.ph = SortedPhase::JBody;
                        if consume(reds, &mut self.debt, LOOP_DEPTH_2) {
                            return None;
                        }
                        continue;
                    }
                    self.n_colliders = self.jx - self.ix;
                    let mut builder =
                        factory.produce_boxed_words(heap, self.n_colliders + 1, HALLOC_EXTRA);
                    builder.write_header((self.n_colliders as u64) << 6);
                    self.pending = Some(builder);
                    self.i = 0;
                    self.ph = SortedPhase::ForTest;
                }
                SortedPhase::JBody => {
                    self.jx += 1;
                    self.ph = SortedPhase::JTest;
                }
                SortedPhase::ForTest => {
                    if self.i < self.n_colliders {
                        self.ph = SortedPhase::ForBody;
                        if consume(reds, &mut self.debt, LOOP_DEPTH_2) {
                            return None;
                        }
                        continue;
                    }
                    self.ph = SortedPhase::ForEnd;
                }
                SortedPhase::ForBody => {
                    self.pending
                        .as_mut()
                        .expect("collision node allocation")
                        .write_term(hxns[self.ix + self.i].val);
                    self.i += 1;
                    self.ph = SortedPhase::ForTest;
                }
                SortedPhase::ForEnd => {
                    let node = self.pending.take().expect("collision node allocation");
                    hxns[self.elems] = HxNode {
                        hx: hxns[self.ix].hx,
                        val: node.finish(),
                    };
                    self.elems += 1;
                    self.ix = self.jx;
                    self.ph = SortedPhase::OutTest;
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum ChunkPhase {
    Init,
    OneTest,
    OneBody,
    L1Test,
    L1Body,
    AfterL1,
    L2Test,
    L2Body,
    PushFirst,
    ElemsTest,
    ElemsBody,
    L4Test,
    L4Body,
    Branch,
    L5Test,
    L5Body,
    L6Test,
    L6Body,
    L7Test,
    L7Body,
    L6End,
    ElemEnd,
    AfterElems,
    L8Test,
    L8Body,
    AfterL8,
    L9Test,
    L9Body,
    L10Test,
    L10Body,
    L9End,
    RootStart,
    L11Test,
    L11Body,
    RootEnd,
}

/// `hashmap_from_chunked_array`: builds the trie bottom-up on an explicit stack.
///
/// Port of erts/emulator/beam/erl_map.c:919-1158, OTP-29.1.1. A reserved node stays live if
/// its child-copy loop yields.
struct Chunked {
    ph: ChunkPhase,
    /// Records, one for each hash.
    n: usize,
    /// Number of leaves, stored in the root.
    size: usize,
    ix: usize,
    d: usize,
    dn: usize,
    dc: usize,
    wat: usize,
    slot: u64,
    v: u64,
    vp: u64,
    vn: u64,
    hdr: u32,
    sz: usize,
    elems: usize,
    res: Term,
    stack: ErtsSavedEStack<u64, 16>,
    pending: Option<HeapBlockBuilder>,
    /// Consume sites left unpaid at the last yield.
    debt: i64,
}

impl Chunked {
    fn new(n: usize, size: usize) -> Self {
        Self {
            ph: ChunkPhase::Init,
            n,
            size,
            ix: 0,
            d: 0,
            dn: 0,
            dc: 0,
            wat: 0,
            slot: 0,
            v: 0,
            vp: 0,
            vn: 0,
            hdr: 0,
            sz: 0,
            elems: 0,
            res: Term::NIL,
            stack: ErtsSavedEStack::new(),
            pending: None,
            debt: 0,
        }
    }

    fn collision_node(
        factory: &mut HeapFactory,
        heap: &mut ProcessHeap,
        level_hash: u64,
        depth: usize,
        res: Term,
    ) -> Term {
        produce_node(
            factory,
            heap,
            HALLOC_EXTRA,
            &[
                node_bitmap_header(1 << maskval(level_hash, depth)).bits(),
                res.bits(),
            ],
        )
    }

    fn run_simple_elements(
        &mut self,
        hxns: &[HxNode],
        reds: &mut i64,
        paid_first: bool,
        heap: &mut ProcessHeap,
        factory: &mut HeapFactory,
        stack: &mut ErtsEStack<'_, u64, 16>,
    ) {
        let mut elems = self.elems;
        let mut ix = self.ix;
        let mut d = self.d;
        let mut vp = self.vp;
        let mut v = self.v;
        let mut remaining_reds = *reds;
        let mut paid = paid_first;
        loop {
            if !paid {
                if elems == 0 {
                    self.elems = 0;
                    self.ix = ix;
                    self.d = d;
                    self.vp = vp;
                    self.v = v;
                    self.ph = ChunkPhase::AfterElems;
                    *reds = remaining_reds;
                    return;
                }
                elems -= 1;
                remaining_reds -= 1;
                if remaining_reds <= 0 {
                    self.elems = elems;
                    self.ix = ix;
                    self.d = d;
                    self.vp = vp;
                    self.v = v;
                    self.ph = ChunkPhase::ElemsBody;
                    *reds = remaining_reds;
                    return;
                }
            }
            paid = false;

            let hdr = stack_bitmap(stack.pop());
            ix += 1;
            let node = hxnode(hxns, ix);
            let vn = hxnode(hxns, ix + 1).hx;
            let dn = cdepth(v, vn);
            debug_assert!(v > vn);
            let mut hdr = hdr;
            let mut res = node.val;
            if node.is_collision_node() {
                let wat = d.max(dn);
                let mut dc = HAMT_MAX_LEVEL - 1;
                while dc > wat {
                    if consume(&mut remaining_reds, &mut self.debt, LOOP_DEPTH_2) {
                        self.elems = elems;
                        self.ix = ix;
                        self.d = d;
                        self.dn = dn;
                        self.vp = vp;
                        self.v = v;
                        self.vn = vn;
                        self.hdr = hdr;
                        self.res = res;
                        self.wat = wat;
                        self.dc = dc;
                        self.ph = ChunkPhase::L4Body;
                        *reds = remaining_reds;
                        return;
                    }
                    res = Self::collision_node(factory, heap, v, dc, res);
                    dc -= 1;
                }
            }

            if d < dn {
                while d < dn {
                    if consume(&mut remaining_reds, &mut self.debt, LOOP_DEPTH_2) {
                        self.elems = elems;
                        self.ix = ix;
                        self.d = d;
                        self.dn = dn;
                        self.vp = vp;
                        self.v = v;
                        self.vn = vn;
                        self.hdr = hdr;
                        self.res = res;
                        self.ph = ChunkPhase::L5Body;
                        *reds = remaining_reds;
                        return;
                    }
                    let slot = maskval(v, d);
                    stack.push(u64::from(hdr | (1 << slot)));
                    d += 1;
                    hdr = 0;
                }
                let slot = maskval(v, d);
                stack.push2(res.bits(), 1 << slot);
            } else if d == dn {
                let bp = 1 << maskval(v, d);
                stack.push2(res.bits(), u64::from(hdr | bp));
            } else {
                while dn != d {
                    if consume(&mut remaining_reds, &mut self.debt, LOOP_DEPTH_2) {
                        self.elems = elems;
                        self.ix = ix;
                        self.d = d;
                        self.dn = dn;
                        self.vp = vp;
                        self.v = v;
                        self.vn = vn;
                        self.hdr = hdr;
                        self.res = res;
                        self.ph = ChunkPhase::L6Body;
                        *reds = remaining_reds;
                        return;
                    }
                    let slot = maskval(v, d);
                    hdr |= 1 << slot;
                    let mut sz = hdr.count_ones() as usize;
                    let mut builder = factory.produce_boxed_words(heap, sz + 1, HALLOC_EXTRA);
                    builder.write_words(&[node_bitmap_header(hdr).bits(), res.bits()]);
                    sz -= 1;
                    // erl_map.c hashmap_from_chunked_array pops one word per YCF loop body.
                    while sz != 0 {
                        sz -= 1;
                        if consume(&mut remaining_reds, &mut self.debt, LOOP_DEPTH_3) {
                            self.elems = elems;
                            self.ix = ix;
                            self.d = d;
                            self.dn = dn;
                            self.vp = vp;
                            self.v = v;
                            self.vn = vn;
                            self.hdr = hdr;
                            self.res = res;
                            self.sz = sz;
                            self.pending = Some(builder);
                            self.ph = ChunkPhase::L7Body;
                            *reds = remaining_reds;
                            return;
                        }
                        builder.write_term_bits(stack.pop());
                    }
                    res = builder.finish();
                    hdr = stack_bitmap(stack.pop());
                    d -= 1;
                }
                stack.push2(res.bits(), u64::from(hdr));
            }
            vp = v;
            v = vn;
            d = dn;
        }
    }

    fn step(
        &mut self,
        hxns: &[HxNode],
        reds: &mut i64,
        heap: &mut ProcessHeap,
        factory: &mut HeapFactory,
    ) -> Option<Term> {
        // erl_map.c:940-959, OTP-29.1.1: use the default array until it grows or a
        // YCF yield needs it to survive this stack frame.
        let mut default = [MaybeUninit::uninit(); 16];
        let mut stack = ErtsEStack::new(&mut default);
        stack.change_allocator(ErtsAlcType::MAP_TRAP);
        stack.restore(&mut self.stack);
        let result = self.run(hxns, reds, heap, factory, &mut stack);
        if result.is_none() {
            stack.save(&mut self.stack);
        }
        result
    }

    fn run(
        &mut self,
        hxns: &[HxNode],
        reds: &mut i64,
        heap: &mut ProcessHeap,
        factory: &mut HeapFactory,
        stack: &mut ErtsEStack<'_, u64, 16>,
    ) -> Option<Term> {
        use ChunkPhase as C;
        let max_level = HAMT_MAX_LEVEL;
        let mut phase = self.ph;
        let mut remaining_reds = *reds;
        if pay_debt(&mut remaining_reds, &mut self.debt) {
            *reds = remaining_reds;
            return None;
        }
        macro_rules! chunk_tick {
            ($n:expr, $next:expr) => {{
                phase = $next;
                if consume(&mut remaining_reds, &mut self.debt, $n as i64) {
                    self.ph = phase;
                    *reds = remaining_reds;
                    return None;
                }
                continue;
            }};
        }
        loop {
            match phase {
                C::Init => {
                    if self.n == 1 {
                        // Every key shares all HAMT_MAX_LEVEL hash slots.
                        let node = hxnode(hxns, 0);
                        self.res = node.val;
                        self.v = node.hx;
                        self.d = max_level - 1;
                        phase = C::OneTest;
                    } else {
                        self.ix = 0;
                        self.d = 0;
                        let first = hxnode(hxns, 0);
                        self.vp = first.hx;
                        self.v = hxnode(hxns, 1).hx;
                        debug_assert!(self.vp > self.v);
                        self.slot = maskval(self.vp, self.d);
                        phase = C::L1Test;
                    }
                }
                C::OneTest => {
                    if self.d > 0 {
                        chunk_tick!(1, C::OneBody);
                    }
                    let slot = maskval(self.v, 0);
                    let root = produce_node(
                        factory,
                        heap,
                        0,
                        &[
                            head_bitmap_header(1 << slot).bits(),
                            self.size as u64,
                            self.res.bits(),
                        ],
                    );
                    *reds = remaining_reds;
                    return Some(root);
                }
                C::OneBody => {
                    self.res = Self::collision_node(factory, heap, self.v, self.d, self.res);
                    self.d -= 1;
                    phase = C::OneTest;
                }
                C::L1Test => {
                    if self.slot == maskval(self.v, self.d) {
                        chunk_tick!(1, C::L1Body);
                    }
                    phase = C::AfterL1;
                }
                C::L1Body => {
                    stack.push(1 << self.slot);
                    self.d += 1;
                    self.slot = maskval(self.vp, self.d);
                    phase = C::L1Test;
                }
                C::AfterL1 => {
                    let node = hxnode(hxns, self.ix);
                    self.res = node.val;
                    if node.is_collision_node() {
                        self.dc = max_level - 1;
                        phase = C::L2Test;
                    } else {
                        phase = C::PushFirst;
                    }
                }
                C::L2Test => {
                    if self.dc > self.d {
                        chunk_tick!(1, C::L2Body);
                    }
                    phase = C::PushFirst;
                }
                C::L2Body => {
                    self.res = Self::collision_node(factory, heap, self.vp, self.dc, self.res);
                    self.dc -= 1;
                    phase = C::L2Test;
                }
                C::PushFirst => {
                    stack.push2(self.res.bits(), 1 << self.slot);
                    // Remove first and last elements.
                    self.elems = self.n - 2;
                    phase = C::ElemsTest;
                }
                C::ElemsTest => {
                    self.run_simple_elements(
                        hxns,
                        &mut remaining_reds,
                        false,
                        heap,
                        factory,
                        stack,
                    );
                    phase = self.ph;
                    // run_simple_elements stops at a yield with the budget spent.
                    if remaining_reds <= 0 {
                        *reds = remaining_reds;
                        return None;
                    }
                }
                C::ElemsBody => {
                    self.run_simple_elements(hxns, &mut remaining_reds, true, heap, factory, stack);
                    phase = self.ph;
                    // run_simple_elements stops at a yield with the budget spent.
                    if remaining_reds <= 0 {
                        *reds = remaining_reds;
                        return None;
                    }
                }
                C::L4Test => {
                    if self.dc > self.wat {
                        chunk_tick!(LOOP_DEPTH_2, C::L4Body);
                    }
                    phase = C::Branch;
                }
                C::L4Body => {
                    self.res = Self::collision_node(factory, heap, self.v, self.dc, self.res);
                    self.dc -= 1;
                    phase = C::L4Test;
                }
                C::Branch => {
                    if self.d < self.dn {
                        // Next depth is higher (implies collision).
                        phase = C::L5Test;
                    } else if self.d == self.dn {
                        // No collisions at all.
                        let bp = 1 << maskval(self.v, self.d);
                        stack.push2(self.res.bits(), u64::from(self.hdr | bp));
                        phase = C::ElemEnd;
                    } else {
                        // A drop: build nodes and subtree.
                        phase = C::L6Test;
                    }
                }
                C::L5Test => {
                    if self.d < self.dn {
                        chunk_tick!(LOOP_DEPTH_2, C::L5Body);
                    }
                    self.slot = maskval(self.v, self.d);
                    stack.push2(self.res.bits(), 1 << self.slot);
                    phase = C::ElemEnd;
                }
                C::L5Body => {
                    self.slot = maskval(self.v, self.d);
                    stack.push(u64::from(self.hdr | (1 << self.slot)));
                    self.d += 1;
                    self.hdr = 0;
                    phase = C::L5Test;
                }
                C::L6Test => {
                    if self.dn != self.d {
                        chunk_tick!(LOOP_DEPTH_2, C::L6Body);
                    }
                    stack.push2(self.res.bits(), u64::from(self.hdr));
                    phase = C::ElemEnd;
                }
                C::L6Body => {
                    self.slot = maskval(self.v, self.d);
                    // OR the bit position before the size calculation to handle redundant
                    // collisions.
                    self.hdr |= 1 << self.slot;
                    self.sz = self.hdr.count_ones() as usize;
                    let mut builder = factory.produce_boxed_words(heap, self.sz + 1, HALLOC_EXTRA);
                    builder.write_words(&[node_bitmap_header(self.hdr).bits(), self.res.bits()]);
                    self.pending = Some(builder);
                    self.sz -= 1;
                    phase = C::L7Test;
                }
                C::L7Test => {
                    if self.sz != 0 {
                        // YCF consumes the reduction before popping the next stack word.
                        self.sz -= 1;
                        chunk_tick!(LOOP_DEPTH_3, C::L7Body);
                    }
                    phase = C::L6End;
                }
                C::L7Body => {
                    let word = stack.pop();
                    self.pending
                        .as_mut()
                        .expect("bitmap node allocation")
                        .write_term_bits(word);
                    phase = C::L7Test;
                }
                C::L6End => {
                    self.res = self
                        .pending
                        .take()
                        .expect("bitmap node allocation")
                        .finish();
                    // Pop the next hdr; it is pushed back if it is not needed.
                    self.hdr = stack_bitmap(stack.pop());
                    self.d -= 1;
                    phase = C::L6Test;
                }
                C::ElemEnd => {
                    self.vp = self.v;
                    self.v = self.vn;
                    self.d = self.dn;
                    phase = C::ElemsTest;
                }
                C::AfterElems => {
                    self.dn = cdepth(self.vp, self.v);
                    self.ix += 1;
                    let node = hxnode(hxns, self.ix);
                    self.res = node.val;
                    if node.is_collision_node() {
                        self.dc = max_level - 1;
                        phase = C::L8Test;
                    } else {
                        phase = C::AfterL8;
                    }
                }
                C::L8Test => {
                    if self.dc > self.dn {
                        chunk_tick!(1, C::L8Body);
                    }
                    phase = C::AfterL8;
                }
                C::L8Body => {
                    self.res = Self::collision_node(factory, heap, self.v, self.dc, self.res);
                    self.dc -= 1;
                    phase = C::L8Test;
                }
                C::AfterL8 => {
                    self.hdr = stack_bitmap(stack.pop());
                    phase = C::L9Test;
                }
                C::L9Test => {
                    if self.dn != 0 {
                        chunk_tick!(1, C::L9Body);
                    }
                    phase = C::RootStart;
                }
                C::L9Body => {
                    self.slot = maskval(self.v, self.dn);
                    self.hdr |= 1 << self.slot;
                    self.sz = self.hdr.count_ones() as usize;
                    let mut builder = factory.produce_boxed_words(heap, self.sz + 1, HALLOC_EXTRA);
                    builder.write_words(&[node_bitmap_header(self.hdr).bits(), self.res.bits()]);
                    self.pending = Some(builder);
                    self.sz -= 1;
                    phase = C::L10Test;
                }
                C::L10Test => {
                    if self.sz != 0 {
                        self.sz -= 1;
                        chunk_tick!(LOOP_DEPTH_2, C::L10Body);
                    }
                    phase = C::L9End;
                }
                C::L10Body => {
                    let word = stack.pop();
                    self.pending
                        .as_mut()
                        .expect("bitmap node allocation")
                        .write_term_bits(word);
                    phase = C::L10Test;
                }
                C::L9End => {
                    self.res = self
                        .pending
                        .take()
                        .expect("bitmap node allocation")
                        .finish();
                    self.hdr = stack_bitmap(stack.pop());
                    self.dn -= 1;
                    phase = C::L9Test;
                }
                C::RootStart => {
                    // And finally the root.
                    self.slot = maskval(self.v, self.dn);
                    self.hdr |= 1 << self.slot;
                    self.sz = self.hdr.count_ones() as usize;
                    let mut builder = factory.produce_boxed_words(heap, self.sz + 2, 0);
                    let header = if self.hdr == 0xffff {
                        HEAD_ARRAY_HEADER
                    } else {
                        head_bitmap_header(self.hdr)
                    };
                    builder.write_words(&[header.bits(), self.size as u64, self.res.bits()]);
                    self.pending = Some(builder);
                    self.sz -= 1;
                    phase = C::L11Test;
                }
                C::L11Test => {
                    if self.sz != 0 {
                        self.sz -= 1;
                        chunk_tick!(1, C::L11Body);
                    }
                    phase = C::RootEnd;
                }
                C::L11Body => {
                    let word = stack.pop();
                    self.pending
                        .as_mut()
                        .expect("map head allocation")
                        .write_term_bits(word);
                    phase = C::L11Test;
                }
                C::RootEnd => {
                    let root = self.pending.take().expect("map head allocation").finish();
                    debug_assert!(stack.is_empty());
                    *reds = remaining_reds;
                    return Some(root);
                }
            }
        }
    }
}

enum Stage {
    Sort(HashSort),
    Unsorted(Unsorted),
    SortedUnique(SortedUnique),
    Chunked(Chunked),
}

// Node allocation and immediate fill in erl_map.c:844-848 and :969-981, OTP-29.1.1.
fn produce_node(
    factory: &mut HeapFactory,
    heap: &mut ProcessHeap,
    extra: usize,
    words: &[u64],
) -> Term {
    let mut node = factory.produce_boxed_words(heap, words.len(), extra);
    node.write_words(words);
    node.finish()
}

/// Yielding `hashmap_from_unsorted_array`: sort, compact, annotate collisions, chunk.
///
/// Port of erts/emulator/beam/erl_map.c:774-1158 as transformed by YCF, OTP-29.1.1. All four
/// functions are `-f` (automatic) yielders and cost nothing for the calls between them.
pub struct HashmapBuild {
    hxns: crate::raw::HxNodeArray,
    factory: HeapFactory,
    stage: Stage,
}

impl HashmapBuild {
    /// Start building from the leaf records using the process heap factory.
    // Port of erl_map.c:534-536 (`erts_factory_proc_init`), OTP-29.1.1.
    pub fn new(hxns: crate::raw::HxNodeArray, heap: &mut ProcessHeap) -> Self {
        assert!(!hxns.is_empty());
        let sort = HashSort::new(hxns.len());
        Self {
            hxns,
            factory: HeapFactory::proc_init(heap),
            stage: Stage::Sort(sort),
        }
    }

    /// Run with `reds` reductions of budget left (the `ycf_nr_of_reductions` counter, which
    /// may end up negative). Returns the map once complete, `None` after a yield.
    pub fn step(
        &mut self,
        reds: &mut i64,
        heap: &mut ProcessHeap,
        random: &mut impl FnMut() -> u32,
    ) -> Option<Term> {
        let root = loop {
            match &mut self.stage {
                Stage::Sort(sort) => match sort.step(&mut self.hxns, reds, random)? {
                    true => self.stage = Stage::Unsorted(Unsorted::new()),
                    false if self.hxns.len() > 1 => {
                        let n = self.hxns.len();
                        self.stage = Stage::Chunked(Chunked::new(n, n));
                    }
                    false => break self.one_item(heap),
                },
                Stage::Unsorted(unsorted) => {
                    let unique = unsorted.step(&mut self.hxns, reds, random)?;
                    self.hxns.truncate(unique);
                    if unique == 1 {
                        break self.one_item(heap);
                    }
                    self.stage = Stage::SortedUnique(SortedUnique::new());
                }
                Stage::SortedUnique(sorted) => {
                    let elems = sorted.step(&mut self.hxns, reds, heap, &mut self.factory)?;
                    let size = self.hxns.len();
                    self.hxns.truncate(elems);
                    self.stage = Stage::Chunked(Chunked::new(elems, size));
                }
                Stage::Chunked(chunked) => {
                    break chunked.step(&self.hxns, reds, heap, &mut self.factory)?;
                }
            }
        };
        self.factory.erts_factory_close();
        Some(root)
    }

    fn one_item(&mut self, heap: &mut ProcessHeap) -> Term {
        produce_node(&mut self.factory, heap, 0, &one_item_head(&self.hxns))
    }
}

/// Backwards walk over the children of one map or collision node.
///
/// `next` visits children in reverse storage order; `next_back` visits them in storage order.
pub struct MapNodeChildren {
    node: Term,
    front: usize,
    back: usize,
    head: bool,
}

impl MapNodeChildren {
    /// Start iterating the children of a HAMT node or collision tuple.
    // Port of erts/emulator/beam/external.c:3411-3424 (ENC_HASHMAP_NODE), OTP-29.1.1.
    pub fn new(node: Term) -> Option<Self> {
        let view = HashMapNode::try_from(node).ok()?;
        let range = view.child_range();
        Some(Self {
            node,
            front: range.start,
            back: range.end,
            head: view.is_head(),
        })
    }

    /// Whether this is a HAMT head node that carries the map size and ETF header.
    pub fn is_head(&self) -> bool {
        self.head
    }

    fn child_at(&self, index: usize) -> Term {
        Term(boxed_word(self.node, index))
    }
}

impl Iterator for MapNodeChildren {
    type Item = Term;

    // Port of erts/emulator/beam/external.c:3411-3424 (ENC_HASHMAP_NODE), OTP-29.1.1.
    fn next(&mut self) -> Option<Self::Item> {
        if self.back <= self.front {
            return None;
        }
        self.back -= 1;
        Some(self.child_at(self.back))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.back.saturating_sub(self.front);
        (remaining, Some(remaining))
    }
}

impl DoubleEndedIterator for MapNodeChildren {
    // Port of erts/emulator/beam/external.c:3411-3424 (ENC_HASHMAP_NODE), OTP-29.1.1.
    fn next_back(&mut self) -> Option<Self::Item> {
        if self.back <= self.front {
            return None;
        }
        let index = self.front;
        self.front += 1;
        Some(self.child_at(index))
    }
}

/// Read a HAMT leaf's key and value without exposing its heap pointer.
// Port of erts/emulator/beam/external.c:3404-3419 (ENC_HASHMAP_NODE), OTP-29.1.1.
pub fn hashmap_leaf_pair(leaf: Term) -> Option<(Term, Term)> {
    Cons::try_from(leaf).ok().map(Cons::pair)
}

/// Backwards walk over a hashmap's entries, so that consing each one onto a list yields the
/// entries in `maps:to_list/1` order.
///
/// Port of erts/emulator/beam/erl_map.c:2337-2420 (hashmap_iterator_init with `reverse`,
/// hashmap_iterator_prev), OTP-29.1.1.
pub struct MapReverseIter {
    nodes: SmallVec<[MapNodeChildren; 16]>,
}

impl MapReverseIter {
    /// Start at the end of a hashmap; `None` for any other term.
    pub fn new(map: Term) -> Option<Self> {
        if map.classify() != TermKind::Map || !map.is_hashmap() {
            return None;
        }
        let mut iter = Self {
            nodes: SmallVec::new(),
        };
        iter.push_node(map);
        Some(iter)
    }

    fn push_node(&mut self, node: Term) {
        self.nodes
            .push(MapNodeChildren::new(node).expect("HAMT node"));
    }
}

impl Iterator for MapReverseIter {
    type Item = (Term, Term);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let Some(child) = self.nodes.last_mut()?.next() else {
                self.nodes.pop();
                continue;
            };
            if child.classify() == TermKind::List {
                return hashmap_leaf_pair(child);
            }
            self.push_node(child);
        }
    }
}
