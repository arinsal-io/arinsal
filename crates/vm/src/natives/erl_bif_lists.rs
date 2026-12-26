//! The list BIFs of `erl_bif_lists.c`.
//!
//! Each BIF is registered directly as `bif_table[].f` with `(c_p, reg, I)`. Trapping
//! continuations use magic binaries and the same export and argument sequence as ERTS.

use crate::bif_traps::TrapContext;
use crate::natives::bif::{bif_badarg, bif_trap_export};
use crate::natives::raw::{cons, link_cell, set_result_cdr};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::raw::cons_run::{
    CellAreas, FEW_REVERSED, count_cells, reverse_ahead, reverse_rest, reverse_singly,
};
use arinsal_term::raw::cons_walk::{Walked, walk_cells};
use arinsal_term::raw::{Cons, SubtractUnion, Tuple, TuplePosition};
use arinsal_term::{
    ErtsCodePtr, MagicBin, MagicRef, Term, TermBuilder, TermKind, atoms, exact_eq,
    exact_eq_after_word_mismatch, loose_eq,
};
use arinsal_term::{HeapAlloc, ProcessHeapHandle};
use std::cell::Cell;

mod raw;
use raw::{SubtractTree, subtract_set_build, subtract_set_finish};

/// `sizeof(ErtsAppendContext)` on a 64-bit build.
// Port of erts/emulator/beam/erl_bif_lists.c (ErtsAppendContext), OTP-29.1.1.
const ERTS_APPEND_CONTEXT_SIZE: usize = 40;
/// `sizeof(ErtsSubtractContext)` on a 64-bit build.
// Port of erts/emulator/beam/erl_bif_lists.c (ErtsSubtractContext), OTP-29.1.1.
const ERTS_SUBTRACT_CONTEXT_SIZE: usize = 192;
const APPEND_EMPTY_PER_RED: usize = 32;
const APPEND_ONHEAP_PER_RED: usize = 60;
const APPEND_ALLOC_PER_RED: usize = 40;
const MEMBER_PER_RED: i32 = 16;
const KEYFIND_MAX_ITER: usize = 10 * crate::process::CONTEXT_REDS as usize;
const REVERSE_ONHEAP_PER_RED: usize = 60;
const REVERSE_ALLOC_PER_RED: usize = 40;

/// `is_list(term)`.
// Port of erts/emulator/beam/erl_term.h (is_list), OTP-29.1.1.
#[inline(always)]
fn is_list(term: Term) -> bool {
    Cons::list_val(term).is_some()
}

/// `ERTS_BIF_REDS_LEFT(c_p)`.
// Port of erts/emulator/beam/bif.h (ERTS_REDS_LEFT under BEAMASM), OTP-29.1.1.
#[inline(always)]
pub(crate) fn bif_reds_left(p: &crate::CP<'_>) -> usize {
    debug_assert!(p.heap().abi.fcalls >= 0);
    p.heap().abi.fcalls as usize
}

use crate::natives::bif::{bump_all_reds, bump_reds};

/// `erts_create_magic_binary` and `erts_mk_magic_ref` for a trap context.
// Port of erts/emulator/beam/erl_bif_lists.c (append_create_trap_state, subtract_create_trap_state), OTP-29.1.1.
pub(crate) fn create_trap_state<T>(p: &mut crate::CP<'_>, context: T, c_size: usize) -> Term
where
    TrapContext<T>: arinsal_term::MagicPayload,
{
    let state: MagicBin = MagicBin::with_erts_payload_size_and_refn(
        TrapContext::new(context),
        c_size,
        crate::unique::next_ref_words(),
    );
    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).magic_ref(state)
}

/// `ErtsAppendContext`; `result_cdr` is the address of `result` or of the open CDR slot. The
/// fields are cells because `result` is also written through `result_cdr`.
// Port of erts/emulator/beam/erl_bif_lists.c (ErtsAppendContext), OTP-29.1.1.
#[repr(C)]
#[derive(Clone)]
pub(super) struct AppendContext {
    lhs_original: Term,
    rhs_original: Term,
    iterator: Cell<Term>,
    result: Cell<Term>,
    result_cdr: Cell<usize>,
}

const _: () = assert!(std::mem::size_of::<AppendContext>() == ERTS_APPEND_CONTEXT_SIZE);

/// `erlang:'++'/2`.
// Port of erts/emulator/beam/erl_bif_lists.c (ebif_plusplus_2), OTP-29.1.1.
pub(crate) extern "C" fn ebif_plusplus_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    append(c_p, reg, i, crate::bif_table::BIF_ERLANG_PLUSPLUS_2)
}

/// `erlang:append/2`.
// Port of erts/emulator/beam/erl_bif_lists.c (append_2), OTP-29.1.1.
pub(crate) extern "C" fn append_2(c_p: *mut ProcessHeader, reg: *mut Term, i: ErtsCodePtr) -> Term {
    append(c_p, reg, i, crate::bif_table::BIF_ERLANG_APPEND_2)
}

/// `append` dispatch, stack context, trap resume, and `BIF_ERROR` handling.
// Port of erts/emulator/beam/erl_bif_lists.c (append), OTP-29.1.1.
#[inline(always)]
fn append(c_p: *mut ProcessHeader, reg: *mut Term, i: ErtsCodePtr, bif_number: usize) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [lhs, rhs] = crate::bif_table::bif_args::<2>(reg);
    if lhs == Term::NIL {
        return rhs;
    }
    if is_list(lhs) {
        // The context starts on the stack in the hope that the call does not trap.
        let context = AppendContext {
            lhs_original: lhs,
            rhs_original: rhs,
            iterator: Cell::new(lhs),
            result: Cell::new(Term::NIL),
            result_cdr: Cell::new(0),
        };
        context.result_cdr.set(context.result.as_ptr() as usize);
        let result = append_continue(p, &context);
        return if result == 0 {
            append_trap(c_p, i, p, &context, bif_number)
        } else if result < 0 {
            bif_badarg(c_p)
        } else {
            context.result.get()
        };
    }
    append_resume(c_p, reg, i, p, lhs, bif_number)
}

