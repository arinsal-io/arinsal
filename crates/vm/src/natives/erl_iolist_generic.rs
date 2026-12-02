//! `generic_iolist_size` and `generic_iolist_copy` of erl_iolist.c.
//!
//! Port of erts/emulator/beam/erl_iolist.c (ErtsIOListState, ErtsIOListCopyState,
//! generic_iolist_size, generic_iolist_copy, generic_iolist_copy_bitstring,
//! generic_iolist_copy_vec_enqueue), OTP-29.1.1. erts instantiates both functions through
//! `ERTS_FORCE_INLINE` with constant `VecThreshold`, `Unit`, `ErrorSupport` and `YieldSupport`;
//! the yielding callers of this port (`iolist_size/1`, `list_to_binary/1` and friends,
//! `iolist_to_iovec/1`) use `YieldSupport = 1`, `ErrorSupport = 0`, so `UNIT` is a const parameter
//! and `VecThreshold == ERTS_UINT_MAX` (usize::MAX) switches the iovec logic off.

use crate::natives::erl_iolist::charge;
mod raw;
use arinsal_alloc::typed::ErtsAlcType;
use arinsal_term::raw::Cons;
use arinsal_term::raw::estack::{ErtsEStack, ErtsSavedEStack};
use arinsal_term::{ConsHeapChain, Term};

pub(crate) use raw::copy_bits;

/// `ERTS_IOLIST_SIZE_YIELDS_COUNT_PER_RED`.
pub(crate) const YIELDS_PER_RED: i64 = 8;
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

/// Why a pass left its loop early.
enum Stop {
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
    pub(crate) reds_left: i64,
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
    pub(crate) fn set_reds_left(&mut self, process: &crate::Process) {
        self.reds_left = i64::from(process.heap.abi.fcalls);
    }

    /// `BUMP_REDS` for `used` yield counts and the reductions left.
    fn finish_reds(&mut self, process: &mut crate::Process, init: i64, yield_count: i64) {
        let reds = (init - yield_count - 1) / YIELDS_PER_RED + 1;
        charge(process, reds as usize);
        self.reds_left -= reds;
    }

    /// `L_yield`: `BUMP_ALL_REDS`, `reds_left = 0`, keep the cursor.
    fn yield_pass(&mut self, process: &mut crate::Process, obj: Term) -> IolistAction {
        process.heap.abi.fcalls = 0;
        self.reds_left = 0;
        self.obj = obj;
        IolistAction::Yield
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

/// `is_byte`.
#[inline(always)]
fn as_byte(term: Term) -> Option<u8> {
    term.as_small().and_then(|n| u8::try_from(n).ok())
}

/// `IOL_SHOULD_COPY(VecThreshold, Unit, offset, size)`.
#[inline(always)]
fn should_copy<const UNIT: usize>(threshold: usize, start_bit: usize, bit_len: usize) -> bool {
    bit_len <= threshold || !start_bit.is_multiple_of(UNIT)
}

/// `generic_iolist_size(state, VecThreshold, Unit, 1)`.
// Port of erts/emulator/beam/erl_iolist.c (generic_iolist_size), OTP-29.1.1.
pub(crate) fn generic_iolist_size<const UNIT: usize>(
    state: &mut IolistState,
    process: &mut crate::Process,
    threshold: usize,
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
    let run: Result<(), Stop> = 'pass: {
        let mut resume = true;
        loop {
            if !resume {
                if stack.is_empty() {
                    break;
                }
                obj = stack.pop();
            }
            resume = false;
            while let Ok(cons) = Cons::try_from(obj) {
                yield_count -= 1;
                if yield_count <= 0 {
                    break 'pass Err(Stop::Yield);
                }
                let (head, tail) = cons.pair();
                if arinsal_term::raw::is_byte(head) {
                    if size > usize::MAX - 8 {
                        break 'pass Err(Stop::Overflow);
                    }
                    size += 8;
                    // A run of bytes stays in this loop: the next cell is the tail.
                    obj = tail;
                    continue;
                } else {
                    let (mut start, mut bits) = (0, 0);
                    if arinsal_term::raw::get_bitstring(head, &mut start, &mut bits) {
                        if bits % UNIT != 0 {
                            break 'pass Err(Stop::Type);
                        }
                        if should_copy::<UNIT>(threshold, start, bits) {
                            if size > usize::MAX - bits {
                                break 'pass Err(Stop::Overflow);
                            }
                            size += bits;
                        }
                    } else if Cons::try_from(head).is_ok() {
                        stack.push(tail);
                        obj = head;
                        continue;
                    } else if head != Term::NIL {
                        break 'pass Err(Stop::Type);
                    }
                }
                obj = tail;
            }
            yield_count -= 1;
            if yield_count <= 0 {
                break 'pass Err(Stop::Yield);
            } else {
                let (mut start, mut bits) = (0, 0);
                if arinsal_term::raw::get_bitstring(obj, &mut start, &mut bits) {
                    if bits % UNIT != 0 {
                        break 'pass Err(Stop::Type);
                    }
                    if should_copy::<UNIT>(threshold, start, bits) {
                        if size > usize::MAX - bits {
                            break 'pass Err(Stop::Overflow);
                        }
                        size += bits;
                    }
                } else if obj != Term::NIL {
                    break 'pass Err(Stop::Type);
                }
            }
        }
        Ok(())
    };
    match run {
        Ok(()) => {
            state.have_size = true;
            state.size = size;
            state.finish_reds(process, init, yield_count);
            IolistAction::Ok
        }
        Err(Stop::Type) => {
            state.finish_reds(process, init, yield_count);
            IolistAction::Type
        }
        Err(Stop::Overflow) => {
            state.size = size;
            state.obj = obj;
            stack.save(&mut state.estack);
            state.finish_reds(process, init, yield_count);
            IolistAction::Overflow
        }
        Err(Stop::Yield) => {
            state.size = size;
            stack.save(&mut state.estack);
            state.yield_pass(process, obj)
        }
    }
}

/// `generic_iolist_copy(copy_state, VecThreshold, Unit, 0, 1)`.
// Port of erts/emulator/beam/erl_iolist.c (generic_iolist_copy), OTP-29.1.1.
pub(crate) fn generic_iolist_copy<const UNIT: usize>(
    copy: &mut CopyState,
    process: &mut crate::Process,
    threshold: usize,
) -> IolistAction {
    raw::generic_iolist_copy::<UNIT>(copy, process, threshold)
}
