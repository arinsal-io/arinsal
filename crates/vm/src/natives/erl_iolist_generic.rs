//! The walks of the iolist BIFs: sizing (`iolist_size/1`) and gathering (`iolist_to_binary/1`
//! and friends, `iolist_to_iovec/1`).
//!
//! Port of erts/emulator/beam/erl_iolist.c (ErtsIOListState, generic_iolist_size),
//! OTP-29.1.1, with a speed deviation (docs/runtime/byte-list-building.md): where erts walks the
//! list again to copy (generic_iolist_copy), the conversions here collect bytes and short leaves
//! in a [`ByteStage`] and longer leaves as references during the one walk, then allocate the
//! exact result and publish into it. The visiting order, the checks of each element and their
//! precedence are those of generic_iolist_size.

mod raw;
use arinsal_alloc::typed::ErtsAlcType;
use arinsal_term::raw::Cons;
use arinsal_term::raw::byte_stage::{
    ByteStage, Output, STAGE_INLINE, SavedStage, StagedBytes, StagedLeaf,
};
use arinsal_term::raw::cons_run::{CellAreas, count_byte_run};
use arinsal_term::raw::estack::{ErtsEStack, ErtsSavedEStack};
use arinsal_term::{ConsHeapChain, ProcessHeap, ProcessHeapHandle, Term};
use std::mem::MaybeUninit;

pub(crate) use raw::copy_bits;

/// `ERTS_IOLIST_SIZE_YIELDS_COUNT_PER_RED`.
const YIELDS_PER_RED: i32 = 8;
/// `ERTS_IOLIST_COPY_BITS_PER_YIELD_COUNT`.
const COPY_BITS_PER_YIELD: usize = 32 * 8;
/// `IOL2V_COPY_THRESHOLD`: `ERL_ONHEAP_BITS_LIMIT * 8` bits.
const IOL2V_COPY_THRESHOLD: usize = 64 * 8 * 8;

/// Inline entries of the stack of list tails. erts has 16; a list nested deeper on its head
/// side than that would allocate (docs/runtime/byte-list-building.md).
const TAILS: usize = 256;
/// Inline entries of the stack of leaf references.
const REFS: usize = 64;

/// `enum iolist_action`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum IolistAction {
    Ok,
    Overflow,
    Type,
    Yield,
}

/// `BUMP_REDS` for the yield counts used of `init`.
// Port of erts/emulator/beam/erl_iolist.c:246-250 (L_return), OTP-29.1.1.
#[inline(always)]
fn finish_reds(p: &mut crate::CP<'_>, init: i32, left: i32) -> i32 {
    let reds = (init - left - 1) / YIELDS_PER_RED + 1;
    crate::natives::bif::bump_reds(p, reds);
    reds
}

/// The cursor of a walk: `estack` and `obj` of `ErtsIOListState`.
struct Cursor {
    tails: ErtsSavedEStack<Term, TAILS>,
    obj: Term,
}

impl Cursor {
    fn new(obj: Term) -> Self {
        Self {
            tails: ErtsSavedEStack::new(),
            obj,
        }
    }
}

/// What a walk does with the elements it visits.
trait Sink {
    /// Whether the walk uses exactly the yield counts of generic_iolist_size. The error frame of
    /// `iolist_to_iovec/1` names the continuation once the walk has trapped, so where it traps
    /// is visible there.
    const ERTS_COUNTS: bool = false;

    /// Take the byte of a head, or report that the size overflows.
    fn byte(&mut self, head: Term) -> bool;

    /// Take byte heads from `*list`, the tail of the cell `prev`, for at most `ticks` yield
    /// counts; returns the counts used.
    fn run(
        &mut self,
        areas: impl Fn() -> CellAreas,
        prev: Term,
        list: &mut Term,
        ticks: usize,
    ) -> usize;

    /// Take a bitstring, or say why not: `Type` for a bitstring of the wrong unit.
    fn leaf(&mut self, term: Term) -> Option<IolistAction>;
}