/// The `is_internal_magic_ref(lhs)` arm of `append`: continue a trapped append.
// Port of erts/emulator/beam/erl_bif_lists.c (append), OTP-29.1.1.
#[inline(never)]
fn append_resume(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
    p: &mut crate::CP<'_>,
    lhs: Term,
    bif_number: usize,
) -> Term {
    let resumed = lhs.with_magic_payload_mut::<TrapContext<AppendContext>, _>(|context| {
        let context = &mut context.0;
        let originals = (context.lhs_original, context.rhs_original);
        let result = append_continue(p, context);
        (result, originals, context.result.get())
    });
    let Some((result, (lhs_original, rhs_original), value)) = resumed else {
        return bif_badarg(c_p);
    };
    match result {
        1 => {
            p.set_gc_enabled(true);
            value
        }
        0 => bif_trap_export(
            p,
            crate::bif_table::trap_export(bif_number),
            &[lhs, Term::NIL],
        ),
        _ => {
            p.set_gc_enabled(true);
            crate::bif_table::set_bif_arg(reg, 0, lhs_original);
            crate::bif_table::set_bif_arg(reg, 1, rhs_original);
            bif_badarg(c_p)
        }
    }
}

/// `append_create_trap_state`, `erts_set_gc_state(p, 0)`, then `BIF_TRAP2`.
// Port of erts/emulator/beam/erl_bif_lists.c (append_create_trap_state, append), OTP-29.1.1.
#[cold]
#[inline(never)]
fn append_trap(
    _c_p: *mut ProcessHeader,
    _i: ErtsCodePtr,
    p: &mut crate::CP<'_>,
    context: &AppendContext,
    bif_number: usize,
) -> Term {
    let state_mref = create_append_trap_state(p, context);
    p.set_gc_enabled(false);
    bif_trap_export(
        p,
        crate::bif_table::trap_export(bif_number),
        &[state_mref, Term::NIL],
    )
}

/// Copy `ErtsAppendContext` into the magic binary and rebase its self-referential result slot.
// Port of erts/emulator/beam/erl_bif_lists.c (append_create_trap_state), OTP-29.1.1.
fn create_append_trap_state(p: &mut crate::CP<'_>, context: &AppendContext) -> Term {
    let state = create_trap_state(p, context.clone(), ERTS_APPEND_CONTEXT_SIZE);
    state
        .with_magic_payload_mut::<TrapContext<AppendContext>, _>(|payload| {
            if context.result_cdr.get() == context.result.as_ptr() as usize {
                payload.0.result_cdr.set(payload.0.result.as_ptr() as usize);
            }
        })
        .expect("append trap state contains its new context");
    state
}

/// `append_continue`: nil-RHS scan, young-heap copy, or exact alloc chunk.
// Port of erts/emulator/beam/erl_bif_lists.c (append_start, append_continue), OTP-29.1.1.
#[inline(always)]
fn append_continue(p: &mut crate::CP<'_>, context: &AppendContext) -> i32 {
    // Fast lane when the rhs is nil: return lhs.
    if context.rhs_original == Term::NIL {
        return append_empty_rhs(p, context);
    }
    // Build the result on the unused part of the heap if possible, falling back to
    // lists_append_alloc when it runs out.
    if p.heap().heap_words_left() > 8 {
        return lists_append_onheap(p, context);
    }
    lists_append_alloc(p, context)
}

/// Walk `lhs` to check that it is a proper list; the result is `lhs` itself.
// Port of erts/emulator/beam/erl_bif_lists.c (append_empty_rhs), OTP-29.1.1.
#[inline(never)]
fn append_empty_rhs(p: &mut crate::CP<'_>, context: &AppendContext) -> i32 {
    let budget = APPEND_EMPTY_PER_RED * bif_reds_left(p);
    let mut count = 0;
    while count < budget
        && let Some(cell) = Cons::list_val(context.iterator.get())
    {
        context.iterator.set(cell.tail());
        count += 1;
    }
    bump_reds(p, (count / APPEND_EMPTY_PER_RED) as i32);
    let iterator = context.iterator.get();
    if is_list(iterator) {
        return 0;
    } else if iterator == Term::NIL {
        context.result.set(context.lhs_original);
        return 1;
    }
    -1
}

/// Copy `lhs` into `[HEAP_TOP, HEAP_LIMIT - 2)` for at most the cells the reductions allow.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_append_onheap), OTP-29.1.1.
#[inline(always)]
fn lists_append_onheap(p: &mut crate::CP<'_>, context: &AppendContext) -> i32 {
    let max_cells = APPEND_ONHEAP_PER_RED * bif_reds_left(p);
    let alloc_start = p.heap().abi.htop;
    // Don't process more cells than we have reductions for.
    let alloc_end = alloc_start
        .wrapping_add(max_cells * 2)
        .min((p.heap().heap_limit_addr() as *mut u64).wrapping_sub(2));
    let mut alloc_top = alloc_start;
    while alloc_top < alloc_end
        && let Some(cell) = Cons::list_val(context.iterator.get())
    {
        context
            .result_cdr
            .set(link_cell(context.result_cdr.get(), alloc_top, cell.head()));
        context.iterator.set(cell.tail());
        alloc_top = alloc_top.wrapping_add(2);
    }
    let cells = (alloc_top as usize - alloc_start as usize) / 16;
    p.heap_mut().abi.htop = alloc_top;
    bump_reds(p, (cells / APPEND_ONHEAP_PER_RED) as i32);
    let iterator = context.iterator.get();
    if !is_list(iterator) && iterator != Term::NIL {
        set_result_cdr(context.result_cdr.get(), Term::NIL);
        return -1;
    }
    if is_list(iterator) {
        if max_cells - cells > APPEND_ONHEAP_PER_RED {
            return lists_append_alloc(p, context);
        }
        set_result_cdr(context.result_cdr.get(), Term::NIL);
        return 0;
    }
    append_finish(context)
}

/// `*result_cdr = rhs`; a nil rhs makes the result the original lhs.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_append_onheap, lists_append_alloc), OTP-29.1.1.
#[inline(always)]
fn append_finish(context: &AppendContext) -> i32 {
    set_result_cdr(context.result_cdr.get(), context.rhs_original);
    if context.rhs_original == Term::NIL {
        context.result.set(context.lhs_original);
    }
    1
}

