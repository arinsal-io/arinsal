//! The iolist BIFs of erl_iolist.c.
//!
//! Port of erts/emulator/beam/erl_iolist.c (iolist_size_1, iolist_size_continue,
//! iolist_size_dispatch, list_to_bitstring_bif, list_to_bitstring_engine,
//! list_to_bitstring_dispatch, list_to_bitstring_continue, iolist_to_iovec_1,
//! iolist_to_iovec_continue), OTP-29.1.1.
//! Each BIF is `bif_table[].f` with `(c_p, reg, I)`; the walks are `generic_iolist_size` and
//! `gather` of `erl_iolist_generic.rs`. A walk that runs out of reductions keeps its
//! state in a magic binary, disables collection and `BIF_TRAP1`s to the hidden
//! `erts_internal:*_continue/1` export (installed by `erts_init_trap_export`) with the magic
//! reference in X0.

use crate::bif_traps::TrapContext;
use crate::natives::bif::{bif_error_trapped, erts_bif_prep_trap};
use crate::natives::erl_iolist_generic::{
    GatherState, Gathered, IolistAction, IolistState, gather, generic_iolist_size, resume,
};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::raw::Cons;
use arinsal_term::{ErtsCodePtr, MagicBin, Term, TermBuilder};

static IOLIST_SIZE_CONTINUE_EXPORT: crate::export::ExportStatic =
    crate::export::ExportStatic::new();
static LIST_TO_BITSTRING_CONTINUE_EXPORT: crate::export::ExportStatic =
    crate::export::ExportStatic::new();
static IOLIST_TO_IOVEC_CONTINUE_EXPORT: crate::export::ExportStatic =
    crate::export::ExportStatic::new();

/// Initialize the private continuation exports owned by `erl_iolist.c`.
// Port of erts/emulator/beam/erl_iolist.c (`erts_init_iolist`), OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    crate::natives::bif::erts_init_trap_export(
        &IOLIST_SIZE_CONTINUE_EXPORT,
        "erts_internal",
        "iolist_size_continue",
        1,
        crate::bif_table::bif!(iolist_size_continue_1),
    );
    crate::natives::bif::erts_init_trap_export(
        &LIST_TO_BITSTRING_CONTINUE_EXPORT,
        "erts_internal",
        "list_to_bitstring_continue",
        1,
        crate::bif_table::bif!(list_to_bitstring_continue_1),
    );
    crate::natives::bif::erts_init_trap_export(
        &IOLIST_TO_IOVEC_CONTINUE_EXPORT,
        "erts_internal",
        "iolist_to_iovec_continue",
        1,
        crate::bif_table::bif!(iolist_to_iovec_continue_1),
    );
}

fn iolist_size_continue_export() -> &'static arinsal_term::ExportEntry {
    IOLIST_SIZE_CONTINUE_EXPORT.get()
}

fn list_to_bitstring_continue_export() -> &'static arinsal_term::ExportEntry {
    LIST_TO_BITSTRING_CONTINUE_EXPORT.get()
}

fn iolist_to_iovec_continue_export() -> &'static arinsal_term::ExportEntry {
    IOLIST_TO_IOVEC_CONTINUE_EXPORT.get()
}

/// `CONTEXT_REDS`.
const CONTEXT_REDS: usize = 4000;
/// `IOL2B_MIN_EXEC_REDS` and `IOL2B_RESCHED_REDS`.
const IOL2B_MIN_EXEC_REDS: usize = CONTEXT_REDS / 4;
const IOL2B_RESCHED_REDS: usize = CONTEXT_REDS / 40;
/// `IOLIST_SIZE_MAX_BIGNUM_ARITY`.
const IOLIST_SIZE_MAX_BIGNUM_ARITY: usize = 64;

/// `sizeof(IOListSizeState)`, `sizeof(ErtsL2BState)` and `sizeof(ErtsIOList2VecState)` on a
/// 64-bit build: the magic binaries' `orig_size`.
// Port of erts/emulator/beam/erl_iolist.c (IOListSizeState, ErtsL2BState, ErtsIOList2VecState),
// OTP-29.1.1.
const ERTS_IOLIST_SIZE_STATE_SIZE: usize = 88;
const ERTS_L2B_STATE_SIZE: usize = 176;
const ERTS_IOLIST_TO_IOVEC_STATE_SIZE: usize = 152;