/// Visit the elements from the cursor in the order of generic_iolist_size: one yield count per
/// cell and per list end, or per block of eight adjacent byte cells unless `S::ERTS_COUNTS`.
// Port of erts/emulator/beam/erl_iolist.c:114 (generic_iolist_size), OTP-29.1.1.
#[inline(always)]
fn walk<S: Sink>(
    cursor: &mut Cursor,
    left: &mut i32,
    heap: &ProcessHeap,
    sink: &mut S,
) -> IolistAction {
    let mut inline = [const { MaybeUninit::uninit() }; TAILS];
    let mut stack = ErtsEStack::new(&mut inline);
    // Port of erts/emulator/beam/erl_iolist.c:138 (generic_iolist_size), OTP-29.1.1.
    stack.change_allocator(ErtsAlcType::SAVED_ESTACK);
    stack.restore(&mut cursor.tails);
    let mut obj = cursor.obj;
    let mut yield_count = *left;
    let action = 'traverse: loop {
        while let Some(cell) = Cons::list_val(obj) {
            yield_count -= 1;
            if yield_count <= 0 {
                break 'traverse IolistAction::Yield;
            }
            let (head, mut tail) = cell.pair();
            if arinsal_term::raw::is_byte(head) {
                if !sink.byte(head) {
                    break 'traverse IolistAction::Overflow;
                }
                // Look for a run where at least two cells follow. It stops before the count that
                // yields.
                if let Some(next) = Cons::list_val(tail)
                    && let (byte, after) = next.pair()
                    && arinsal_term::raw::is_byte(byte)
                    && Cons::list_val(after).is_some()
                {
                    let ticks = (yield_count - 1) as usize;
                    yield_count -= sink.run(|| CellAreas::new(heap), obj, &mut tail, ticks) as i32;
                }
            } else {
                match sink.leaf(head) {
                    Some(IolistAction::Ok) => {}
                    Some(action) => break 'traverse action,
                    None if Cons::list_val(head).is_some() => {
                        // An empty tail has nothing to come back for.
                        if S::ERTS_COUNTS || tail != Term::NIL {
                            stack.push(tail);
                        }
                        obj = head;
                        continue;
                    }
                    None if head == Term::NIL => {}
                    None => break 'traverse IolistAction::Type,
                }
            }
            obj = tail;
        }
        yield_count -= 1;
        if yield_count <= 0 {
            break IolistAction::Yield;
        }
        if obj != Term::NIL {
            match sink.leaf(obj) {
                Some(IolistAction::Ok) => {}
                Some(action) => break action,
                None => break IolistAction::Type,
            }
        }
        if stack.is_empty() {
            break IolistAction::Ok;
        }
        obj = stack.pop();
    };
    if matches!(action, IolistAction::Yield | IolistAction::Overflow) {
        cursor.obj = obj;
        let mut tails = ErtsSavedEStack::new();
        stack.save(&mut tails);
        cursor.tails = tails;
    }
    *left = yield_count;
    action
}

// ---- iolist_size -------------------------------------------------------------------------

/// `ErtsIOListState` of `iolist_size/1`.
pub(crate) struct IolistState {
    cursor: Cursor,
    /// In bits.
    pub(crate) size: usize,
    pub(crate) reds_left: i32,
}

impl IolistState {
    /// `ERTS_IOLIST_STATE_INITER`.
    pub(crate) fn new(obj: Term) -> Self {
        Self {
            cursor: Cursor::new(obj),
            size: 0,
            reds_left: 0,
        }
    }
}

/// The size in bits of what was visited.
struct SizeSink(usize);

/// [`count_byte_run`] apart from the walk, whose few values then stay in registers.
#[inline(never)]
fn size_run(
    areas: impl Fn() -> CellAreas,
    prev: Term,
    mut list: Term,
    cells: usize,
    ticks: usize,
) -> (usize, usize, Term) {
    let (cells, used) = count_byte_run(areas, prev, &mut list, cells, ticks);
    (cells, used, list)
}

