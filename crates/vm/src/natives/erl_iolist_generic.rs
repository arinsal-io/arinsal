//! `generic_iolist_size` and `generic_iolist_copy` of erl_iolist.c.
//!
//! Port of erts/emulator/beam/erl_iolist.c (ErtsIOListState, ErtsIOListCopyState,
//! generic_iolist_size, generic_iolist_copy, generic_iolist_copy_bitstring,
//! generic_iolist_copy_vec_enqueue), OTP-29.1.1. erts instantiates both functions through
//! `ERTS_FORCE_INLINE` with constant `VecThreshold`, `Unit`, `ErrorSupport` and `YieldSupport`;
//! the yielding callers of this port (`iolist_size/1`, `list_to_binary/1` and friends,
//! `iolist_to_iovec/1`) use `YieldSupport = 1`, `ErrorSupport = 0`.

mod raw;
use arinsal_alloc::typed::ErtsAlcType;
use arinsal_term::raw::Cons;
use arinsal_term::raw::estack::{ErtsEStack, ErtsSavedEStack};
use arinsal_term::{ConsHeapChain, Term};

pub(crate) use raw::copy_bits;

/// `ERTS_IOLIST_SIZE_YIELDS_COUNT_PER_RED`.
const YIELDS_PER_RED: i32 = 8;
/// `ERTS_IOLIST_COPY_BITS_PER_YIELD_COUNT`.
const COPY_BITS_PER_YIELD: usize = 32 * 8;
/// `ERTS_UINT_MAX` as the `VecThreshold` that suppresses the iovec logic.
pub(crate) const NO_VEC: usize = usize::MAX;

/// `enum iolist_action`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum IolistAction {
    Ok,
    Overflow,
    Type,
    Yield,
}

/// `ErtsIOListState`.
pub(crate) struct IolistState {
    pub(crate) estack: ErtsSavedEStack<Term, 16>,
    pub(crate) obj: Term,
    /// In bits.
    pub(crate) size: usize,
    pub(crate) have_size: bool,
    pub(crate) reds_left: i32,
}

impl IolistState {
    /// `ERTS_IOLIST_STATE_INITER`.
    pub(crate) fn new(obj: Term) -> Self {
        Self {
            estack: ErtsSavedEStack::new(),
            obj,
            size: 0,
            have_size: false,
            reds_left: 0,
        }
    }

    /// `state.reds_left = ERTS_BIF_REDS_LEFT(c_p)`.
    pub(crate) fn set_reds_left(&mut self, p: &crate::CP<'_>) {
        self.reds_left = p.heap().abi.fcalls;
    }

    /// `BUMP_REDS` for `used` yield counts and the reductions left.
    #[inline(always)]
    fn finish_reds(&mut self, p: &mut crate::CP<'_>, init: i32, yield_count: i32) {
        let reds = (init - yield_count - 1) / YIELDS_PER_RED + 1;
        crate::natives::bif::bump_reds(p, reds);
        self.reds_left -= reds;
    }

    /// `L_yield`: `BUMP_ALL_REDS`, `reds_left = 0`, keep the cursor.
    // Port of erts/emulator/beam/erl_iolist.c:283,643 (L_yield), OTP-29.1.1.
    fn yield_pass(&mut self, p: &mut crate::CP<'_>, obj: Term) {
        crate::natives::bif::bump_all_reds(p);
        self.reds_left = 0;
        self.obj = obj;
    }
}

/// A binary leaf copied in several yields: `from_base`, `from_offset` and `from_size`.
#[derive(Default)]
struct PartialLeaf {
    base: usize,
    offset: usize,
    size: usize,
}

/// The iovec part of `ErtsIOListCopyState`: `bin_ref`, `vec_start` and `vec_tail`.
struct Vec2 {
    bin_ref: Term,
    vec_start: usize,
    vec_tail: ConsHeapChain,
}

/// `ErtsIOListCopyState`.
pub(crate) struct CopyState {
    pub(crate) iolist: IolistState,
    vec: Vec2,
    from: PartialLeaf,
    /// The allocation's payload address. The result term keeps it alive while GC is disabled.
    pub(crate) to_base: usize,
    to_offset: usize,
}

impl CopyState {
    /// `ERTS_IOLIST_COPY_STATE_INITER`.
    pub(crate) fn new(obj: Term) -> Self {
        Self {
            iolist: IolistState::new(obj),
            vec: Vec2 {
                bin_ref: Term::NIL,
                vec_start: 0,
                vec_tail: ConsHeapChain::new(),
            },
            from: PartialLeaf::default(),
            to_base: 0,
            to_offset: 0,
        }
    }

    /// The common off-heap binary that `iolist_to_iovec` copies into: `state->copy.bin_ref` and
    /// `to_base`.
    pub(crate) fn set_vec_output(&mut self, bin_ref: Term, to_base: usize) {
        self.vec.bin_ref = bin_ref;
        self.to_base = to_base;
    }

    /// `state->copy.vec_tail = &state->result`.
    pub(crate) fn start_vec_result(&mut self) {
        self.vec.vec_tail = ConsHeapChain::new();
    }