/// Count the cells the reductions allow, then copy them into one `HAlloc`.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_append_alloc), OTP-29.1.1.
#[inline(never)]
fn lists_append_alloc(p: &mut crate::CP<'_>, context: &AppendContext) -> i32 {
    let max_cells = APPEND_ALLOC_PER_RED * bif_reds_left(p);
    let mut cells_left = max_cells;
    let mut lookahead = context.iterator.get();
    while cells_left != 0
        && let Some(cell) = Cons::list_val(lookahead)
    {
        lookahead = cell.tail();
        cells_left -= 1;
    }
    let cells = max_cells - cells_left;
    bump_reds(p, (cells / APPEND_ALLOC_PER_RED) as i32);
    if !is_list(lookahead) && lookahead != Term::NIL {
        // The incomplete list must be terminated or it leaves a hole in the heap.
        set_result_cdr(context.result_cdr.get(), Term::NIL);
        return -1;
    }

    let mut alloc_top = p.heap_mut().alloc_halloc(2 * cells);
    let alloc_end = alloc_top.wrapping_add(2 * cells);
    while alloc_top < alloc_end
        && let Some(cell) = Cons::list_val(context.iterator.get())
    {
        context
            .result_cdr
            .set(link_cell(context.result_cdr.get(), alloc_top, cell.head()));
        context.iterator.set(cell.tail());
        alloc_top = alloc_top.wrapping_add(2);
    }
    if is_list(context.iterator.get()) {
        set_result_cdr(context.result_cdr.get(), Term::NIL);
        return 0;
    }
    append_finish(context)
}

/// `erlang:'--'/2`.
// Port of erts/emulator/beam/erl_bif_lists.c (ebif_minusminus_2), OTP-29.1.1.
pub(crate) extern "C" fn ebif_minusminus_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    subtract(c_p, reg, i, crate::bif_table::BIF_ERLANG_MINUSMINUS_2)
}

/// `erlang:subtract/2`.
// Port of erts/emulator/beam/erl_bif_lists.c (subtract_2), OTP-29.1.1.
pub(crate) extern "C" fn subtract_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    subtract(c_p, reg, i, crate::bif_table::BIF_ERLANG_SUBTRACT_2)
}

const SUBTRACT_LHS_THRESHOLD: usize = 16;
const SUBTRACT_RHS_THRESHOLD: usize = 16;

// Port of erts/emulator/beam/erl_bif_lists.c (ErtsSubtractCtxStage), OTP-29.1.1.
#[repr(u32)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum SubtractStage {
    Start,
    LenLhs,
    NaiveLhs,
    LenRhs,
    NaiveRhs,
    SetBuild,
    SetFinish,
}

/// `ErtsSubtractContext`; `result_cdr` is the address of `result` or of the open CDR slot. The
/// fields are cells because `result` is also written through `result_cdr`.
// Port of erts/emulator/beam/erl_bif_lists.c (ErtsSubtractContext), OTP-29.1.1.
#[repr(C)]
pub(super) struct SubtractContext {
    stage: Cell<SubtractStage>,
    lhs_original: Term,
    rhs_original: Term,
    lhs_remaining: Cell<usize>,
    rhs_remaining: Cell<usize>,
    iterator: Cell<Term>,
    result_cdr: Cell<usize>,
    result: Cell<Term>,
    u: SubtractUnion<16, SubtractTree>,
}

const _: () = assert!(std::mem::size_of::<SubtractContext>() == ERTS_SUBTRACT_CONTEXT_SIZE);

/// `subtract_ctx_dtor`: free the tree of the set stages.
// Port of erts/emulator/beam/erl_bif_lists.c (subtract_ctx_dtor), OTP-29.1.1.
#[inline(always)]
fn subtract_ctx_dtor(context: &SubtractContext) {
    if matches!(
        context.stage.get(),
        SubtractStage::SetBuild | SubtractStage::SetFinish
    ) {
        // `erts_free(ERTS_ALC_T_LIST_TRAP, alloc_start)`.
        context.u.with_set(|tree| drop(std::mem::take(tree)));
    }
}

/// `subtract_ctx_bin_dtor`.
// Port of erts/emulator/beam/erl_bif_lists.c (subtract_ctx_bin_dtor), OTP-29.1.1.
fn finalize_subtract_context(_: &MagicRef, context: &mut TrapContext<SubtractContext>) -> bool {
    subtract_ctx_dtor(&context.0);
    true
}

/// `subtract_ctx_move` into a new magic binary and its reference. The stack context gives up its
/// tree: the caller traps without `subtract_ctx_dtor`.
// Port of erts/emulator/beam/erl_bif_lists.c (subtract_ctx_move, subtract_create_trap_state),
// OTP-29.1.1.
fn subtract_create_trap_state(p: &mut crate::CP<'_>, from: &SubtractContext) -> Term {
    let to = SubtractContext {
        stage: from.stage.clone(),
        lhs_original: from.lhs_original,
        rhs_original: from.rhs_original,
        lhs_remaining: from.lhs_remaining.clone(),
        rhs_remaining: from.rhs_remaining.clone(),
        iterator: from.iterator.clone(),
        result_cdr: from.result_cdr.clone(),
        result: from.result.clone(),
        u: from.u.take(),
    };
    let state = create_trap_state(p, to, ERTS_SUBTRACT_CONTEXT_SIZE);
    state
        .with_magic_payload_mut::<TrapContext<SubtractContext>, _>(|payload| {
            if from.result_cdr.get() == from.result.as_ptr() as usize {
                payload.0.result_cdr.set(payload.0.result.as_ptr() as usize);
            }
        })
        .expect("the trap state was just created");
    state
}

// Port of erts/emulator/beam/erl_bif_lists.c (subtract_enter_len_lhs), OTP-29.1.1.
#[inline(always)]
fn subtract_enter_len_lhs(p: &mut crate::CP<'_>, context: &SubtractContext) -> i32 {
    context.stage.set(SubtractStage::LenLhs);
    context.iterator.set(context.lhs_original);
    context.lhs_remaining.set(0);
    subtract_continue(p, context)
}

// Port of erts/emulator/beam/erl_bif_lists.c (subtract_enter_len_rhs), OTP-29.1.1.
#[inline(always)]
fn subtract_enter_len_rhs(p: &mut crate::CP<'_>, context: &SubtractContext) -> i32 {
    context.stage.set(SubtractStage::LenRhs);
    context.iterator.set(context.rhs_original);
    context.rhs_remaining.set(0);
    subtract_continue(p, context)
}