impl Sink for SizeSink {
    #[inline(always)]
    fn byte(&mut self, _head: Term) -> bool {
        let Some(size) = self.0.checked_add(8) else {
            return false;
        };
        self.0 = size;
        true
    }

    #[inline(always)]
    fn run(
        &mut self,
        areas: impl Fn() -> CellAreas,
        prev: Term,
        list: &mut Term,
        ticks: usize,
    ) -> usize {
        let (cells, used, next) = size_run(areas, prev, *list, (usize::MAX - self.0) / 8, ticks);
        self.0 += 8 * cells;
        *list = next;
        used
    }

    #[inline(always)]
    fn leaf(&mut self, term: Term) -> Option<IolistAction> {
        let (_, _, bits) = raw::get_bitstring(term)?;
        if bits % 8 != 0 {
            return Some(IolistAction::Type);
        }
        let Some(size) = self.0.checked_add(bits) else {
            return Some(IolistAction::Overflow);
        };
        self.0 = size;
        Some(IolistAction::Ok)
    }
}

/// `generic_iolist_size(state, ERTS_UINT_MAX, 8, 1)`. After `Overflow` the cursor is at the
/// element that did not fit.
// Port of erts/emulator/beam/erl_iolist.c:114 (generic_iolist_size), OTP-29.1.1.
pub(crate) fn generic_iolist_size(state: &mut IolistState, p: &mut crate::CP<'_>) -> IolistAction {
    if state.reds_left <= 0 {
        return IolistAction::Yield;
    }
    let init = YIELDS_PER_RED * state.reds_left;
    let mut left = init;
    let mut sink = SizeSink(state.size);
    let action = walk(&mut state.cursor, &mut left, p.heap(), &mut sink);
    state.size = sink.0;
    if action == IolistAction::Yield {
        crate::natives::bif::bump_all_reds(p);
        state.reds_left = 0;
    } else {
        state.reds_left -= finish_reds(p, init, left);
    }
    action
}

// ---- conversions -------------------------------------------------------------------------

/// A leaf published from where it is, and the staged bytes in front of it.
#[derive(Clone, Copy)]
struct LeafRef {
    at: usize,
    leaf: Term,
}

/// A parked conversion. The process does not collect while its magic binary holds one, so the
/// terms in it stay valid; dropping it frees everything else.
pub(crate) enum GatherState {
    Walking(Walking),
    Publishing(Publishing),
}

/// A conversion parked in its walk.
pub(crate) struct Walking {
    cursor: Cursor,
    refs: ErtsSavedEStack<LeafRef, REFS>,
    stage: SavedStage,
    ref_bits: usize,
}

/// A conversion parked in its publication.
pub(crate) struct Publishing {
    refs: ErtsSavedEStack<LeafRef, REFS>,
    stage: SavedStage,
    publication: Publication,
}

/// What a call of a conversion comes to.
pub(crate) enum Gathered {
    Done(Term),
    /// `BUMP_ALL_REDS` is done; call [`resume`] with the state.
    Yield(GatherState),
    SystemLimit,
    Badarg,
}

/// `IOL_SHOULD_COPY(VecThreshold, Unit, offset, size)`.
#[inline(always)]
fn should_copy<const VEC: bool>(start: usize, bits: usize) -> bool {
    !VEC || bits <= IOL2V_COPY_THRESHOLD || !start.is_multiple_of(8)
}

/// Whether `iolist_to_iovec/1` copies a referenced leaf.
fn copies_leaf(leaf: Term) -> bool {
    let (_, start, bits) = raw::get_bitstring(leaf).expect("a bitstring leaf");
    should_copy::<true>(start, bits)
}