    /// The finished list of `iolist_to_iovec` (`state->result`).
    pub(crate) fn take_vec_result(&mut self) -> Term {
        std::mem::replace(&mut self.vec.vec_tail, ConsHeapChain::new()).finish(Term::NIL)
    }
}

/// `is_byte` followed by `unsigned_val` for the copy pass.
// Port of erts/emulator/beam/erl_iolist.c:481-492, OTP-29.1.1.
#[inline(always)]
fn as_byte(term: Term) -> Option<u8> {
    arinsal_term::raw::is_byte(term).then(|| (term.word() >> 4) as u8)
}

/// `IOL_SHOULD_COPY(VecThreshold, Unit, offset, size)`.
#[inline(always)]
fn should_copy<const UNIT: usize>(threshold: usize, start_bit: usize, bit_len: usize) -> bool {
    bit_len <= threshold || !start_bit.is_multiple_of(UNIT)
}

/// Bytes of the call-local stage of a fresh unit-8 list conversion.
pub(crate) const STAGE_BYTES: usize = 4096;

/// Call-local output of a fresh `list_to_binary`-family conversion, filled by the sizing walk.
///
/// While `active`, the first `len` bytes are exactly the output of the visited prefix. Byte
/// heads and leaves shorter than one copy quantum (`ERTS_IOLIST_COPY_BITS_PER_YIELD_COUNT`) are
/// collected; a longer leaf, a full stage or a suspension ends collection, and the ordinary
/// copy pass then produces the result. The stage holds no terms and never outlives the call.
/// Speed deviation from erts (docs/runtime/byte-list-building.md): erts always walks twice.
pub(crate) struct ByteStage {
    len: usize,
    active: bool,
    /// Visits of the completed sizing walk (`init - yield_count`).
    visits: i32,
    buf: [std::mem::MaybeUninit<u8>; STAGE_BYTES],
}

impl ByteStage {
    pub(crate) fn new() -> Self {
        Self {
            len: 0,
            active: true,
            visits: 0,
            buf: [const { std::mem::MaybeUninit::uninit() }; STAGE_BYTES],
        }
    }

    /// The uninitialized remainder of an active stage.
    #[inline(always)]
    fn room(&mut self) -> &mut [std::mem::MaybeUninit<u8>] {
        &mut self.buf[self.len..]
    }

    #[inline(always)]
    fn push_byte(&mut self, byte: Term) {
        if self.active && self.len < STAGE_BYTES {
            self.buf[self.len].write((byte.word() >> 4) as u8);
            self.len += 1;
        } else {
            self.active = false;
        }
    }

    /// Stage a whole-byte leaf below one copy quantum, or end collection.
    #[inline(always)]
    fn push_leaf(&mut self, (source, start, bits): (*const u8, usize, usize)) {
        let bytes = bits / 8;
        if self.active && bits < COPY_BITS_PER_YIELD && bytes <= STAGE_BYTES - self.len {
            raw::stage_leaf(&mut self.buf[self.len..self.len + bytes], source, start);
            self.len += bytes;
        } else {
            self.active = false;
        }
    }
}

/// The bytes of a run of byte-headed cells from `*obj`, at most `limit` cells, stored into
/// `out` when `STORE`. `*obj` is left at the first cell not consumed (or the final tail).
// Speed deviation from erts/emulator/beam/erl_iolist.c (generic_iolist_size): the visit credit,
// overflow bound and stage room are folded into one limit computed before the run.
#[inline(always)]
fn byte_run<const STORE: bool>(
    obj: &mut Term,
    limit: usize,
    out: &mut [std::mem::MaybeUninit<u8>],
) -> usize {
    let limit = if STORE { out.len().min(limit) } else { limit };
    let mut cur = *obj;
    let mut n = 0;
    while n < limit {
        let Some(cell) = Cons::list_val(cur) else {
            break;
        };
        let (head, tail) = cell.pair();
        if !arinsal_term::raw::is_byte(head) {
            break;
        }
        if STORE {
            out[n].write((head.word() >> 4) as u8);
        }
        n += 1;
        cur = tail;
    }
    *obj = cur;
    n
}