/// `IOListSizeState`.
struct SizeState {
    iolist: IolistState,
    accumulator: Term,
    arg: Term,
}

type SizeHolder = TrapContext<SizeState>;

/// `ErtsL2BState`.
struct L2bState {
    /// Absent only while the conversion runs.
    gather: Option<GatherState>,
    arg: Term,
    /// `ErtsL2BState.bif`: the BIF export whose error frame a resumed walk restores.
    bif: &'static arinsal_term::ExportEntry,
    /// `iolist_to_buf_size` and `iolist_to_buf`: the conversion for the BIF's unit.
    resume: Resume,
}

type Resume = fn(&mut crate::CP<'_>, i32, GatherState) -> Gathered;
type L2bHolder = TrapContext<L2bState>;

/// `ErtsIOList2VecState`.
struct VecState {
    /// Absent only while the conversion runs.
    gather: Option<GatherState>,
    arg: Term,
}

type VecHolder = TrapContext<VecState>;

/// `erts_set_gc_state(c_p, 1)`: whether delayed GC tasks were moved back to the system queue.
pub(crate) fn gc_enable(p: &mut crate::CP<'_>) -> bool {
    p.erts_set_gc_state_enable()
}

/// The magic reference of a new trap state: `erts_create_magic_binary` + `erts_mk_magic_ref`,
/// then `erts_set_gc_state(c_p, 0)`.
pub(crate) fn create_holder<T: arinsal_term::MagicPayload>(
    p: &mut crate::CP<'_>,
    holder: T,
    c_size: usize,
) -> Term {
    let state: MagicBin =
        MagicBin::with_erts_payload_size_and_refn(holder, c_size, crate::unique::next_ref_words());
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let mref = TermBuilder::new(&mut heap).magic_ref(state);
    p.set_gc_enabled(false);
    mref
}

/// `erlang:iolist_size/1`.
// Port of erts/emulator/beam/erl_iolist.c (iolist_size_1), OTP-29.1.1.
pub(crate) extern "C" fn iolist_size_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [arg] = crate::bif_table::bif_args::<1>(reg);
    let mut state = SizeState {
        iolist: IolistState::new(arg),
        accumulator: Term::NON_VALUE,
        arg,
    };
    state.iolist.reds_left = p.heap().abi.fcalls;
    iolist_size_dispatch(p, reg, Term::NON_VALUE, &mut state)
}

/// `erts_internal:iolist_size_continue/1`.
// Port of erts/emulator/beam/erl_iolist.c (iolist_size_continue), OTP-29.1.1.
pub(crate) extern "C" fn iolist_size_continue_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [mref] = crate::bif_table::bif_args::<1>(reg);
    mref.with_magic_payload_mut::<SizeHolder, _>(|holder| {
        holder.iolist.reds_left = p.heap().abi.fcalls;
        iolist_size_dispatch(p, reg, mref, &mut holder.0)
    })
    .expect("iolist_size continuation owns its magic binary")
}

/// `iolist_size_accumulate`: `accumulator` plus `bits` in bytes, `None` past the bignum limit.
// Port of erts/emulator/beam/erl_iolist.c (iolist_size_accumulate), OTP-29.1.1.
#[inline]
fn iolist_size_accumulate(p: &mut crate::CP<'_>, accumulator: Term, bits: usize) -> Option<Term> {
    debug_assert_eq!(bits % 8, 0);
    let mut bytes = (bits / 8) as u64;
    let mut heap = ProcessHeapHandle(p.heap_mut());
    if accumulator.is_immed() {
        let small = accumulator.as_small().expect("iolist size is an integer");
        // A word of bits divided by eight plus MAX_SMALL fits in a word.
        bytes += small as u64;
    } else if !accumulator.is_non_value() {
        let digits = accumulator.bignum_digit_count();
        let guessed_size = digits.expect("iolist size is an integer") + 2;
        if guessed_size > IOLIST_SIZE_MAX_BIGNUM_ARITY {
            return None;
        }
        return arinsal_arith::big::plus_small(accumulator, bytes, &mut heap).ok();
    }
    Some(TermBuilder::new(&mut heap).int_from_u64(bytes))
}

