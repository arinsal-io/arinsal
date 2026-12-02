//! The list BIFs of `erl_bif_lists.c`.
//!
//! Each BIF is registered directly as `bif_table[].f` with `(c_p, reg, I)`. Trapping
//! continuations use magic binaries and the same export and argument sequence as ERTS.

use crate::VmError;
use crate::bif_traps::TrapContext;
use crate::natives::bif::{bif_badarg, bif_ret};
use crate::natives::raw::{cons, link_cell, set_result_cdr};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::raw::{Cons, SubtractUnion, Tuple};
use arinsal_term::{
    MagicBin, MagicRef, Term, TermBuilder, atoms, exact_eq_after_word_mismatch, loose_eq,
};
use std::cell::Cell;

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
const KEYFIND_MAX_ITER: i32 = 10 * crate::process::CONTEXT_REDS;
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
pub(crate) fn bif_reds_left(process: &crate::Process) -> usize {
    debug_assert!(process.heap.abi.fcalls >= 0);
    process.heap.abi.fcalls as usize
}

/// `BUMP_REDS(p, reds)`.
// Port of erts/emulator/beam/bif.h (BUMP_REDS), OTP-29.1.1.
#[inline(always)]
pub(super) fn bump_reds(process: &mut crate::Process, reds: usize) {
    process.heap.abi.fcalls = process.heap.abi.fcalls.wrapping_sub(reds as i32).max(0);
}

/// `BUMP_ALL_REDS(p)`.
// Port of erts/emulator/beam/bif.h (BUMP_ALL_REDS), OTP-29.1.1.
#[inline(always)]
fn bump_all_reds(process: &mut crate::Process) {
    process.heap.abi.fcalls = 0;
}

/// `BIF_TRAPn(BIF_TRAP_EXPORT(bif), c_p, args...)`.
#[cold]
#[inline(never)]
pub(crate) fn bif_trap(export: &'static arinsal_term::ExportEntry, args: Vec<Term>) -> VmError {
    VmError::TrapExport(crate::ExportTrap::new(export, args))
}

/// `erts_create_magic_binary` and `erts_mk_magic_ref` for a trap context.
// Port of erts/emulator/beam/erl_bif_lists.c (append_create_trap_state, subtract_create_trap_state), OTP-29.1.1.
pub(crate) fn create_trap_state<T>(process: &mut crate::Process, context: T, c_size: usize) -> Term
where
    TrapContext<T>: arinsal_term::MagicPayload,
{
    let state: MagicBin = MagicBin::with_erts_payload_size_and_refn(
        TrapContext::new(context),
        c_size,
        arinsal_sched::unique::next_ref_words(),
    );
    TermBuilder::new(&mut ProcessHeapHandle(&mut process.heap)).magic_ref(state)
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
pub(crate) extern "C" fn ebif_plusplus_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    append(c_p, reg, i, crate::bif_table::BIF_ERLANG_PLUSPLUS_2)
}

/// `erlang:append/2`.
// Port of erts/emulator/beam/erl_bif_lists.c (append_2), OTP-29.1.1.
pub(crate) extern "C" fn append_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    append(c_p, reg, i, crate::bif_table::BIF_ERLANG_APPEND_2)
}

/// `append` dispatch, stack context, trap resume, and `BIF_ERROR` handling.
// Port of erts/emulator/beam/erl_bif_lists.c (append), OTP-29.1.1.
#[inline(always)]
fn append(c_p: *mut ProcessHeader, reg: *mut u64, i: u64, bif_number: usize) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [lhs, rhs] = crate::bif_table::bif_args::<2>(reg);
    if lhs == Term::NIL {
        return crate::native_hooks::raw(rhs);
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
        let result = append_continue(process, &context);
        return if result == 0 {
            append_trap(c_p, i, process, &context, bif_number)
        } else if result < 0 {
            bif_badarg(c_p)
        } else {
            crate::native_hooks::raw(context.result.get())
        };
    }
    append_resume(c_p, reg, i, process, lhs, bif_number)
}