/// `subtract_get_length`, in 32-cell reduction slices.
// Port of erts/emulator/beam/erl_bif_lists.c (subtract_get_length), OTP-29.1.1.
#[inline(always)]
fn subtract_get_length(
    p: &mut crate::CP<'_>,
    iterator_p: &Cell<Term>,
    count_p: &Cell<usize>,
) -> i32 {
    const ELEMENTS_PER_RED: usize = 32;
    let budget = ELEMENTS_PER_RED * bif_reds_left(p);
    let (count, iterator) = count_cells(p.heap(), iterator_p.get(), budget);
    if !is_list(iterator) && iterator != Term::NIL {
        return -1;
    }
    bump_reds(p, (count / ELEMENTS_PER_RED) as i32);
    iterator_p.set(iterator);
    count_p.set(count_p.get() + count);
    i32::from(iterator == Term::NIL)
}

/// Copy the heads of `list` to `u.elements`; its length was checked against the array size.
#[inline(always)]
fn subtract_fill_elements(context: &SubtractContext, mut list: Term) {
    let mut i = 0;
    while let Some(cell) = Cons::list_val(list) {
        context.u.set_element(i, cell.head());
        i += 1;
        list = cell.tail();
    }
}

/// Words that may be among a few elements, to tell without a search that a term is not.
///
/// A bit out of 256 for every element: with at most 16 of them at most one absent term in 16 is
/// searched in vain. The bit of an element that has been removed stays.
// Speed deviation from erts (docs/runtime/list-walks.md): erts searches for every term.
struct FewWords([u64; 4]);

impl FewWords {
    /// The word and the bit of `term`, from the top of a product as in Fibonacci hashing.
    #[inline(always)]
    fn place(term: Term) -> (usize, u64) {
        let hash = term.tagged_word().wrapping_mul(0x9e37_79b9_7f4a_7c15);
        ((hash >> 62) as usize, 1 << (hash >> 56 & 63))
    }

    /// The first `count` elements of `context`.
    #[inline(always)]
    fn of_elements(context: &SubtractContext, count: usize) -> Self {
        let mut words = [0; 4];
        for i in 0..count {
            let (word, bit) = Self::place(context.u.element(i));
            words[word] |= bit;
        }
        Self(words)
    }

    /// Whether no element is `EQ` to `term`. Only the same word is `EQ` to an immediate; nothing
    /// is said about other terms.
    #[inline(always)]
    fn exclude(&self, term: Term) -> bool {
        let (word, bit) = Self::place(term);
        term.is_immed() && self.0[word] & bit == 0
    }
}

// Port of erts/emulator/beam/erl_bif_lists.c (subtract_enter_naive_lhs), OTP-29.1.1.
#[inline(always)]
fn subtract_enter_naive_lhs(p: &mut crate::CP<'_>, context: &SubtractContext) -> i32 {
    context.stage.set(SubtractStage::NaiveLhs);
    context.iterator.set(context.rhs_original);
    context.result.set(Term::NIL);
    subtract_fill_elements(context, context.lhs_original);
    subtract_continue(p, context)
}

/// `subtract_naive_lhs`: remove matching RHS elements from the <=16-entry LHS array.
// Port of erts/emulator/beam/erl_bif_lists.c (subtract_naive_lhs), OTP-29.1.1.
#[inline(always)]
fn subtract_naive_lhs(p: &mut crate::CP<'_>, context: &SubtractContext) -> i32 {
    const CHECKS_PER_RED: usize = 16;
    let budget = CHECKS_PER_RED * bif_reds_left(p);
    let mut iterator = context.iterator.get();
    let mut lhs_remaining = context.lhs_remaining.get();
    let mut checks = 0;
    while lhs_remaining != 0
        && let Some(cell) = Cons::list_val(iterator).filter(|_| checks < budget)
    {
        iterator = cell.tail();
        if let Some(found_at) = subtract_find(context, cell.head(), 0..lhs_remaining) {
            // Shift the array one step down to preserve order. There is no early exit: it would
            // suppress errors in the right-hand side.
            lhs_remaining -= 1;
            context
                .u
                .shift_elements_down(found_at, lhs_remaining - found_at);
        }
        checks += lhs_remaining.max(1);
    }
    if lhs_remaining == 0 {
        // Only the end of the RHS is still of interest; one check per cell.
        let cells;
        (cells, iterator) = count_cells(p.heap(), iterator, budget.saturating_sub(checks));
        checks += cells;
    }
    context.iterator.set(iterator);
    context.lhs_remaining.set(lhs_remaining);
    bump_reds(p, (checks.min(budget) / CHECKS_PER_RED) as i32);
    if is_list(iterator) {
        return 0;
    } else if iterator != Term::NIL {
        return -1;
    }
    if lhs_remaining > 0 {
        let mut hp = p.heap_mut().alloc_halloc(lhs_remaining * 2);
        let mut result = context.result.get();
        for i in (0..lhs_remaining).rev() {
            result = cons(hp, context.u.element(i), result);
            hp = hp.wrapping_add(2);
        }
        context.result.set(result);
    }
    1
}

/// The first of the elements at `places` that is `EQ` to `value`. Only the same word is `EQ` to an
/// immediate.
#[inline(always)]
fn subtract_find(
    context: &SubtractContext,
    value: Term,
    mut places: impl Iterator<Item = usize>,
) -> Option<usize> {
    if value.is_immed() {
        return places.find(|&place| context.u.element(place) == value);
    }
    subtract_find_compound(context, value, places)
}

/// [`subtract_find`] for a term on the heap, apart so that a loop over immediates needs not save
/// registers for the comparison's calls.
#[inline(never)]
fn subtract_find_compound(
    context: &SubtractContext,
    value: Term,
    mut places: impl Iterator<Item = usize>,
) -> Option<usize> {
    places.find(|&place| subtract_term_eq(value, context.u.element(place)))
}

// Port of erts/emulator/beam/erl_bif_lists.c (subtract_enter_naive_rhs), OTP-29.1.1.
#[inline(always)]
fn subtract_enter_naive_rhs(p: &mut crate::CP<'_>, context: &SubtractContext) -> i32 {
    context.stage.set(SubtractStage::NaiveRhs);
    context.iterator.set(context.lhs_original);
    context.result_cdr.set(context.result.as_ptr() as usize);
    context.result.set(Term::NIL);
    subtract_fill_elements(context, context.rhs_original);
    subtract_continue(p, context)
}