/// `iolist_size_dispatch`: the size, `BIF_TRAP1` to `iolist_size_continue_export`, or
/// `ERTS_BIF_ERROR_TRAPPED1` naming `iolist_size/1` with the original argument.
// Port of erts/emulator/beam/erl_iolist.c (iolist_size_dispatch), OTP-29.1.1.
#[inline(always)]
fn iolist_size_dispatch(
    p: &mut crate::CP<'_>,
    reg: *mut Term,
    mut mref: Term,
    state: &mut SizeState,
) -> Term {
    let gc_disabled = !mref.is_non_value();
    let accumulate = |p: &mut crate::CP<'_>, state: &mut SizeState| {
        iolist_size_accumulate(p, state.accumulator, std::mem::take(&mut state.iolist.size))
    };
    let error = loop {
        match generic_iolist_size(&mut state.iolist, p) {
            IolistAction::Yield => {
                if !gc_disabled {
                    let parked = SizeState {
                        iolist: std::mem::replace(&mut state.iolist, IolistState::new(state.arg)),
                        ..*state
                    };
                    mref = create_holder(p, SizeHolder::new(parked), ERTS_IOLIST_SIZE_STATE_SIZE);
                }
                let x = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
                erts_bif_prep_trap(p, x, iolist_size_continue_export(), &[mref]);
                return Term::NON_VALUE;
            }
            IolistAction::Ok => {
                if let Some(size) = accumulate(p, state) {
                    if gc_disabled {
                        p.set_gc_enabled(true);
                    }
                    return size;
                }
                break arinsal_term::exc::EXC_SYSTEM_LIMIT;
            }
            IolistAction::Overflow => {
                // Retry the same cell after adding the full word to the integer accumulator.
                let Some(size) = accumulate(p, state) else {
                    break arinsal_term::exc::EXC_SYSTEM_LIMIT;
                };
                state.accumulator = size;
            }
            IolistAction::Type => break arinsal_term::exc::EXC_BADARG,
        }
    };
    if gc_disabled && gc_enable(p) {
        crate::bif_traps::vbump_all_reds(p);
    }
    let bif = crate::bif_table::trap_export(
        const { crate::bif_table::bif_index("erlang", "iolist_size", 1) },
    );
    bif_error_trapped(p, reg, bif, &[state.arg], error)
}

// ---- list_to_bitstring family ------------------------------------------------------------

/// `binary:list_to_bin/1`.
// Port of erts/emulator/beam/erl_iolist.c (binary_list_to_bin_1), OTP-29.1.1.
pub(crate) extern "C" fn binary_list_to_bin_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [arg] = crate::bif_table::bif_args::<1>(reg);
    list_to_bitstring_bif::<8>(
        c_p,
        reg,
        arg,
        crate::bif_table::trap_export(crate::bif_table::BIF_BINARY_LIST_TO_BIN_1),
    )
}

/// `erlang:list_to_binary/1`.
// Port of erts/emulator/beam/erl_iolist.c (list_to_binary_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_binary_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [arg] = crate::bif_table::bif_args::<1>(reg);
    list_to_bitstring_bif::<8>(
        c_p,
        reg,
        arg,
        crate::bif_table::trap_export(crate::bif_table::BIF_ERLANG_LIST_TO_BINARY_1),
    )
}

/// `erlang:iolist_to_binary/1`.
// Port of erts/emulator/beam/erl_iolist.c (iolist_to_binary_1), OTP-29.1.1.
pub(crate) extern "C" fn iolist_to_binary_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [arg] = crate::bif_table::bif_args::<1>(reg);
    if let Some((_, _, size)) = arinsal_term::raw::erts_get_bitstring(arg) {
        if size % 8 == 0 {
            return arg;
        }
        return crate::natives::bif::bif_badarg(c_p);
    }
    list_to_bitstring_bif::<8>(
        c_p,
        reg,
        arg,
        crate::bif_table::trap_export(crate::bif_table::BIF_ERLANG_IOLIST_TO_BINARY_1),
    )
}