/// The `is_internal_magic_ref(lhs)` arm of `append`: continue a trapped append.
// Port of erts/emulator/beam/erl_bif_lists.c (append), OTP-29.1.1.
#[inline(never)]
fn append_resume(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
    process: &mut crate::Process,
    lhs: Term,
    bif_number: usize,
) -> u64 {
    let resumed = lhs.with_magic_payload_mut::<TrapContext<AppendContext>, _>(|context| {
        let context = &mut context.0;
        let originals = (context.lhs_original, context.rhs_original);
        let result = append_continue(process, context);
        (result, originals, context.result.get())
    });
    let Some((result, (lhs_original, rhs_original), value)) = resumed else {
        return bif_badarg(c_p);
    };
    match result {
        1 => {
            process.set_gc_enabled(true);
            crate::native_hooks::raw(value)
        }
        0 => {
            let trap = bif_trap(
                crate::bif_table::trap_export(bif_number),
                vec![lhs, Term::NIL],
            );
            bif_ret(c_p, i, Err(trap))
        }
        _ => {
            process.set_gc_enabled(true);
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
    c_p: *mut ProcessHeader,
    i: u64,
    process: &mut crate::Process,
    context: &AppendContext,
    bif_number: usize,
) -> u64 {
    let state_mref = match create_append_trap_state(process, context) {
        Ok(state_mref) => state_mref,
        Err(error) => return bif_ret(c_p, i, Err(error)),
    };
    process.set_gc_enabled(false);
    let trap = bif_trap(
        crate::bif_table::trap_export(bif_number),
        vec![state_mref, Term::NIL],
    );
    bif_ret(c_p, i, Err(trap))
}

/// Copy `ErtsAppendContext` into the magic binary and rebase its self-referential result slot.
// Port of erts/emulator/beam/erl_bif_lists.c (append_create_trap_state), OTP-29.1.1.
fn create_append_trap_state(
    process: &mut crate::Process,
    context: &AppendContext,
) -> Result<Term, VmError> {
    let state = create_trap_state(process, context.clone(), ERTS_APPEND_CONTEXT_SIZE);
    let rebased = state.with_magic_payload_mut::<TrapContext<AppendContext>, _>(|payload| {
        if context.result_cdr.get() == context.result.as_ptr() as usize {
            payload.0.result_cdr.set(payload.0.result.as_ptr() as usize);
        }
    });
    if rebased.is_none() {
        return Err(VmError::Trap(crate::exceptions::Trap::error(Term::atom(
            atoms::SYSTEM_LIMIT,
        ))));
    }
    Ok(state)
}

/// `append_continue`: nil-RHS scan, young-heap copy, or exact alloc chunk.
// Port of erts/emulator/beam/erl_bif_lists.c (append_start, append_continue), OTP-29.1.1.
#[inline(always)]
fn append_continue(process: &mut crate::Process, context: &AppendContext) -> i32 {
    // Fast lane when the rhs is nil: return lhs.
    if context.rhs_original == Term::NIL {
        return append_empty_rhs(process, context);
    }
    // Build the result on the unused part of the heap if possible, falling back to
    // lists_append_alloc when it runs out.
    if process.heap.heap_words_left() > 8 {
        return lists_append_onheap(process, context);
    }
    lists_append_alloc(process, context)
}

/// Walk `lhs` to check that it is a proper list; the result is `lhs` itself.
// Port of erts/emulator/beam/erl_bif_lists.c (append_empty_rhs), OTP-29.1.1.
#[inline(never)]
fn append_empty_rhs(process: &mut crate::Process, context: &AppendContext) -> i32 {
    let budget = APPEND_EMPTY_PER_RED * bif_reds_left(process);
    let mut count = 0;
    while count < budget
        && let Some(cell) = Cons::list_val(context.iterator.get())
    {
        context.iterator.set(cell.tail());
        count += 1;
    }
    bump_reds(process, count / APPEND_EMPTY_PER_RED);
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
fn lists_append_onheap(process: &mut crate::Process, context: &AppendContext) -> i32 {
    let max_cells = APPEND_ONHEAP_PER_RED * bif_reds_left(process);
    let alloc_start = process.heap.abi.htop;
    // Don't process more cells than we have reductions for.
    let alloc_end = alloc_start
        .wrapping_add(max_cells * 2)
        .min((process.heap.heap_limit_addr() as *mut u64).wrapping_sub(2));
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
    process.heap.abi.htop = alloc_top;
    bump_reds(process, cells / APPEND_ONHEAP_PER_RED);
    let iterator = context.iterator.get();
    if !is_list(iterator) && iterator != Term::NIL {
        set_result_cdr(context.result_cdr.get(), Term::NIL);
        return -1;
    }
    if is_list(iterator) {
        if max_cells - cells > APPEND_ONHEAP_PER_RED {
            return lists_append_alloc(process, context);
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
fn lists_append_alloc(process: &mut crate::Process, context: &AppendContext) -> i32 {
    let max_cells = APPEND_ALLOC_PER_RED * bif_reds_left(process);
    let mut cells_left = max_cells;
    let mut lookahead = context.iterator.get();
    while cells_left != 0
        && let Some(cell) = Cons::list_val(lookahead)
    {
        lookahead = cell.tail();
        cells_left -= 1;
    }
    let cells = max_cells - cells_left;
    bump_reds(process, cells / APPEND_ALLOC_PER_RED);
    if !is_list(lookahead) && lookahead != Term::NIL {
        // The incomplete list must be terminated or it leaves a hole in the heap.
        set_result_cdr(context.result_cdr.get(), Term::NIL);
        return -1;
    }

    let mut alloc_top = process.heap.alloc_halloc(2 * cells);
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
pub(crate) extern "C" fn ebif_minusminus_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    subtract(c_p, reg, i, crate::bif_table::BIF_ERLANG_MINUSMINUS_2)
}

/// `erlang:subtract/2`.
// Port of erts/emulator/beam/erl_bif_lists.c (subtract_2), OTP-29.1.1.
pub(crate) extern "C" fn subtract_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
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
fn subtract_create_trap_state(process: &mut crate::Process, from: &SubtractContext) -> Term {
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
    let state = create_trap_state(process, to, ERTS_SUBTRACT_CONTEXT_SIZE);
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
fn subtract_enter_len_lhs(process: &mut crate::Process, context: &SubtractContext) -> i32 {
    context.stage.set(SubtractStage::LenLhs);
    context.iterator.set(context.lhs_original);
    context.lhs_remaining.set(0);
    subtract_continue(process, context)
}

// Port of erts/emulator/beam/erl_bif_lists.c (subtract_enter_len_rhs), OTP-29.1.1.
#[inline(always)]
fn subtract_enter_len_rhs(process: &mut crate::Process, context: &SubtractContext) -> i32 {
    context.stage.set(SubtractStage::LenRhs);
    context.iterator.set(context.rhs_original);
    context.rhs_remaining.set(0);
    subtract_continue(process, context)
}

/// `subtract_get_length`, in 32-cell reduction slices.
// Port of erts/emulator/beam/erl_bif_lists.c (subtract_get_length), OTP-29.1.1.
#[inline(always)]
fn subtract_get_length(
    process: &mut crate::Process,
    iterator_p: &Cell<Term>,
    count_p: &Cell<usize>,
) -> i32 {
    const ELEMENTS_PER_RED: usize = 32;
    let budget = ELEMENTS_PER_RED * bif_reds_left(process);
    let mut iterator = iterator_p.get();
    let mut count = 0;
    while count < budget
        && let Some(cell) = Cons::list_val(iterator)
    {
        iterator = cell.tail();
        count += 1;
    }
    if !is_list(iterator) && iterator != Term::NIL {
        return -1;
    }
    bump_reds(process, count / ELEMENTS_PER_RED);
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

// Port of erts/emulator/beam/erl_bif_lists.c (subtract_enter_naive_lhs), OTP-29.1.1.
#[inline(always)]
fn subtract_enter_naive_lhs(process: &mut crate::Process, context: &SubtractContext) -> i32 {
    context.stage.set(SubtractStage::NaiveLhs);
    context.iterator.set(context.rhs_original);
    context.result.set(Term::NIL);
    subtract_fill_elements(context, context.lhs_original);
    subtract_continue(process, context)
}

/// `subtract_naive_lhs`: remove matching RHS elements from the <=16-entry LHS array.
// Port of erts/emulator/beam/erl_bif_lists.c (subtract_naive_lhs), OTP-29.1.1.
#[inline(always)]
fn subtract_naive_lhs(process: &mut crate::Process, context: &SubtractContext) -> i32 {
    const CHECKS_PER_RED: usize = 16;
    let budget = CHECKS_PER_RED * bif_reds_left(process);
    let mut checks = 0;
    while checks < budget
        && let Some(cell) = Cons::list_val(context.iterator.get())
    {
        let value = cell.head();
        let next = cell.tail();
        let mut found_at = 0;
        while found_at < context.lhs_remaining.get() {
            if subtract_term_eq(value, context.u.element(found_at)) {
                // Shift the array one step down to preserve order. There is no early exit: it
                // would suppress errors in the right-hand side.
                let remaining = context.lhs_remaining.get() - 1;
                context.lhs_remaining.set(remaining);
                context
                    .u
                    .shift_elements_down(found_at, remaining - found_at);
                break;
            }
            found_at += 1;
        }
        checks += context.lhs_remaining.get().max(1);
        context.iterator.set(next);
    }
    bump_reds(process, checks.min(budget) / CHECKS_PER_RED);
    let iterator = context.iterator.get();
    if is_list(iterator) {
        return 0;
    } else if iterator != Term::NIL {
        return -1;
    }
    let remaining = context.lhs_remaining.get();
    if remaining > 0 {
        let mut hp = process.heap.alloc_halloc(remaining * 2);
        let mut result = context.result.get();
        for i in (0..remaining).rev() {
            result = cons(hp, context.u.element(i), result);
            hp = hp.wrapping_add(2);
        }
        context.result.set(result);
    }
    1
}

// Port of erts/emulator/beam/erl_bif_lists.c (subtract_enter_naive_rhs), OTP-29.1.1.
#[inline(always)]
fn subtract_enter_naive_rhs(process: &mut crate::Process, context: &SubtractContext) -> i32 {
    context.stage.set(SubtractStage::NaiveRhs);
    context.iterator.set(context.lhs_original);
    context.result_cdr.set(context.result.as_ptr() as usize);
    context.result.set(Term::NIL);
    subtract_fill_elements(context, context.rhs_original);
    subtract_continue(process, context)
}

/// `subtract_naive_rhs`: scan LHS and consume the last matching RHS occurrence.
// Port of erts/emulator/beam/erl_bif_lists.c (subtract_naive_rhs), OTP-29.1.1.
fn subtract_naive_rhs(process: &mut crate::Process, context: &SubtractContext) -> i32 {
    const CHECKS_PER_RED: usize = 16;
    let budget = CHECKS_PER_RED * bif_reds_left(process);
    let mut checks = 0;
    while checks < budget
        && let Some(cell) = Cons::list_val(context.iterator.get())
    {
        let value = cell.head();
        let next = cell.tail();
        let mut found_at = context.rhs_remaining.get();
        while found_at > 0 && !subtract_term_eq(value, context.u.element(found_at - 1)) {
            found_at -= 1;
        }
        if found_at == 0 {
            // Destructively add the value to the result: GC is disabled while trapped and the
            // unfinished term never leaks.
            subtract_add_to_result(process, context, value);
        } else {
            let remaining = context.rhs_remaining.get() - 1;
            context.rhs_remaining.set(remaining);
            if remaining == 0 {
                // No items left to remove: the rest of the result is the rest of the input,
                // already known to be well-formed.
                set_result_cdr(context.result_cdr.get(), next);
                bump_reds(process, budget.min(checks) / CHECKS_PER_RED);
                return 1;
            }
            let swap = context.u.element(remaining);
            context.u.set_element(found_at - 1, swap);
        }
        checks += context.rhs_remaining.get();
        context.iterator.set(next);
        context.lhs_remaining.set(context.lhs_remaining.get() - 1);
    }
    // Terminated when trapping too, as erts does.
    set_result_cdr(context.result_cdr.get(), Term::NIL);
    bump_reds(process, budget.min(checks) / CHECKS_PER_RED);
    i32::from(!is_list(context.iterator.get()))
}

/// `HAllocX(p, 2, lhs_remaining * 2)` and the cell at `result_cdr`.
// Port of erts/emulator/beam/erl_bif_lists.c (subtract_naive_rhs, subtract_set_finish), OTP-29.1.1.
#[inline(always)]
fn subtract_add_to_result(process: &mut crate::Process, context: &SubtractContext, value: Term) {
    let hp = process
        .heap
        .alloc_halloc_with_extra(2, context.lhs_remaining.get() * 2);
    context
        .result_cdr
        .set(link_cell(context.result_cdr.get(), hp, value));
}

// Port of erts/emulator/beam/erl_bif_lists.c (subtract_enter_set_build), OTP-29.1.1.
fn subtract_enter_set_build(process: &mut crate::Process, context: &SubtractContext) -> i32 {
    context.stage.set(SubtractStage::SetBuild);
    context
        .u
        .enter_set(SubtractTree::with_capacity(context.rhs_remaining.get()));
    context.iterator.set(context.rhs_original);
    subtract_continue(process, context)
}

/// `subtract_set_build`: insert each RHS term into its multiplicity tree.
// Port of erts/emulator/beam/erl_bif_lists.c (subtract_set_build), OTP-29.1.1.
fn subtract_set_build(process: &mut crate::Process, context: &SubtractContext) -> i32 {
    const INSERTIONS_PER_RED: usize = 16;
    let budget = INSERTIONS_PER_RED * bif_reds_left(process);
    let mut insertions = 0;
    context.u.with_set(|tree| {
        while insertions < budget
            && let Some(cell) = Cons::list_val(context.iterator.get())
        {
            tree.insert(cell.head());
            context.iterator.set(cell.tail());
            insertions += 1;
        }
    });
    bump_reds(process, insertions / INSERTIONS_PER_RED);
    i32::from(context.iterator.get() == Term::NIL)
}

// Port of erts/emulator/beam/erl_bif_lists.c (subtract_enter_set_finish), OTP-29.1.1.
fn subtract_enter_set_finish(process: &mut crate::Process, context: &SubtractContext) -> i32 {
    context.stage.set(SubtractStage::SetFinish);
    context.result_cdr.set(context.result.as_ptr() as usize);
    context.result.set(Term::NIL);
    context.iterator.set(context.lhs_original);
    subtract_continue(process, context)
}

/// `subtract_set_finish`: retain unmatched heads and splice the tail when the set empties.
// Port of erts/emulator/beam/erl_bif_lists.c (subtract_set_finish), OTP-29.1.1.
fn subtract_set_finish(process: &mut crate::Process, context: &SubtractContext) -> i32 {
    const CHECKS_PER_RED: usize = 8;
    let budget = CHECKS_PER_RED * bif_reds_left(process);
    let mut checks = 0;
    while checks < budget
        && let Some(cell) = Cons::list_val(context.iterator.get())
    {
        let value = cell.head();
        let next = cell.tail();
        let node = context.u.with_set(|tree| tree.lookup(value));
        if let Some(node) = node {
            let remaining = context.rhs_remaining.get() - 1;
            context.rhs_remaining.set(remaining);
            if remaining == 0 {
                set_result_cdr(context.result_cdr.get(), next);
                bump_reds(process, checks / CHECKS_PER_RED);
                return 1;
            }
            context.u.with_set(|tree| tree.consume(node));
        } else {
            subtract_add_to_result(process, context, value);
        }
        context.iterator.set(next);
        context.lhs_remaining.set(context.lhs_remaining.get() - 1);
        checks += 1;
    }
    set_result_cdr(context.result_cdr.get(), Term::NIL);
    bump_reds(process, checks / CHECKS_PER_RED);
    i32::from(!is_list(context.iterator.get()))
}

/// `subtract_continue`: run the current stage; -1 is badarg, 0 traps and 1 is done.
// Port of erts/emulator/beam/erl_bif_lists.c (subtract_continue), OTP-29.1.1.
fn subtract_continue(process: &mut crate::Process, context: &SubtractContext) -> i32 {
    match context.stage.get() {
        SubtractStage::Start => subtract_enter_len_lhs(process, context),
        SubtractStage::LenLhs => {
            let res = subtract_get_length(process, &context.iterator, &context.lhs_remaining);
            if res != 1 {
                return res;
            }
            // An empty lhs list returns early in the LEN_RHS stage, after the rhs scan.
            let remaining = context.lhs_remaining.get();
            if remaining > 0 && remaining <= SUBTRACT_LHS_THRESHOLD && is_list(context.rhs_original)
            {
                return subtract_enter_naive_lhs(process, context);
            }
            subtract_enter_len_rhs(process, context)
        }
        SubtractStage::NaiveLhs => subtract_naive_lhs(process, context),
        SubtractStage::LenRhs => {
            let res = subtract_get_length(process, &context.iterator, &context.rhs_remaining);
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
                return subtract_enter_naive_rhs(process, context);
            }
            subtract_enter_set_build(process, context)
        }
        SubtractStage::NaiveRhs => subtract_naive_rhs(process, context),
        SubtractStage::SetBuild => {
            let res = subtract_set_build(process, context);
            if res != 1 {
                return res;
            }
            subtract_enter_set_finish(process, context)
        }
        SubtractStage::SetFinish => subtract_set_finish(process, context),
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
fn subtract(c_p: *mut ProcessHeader, reg: *mut u64, i: u64, bif_number: usize) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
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
        let res = subtract_continue(process, &context);
        if res == 0 {
            return subtract_trap(c_p, i, process, &context, bif_number);
        }
        subtract_ctx_dtor(&context);
        if res < 0 {
            return bif_badarg(c_p);
        }
        return crate::native_hooks::raw(context.result.get());
    }
    subtract_resume(c_p, reg, i, process, lhs, bif_number)
}

/// The `is_internal_magic_ref(lhs)` arm of `subtract`: continue a trapped subtraction.
// Port of erts/emulator/beam/erl_bif_lists.c (subtract), OTP-29.1.1.
#[inline(never)]
fn subtract_resume(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
    process: &mut crate::Process,
    lhs: Term,
    bif_number: usize,
) -> u64 {
    let resumed = lhs.with_magic_payload_mut::<TrapContext<SubtractContext>, _>(|payload| {
        let context = &payload.0;
        let res = subtract_continue(process, context);
        let originals = (context.lhs_original, context.rhs_original);
        (res, originals, context.result.get())
    });
    let Some((res, (lhs_original, rhs_original), value)) = resumed else {
        return bif_badarg(c_p);
    };
    if res == 0 {
        let trap = bif_trap(
            crate::bif_table::trap_export(bif_number),
            vec![lhs, Term::NIL],
        );
        return bif_ret(c_p, i, Err(trap));
    }
    process.set_gc_enabled(true);
    if res < 0 {
        crate::bif_table::set_bif_arg(reg, 0, lhs_original);
        crate::bif_table::set_bif_arg(reg, 1, rhs_original);
        return bif_badarg(c_p);
    }
    crate::native_hooks::raw(value)
}

/// `subtract_create_trap_state`, `erts_set_gc_state(p, 0)`, then `BIF_TRAP2`.
// Port of erts/emulator/beam/erl_bif_lists.c (subtract), OTP-29.1.1.
#[cold]
#[inline(never)]
fn subtract_trap(
    c_p: *mut ProcessHeader,
    i: u64,
    process: &mut crate::Process,
    context: &SubtractContext,
    bif_number: usize,
) -> u64 {
    let state_mref = subtract_create_trap_state(process, context);
    process.set_gc_enabled(false);
    let trap = bif_trap(
        crate::bif_table::trap_export(bif_number),
        vec![state_mref, Term::NIL],
    );
    bif_ret(c_p, i, Err(trap))
}

/// `lists:member/2`.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_member_2), OTP-29.1.1.
pub(crate) extern "C" fn lists_member_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [term, list] = crate::bif_table::bif_args::<2>(reg);
    if list == Term::NIL {
        return crate::native_hooks::raw(Term::atom(atoms::FALSE));
    }
    if !is_list(list) {
        return bif_badarg(c_p);
    }
    let reds_left = process.heap.abi.fcalls;
    let non_immed_key = !term.is_immed();
    let mut max_iter = MEMBER_PER_RED * reds_left;
    let mut list = list;
    while let Some(cell) = Cons::list_val(list) {
        max_iter -= 1;
        if max_iter < 0 {
            bump_all_reds(process);
            let trap = bif_trap(
                crate::bif_table::trap_export(crate::bif_table::BIF_LISTS_MEMBER_2),
                vec![term, list],
            );
            return bif_ret(c_p, i, Err(trap));
        }
        let item = cell.head();
        if item == term || (non_immed_key && exact_eq_after_word_mismatch(item, term)) {
            bump_reds(process, (reds_left - max_iter / MEMBER_PER_RED) as usize);
            return crate::native_hooks::raw(Term::atom(atoms::TRUE));
        }
        list = cell.tail();
    }
    bump_reds(process, (reds_left - max_iter / MEMBER_PER_RED) as usize);
    if list != Term::NIL {
        return bif_badarg(c_p);
    }
    crate::native_hooks::raw(Term::atom(atoms::FALSE))
}

/// `lists:reverse/2`.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_reverse_2), OTP-29.1.1.
pub(crate) extern "C" fn lists_reverse_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [list, tail] = crate::bif_table::bif_args::<2>(reg);
    // Handle legal and illegal non-lists quickly.
    if list == Term::NIL {
        return crate::native_hooks::raw(tail);
    }
    if !is_list(list) {
        return bif_badarg(c_p);
    }
    // Build the reversal on the unused part of the heap if possible, falling back to
    // lists_reverse_alloc when it runs out.
    if process.heap.heap_words_left() > 8 {
        return lists_reverse_onheap(c_p, i, process, list, tail);
    }
    lists_reverse_alloc(c_p, i, process, list, tail)
}

/// Reverse into `[HEAP_TOP, HEAP_LIMIT - 2)` for at most the cells the reductions allow.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_reverse_onheap), OTP-29.1.1.
#[inline(always)]
fn lists_reverse_onheap(
    c_p: *mut ProcessHeader,
    i: u64,
    process: &mut crate::Process,
    mut list: Term,
    mut tail: Term,
) -> u64 {
    let max_cells = REVERSE_ONHEAP_PER_RED * bif_reds_left(process);
    let alloc_start = process.heap.abi.htop;
    // Don't process more cells than we have reductions for.
    let alloc_end = alloc_start
        .wrapping_add(max_cells * 2)
        .min((process.heap.heap_limit_addr() as *mut u64).wrapping_sub(2));
    let mut alloc_top = alloc_start;
    while alloc_top < alloc_end
        && let Some(cell) = Cons::list_val(list)
    {
        let (head, next) = cell.pair();
        tail = cons(alloc_top, head, tail);
        list = next;
        alloc_top = alloc_top.wrapping_add(2);
    }
    let cells = (alloc_top as usize - alloc_start as usize) / 16;
    process.heap.abi.htop = alloc_top;
    bump_reds(process, cells / REVERSE_ONHEAP_PER_RED);
    if list == Term::NIL {
        return crate::native_hooks::raw(tail);
    }
    lists_reverse_onheap_rest(c_p, i, process, list, tail, max_cells - cells)
}

/// The not-nil exits of `lists_reverse_onheap`: badarg, the `HAlloc` rest or a trap.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_reverse_onheap), OTP-29.1.1.
#[inline(never)]
fn lists_reverse_onheap_rest(
    c_p: *mut ProcessHeader,
    i: u64,
    process: &mut crate::Process,
    list: Term,
    tail: Term,
    cells_left: usize,
) -> u64 {
    if !is_list(list) {
        return bif_badarg(c_p);
    }
    if cells_left > REVERSE_ONHEAP_PER_RED {
        return lists_reverse_alloc(c_p, i, process, list, tail);
    }
    bump_all_reds(process);
    lists_reverse_trap(c_p, i, list, tail)
}

/// Count the cells the reductions allow, then build them in one `HAlloc`.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_reverse_alloc), OTP-29.1.1.
#[inline(never)]
fn lists_reverse_alloc(
    c_p: *mut ProcessHeader,
    i: u64,
    process: &mut crate::Process,
    mut list: Term,
    mut tail: Term,
) -> u64 {
    let max_cells = REVERSE_ALLOC_PER_RED * bif_reds_left(process);
    let mut cells_left = max_cells;
    let mut lookahead = list;
    while cells_left != 0
        && let Some(cell) = Cons::list_val(lookahead)
    {
        lookahead = cell.tail();
        cells_left -= 1;
    }
    let cells = max_cells - cells_left;
    bump_reds(process, cells / REVERSE_ALLOC_PER_RED);
    if lookahead != Term::NIL && !is_list(lookahead) {
        return bif_badarg(c_p);
    }
    let mut alloc_top = process.heap.alloc_halloc(2 * cells);
    let alloc_end = alloc_top.wrapping_add(2 * cells);
    while alloc_top < alloc_end
        && let Some(cell) = Cons::list_val(list)
    {
        let (head, next) = cell.pair();
        tail = cons(alloc_top, head, tail);
        list = next;
        alloc_top = alloc_top.wrapping_add(2);
    }
    if list == Term::NIL {
        return crate::native_hooks::raw(tail);
    }
    lists_reverse_trap(c_p, i, list, tail)
}

/// `BIF_TRAP2(&bif_trap_export[BIF_lists_reverse_2], c_p, list, tail)`.
#[cold]
#[inline(never)]
fn lists_reverse_trap(c_p: *mut ProcessHeader, i: u64, list: Term, tail: Term) -> u64 {
    let trap = bif_trap(
        crate::bif_table::trap_export(crate::bif_table::BIF_LISTS_REVERSE_2),
        vec![list, tail],
    );
    bif_ret(c_p, i, Err(trap))
}

/// `lists:keymember/3`.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_keymember_3), OTP-29.1.1.
pub(crate) extern "C" fn lists_keymember_3(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [key, pos, list] = crate::bif_table::bif_args::<3>(reg);
    let result = keyfind(c_p, crate::bif_table::BIF_LISTS_KEYMEMBER_3, key, pos, list);
    if Tuple::try_from(result).is_ok() {
        Term::atom(atoms::TRUE).tagged_word()
    } else {
        result.tagged_word()
    }
}

/// `lists:keysearch/3`.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_keysearch_3), OTP-29.1.1.
pub(crate) extern "C" fn lists_keysearch_3(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [key, pos, list] = crate::bif_table::bif_args::<3>(reg);
    let result = keyfind(c_p, crate::bif_table::BIF_LISTS_KEYSEARCH_3, key, pos, list);
    if Tuple::try_from(result).is_ok() {
        let process = crate::raw::beam_common_ffi::process_mut(c_p);
        process
            .heap
            .halloc_tuple2(Term::atom(atoms::VALUE), result)
            .tagged_word()
    } else {
        result.tagged_word()
    }
}

/// `lists:keyfind/3`.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_keyfind_3), OTP-29.1.1.
pub(crate) extern "C" fn lists_keyfind_3(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [key, pos, list] = crate::bif_table::bif_args::<3>(reg);
    keyfind(c_p, crate::bif_table::BIF_LISTS_KEYFIND_3, key, pos, list).tagged_word()
}

// Port of erts/emulator/beam/erl_bif_lists.c:1302-1395 (keyfind), OTP-29.1.1.
fn keyfind(
    c_p: *mut ProcessHeader,
    bif_number: usize,
    key: Term,
    pos_term: Term,
    mut list: Term,
) -> Term {
    let Some(pos) = pos_term.as_small().filter(|pos| *pos >= 1) else {
        bif_badarg(c_p);
        return Term::NON_VALUE;
    };
    let index = pos as usize - 1;
    let mut remaining = KEYFIND_MAX_ITER;

    if let Some(small) = key.as_small() {
        let float_key = small as f64;
        while let Some(cell) = Cons::list_val(list) {
            remaining -= 1;
            if remaining < 0 {
                return keyfind_trap(c_p, bif_number, key, pos_term, list);
            }
            let term = cell.head();
            list = cell.tail();
            if let Ok(tuple) = Tuple::try_from(term)
                && let Some(element) = tuple.get(index)
                && (key == element || element.float_value() == Some(float_key))
            {
                return term;
            }
        }
    } else if key.is_immed() {
        while let Some(cell) = Cons::list_val(list) {
            remaining -= 1;
            if remaining < 0 {
                return keyfind_trap(c_p, bif_number, key, pos_term, list);
            }
            let term = cell.head();
            list = cell.tail();
            if let Ok(tuple) = Tuple::try_from(term)
                && let Some(element) = tuple.get(index)
                && key == element
            {
                return term;
            }
        }
    } else {
        while let Some(cell) = Cons::list_val(list) {
            remaining -= 1;
            if remaining < 0 {
                return keyfind_trap(c_p, bif_number, key, pos_term, list);
            }
            let term = cell.head();
            list = cell.tail();
            if let Ok(tuple) = Tuple::try_from(term)
                && let Some(element) = tuple.get(index)
                && loose_eq(key, element)
            {
                return term;
            }
        }
    }
    if list != Term::NIL {
        bif_badarg(c_p);
        return Term::NON_VALUE;
    }
    Term::atom(atoms::FALSE)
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
    let process = crate::raw::beam_common_ffi::process_mut(c_p);
    bump_all_reds(process);
    let reg = crate::beam_common::erts_proc_sched_x_reg_array(process);
    let export = crate::bif_table::trap_export(bif_number);
    crate::natives::bif::erts_bif_prep_trap(process, reg, export, &[key, pos, list]);
    Term::NON_VALUE
}

mod subtract_tree {

    //! Red-black tree used by `erlang:'--'/2`.

    use arinsal_term::{Term, cmp_exact, global_atoms};
    use std::cmp::Ordering;
    use std::ops::{Index, IndexMut};

    const NONE: usize = 0;

    /// One node in the preallocated contiguous multiset node area.
    ///
    /// Port of `erts/emulator/beam/erl_bif_lists.c:389-398` and the configured
    /// `erl_rbtree.h` node operations, OTP-29.1.1. Pointer addresses retain the C
    /// node links' values, order, and width while keeping all tree manipulation safe.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Node {
        parent: usize,
        left: usize,
        right: usize,
        is_red: i32,
        key: Term,
        count: usize,
    }

    impl Node {
        fn candidate(key: Term) -> Self {
            Self {
                parent: 0,
                left: 0,
                right: 0,
                is_red: 0,
                key,
                count: 1,
            }
        }
    }

    /// Address-indexed view of the contiguous node allocation. ERTS stores native pointers in each
    /// node; this safe index maps those same pointer words into the Rust-owned array.
    #[derive(Default)]
    struct NodeArena(Vec<Node>);

    impl NodeArena {
        fn with_capacity(capacity: usize) -> Self {
            Self(Vec::with_capacity(capacity))
        }

        fn push(&mut self, node: Node) -> usize {
            debug_assert!(self.0.len() < self.0.capacity());
            let address = self.0.as_ptr().wrapping_add(self.0.len()) as usize;
            self.0.push(node);
            address
        }

        fn pop(&mut self) {
            self.0.pop().expect("unlinked candidate node");
        }

        #[cfg(test)]
        fn len(&self) -> usize {
            self.0.len()
        }

        fn index_of(&self, address: usize) -> usize {
            debug_assert_ne!(address, NONE);
            let base = self.0.as_ptr() as usize;
            let offset = address.checked_sub(base).expect("node address in arena");
            debug_assert_eq!(offset % std::mem::size_of::<Node>(), 0);
            let index = offset / std::mem::size_of::<Node>();
            debug_assert!(index < self.0.len());
            index
        }
    }

    impl Index<usize> for NodeArena {
        type Output = Node;

        fn index(&self, address: usize) -> &Self::Output {
            &self.0[self.index_of(address)]
        }
    }

    impl IndexMut<usize> for NodeArena {
        fn index_mut(&mut self, address: usize) -> &mut Self::Output {
            let index = self.index_of(address);
            &mut self.0[index]
        }
    }

    /// A contiguous red-black multiset with one count per exact Erlang key.
    #[derive(Default)]
    pub(super) struct RbTree {
        nodes: NodeArena,
        root: usize,
    }

    impl RbTree {
        /// Reserve room for the maximum number of distinct input keys.
        ///
        /// Port of `subtract_enter_set_build` at `erl_bif_lists.c:797-804`, OTP-29.1.1.
        pub(super) fn with_capacity(capacity: usize) -> Self {
            Self {
                nodes: NodeArena::with_capacity(capacity),
                root: NONE,
            }
        }

        /// Add one occurrence, returning the existing or newly inserted node.
        ///
        /// Port of `erl_rbtree.h:1056-1139` (`insert_aux__` and
        /// `lookup_insert`), OTP-29.1.1.
        pub(super) fn insert(&mut self, key: Term) -> usize {
            let index = self.nodes.push(Node::candidate(key));
            // OTP writes key/count into the next arena slot before lookup_insert initializes
            // its links and searches the tree. A duplicate leaves alloc unchanged, so pop the
            // unlinked candidate after incrementing the existing node.
            if self.root == NONE {
                self.root = index;
                return index;
            }

            let mut cursor = self.root;
            loop {
                let direction = subtract_term_cmp(self.nodes[index].key, self.nodes[cursor].key);
                if direction == Ordering::Equal {
                    self.nodes[cursor].count += 1;
                    self.nodes.pop();
                    return cursor;
                }
                let child = if direction == Ordering::Less {
                    self.nodes[cursor].left
                } else {
                    self.nodes[cursor].right
                };
                if child == NONE {
                    self.nodes[index].parent = cursor;
                    self.nodes[index].is_red = 1;
                    if direction == Ordering::Less {
                        self.nodes[cursor].left = index;
                    } else {
                        self.nodes[cursor].right = index;
                    }
                    break;
                }
                cursor = child;
            }

            if self.is_red(cursor) {
                self.insert_fixup(index);
            }
            index
        }

        /// Find a key by OTP's exact term ordering.
        ///
        /// Port of `erl_rbtree.h:1249-1292` (`lookup`), OTP-29.1.1.
        pub(super) fn lookup(&self, key: Term) -> Option<usize> {
            let mut cursor = self.root;
            while cursor != NONE {
                let node = self.nodes[cursor];
                match subtract_term_cmp(key, node.key) {
                    Ordering::Equal => return Some(cursor),
                    Ordering::Less => cursor = node.left,
                    Ordering::Greater => cursor = node.right,
                }
            }
            None
        }

        /// Return the number of still available occurrences for a found key.
        #[cfg(test)]
        pub(super) fn count(&self, node: usize) -> usize {
            self.nodes[node].count
        }

        /// Consume one occurrence of a key, deleting its node when its count ends.
        ///
        /// Port of `erl_rbtree.h:705-935` (`delete`), OTP-29.1.1.
        pub(super) fn consume(&mut self, node: usize) {
            if self.nodes[node].count > 1 {
                self.nodes[node].count -= 1;
                return;
            }
            self.delete_node(node);
        }

        fn is_red(&self, node: usize) -> bool {
            node != NONE && self.nodes[node].is_red != 0
        }

        fn set_red(&mut self, node: usize) {
            if node != NONE {
                self.nodes[node].is_red = 1;
            }
        }

        fn set_black(&mut self, node: usize) {
            if node != NONE {
                self.nodes[node].is_red = 0;
            }
        }

        fn parent(&self, node: usize) -> usize {
            if node == NONE {
                NONE
            } else {
                self.nodes[node].parent
            }
        }

        fn left(&self, node: usize) -> usize {
            if node == NONE {
                NONE
            } else {
                self.nodes[node].left
            }
        }

        fn right(&self, node: usize) -> usize {
            if node == NONE {
                NONE
            } else {
                self.nodes[node].right
            }
        }

        /// Rotate a subtree left.
        ///
        /// Port of `erl_rbtree.h:565-600` (`left_rotate__`), OTP-29.1.1.
        fn left_rotate(&mut self, x: usize) {
            let y = self.nodes[x].right;
            let left = self.nodes[y].left;
            self.nodes[x].right = left;
            if left != NONE {
                self.nodes[left].parent = x;
            }
            let parent = self.nodes[x].parent;
            self.nodes[y].parent = parent;
            if parent == NONE {
                self.root = y;
            } else if self.nodes[parent].left == x {
                self.nodes[parent].left = y;
            } else {
                self.nodes[parent].right = y;
            }
            self.nodes[y].left = x;
            self.nodes[x].parent = y;
        }

        /// Rotate a subtree right.
        ///
        /// Port of `erl_rbtree.h:602-639` (`right_rotate__`), OTP-29.1.1.
        fn right_rotate(&mut self, x: usize) {
            let y = self.nodes[x].left;
            let right = self.nodes[y].right;
            self.nodes[x].left = right;
            if right != NONE {
                self.nodes[right].parent = x;
            }
            let parent = self.nodes[x].parent;
            self.nodes[y].parent = parent;
            if parent == NONE {
                self.root = y;
            } else if self.nodes[parent].right == x {
                self.nodes[parent].right = y;
            } else {
                self.nodes[parent].left = y;
            }
            self.nodes[y].right = x;
            self.nodes[x].parent = y;
        }

        /// Restore the red-black properties after insertion.
        ///
        /// Port of `erl_rbtree.h:939-1054` (`insert_fixup__`), OTP-29.1.1.
        fn insert_fixup(&mut self, mut x: usize) {
            while x != self.root && self.is_red(self.parent(x)) {
                let parent = self.parent(x);
                let grandparent = self.parent(parent);
                if parent == self.nodes[grandparent].left {
                    let uncle = self.nodes[grandparent].right;
                    if self.is_red(uncle) {
                        self.set_black(uncle);
                        self.set_black(parent);
                        self.set_red(grandparent);
                        x = grandparent;
                    } else {
                        if x == self.nodes[parent].right {
                            x = parent;
                            self.left_rotate(x);
                        }
                        let parent = self.parent(x);
                        let grandparent = self.parent(parent);
                        self.set_black(parent);
                        self.set_red(grandparent);
                        self.right_rotate(grandparent);
                        break;
                    }
                } else {
                    let uncle = self.nodes[grandparent].left;
                    if self.is_red(uncle) {
                        self.set_black(uncle);
                        self.set_black(parent);
                        self.set_red(grandparent);
                        x = grandparent;
                    } else {
                        if x == self.nodes[parent].left {
                            x = parent;
                            self.right_rotate(x);
                        }
                        let parent = self.parent(x);
                        let grandparent = self.parent(parent);
                        self.set_black(parent);
                        self.set_red(grandparent);
                        self.left_rotate(grandparent);
                        break;
                    }
                }
            }
            self.set_black(self.root);
        }

        /// Replace one node with another, retaining the removed node's position.
        ///
        /// Port of `erl_rbtree.h:642-688` (`replace__`), OTP-29.1.1.
        fn replace(&mut self, old: usize, new: usize) {
            let parent = self.nodes[old].parent;
            let left = self.nodes[old].left;
            let right = self.nodes[old].right;
            if parent == NONE {
                self.root = new;
            } else if self.nodes[parent].left == old {
                self.nodes[parent].left = new;
            } else {
                self.nodes[parent].right = new;
            }
            if left != NONE {
                self.nodes[left].parent = new;
            }
            if right != NONE {
                self.nodes[right].parent = new;
            }
            self.nodes[new].is_red = self.nodes[old].is_red;
            self.nodes[new].parent = parent;
            self.nodes[new].left = left;
            self.nodes[new].right = right;
        }

        /// Remove a node and restore the red-black properties.
        ///
        /// Port of `erl_rbtree.h:705-935` (`delete`), OTP-29.1.1.
        fn delete_node(&mut self, z: usize) {
            let mut y = z;
            if self.nodes[z].left != NONE && self.nodes[z].right != NONE {
                y = self.nodes[z].right;
                while self.nodes[y].left != NONE {
                    y = self.nodes[y].left;
                }
            }

            let left = self.nodes[y].left;
            let x = if left != NONE {
                left
            } else {
                self.nodes[y].right
            };
            let spliced_is_black = !self.is_red(y);
            let mut parent = self.nodes[y].parent;
            if x != NONE {
                self.nodes[x].parent = parent;
            }
            if parent == NONE {
                self.root = x;
            } else if self.nodes[parent].left == y {
                self.nodes[parent].left = x;
            } else {
                self.nodes[parent].right = x;
            }

            if y != z {
                self.replace(z, y);
                if x == NONE && parent == z {
                    parent = y;
                }
            }

            if spliced_is_black {
                let mut x = x;
                while !self.is_red(x) && x != self.root && parent != NONE {
                    if x == self.nodes[parent].left {
                        let mut sibling = self.nodes[parent].right;
                        if self.is_red(sibling) {
                            self.set_black(sibling);
                            self.set_red(parent);
                            self.left_rotate(parent);
                            if x != NONE {
                                parent = self.parent(x);
                            }
                            sibling = self.nodes[parent].right;
                        }
                        let left = self.left(sibling);
                        let right = self.right(sibling);
                        if !self.is_red(left) && !self.is_red(right) {
                            self.set_red(sibling);
                            x = parent;
                            parent = self.parent(x);
                        } else {
                            if !self.is_red(right) {
                                self.set_black(left);
                                self.set_red(sibling);
                                self.right_rotate(sibling);
                                if x != NONE {
                                    parent = self.parent(x);
                                }
                                sibling = self.nodes[parent].right;
                            }
                            if self.is_red(parent) {
                                self.set_black(parent);
                                self.set_red(sibling);
                            }
                            self.set_black(self.right(sibling));
                            self.left_rotate(parent);
                            x = self.root;
                            parent = NONE;
                        }
                    } else {
                        let mut sibling = self.nodes[parent].left;
                        if self.is_red(sibling) {
                            self.set_black(sibling);
                            self.set_red(parent);
                            self.right_rotate(parent);
                            if x != NONE {
                                parent = self.parent(x);
                            }
                            sibling = self.nodes[parent].left;
                        }
                        let left = self.left(sibling);
                        let right = self.right(sibling);
                        if !self.is_red(right) && !self.is_red(left) {
                            self.set_red(sibling);
                            x = parent;
                            parent = self.parent(x);
                        } else {
                            if !self.is_red(left) {
                                self.set_black(right);
                                self.set_red(sibling);
                                self.left_rotate(sibling);
                                if x != NONE {
                                    parent = self.parent(x);
                                }
                                sibling = self.nodes[parent].left;
                            }
                            if self.is_red(parent) {
                                self.set_black(parent);
                                self.set_red(sibling);
                            }
                            self.set_black(self.left(sibling));
                            self.right_rotate(parent);
                            x = self.root;
                            parent = NONE;
                        }
                    }
                }
                self.set_black(x);
            }
        }
    }

    /// Compare tagged terms using `erts_cmp`'s immediate fast paths before falling
    /// back to the full exact term order.
    ///
    /// Port of `erts/emulator/beam/utils.c:1723-1737` (`erts_cmp` immediate cases),
    /// reached through `erl_utils.h:122` (`CMP_TERM`), OTP-29.1.1.
    #[inline]
    fn subtract_term_cmp(a: Term, b: Term) -> Ordering {
        if a == b {
            return Ordering::Equal;
        }
        if let (Some(a), Some(b)) = (a.as_small(), b.as_small()) {
            return a.cmp(&b);
        }
        if let (Some(a), Some(b)) = (a.as_atom(), b.as_atom()) {
            let atoms = global_atoms();
            return atoms.text(a).cmp(&atoms.text(b));
        }
        cmp_exact(a, b)
    }

    #[cfg(test)]
    mod tests {
        use super::{NONE, Node, RbTree};
        use arinsal_term::{Term, cmp_exact};
        use similar_asserts::assert_eq;
        use std::cmp::Ordering;

        #[test]
        fn node_layout_matches_erts_subtract_tree() {
            assert_eq!(std::mem::size_of::<Node>(), 48);
            assert_eq!(std::mem::offset_of!(Node, parent), 0);
            assert_eq!(std::mem::offset_of!(Node, left), 8);
            assert_eq!(std::mem::offset_of!(Node, right), 16);
            assert_eq!(std::mem::offset_of!(Node, is_red), 24);
            assert_eq!(std::mem::offset_of!(Node, key), 32);
            assert_eq!(std::mem::offset_of!(Node, count), 40);
        }

        fn assert_valid(tree: &RbTree) {
            fn walk(tree: &RbTree, node: usize, parent: usize) -> (usize, usize) {
                if node == NONE {
                    return (1, 0);
                }
                let current = tree.nodes[node];
                assert_eq!(current.parent, parent);
                if current.is_red != 0 {
                    assert!(!tree.is_red(current.left));
                    assert!(!tree.is_red(current.right));
                }
                if current.left != NONE {
                    assert_eq!(
                        cmp_exact(tree.nodes[current.left].key, current.key),
                        Ordering::Less
                    );
                }
                if current.right != NONE {
                    assert_eq!(
                        cmp_exact(tree.nodes[current.right].key, current.key),
                        Ordering::Greater
                    );
                }
                let (left_black, left_nodes) = walk(tree, current.left, node);
                let (right_black, right_nodes) = walk(tree, current.right, node);
                assert_eq!(left_black, right_black);
                (
                    left_black + usize::from(current.is_red == 0),
                    left_nodes + right_nodes + 1,
                )
            }

            if tree.root != NONE {
                assert!(!tree.is_red(tree.root));
            }
            let (_, visited) = walk(tree, tree.root, NONE);
            assert!(visited <= tree.nodes.len());
        }

        #[test]
        fn insertion_and_deletion_preserve_tree_and_multiset_counts() {
            let repeated = Term::small(17).unwrap();
            let mut multiset = RbTree::with_capacity(3);
            let first = multiset.insert(repeated);
            assert_eq!(multiset.insert(repeated), first);
            assert_eq!(multiset.insert(repeated), first);
            assert_eq!(multiset.nodes.len(), 1);
            assert_eq!(multiset.count(first), 3);
            multiset.consume(first);
            assert_eq!(multiset.count(first), 2);
            multiset.consume(first);
            assert_eq!(multiset.count(first), 1);
            multiset.consume(first);
            assert_eq!(multiset.root, NONE);

            let mut tree = RbTree::with_capacity(256);
            let mut values = Vec::new();
            for step in 0..256 {
                let key = Term::small(((step * 73) % 257) as i64).unwrap();
                values.push(key);
                tree.insert(key);
                assert_valid(&tree);
            }
            for key in values {
                let node = tree.lookup(key).unwrap();
                assert!(tree.count(node) > 0);
                tree.consume(node);
                assert_valid(&tree);
            }
            assert_eq!(tree.root, NONE);
        }
    }
}

type SubtractTree = subtract_tree::RbTree;

arinsal_term::magic_payload!(TrapContext<AppendContext> => append_ctx_bin_dtor);
arinsal_term::magic_payload!(
    TrapContext<SubtractContext> => subtract_ctx_bin_dtor,
    finalize_subtract_context
);