/// Collects a conversion's output; `UNIT` is 1 for `list_to_bitstring/1`, else 8, and `VEC`
/// holds for `iolist_to_iovec/1`.
struct GatherSink<'a, const UNIT: usize, const VEC: bool> {
    stage: ByteStage<'a>,
    refs: ErtsEStack<'a, LeafRef, REFS>,
    /// Bits of the referenced leaves that are copied.
    ref_bits: usize,
}

/// Reference a leaf that is not staged, with `at` bytes staged before it.
#[inline(always)]
fn reference<const UNIT: usize, const VEC: bool>(
    refs: &mut ErtsEStack<'_, LeafRef, REFS>,
    ref_bits: &mut usize,
    at: usize,
    leaf: Term,
    (start, bits): (usize, usize),
) -> IolistAction {
    if !bits.is_multiple_of(UNIT) {
        return IolistAction::Type;
    }
    if should_copy::<VEC>(start, bits) {
        let Some(sum) = ref_bits.checked_add(bits) else {
            return IolistAction::Overflow;
        };
        *ref_bits = sum;
    }
    refs.push(LeafRef { at, leaf });
    IolistAction::Ok
}

impl<const UNIT: usize, const VEC: bool> Sink for GatherSink<'_, UNIT, VEC> {
    const ERTS_COUNTS: bool = VEC;

    #[inline(always)]
    fn byte(&mut self, head: Term) -> bool {
        self.stage.push_byte(head);
        true
    }

    #[inline(always)]
    fn run(
        &mut self,
        areas: impl Fn() -> CellAreas,
        prev: Term,
        list: &mut Term,
        ticks: usize,
    ) -> usize {
        let most = if Self::ERTS_COUNTS { ticks } else { usize::MAX };
        let (cells, used) = self.stage.push_run(areas, prev, list, most, ticks);
        if Self::ERTS_COUNTS { cells } else { used }
    }

    #[inline(always)]
    fn leaf(&mut self, term: Term) -> Option<IolistAction> {
        match self.stage.push_leaf(term) {
            StagedLeaf::Staged => Some(IolistAction::Ok),
            StagedLeaf::NotBitstring => None,
            StagedLeaf::Large(start, bits) => {
                let at = self.stage.len();
                let (refs, ref_bits) = (&mut self.refs, &mut self.ref_bits);
                Some(reference::<UNIT, VEC>(
                    refs,
                    ref_bits,
                    at,
                    term,
                    (start, bits),
                ))
            }
        }
    }
}

/// The result being filled.
pub(crate) struct Publication {
    /// The bitstring or, for `iolist_to_iovec/1`, the `BinRef` of the common binary (NIL when
    /// nothing is copied) and in the end the list.
    result: Term,
    output: Option<Output>,
    /// Staged bytes published.
    staged: usize,
    /// References published and the bits copied of the next one.
    refs: usize,
    leaf_bits: usize,
    /// `vec_start` and `vec_tail` of `ErtsIOListCopyState`.
    vec_start: usize,
    vec_tail: ConsHeapChain,
}

impl Publication {
    /// `list_to_bitstring_engine` and `iolist_to_iovec_engine` after sizing: allocate the exact
    /// output. We cannot fail from here on.
    #[inline(always)]
    fn new<const VEC: bool>(p: &mut crate::CP<'_>, bits: usize) -> Self {
        let mut heap = ProcessHeapHandle(p.heap_mut());
        let (result, output) = if !VEC {
            let (term, output) = Output::bitstring(&mut heap, bits);
            (term, Some(output))
        } else if bits != 0 {
            let (bin_ref, output) = Output::iovec_binary(&mut heap, bits / 8);
            (bin_ref, Some(output))
        } else {
            (Term::NIL, None)
        };
        Self {
            result,
            output,
            staged: 0,
            refs: 0,
            leaf_bits: 0,
            vec_start: 0,
            vec_tail: ConsHeapChain::new(),
        }
    }