/// `erlang:list_to_bitstring/1`.
// Port of erts/emulator/beam/erl_iolist.c (list_to_bitstring_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_bitstring_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [arg] = crate::bif_table::bif_args::<1>(reg);
    list_to_bitstring_bif::<1>(
        c_p,
        reg,
        arg,
        crate::bif_table::trap_export(crate::bif_table::BIF_ERLANG_LIST_TO_BITSTRING_1),
    )
}

// Port of erts/emulator/beam/erl_iolist.c (list_to_bitstring_bif), OTP-29.1.1.
#[inline]
fn list_to_bitstring_bif<const UNIT: usize>(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    arg: Term,
    bif: &'static arinsal_term::ExportEntry,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let mut reds_left = p.heap().abi.fcalls;
    if reds_left < IOL2B_MIN_EXEC_REDS as i32 {
        if reds_left <= IOL2B_RESCHED_REDS as i32 {
            // ERTS_BIF_YIELD1(bif, c_p, arg): ERTS_VBUMP_ALL_REDS, then BIF_TRAP1 to itself.
            crate::bif_traps::vbump_all_reds(p);
            let x = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
            erts_bif_prep_trap(p, x, bif, &[arg]);
            return Term::NON_VALUE;
        }
        // Allow a bit more reductions...
        reds_left = IOL2B_MIN_EXEC_REDS as i32;
    }
    if arg == Term::NIL {
        let mut heap = ProcessHeapHandle(p.heap_mut());
        return TermBuilder::new(&mut heap).bitstring(&[], 0);
    }
    let Ok(cons) = Cons::try_from(arg) else {
        return crate::natives::bif::bif_badarg(c_p);
    };
    // Check for the `[bitstring()]` case.
    let (head, tail) = cons.pair();
    if let Some((_, _, size)) = arinsal_term::raw::erts_get_bitstring(head)
        && tail == Term::NIL
        && size.is_multiple_of(UNIT)
    {
        return head;
    }
    match gather::<UNIT, false>(p, reds_left, arg) {
        Gathered::Done(result) => result,
        Gathered::Yield(state) => {
            let parked = L2bState {
                gather: Some(state),
                arg,
                bif,
                resume: resume::<UNIT, false>,
            };
            let mref = create_holder(p, L2bHolder::new(parked), ERTS_L2B_STATE_SIZE);
            trap_to(p, list_to_bitstring_continue_export(), mref)
        }
        stopped => bif_error_trapped(p, reg, bif, &[arg], error_reason(&stopped)),
    }
}

/// `BIF_TRAP1(export, c_p, mref)`.
fn trap_to(p: &mut crate::CP<'_>, export: &'static arinsal_term::ExportEntry, mref: Term) -> Term {
    let x = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
    erts_bif_prep_trap(p, x, export, &[mref]);
    Term::NON_VALUE
}

/// `ERTS_IOLIST_OVERFLOW` and `ERTS_IOLIST_TYPE` as `freason`.
fn error_reason(stopped: &Gathered) -> u64 {
    match stopped {
        Gathered::SystemLimit => arinsal_term::exc::EXC_SYSTEM_LIMIT,
        _ => arinsal_term::exc::EXC_BADARG,
    }
}