/// `subtract_naive_rhs`: scan LHS and consume the last matching RHS occurrence.
// Port of erts/emulator/beam/erl_bif_lists.c (subtract_naive_rhs), OTP-29.1.1.
#[inline(never)]
fn subtract_naive_rhs(p: &mut crate::CP<'_>, context: &SubtractContext) -> i32 {
    const CHECKS_PER_RED: usize = 16;
    let budget = CHECKS_PER_RED * bif_reds_left(p);
    let mut checks = 0;
    let mut iterator = context.iterator.get();
    let mut lhs_remaining = context.lhs_remaining.get();
    let mut rhs_remaining = context.rhs_remaining.get();
    let words = FewWords::of_elements(context, rhs_remaining);
    let mut result = SubtractResult::of(p, context);
    let res = loop {
        let Some(cell) = Cons::list_val(iterator).filter(|_| checks < budget) else {
            // Terminated when trapping too, as erts does.
            result.end(Term::NIL);
            break i32::from(!is_list(iterator));
        };
        let value = cell.head();
        iterator = cell.tail();
        let found_at = if words.exclude(value) {
            None
        } else {
            subtract_find(context, value, (0..rhs_remaining).rev())
        };
        if let Some(found_at) = found_at {
            rhs_remaining -= 1;
            if rhs_remaining == 0 {
                // No items left to remove: the rest of the result is the rest of the input,
                // already known to be well-formed.
                result.end(iterator);
                break 1;
            }
            let swap = context.u.element(rhs_remaining);
            context.u.set_element(found_at, swap);
        } else {
            // Destructively add the value to the result: GC is disabled while trapped and the
            // unfinished term never leaks.
            result.add(p, value, lhs_remaining);
        }
        checks += rhs_remaining;
        lhs_remaining -= 1;
    };
    result.store(p, context);
    context.iterator.set(iterator);
    context.lhs_remaining.set(lhs_remaining);
    context.rhs_remaining.set(rhs_remaining);
    bump_reds(p, (budget.min(checks) / CHECKS_PER_RED) as i32);
    res
}

/// The end of the result and the free part of the heap, in registers while a loop adds to it.
struct SubtractResult {
    result_cdr: usize,
    htop: *mut u64,
    heap_limit: usize,
}

impl SubtractResult {
    #[inline(always)]
    fn of(p: &crate::CP<'_>, context: &SubtractContext) -> Self {
        Self {
            result_cdr: context.result_cdr.get(),
            htop: p.heap().abi.htop,
            heap_limit: p.heap().heap_limit_addr(),
        }
    }

    /// `HAllocX(p, 2, lhs_remaining * 2)` and the cell at `result_cdr`.
    // Port of erts/emulator/beam/erl_bif_lists.c (subtract_naive_rhs, subtract_set_finish), OTP-29.1.1.
    #[inline(always)]
    fn add(&mut self, p: &mut crate::CP<'_>, value: Term, lhs_remaining: usize) {
        let hp = if self.htop as usize + size_of::<[Term; 2]>() <= self.heap_limit {
            let hp = self.htop;
            self.htop = hp.wrapping_add(2);
            hp
        } else {
            p.heap_mut().abi.htop = self.htop;
            p.heap_mut().alloc_halloc_with_extra(2, lhs_remaining * 2)
        };
        self.result_cdr = link_cell(self.result_cdr, hp, value);
    }

    /// `*result_cdr = tail`.
    #[inline(always)]
    fn end(&self, tail: Term) {
        set_result_cdr(self.result_cdr, tail);
    }

    #[inline(always)]
    fn store(self, p: &mut crate::CP<'_>, context: &SubtractContext) {
        p.heap_mut().abi.htop = self.htop;
        context.result_cdr.set(self.result_cdr);
    }
}

// Port of erts/emulator/beam/erl_bif_lists.c (subtract_enter_set_build), OTP-29.1.1.
fn subtract_enter_set_build(p: &mut crate::CP<'_>, context: &SubtractContext) -> i32 {
    context.stage.set(SubtractStage::SetBuild);
    context
        .u
        .enter_set(SubtractTree::with_capacity(context.rhs_remaining.get()));
    context.iterator.set(context.rhs_original);
    subtract_continue(p, context)
}

// Port of erts/emulator/beam/erl_bif_lists.c (subtract_enter_set_finish), OTP-29.1.1.
fn subtract_enter_set_finish(p: &mut crate::CP<'_>, context: &SubtractContext) -> i32 {
    context.stage.set(SubtractStage::SetFinish);
    context.result_cdr.set(context.result.as_ptr() as usize);
    context.result.set(Term::NIL);
    context.iterator.set(context.lhs_original);
    subtract_continue(p, context)
}

/// `subtract_continue`: run the current stage; -1 is badarg, 0 traps and 1 is done. The stages of a
/// long LHS are functions of their own: they need all registers, which a short one would save.
// Port of erts/emulator/beam/erl_bif_lists.c (subtract_continue), OTP-29.1.1.
fn subtract_continue(p: &mut crate::CP<'_>, context: &SubtractContext) -> i32 {
    match context.stage.get() {
        SubtractStage::Start => subtract_enter_len_lhs(p, context),
        SubtractStage::LenLhs => {
            let res = subtract_get_length(p, &context.iterator, &context.lhs_remaining);
            if res != 1 {
                return res;
            }
            // An empty lhs list returns early in the LEN_RHS stage, after the rhs scan.
            let remaining = context.lhs_remaining.get();
            if remaining > 0 && remaining <= SUBTRACT_LHS_THRESHOLD && is_list(context.rhs_original)
            {
                return subtract_enter_naive_lhs(p, context);
            }
            subtract_enter_len_rhs(p, context)
        }
        SubtractStage::NaiveLhs => subtract_naive_lhs(p, context),
        SubtractStage::LenRhs => {
            let res = subtract_get_length(p, &context.iterator, &context.rhs_remaining);
            if res != 1 {
                return res;
            }
            if context.lhs_remaining.get() == 0 {
                context.result.set(Term::NIL);
                return 1;
            }
            if context.rhs_remaining.get() == 0 {
                context.result.set(context.lhs_original);
                return 1;
            }
            // Both lists are fully walked: no errors are possible past this point.
            if context.rhs_remaining.get() <= SUBTRACT_RHS_THRESHOLD {
                return subtract_enter_naive_rhs(p, context);
            }
            subtract_enter_set_build(p, context)
        }
        SubtractStage::NaiveRhs => subtract_naive_rhs(p, context),
        SubtractStage::SetBuild => {
            let res = subtract_set_build(p, context);
            if res != 1 {
                return res;
            }
            subtract_enter_set_finish(p, context)
        }
        SubtractStage::SetFinish => subtract_set_finish(p, context),
    }
}