    /// Append the copied bytes since the last element, then `leaf`, to the vector.
    // Port of erts/emulator/beam/erl_iolist.c (generic_iolist_copy_vec_enqueue), OTP-29.1.1.
    fn vec_enqueue(&mut self, p: &mut crate::CP<'_>, leaf: Option<Term>) {
        let mut heap = ProcessHeapHandle(p.heap_mut());
        if let Some(output) = &self.output
            && self.vec_start < output.filled()
        {
            let copied = output.filled_since(&mut heap, self.result, self.vec_start);
            self.vec_start = output.filled();
            self.vec_tail.push(&mut heap, copied, 0).expect("HAlloc");
        }
        if let Some(leaf) = leaf {
            self.vec_tail.push(&mut heap, leaf, 0).expect("HAlloc");
        }
    }

    /// Fill the output: one yield count per reference and per 32 bytes copied. Whether it is
    /// complete.
    // The yield counts are those of erts/emulator/beam/erl_iolist.c (generic_iolist_copy,
    // generic_iolist_copy_bitstring), OTP-29.1.1, without the visits of cells.
    #[inline(always)]
    fn publish<const VEC: bool>(
        &mut self,
        p: &mut crate::CP<'_>,
        left: &mut i32,
        bytes: &mut StagedBytes<'_>,
        refs: &[LeafRef],
    ) -> bool {
        loop {
            let next = refs.get(self.refs).copied();
            let ahead = next.map_or(bytes.len(), |next| next.at - self.staged);
            if ahead != 0 {
                if *left <= 0 {
                    return false;
                }
                let n = ahead.min((*left as usize + 1) * (COPY_BITS_PER_YIELD / 8));
                let output = self.output.as_mut().expect("staged bytes have an output");
                output.append_staged(bytes, n);
                self.staged += n;
                if n != ahead {
                    return false;
                }
                *left -= (n / (COPY_BITS_PER_YIELD / 8)) as i32;
            }
            let Some(LeafRef { leaf, .. }) = next else {
                break;
            };
            *left -= 1;
            if *left <= 0 {
                return false;
            }
            if VEC && !copies_leaf(leaf) {
                self.vec_enqueue(p, Some(leaf));
            } else {
                let most = (*left as usize + 1) * COPY_BITS_PER_YIELD;
                let output = self.output.as_mut().expect("copied leaves have an output");
                let (n, rest) = output.append_leaf(leaf, self.leaf_bits, most);
                if rest != 0 {
                    self.leaf_bits += n;
                    return false;
                }
                self.leaf_bits = 0;
                *left -= (n / COPY_BITS_PER_YIELD) as i32;
            }
            self.refs += 1;
        }
        if VEC {
            self.vec_enqueue(p, None);
            self.result =
                std::mem::replace(&mut self.vec_tail, ConsHeapChain::new()).finish(Term::NIL);
        }
        true
    }
}

/// Convert `obj`, or stop at an error or when `reds_left` is used.
///
/// The walk uses at most the yield counts of generic_iolist_size and publication at most those
/// of generic_iolist_copy, so a call costs at most the reductions it costs in erts.
#[inline(always)]
pub(crate) fn gather<const UNIT: usize, const VEC: bool>(
    p: &mut crate::CP<'_>,
    reds_left: i32,
    obj: Term,
) -> Gathered {
    let cursor = Cursor::new(obj);
    walk_and_publish::<UNIT, VEC>(p, reds_left, cursor, None)
}

/// Continue a parked conversion.
#[inline(never)]
pub(crate) fn resume<const UNIT: usize, const VEC: bool>(
    p: &mut crate::CP<'_>,
    reds_left: i32,
    state: GatherState,
) -> Gathered {
    match state {
        GatherState::Walking(walking) => {
            let Walking {
                cursor,
                refs,
                stage,
                ref_bits,
            } = walking;
            walk_and_publish::<UNIT, VEC>(p, reds_left, cursor, Some((refs, stage, ref_bits)))
        }
        GatherState::Publishing(mut parked) => {
            if reds_left <= 0 {
                return Gathered::Yield(GatherState::Publishing(parked));
            }
            let init = YIELDS_PER_RED * reds_left;
            let mut inline = [const { MaybeUninit::uninit() }; REFS];
            let mut refs = ErtsEStack::new(&mut inline);
            refs.restore(&mut parked.refs);
            let bytes = parked.stage.into_bytes();
            publish::<VEC>(p, (init, init), parked.publication, bytes, refs)
        }
    }
}