/// The end of a resumed conversion: the result, another trap, or the error of `bif` with the
/// original argument. The process collects again unless the conversion is still parked.
// Port of erts/emulator/beam/erl_iolist.c (list_to_bitstring_dispatch,
// iolist_to_iovec_dispatch), OTP-29.1.1.
fn finish_resumed(
    p: &mut crate::CP<'_>,
    reg: *mut Term,
    outcome: Gathered,
    (parked, continue_export, mref): (
        &mut Option<GatherState>,
        &'static arinsal_term::ExportEntry,
        Term,
    ),
    (bif, arg): (&'static arinsal_term::ExportEntry, Term),
) -> Term {
    match outcome {
        Gathered::Done(result) => {
            p.set_gc_enabled(true);
            result
        }
        Gathered::Yield(state) => {
            *parked = Some(state);
            trap_to(p, continue_export, mref)
        }
        stopped => {
            if gc_enable(p) {
                crate::bif_traps::vbump_all_reds(p);
            }
            bif_error_trapped(p, reg, bif, &[arg], error_reason(&stopped))
        }
    }
}

/// `erts_internal:list_to_bitstring_continue/1`.
// Port of erts/emulator/beam/erl_iolist.c (list_to_bitstring_continue), OTP-29.1.1.
pub(crate) extern "C" fn list_to_bitstring_continue_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [mref] = crate::bif_table::bif_args::<1>(reg);
    mref.with_magic_payload_mut::<L2bHolder, _>(|holder| {
        let L2bState { arg, bif, .. } = holder.0;
        let state = holder.gather.take().expect("a parked conversion");
        let reds_left = p.heap().abi.fcalls;
        let outcome = (holder.resume)(p, reds_left, state);
        let parked = (
            &mut holder.gather,
            list_to_bitstring_continue_export(),
            mref,
        );
        finish_resumed(p, reg, outcome, parked, (bif, arg))
    })
    .unwrap_or_else(|| crate::natives::bif::bif_badarg(c_p))
}

// ---- iolist_to_iovec ---------------------------------------------------------------------

/// `erlang:iolist_to_iovec/1`.
// Port of erts/emulator/beam/erl_iolist.c (iolist_to_iovec_1), OTP-29.1.1.
pub(crate) extern "C" fn iolist_to_iovec_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [arg] = crate::bif_table::bif_args::<1>(reg);
    let badarg = || crate::natives::bif::bif_badarg(c_p);
    if arg == Term::NIL {
        return Term::NIL;
    }
    let Ok(cons) = Cons::try_from(arg) else {
        let Some((_, _, size)) = arinsal_term::raw::erts_get_bitstring(arg) else {
            return badarg();
        };
        if size % 8 != 0 {
            return badarg();
        } else if size > 0 {
            let cell = TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).list_from_iter([arg]);
            return cell;
        }
        return Term::NIL;
    };
    // Check for the `[bitstring()]` case.
    let (head, tail) = cons.pair();
    if tail == Term::NIL
        && let Some((_, _, size)) = arinsal_term::raw::erts_get_bitstring(head)
    {
        if size % 8 != 0 {
            return badarg();
        } else if size > 0 {
            return arg;
        }
        return Term::NIL;
    }
    let reds_left = p.heap().abi.fcalls;
    match gather::<8, true>(p, reds_left, arg) {
        Gathered::Done(result) => result,
        Gathered::Yield(state) => {
            let parked = VecState {
                gather: Some(state),
                arg,
            };
            let mref = create_holder(p, VecHolder::new(parked), ERTS_IOLIST_TO_IOVEC_STATE_SIZE);
            trap_to(p, iolist_to_iovec_continue_export(), mref)
        }
        stopped => {
            let bif = iolist_to_iovec_continue_export();
            bif_error_trapped(p, reg, bif, &[arg], error_reason(&stopped))
        }
    }
}

/// `erts_internal:iolist_to_iovec_continue/1`.
// Port of erts/emulator/beam/erl_iolist.c (iolist_to_iovec_continue), OTP-29.1.1.
pub(crate) extern "C" fn iolist_to_iovec_continue_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [mref] = crate::bif_table::bif_args::<1>(reg);
    mref.with_magic_payload_mut::<VecHolder, _>(|holder| {
        let arg = holder.arg;
        let state = holder.gather.take().expect("a parked conversion");
        let reds_left = p.heap().abi.fcalls;
        let outcome = resume::<8, true>(p, reds_left, state);
        let export = iolist_to_iovec_continue_export();
        finish_resumed(
            p,
            reg,
            outcome,
            (&mut holder.gather, export, mref),
            (export, arg),
        )
    })
    .unwrap_or_else(|| crate::natives::bif::bif_badarg(c_p))
}

arinsal_term::magic_payload!(
    SizeHolder => iolist_size_destructor,
    L2bHolder => list_to_bitstring_destructor,
    VecHolder => iolist_to_iovec_destructor,
);