/// `EQ`.
// Port of erts/emulator/beam/erl_utils.h (EQ) and erl_term.h (is_both_immed), OTP-29.1.1.
#[inline(always)]
fn subtract_term_eq(left: Term, right: Term) -> bool {
    left == right
        || (left.tagged_word() & right.tagged_word() & 3 != 3
            && exact_eq_after_word_mismatch(left, right))
}

/// `subtract` dispatch, stack context, trap and `BIF_ERROR` handling.
// Port of erts/emulator/beam/erl_bif_lists.c (subtract, subtract_start), OTP-29.1.1.
#[inline(always)]
fn subtract(c_p: *mut ProcessHeader, reg: *mut Term, i: ErtsCodePtr, bif_number: usize) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [lhs, rhs] = crate::bif_table::bif_args::<2>(reg);
    if (is_list(lhs) || lhs == Term::NIL) && (is_list(rhs) || rhs == Term::NIL) {
        // The context starts on the stack in the hope that the call does not trap.
        let context = SubtractContext {
            stage: Cell::new(SubtractStage::Start),
            lhs_original: lhs,
            rhs_original: rhs,
            lhs_remaining: Cell::new(0),
            rhs_remaining: Cell::new(0),
            iterator: Cell::new(Term::NIL),
            result_cdr: Cell::new(0),
            result: Cell::new(Term::NIL),
            u: SubtractUnion::new(),
        };
        let res = subtract_continue(p, &context);
        if res == 0 {
            return subtract_trap(c_p, i, p, &context, bif_number);
        }
        subtract_ctx_dtor(&context);
        if res < 0 {
            return bif_badarg(c_p);
        }
        return context.result.get();
    }
    subtract_resume(c_p, reg, i, p, lhs, bif_number)
}

/// The `is_internal_magic_ref(lhs)` arm of `subtract`: continue a trapped subtraction.
// Port of erts/emulator/beam/erl_bif_lists.c (subtract), OTP-29.1.1.
#[inline(never)]
fn subtract_resume(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
    p: &mut crate::CP<'_>,
    lhs: Term,
    bif_number: usize,
) -> Term {
    let resumed = lhs.with_magic_payload_mut::<TrapContext<SubtractContext>, _>(|payload| {
        let context = &payload.0;
        let res = subtract_continue(p, context);
        let originals = (context.lhs_original, context.rhs_original);
        (res, originals, context.result.get())
    });
    let Some((res, (lhs_original, rhs_original), value)) = resumed else {
        return bif_badarg(c_p);
    };
    if res == 0 {
        return bif_trap_export(
            p,
            crate::bif_table::trap_export(bif_number),
            &[lhs, Term::NIL],
        );
    }
    p.set_gc_enabled(true);
    if res < 0 {
        crate::bif_table::set_bif_arg(reg, 0, lhs_original);
        crate::bif_table::set_bif_arg(reg, 1, rhs_original);
        return bif_badarg(c_p);
    }
    value
}

/// `subtract_create_trap_state`, `erts_set_gc_state(p, 0)`, then `BIF_TRAP2`.
// Port of erts/emulator/beam/erl_bif_lists.c (subtract), OTP-29.1.1.
#[cold]
#[inline(never)]
fn subtract_trap(
    _c_p: *mut ProcessHeader,
    _i: ErtsCodePtr,
    p: &mut crate::CP<'_>,
    context: &SubtractContext,
    bif_number: usize,
) -> Term {
    let state_mref = subtract_create_trap_state(p, context);
    p.set_gc_enabled(false);
    bif_trap_export(
        p,
        crate::bif_table::trap_export(bif_number),
        &[state_mref, Term::NIL],
    )
}

/// `lists:member/2`.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_member_2), OTP-29.1.1.
pub(crate) extern "C" fn lists_member_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [term, list] = crate::bif_table::bif_args::<2>(reg);
    if list == Term::NIL {
        return Term::atom(atoms::FALSE);
    }
    if !is_list(list) {
        return bif_badarg(c_p);
    }
    let reds_left = p.heap().abi.fcalls;
    let max_iter = usize::try_from(MEMBER_PER_RED * reds_left).unwrap_or(0);
    let (walked, left) = if term.is_immed() {
        walk_cells(list, max_iter, |item| (item == term).then_some(()))
    } else {
        member_compound(list, max_iter, term)
    };
    let result = match walked {
        Walked::Paused(list) => {
            bump_all_reds(p);
            return bif_trap_export(
                p,
                crate::bif_table::trap_export(crate::bif_table::BIF_LISTS_MEMBER_2),
                &[term, list],
            );
        }
        Walked::Found(()) => Term::atom(atoms::TRUE),
        Walked::Tail(Term::NIL) => Term::atom(atoms::FALSE),
        Walked::Tail(_) => bif_badarg(c_p),
    };
    bump_reds(p, reds_left - (left / MEMBER_PER_RED as usize) as i32);
    result
}

/// The loop of `lists:member/2` for a term on the heap, apart so that the other one needs not save
/// registers for the calls.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_member_2), OTP-29.1.1.
#[inline(never)]
fn member_compound(list: Term, max_iter: usize, term: Term) -> (Walked<()>, usize) {
    walk_cells(list, max_iter, |item| {
        (item == term || exact_eq_after_word_mismatch(item, term)).then_some(())
    })
}