#[inline(always)]
fn walk_and_publish<const UNIT: usize, const VEC: bool>(
    p: &mut crate::CP<'_>,
    reds_left: i32,
    mut cursor: Cursor,
    parked: Option<(ErtsSavedEStack<LeafRef, REFS>, SavedStage, usize)>,
) -> Gathered {
    let mut array = [const { MaybeUninit::uninit() }; STAGE_INLINE];
    let mut inline = [const { MaybeUninit::uninit() }; REFS];
    let mut sink = GatherSink::<UNIT, VEC> {
        stage: ByteStage::new(&mut array),
        refs: ErtsEStack::new(&mut inline),
        ref_bits: 0,
    };
    sink.refs.change_allocator(ErtsAlcType::SAVED_ESTACK);
    if let Some((mut refs, stage, ref_bits)) = parked {
        sink.refs.restore(&mut refs);
        if !stage.is_empty() {
            sink.stage = ByteStage::resume(stage);
        }
        sink.ref_bits = ref_bits;
    }
    let init = YIELDS_PER_RED * reds_left.max(0);
    let mut left = init;
    // Without reductions the walk is parked where it is, as in erts.
    let action = walk(&mut cursor, &mut left, p.heap(), &mut sink);
    let GatherSink {
        stage,
        refs,
        ref_bits,
    } = sink;
    if action == IolistAction::Yield {
        return park_walk(p, reds_left, cursor, stage, refs, ref_bits);
    }
    // Staged bytes count towards the size here only: an overflow they caused came before the
    // element the walk stopped at.
    let error = match (action, ref_bits.checked_add(8 * stage.len())) {
        (IolistAction::Ok, Some(bits)) => {
            let publication = Publication::new::<VEC>(p, bits);
            return publish::<VEC>(p, (init, left), publication, stage.finish(), refs);
        }
        (IolistAction::Overflow, _) | (_, None) => Gathered::SystemLimit,
        _ => Gathered::Badarg,
    };
    finish_reds(p, init, left);
    error
}

/// `L_yield` of the walk.
#[cold]
#[inline(never)]
fn park_walk(
    p: &mut crate::CP<'_>,
    reds_left: i32,
    cursor: Cursor,
    stage: ByteStage<'_>,
    stack: ErtsEStack<'_, LeafRef, REFS>,
    ref_bits: usize,
) -> Gathered {
    if reds_left > 0 {
        crate::natives::bif::bump_all_reds(p);
    }
    let mut refs = ErtsSavedEStack::new();
    if !stack.is_empty() {
        stack.save(&mut refs);
    }
    Gathered::Yield(GatherState::Walking(Walking {
        cursor,
        refs,
        stage: stage.save(),
        ref_bits,
    }))
}

/// Publish with the yield counts `(init, left)` of this call.
#[inline(always)]
fn publish<const VEC: bool>(
    p: &mut crate::CP<'_>,
    (init, mut left): (i32, i32),
    mut publication: Publication,
    mut bytes: StagedBytes<'_>,
    refs: ErtsEStack<'_, LeafRef, REFS>,
) -> Gathered {
    if publication.publish::<VEC>(p, &mut left, &mut bytes, refs.entries()) {
        finish_reds(p, init, left);
        return Gathered::Done(publication.result);
    }
    crate::natives::bif::bump_all_reds(p);
    let mut saved = ErtsSavedEStack::new();
    refs.save(&mut saved);
    Gathered::Yield(GatherState::Publishing(Publishing {
        refs: saved,
        stage: bytes.save(),
        publication,
    }))
}