/// `generic_iolist_size(state, VecThreshold, Unit, 1)`; a fresh unit-8 conversion also passes
/// its [`ByteStage`].
// Port of erts/emulator/beam/erl_iolist.c:114 (generic_iolist_size), OTP-29.1.1.
#[inline(always)]
pub(crate) fn generic_iolist_size<const THRESHOLD: usize, const UNIT: usize>(
    state: &mut IolistState,
    p: &mut crate::CP<'_>,
    mut stage: Option<&mut ByteStage>,
) -> IolistAction {
    if state.reds_left <= 0 {
        return IolistAction::Yield;
    }
    let init = YIELDS_PER_RED * state.reds_left;
    let mut yield_count = init;
    let mut obj = state.obj;
    let mut size = state.size;
    let mut default = [const { std::mem::MaybeUninit::uninit() }; 16];
    let mut stack = ErtsEStack::new(&mut default);
    // Port of erts/emulator/beam/erl_iolist.c:138 (generic_iolist_size), OTP-29.1.1.
    stack.change_allocator(ErtsAlcType::SAVED_ESTACK);
    stack.restore(&mut state.estack);
    let action = 'traverse: loop {
        while let Some(cell) = Cons::list_val(obj) {
            yield_count -= 1;
            if yield_count <= 0 {
                break 'traverse IolistAction::Yield;
            }
            let (head, mut tail) = cell.pair();
            if arinsal_term::raw::is_byte(head) {
                if size > usize::MAX - 8 {
                    break 'traverse IolistAction::Overflow;
                }
                size += 8;
                if let Some(stage) = stage.as_deref_mut() {
                    stage.push_byte(head);
                    // A conversion continues with a run when the next head is a byte too.
                    // Each cell is one visit; the run stops before the visit that exhausts
                    // the credit or overflows the size, which the per-cell code takes exactly
                    // as erts does.
                    if let Some(next) = Cons::list_val(tail)
                        && arinsal_term::raw::is_byte(next.head())
                    {
                        let limit = ((yield_count - 1) as usize).min((usize::MAX - size) / 8);
                        let n = if stage.active {
                            let n = byte_run::<true>(&mut tail, limit, stage.room());
                            stage.len += n;
                            n
                        } else {
                            byte_run::<false>(&mut tail, limit, &mut [])
                        };
                        yield_count -= n as i32;
                        size += 8 * n;
                    }
                }
            } else {
                if let Some(leaf @ (_, start, bits)) = raw::get_bitstring(head) {
                    if bits % UNIT != 0 {
                        break 'traverse IolistAction::Type;
                    }
                    if should_copy::<UNIT>(THRESHOLD, start, bits) {
                        if size > usize::MAX - bits {
                            break 'traverse IolistAction::Overflow;
                        }
                        size += bits;
                        if let Some(stage) = stage.as_deref_mut() {
                            stage.push_leaf(leaf);
                        }
                    }
                } else if Cons::list_val(head).is_some() {
                    stack.push(tail);
                    obj = head;
                    continue;
                } else if head != Term::NIL {
                    break 'traverse IolistAction::Type;
                }
            }
            obj = tail;
        }
        yield_count -= 1;
        if yield_count <= 0 {
            break IolistAction::Yield;
        }
        if let Some(leaf @ (_, start, bits)) = raw::get_bitstring(obj) {
            if bits % UNIT != 0 {
                break IolistAction::Type;
            }
            if should_copy::<UNIT>(THRESHOLD, start, bits) {
                if size > usize::MAX - bits {
                    break IolistAction::Overflow;
                }
                size += bits;
                if let Some(stage) = stage.as_deref_mut() {
                    stage.push_leaf(leaf);
                }
            }
        } else if obj != Term::NIL {
            break IolistAction::Type;
        }
        if stack.is_empty() {
            break IolistAction::Ok;
        }
        obj = stack.pop();
    };
    match action {
        IolistAction::Ok | IolistAction::Type => {
            if action == IolistAction::Ok {
                state.have_size = true;
                state.size = size;
                if let Some(stage) = stage {
                    stage.visits = init - yield_count;
                }
            }
            drop(stack);
            state.finish_reds(p, init, yield_count);
        }
        IolistAction::Overflow => {
            stack.save(&mut state.estack);
            state.size = size;
            state.obj = obj;
            state.finish_reds(p, init, yield_count);
        }
        IolistAction::Yield => {
            state.size = size;
            state.yield_pass(p, obj);
            stack.save(&mut state.estack);
        }
    }
    action
}

/// Complete a fresh conversion from its stage when the copy pass would finish in this call:
/// copy the staged bytes into the result and charge the copy pass's reductions.
///
/// The copy pass would revisit the same `V` nodes with `8 * R` yield counts, where `R` is the
/// local reductions left after sizing; it neither yields nor stops early when `R > 0` and
/// `V < 8 * R`, and staged leaves are below one copy quantum, so they add no copy ticks.
// Speed deviation from erts/emulator/beam/erl_iolist.c (list_to_bitstring_engine): erts runs
// generic_iolist_copy; the reductions, result and traps are those of that pass.
pub(crate) fn publish_stage(
    stage: &ByteStage,
    copy: &mut CopyState,
    p: &mut crate::CP<'_>,
) -> bool {
    let reds_left = copy.iolist.reds_left;
    let init = YIELDS_PER_RED * reds_left;
    if !stage.active || reds_left <= 0 || stage.visits >= init {
        return false;
    }
    debug_assert_eq!(stage.len * 8, copy.iolist.size);
    raw::publish_stage(copy.to_base, &stage.buf[..stage.len]);
    copy.iolist.finish_reds(p, init, init - stage.visits);
    true
}

/// `generic_iolist_copy(copy_state, VecThreshold, Unit, 0, 1)`.
// Port of erts/emulator/beam/erl_iolist.c (generic_iolist_copy), OTP-29.1.1.
pub(crate) fn generic_iolist_copy<const UNIT: usize>(
    copy: &mut CopyState,
    p: &mut crate::CP<'_>,
    threshold: usize,
) -> IolistAction {
    raw::generic_iolist_copy::<UNIT>(copy, p, threshold)
}