/// `lists:reverse/2`.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_reverse_2), OTP-29.1.1.
pub(crate) extern "C" fn lists_reverse_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [list, tail] = crate::bif_table::bif_args::<2>(reg);
    // Handle legal and illegal non-lists quickly.
    if list == Term::NIL {
        return tail;
    }
    if !is_list(list) {
        return bif_badarg(c_p);
    }
    // Build the reversal on the unused part of the heap if possible, falling back to
    // lists_reverse_alloc when it runs out. Compute `HEAP_LIMIT` once for both the
    // `HeapWordsLeft(p) > 8` check and `lists_reverse_onheap`'s `alloc_end`.
    debug_assert!(!p.heap().abi.heap.is_null());
    let alloc_start = p.heap().abi.htop;
    let heap_limit = p.heap().heap_limit_addr() as *mut u64;
    if (heap_limit.addr().wrapping_sub(alloc_start.addr()) >> 3) > 8 {
        return lists_reverse_onheap(c_p, i, p, alloc_start, heap_limit, list, tail);
    }
    lists_reverse_alloc(c_p, i, p, list, tail)
}

/// Reverse into `[HEAP_TOP, HEAP_LIMIT - 2)` for at most the cells the reductions allow.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_reverse_onheap), OTP-29.1.1.
#[inline(always)]
fn lists_reverse_onheap(
    c_p: *mut ProcessHeader,
    i: ErtsCodePtr,
    p: &mut crate::CP<'_>,
    alloc_start: *mut u64,
    heap_limit: *mut u64,
    list: Term,
    tail: Term,
) -> Term {
    let max_cells = REVERSE_ONHEAP_PER_RED * bif_reds_left(p);
    debug_assert!(heap_limit >= alloc_start.wrapping_add(2));
    // Don't process more cells than we have reductions for.
    let alloc_end = alloc_start
        .wrapping_add(max_cells * 2)
        .min(heap_limit.wrapping_sub(2));
    // Most lists are short and end here.
    let (mut alloc_top, mut list, mut tail) = (alloc_start, list, tail);
    loop {
        let few_end = alloc_top.wrapping_add(2 * FEW_REVERSED).min(alloc_end);
        (alloc_top, list, tail) = reverse_singly(alloc_top, few_end, list, tail);
        if !is_list(list) || alloc_top >= alloc_end {
            return lists_reverse_onheap_end(c_p, i, p, alloc_top, list, tail);
        }
        let room = (alloc_end as usize - alloc_top as usize) / 16;
        if reverse_ahead(p.heap(), list, room) {
            return lists_reverse_onheap_long(c_p, i, p, alloc_top, alloc_end, list);
        }
    }
}

/// The rest of a longer list, apart from [`lists_reverse_onheap`] so that a short one pays
/// nothing for it.
// Speed deviation from erts (docs/runtime/byte-list-building.md).
#[inline(never)]
fn lists_reverse_onheap_long(
    c_p: *mut ProcessHeader,
    i: ErtsCodePtr,
    p: &mut crate::CP<'_>,
    alloc_top: *mut u64,
    alloc_end: *mut u64,
    list: Term,
) -> Term {
    let (alloc_top, list, tail) = reverse_rest(p.heap(), alloc_top, alloc_end, list);
    lists_reverse_onheap_end(c_p, i, p, alloc_top, list, tail)
}

/// Publish the cells from `HEAP_TOP` to `alloc_top` and charge for them.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_reverse_onheap), OTP-29.1.1.
#[inline(always)]
fn lists_reverse_onheap_end(
    c_p: *mut ProcessHeader,
    i: ErtsCodePtr,
    p: &mut crate::CP<'_>,
    alloc_top: *mut u64,
    list: Term,
    tail: Term,
) -> Term {
    let max_cells = REVERSE_ONHEAP_PER_RED * bif_reds_left(p);
    let cells = (alloc_top as usize - p.heap().abi.htop as usize) / 16;
    p.heap_mut().abi.htop = alloc_top;
    bump_reds(p, (cells / REVERSE_ONHEAP_PER_RED) as i32);
    if list == Term::NIL {
        return tail;
    }
    lists_reverse_onheap_rest(c_p, i, p, list, tail, max_cells - cells)
}

/// The not-nil exits of `lists_reverse_onheap`: badarg, the `HAlloc` rest or a trap.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_reverse_onheap), OTP-29.1.1.
#[inline(never)]
fn lists_reverse_onheap_rest(
    c_p: *mut ProcessHeader,
    i: ErtsCodePtr,
    p: &mut crate::CP<'_>,
    list: Term,
    tail: Term,
    cells_left: usize,
) -> Term {
    if !is_list(list) {
        return bif_badarg(c_p);
    }
    if cells_left > REVERSE_ONHEAP_PER_RED {
        return lists_reverse_alloc(c_p, i, p, list, tail);
    }
    bump_all_reds(p);
    lists_reverse_trap(c_p, i, list, tail)
}

/// Count the cells the reductions allow, then build them in one `HAlloc`.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_reverse_alloc), OTP-29.1.1.
#[inline(never)]
fn lists_reverse_alloc(
    c_p: *mut ProcessHeader,
    i: ErtsCodePtr,
    p: &mut crate::CP<'_>,
    list: Term,
    tail: Term,
) -> Term {
    let max_cells = REVERSE_ALLOC_PER_RED * bif_reds_left(p);
    let areas = CellAreas::new(p.heap());
    let (cells, lookahead) = count_cells(&areas, list, max_cells);
    bump_reds(p, (cells / REVERSE_ALLOC_PER_RED) as i32);
    if lookahead != Term::NIL && !is_list(lookahead) {
        return bif_badarg(c_p);
    }
    let alloc_top = p.heap_mut().alloc_halloc(2 * cells);
    let alloc_end = alloc_top.wrapping_add(2 * cells);
    let few_end = alloc_top.wrapping_add(2 * FEW_REVERSED).min(alloc_end);
    let (alloc_top, mut list, mut tail) = reverse_singly(alloc_top, few_end, list, tail);
    if alloc_top < alloc_end {
        (_, list, tail) = reverse_rest(&areas, alloc_top, alloc_end, list);
    }
    if list == Term::NIL {
        return tail;
    }
    debug_assert!(cells == max_cells);
    lists_reverse_trap(c_p, i, list, tail)
}

/// `BIF_TRAP2(&bif_trap_export[BIF_lists_reverse_2], c_p, list, tail)`.
#[cold]
#[inline(never)]
fn lists_reverse_trap(c_p: *mut ProcessHeader, _i: ErtsCodePtr, list: Term, tail: Term) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    bif_trap_export(
        p,
        crate::bif_table::trap_export(crate::bif_table::BIF_LISTS_REVERSE_2),
        &[list, tail],
    )
}

/// `lists:keymember/3`.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_keymember_3), OTP-29.1.1.
pub(crate) extern "C" fn lists_keymember_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [key, pos, list] = crate::bif_table::bif_args::<3>(reg);
    let result = keyfind(c_p, crate::bif_table::BIF_LISTS_KEYMEMBER_3, key, pos, list);
    if Tuple::try_from(result).is_ok() {
        Term::atom(atoms::TRUE)
    } else {
        result
    }
}

/// `lists:keysearch/3`.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_keysearch_3), OTP-29.1.1.
pub(crate) extern "C" fn lists_keysearch_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [key, pos, list] = crate::bif_table::bif_args::<3>(reg);
    let result = keyfind(c_p, crate::bif_table::BIF_LISTS_KEYSEARCH_3, key, pos, list);
    if Tuple::try_from(result).is_ok() {
        let p = &mut crate::CP::bif_p(c_p);
        p.heap_mut().halloc_tuple2(Term::atom(atoms::VALUE), result)
    } else {
        result
    }
}

/// `lists:keyfind/3`.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_keyfind_3), OTP-29.1.1.
pub(crate) extern "C" fn lists_keyfind_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [key, pos, list] = crate::bif_table::bif_args::<3>(reg);
    keyfind(c_p, crate::bif_table::BIF_LISTS_KEYFIND_3, key, pos, list)
}

// Port of erts/emulator/beam/erl_bif_lists.c:1302-1395 (keyfind), OTP-29.1.1.
fn keyfind(
    c_p: *mut ProcessHeader,
    bif_number: usize,
    key: Term,
    pos_term: Term,
    list: Term,
) -> Term {
    let Some(position) = pos_term.as_small().and_then(TuplePosition::new) else {
        return bif_badarg(c_p);
    };
    let walked = if let Some(small) = key.as_small() {
        let float_key = small as f64;
        keyfind_walk(list, position, |element| {
            key == element
                || (element.is_boxed() && {
                    // Integer keys and float keys are seldom in one list.
                    std::hint::cold_path();
                    element.float_value() == Some(float_key)
                })
        })
    } else if key.is_immed() {
        keyfind_walk(list, position, |element| key == element)
    } else {
        keyfind_compound(list, position, key)
    };
    match walked {
        Walked::Found(tuple) => tuple,
        Walked::Paused(list) => keyfind_trap(c_p, bif_number, key, pos_term, list),
        Walked::Tail(Term::NIL) => Term::atom(atoms::FALSE),
        Walked::Tail(_) => bif_badarg(c_p),
    }
}

/// [`keyfind_walk`] for a key on the heap, apart so that the others need not save registers for the
/// comparison's calls.
// Port of erts/emulator/beam/erl_bif_lists.c (keyfind), OTP-29.1.1.
#[inline(never)]
fn keyfind_compound(list: Term, position: TuplePosition, key: Term) -> Walked<Term> {
    if let Some(float_key) = key.float_value() {
        return keyfind_walk(list, position, |element| match element.float_value() {
            Some(float) => float == float_key,
            None => loose_eq(key, element),
        });
    }
    if matches!(key.classify(), TermKind::Bitstring | TermKind::Ref) {
        // Such a key is equal to nothing else under `==` than under `=:=`.
        return keyfind_walk(list, position, |element| exact_eq(key, element));
    }
    keyfind_walk(list, position, |element| loose_eq(key, element))
}

/// The loop of `keyfind`: the first tuple of `list` with a key at `position`.
// Port of erts/emulator/beam/erl_bif_lists.c (keyfind), OTP-29.1.1.
#[inline(always)]
fn keyfind_walk(
    list: Term,
    position: TuplePosition,
    is_key: impl Fn(Term) -> bool,
) -> Walked<Term> {
    walk_cells(list, KEYFIND_MAX_ITER, |term| {
        position.element(term).is_some_and(&is_key).then_some(term)
    })
    .0
}

// Port of erts/emulator/beam/erl_bif_lists.c:1315-1380 (keyfind's BIF_TRAP3), OTP-29.1.1.
#[cold]
fn keyfind_trap(
    c_p: *mut ProcessHeader,
    bif_number: usize,
    key: Term,
    pos: Term,
    list: Term,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    bump_all_reds(p);
    let reg = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
    let export = crate::bif_table::trap_export(bif_number);
    crate::natives::bif::erts_bif_prep_trap(p, reg, export, &[key, pos, list]);
    Term::NON_VALUE
}

arinsal_term::magic_payload!(TrapContext<AppendContext> => append_ctx_bin_dtor);
arinsal_term::magic_payload!(
    TrapContext<SubtractContext> => subtract_ctx_bin_dtor,
    finalize_subtract_context
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys_signals::words_before_unreadable_page;

    /// The last cell ends where the mapping does, and the guessed cells beyond it cannot be read.
    #[test]
    fn a_walk_reads_no_cell_behind_the_last_one() {
        for distance in [2, 5] {
            for cells in [1, 7, 8, 9, 10, 25, 200] {
                let words = vec![0; (cells - 1) * distance + 2];
                let first = words_before_unreadable_page(&words) as *mut u64;
                for end in [Term::NIL, Term::atom(atoms::TRUE)] {
                    let list = (0..cells).rev().fold(end, |list, i| {
                        let head = Term::small(i as i64).unwrap();
                        crate::natives::raw::cons(first.wrapping_add(i * distance), head, list)
                    });
                    for budget in 0..cells + 2 {
                        let mut visited = 0;
                        let (walked, left) = walk_cells(list, budget, |_| {
                            visited += 1;
                            None::<()>
                        });
                        assert_eq!((visited, left), (budget.min(cells), budget - visited));
                        match walked {
                            Walked::Found(()) => unreachable!(),
                            Walked::Tail(tail) => assert!(visited == cells && tail == end),
                            Walked::Paused(cell) => {
                                assert!(visited < cells);
                                let cell = Cons::list_val(cell).unwrap();
                                assert_eq!(cell.head().as_small(), Some(visited as i64));
                            }
                        }
                    }
                }
            }
        }
    }
}
