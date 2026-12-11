//! The iolist BIFs of erl_iolist.c.
//!
//! Port of erts/emulator/beam/erl_iolist.c (iolist_size_1, iolist_size_continue,
//! iolist_size_dispatch, list_to_bitstring_bif, list_to_bitstring_engine,
//! list_to_bitstring_dispatch, list_to_bitstring_continue, iolist_to_iovec_1,
//! iolist_to_iovec_engine, iolist_to_iovec_dispatch, iolist_to_iovec_continue), OTP-29.1.1.
//! Each BIF is `bif_table[].f` with `(c_p, reg, I)`; the passes are `generic_iolist_size` and
//! `generic_iolist_copy` of `erl_iolist_generic.rs`. A walk that runs out of reductions keeps its
//! state in a magic binary, disables collection and `BIF_TRAP1`s to the hidden
//! `erts_internal:*_continue/1` export (installed by `erts_init_trap_export`) with the magic
//! reference in X0.

use crate::bif_traps::TrapContext;
use crate::natives::bif::{bif_error_trapped, erts_bif_prep_trap};
use crate::natives::erl_iolist_generic::{
    CopyState, IolistAction, IolistState, NO_VEC, generic_iolist_copy, generic_iolist_size,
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

/// `IOL2V_COPY_THRESHOLD`: `ERL_ONHEAP_BITS_LIMIT * 8` bits.
const IOL2V_COPY_THRESHOLD: usize = 64 * 8 * 8;

/// `IOListSizeState`.
struct SizeState {
    iolist: IolistState,
    accumulator: Term,
    arg: Term,
}

type SizeHolder = TrapContext<SizeState>;

/// `ErtsL2BState`.
struct L2bState {
    copy: CopyState,
    result: Term,
    arg: Term,
    /// `ErtsL2BState.bif`: the BIF export whose error frame a resumed walk restores.
    bif: &'static arinsal_term::ExportEntry,
    iolist_to_buf_size: fn(&mut IolistState, &mut crate::CP<'_>) -> IolistAction,
    iolist_to_buf: fn(&mut CopyState, &mut crate::CP<'_>) -> IolistAction,
}

type L2bHolder = TrapContext<L2bState>;

/// `ErtsIOList2VecState`.
struct VecState {
    copy: CopyState,
    result: Term,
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
    state.iolist.set_reds_left(p);
    crate::native_hooks::from_raw(iolist_size_dispatch(p, reg, Term::NON_VALUE, &mut state))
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
    crate::native_hooks::from_raw(
        mref.with_magic_payload_mut::<SizeHolder, _>(|holder| {
            holder.iolist.set_reds_left(p);
            iolist_size_dispatch(p, reg, mref, &mut holder.0)
        })
        .expect("iolist_size continuation owns its magic binary"),
    )
}

/// `iolist_size_accumulate`: add the bit count to the integer accumulator in bytes.
// Port of erts/emulator/beam/erl_iolist.c (iolist_size_accumulate), OTP-29.1.1.
fn iolist_size_accumulate(p: &mut crate::CP<'_>, state: &mut SizeState) -> bool {
    debug_assert_eq!(state.iolist.size % 8, 0);
    let mut bytes = (std::mem::take(&mut state.iolist.size) / 8) as u64;
    let acc = state.accumulator;
    if acc.is_immed() {
        let small = acc.as_small().expect("iolist size is an integer");
        // A word of bits divided by eight plus MAX_SMALL fits in a word.
        bytes += small as u64;
    } else if !acc.is_non_value() {
        let guessed_size = acc.bignum_digit_count().expect("iolist size is an integer") + 2;
        if guessed_size > IOLIST_SIZE_MAX_BIGNUM_ARITY {
            return false;
        }
        let mut heap = ProcessHeapHandle(p.heap_mut());
        let Ok(total) = arinsal_arith::big::plus_small(acc, bytes, &mut heap) else {
            return false;
        };
        state.accumulator = total;
        return true;
    }
    let mut heap = ProcessHeapHandle(p.heap_mut());
    state.accumulator = TermBuilder::new(&mut heap).int_from_u64(bytes);
    true
}

/// `iolist_size_dispatch`: the size, `BIF_TRAP1` to `iolist_size_continue_export`, or
/// `ERTS_BIF_ERROR_TRAPPED1` naming `iolist_size/1` with the original argument.
// Port of erts/emulator/beam/erl_iolist.c (iolist_size_dispatch), OTP-29.1.1.
fn iolist_size_dispatch(
    p: &mut crate::CP<'_>,
    reg: *mut Term,
    mut mref: Term,
    state: &mut SizeState,
) -> u64 {
    let gc_disabled = !mref.is_non_value();
    let error = loop {
        match generic_iolist_size::<NO_VEC, 8>(&mut state.iolist, p) {
            IolistAction::Yield => {
                if !gc_disabled {
                    let parked = SizeState {
                        iolist: IolistState {
                            estack: std::mem::take(&mut state.iolist.estack),
                            ..state.iolist
                        },
                        ..*state
                    };
                    mref = create_holder(p, SizeHolder::new(parked), ERTS_IOLIST_SIZE_STATE_SIZE);
                }
                let x = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
                erts_bif_prep_trap(p, x, iolist_size_continue_export(), &[mref]);
                return arinsal_term::THE_NON_VALUE;
            }
            IolistAction::Ok => {
                if iolist_size_accumulate(p, state) {
                    if gc_disabled {
                        p.set_gc_enabled(true);
                    }
                    return state.accumulator.tagged_word();
                }
                break arinsal_term::exc::EXC_SYSTEM_LIMIT;
            }
            IolistAction::Overflow => {
                // Retry the same cell after adding the full word to the integer accumulator.
                if !iolist_size_accumulate(p, state) {
                    break arinsal_term::exc::EXC_SYSTEM_LIMIT;
                }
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
    bif_error_trapped(p, reg, bif, &[state.arg], error).tagged_word()
}

// ---- list_to_bitstring family ------------------------------------------------------------

/// `binary:list_to_bin/1`.
// Port of erts/emulator/beam/erl_iolist.c (binary_list_to_bin_1), OTP-29.1.1.
pub(crate) extern "C" fn binary_list_to_bin_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(list_to_bitstring_bif(
        c_p,
        reg,
        crate::bif_table::BIF_BINARY_LIST_TO_BIN_1,
        8,
        false,
    ))
}

/// `erlang:list_to_binary/1`.
// Port of erts/emulator/beam/erl_iolist.c (list_to_binary_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_binary_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(list_to_bitstring_bif(
        c_p,
        reg,
        crate::bif_table::BIF_ERLANG_LIST_TO_BINARY_1,
        8,
        false,
    ))
}

/// `erlang:iolist_to_binary/1`.
// Port of erts/emulator/beam/erl_iolist.c (iolist_to_binary_1), OTP-29.1.1.
pub(crate) extern "C" fn iolist_to_binary_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(list_to_bitstring_bif(
        c_p,
        reg,
        crate::bif_table::BIF_ERLANG_IOLIST_TO_BINARY_1,
        8,
        true,
    ))
}

/// `erlang:list_to_bitstring/1`.
// Port of erts/emulator/beam/erl_iolist.c (list_to_bitstring_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_bitstring_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(list_to_bitstring_bif(
        c_p,
        reg,
        crate::bif_table::BIF_ERLANG_LIST_TO_BITSTRING_1,
        1,
        false,
    ))
}

/// `list_to_bitstring_bif`, with the `is_bitstring` head of `iolist_to_binary_1`.
// Port of erts/emulator/beam/erl_iolist.c (list_to_bitstring_bif, iolist_to_binary_1),
// OTP-29.1.1.
fn list_to_bitstring_bif(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    bif_number: usize,
    unit: usize,
    iolist_to_binary: bool,
) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let [arg] = crate::bif_table::bif_args::<1>(reg);
    if iolist_to_binary && let Some((_, _, size)) = arinsal_term::raw::erts_get_bitstring(arg) {
        return if size % 8 == 0 {
            crate::native_hooks::raw(arg)
        } else {
            crate::natives::bif::bif_badarg(c_p).tagged_word()
        };
    }
    let mut reds_left = p.heap().abi.fcalls;
    if reds_left < IOL2B_MIN_EXEC_REDS as i32 {
        if reds_left <= IOL2B_RESCHED_REDS as i32 {
            // ERTS_BIF_YIELD1(bif, c_p, arg): ERTS_VBUMP_ALL_REDS, then BIF_TRAP1 to itself.
            crate::bif_traps::vbump_all_reds(p);
            let x = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
            erts_bif_prep_trap(p, x, crate::bif_table::trap_export(bif_number), &[arg]);
            return arinsal_term::THE_NON_VALUE;
        }
        // Allow a bit more reductions...
        reds_left = IOL2B_MIN_EXEC_REDS as i32;
    }
    if arg == Term::NIL {
        let mut heap = ProcessHeapHandle(p.heap_mut());
        return crate::native_hooks::raw(TermBuilder::new(&mut heap).bitstring(&[], 0));
    }
    let Ok(cons) = Cons::try_from(arg) else {
        return crate::natives::bif::bif_badarg(c_p).tagged_word();
    };
    // Check for the `[bitstring()]` case.
    let (head, tail) = cons.pair();
    if let Some((_, _, size)) = arinsal_term::raw::erts_get_bitstring(head)
        && tail == Term::NIL
        && size % unit == 0
    {
        return crate::native_hooks::raw(head);
    }
    let mut state = L2bState {
        copy: CopyState::new(arg),
        result: Term::NIL,
        arg,
        bif: crate::bif_table::trap_export(bif_number),
        iolist_to_buf_size: if unit == 8 {
            list_to_binary_size
        } else {
            list_to_bitstring_size
        },
        iolist_to_buf: if unit == 8 {
            list_to_binary_copy
        } else {
            list_to_bitstring_copy
        },
    };
    state.copy.iolist.reds_left = reds_left;
    list_to_bitstring_dispatch(p, reg, &mut state, None)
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
    crate::native_hooks::from_raw(
        mref.with_magic_payload_mut::<L2bHolder, _>(|holder| {
            holder.copy.iolist.set_reds_left(p);
            list_to_bitstring_dispatch(p, reg, &mut holder.0, Some(mref))
        })
        .unwrap_or_else(|| crate::natives::bif::bif_badarg(c_p).tagged_word()),
    )
}

// Port of erts/emulator/beam/erl_iolist.c:837 (list_to_binary_size), OTP-29.1.1.
fn list_to_binary_size(state: &mut IolistState, p: &mut crate::CP<'_>) -> IolistAction {
    generic_iolist_size::<NO_VEC, 8>(state, p)
}

// Port of erts/emulator/beam/erl_iolist.c:842 (list_to_binary_copy), OTP-29.1.1.
fn list_to_binary_copy(state: &mut CopyState, p: &mut crate::CP<'_>) -> IolistAction {
    generic_iolist_copy::<8>(state, p, NO_VEC)
}

// Port of erts/emulator/beam/erl_iolist.c:847 (list_to_bitstring_size), OTP-29.1.1.
fn list_to_bitstring_size(state: &mut IolistState, p: &mut crate::CP<'_>) -> IolistAction {
    generic_iolist_size::<NO_VEC, 1>(state, p)
}

// Port of erts/emulator/beam/erl_iolist.c:852 (list_to_bitstring_copy), OTP-29.1.1.
fn list_to_bitstring_copy(state: &mut CopyState, p: &mut crate::CP<'_>) -> IolistAction {
    generic_iolist_copy::<1>(state, p, NO_VEC)
}

/// `list_to_bitstring_engine`.
// Port of erts/emulator/beam/erl_iolist.c (list_to_bitstring_engine), OTP-29.1.1.
#[inline]
fn list_to_bitstring_engine(sp: &mut L2bState, p: &mut crate::CP<'_>) -> IolistAction {
    // have_size == 0 until iolist_to_buf_size finishes.
    if !sp.copy.iolist.have_size {
        let action = (sp.iolist_to_buf_size)(&mut sp.copy.iolist, p);
        if action != IolistAction::Ok {
            return action;
        }
        (sp.result, sp.copy.to_base) = TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
            .bitstring_with_address(sp.copy.iolist.size);
        if sp.copy.iolist.size == 0 {
            return IolistAction::Ok;
        }
        sp.copy.iolist.obj = sp.arg;
        if sp.copy.iolist.reds_left <= 0 {
            // Port of erts/emulator/beam/erl_iolist.c:746 (BUMP_ALL_REDS), OTP-29.1.1.
            crate::natives::bif::bump_all_reds(p);
            return IolistAction::Yield;
        }
    }
    (sp.iolist_to_buf)(&mut sp.copy, p)
}

/// `list_to_bitstring_dispatch`: the result, `BIF_TRAP1` to `list_to_bitstring_continue_export`,
/// or `ERTS_BIF_ERROR_TRAPPED1` naming the BIF that was called.
// Port of erts/emulator/beam/erl_iolist.c (list_to_bitstring_dispatch), OTP-29.1.1.
fn list_to_bitstring_dispatch(
    p: &mut crate::CP<'_>,
    reg: *mut Term,
    state: &mut L2bState,
    mref: Option<Term>,
) -> u64 {
    let gc_disabled = mref.is_some();
    match list_to_bitstring_engine(state, p) {
        IolistAction::Ok => {
            if gc_disabled {
                p.set_gc_enabled(true);
            }
            crate::native_hooks::raw(state.result)
        }
        IolistAction::Yield => {
            let mref = match mref {
                Some(mref) => mref,
                None => {
                    // Transfer the saved stack with the copy state into the magic binary.
                    let parked = L2bState {
                        copy: std::mem::replace(&mut state.copy, CopyState::new(state.arg)),
                        ..*state
                    };
                    create_holder(p, L2bHolder::new(parked), ERTS_L2B_STATE_SIZE)
                }
            };
            let x = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
            erts_bif_prep_trap(p, x, list_to_bitstring_continue_export(), &[mref]);
            arinsal_term::THE_NON_VALUE
        }
        action => {
            let error = if action == IolistAction::Overflow {
                arinsal_term::exc::EXC_SYSTEM_LIMIT
            } else {
                arinsal_term::exc::EXC_BADARG
            };
            if gc_disabled && gc_enable(p) {
                crate::bif_traps::vbump_all_reds(p);
            }
            bif_error_trapped(p, reg, state.bif, &[state.arg], error).tagged_word()
        }
    }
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
    let badarg = || crate::natives::bif::bif_badarg(c_p).tagged_word();
    if arg == Term::NIL {
        return crate::native_hooks::from_raw(crate::native_hooks::raw(Term::NIL));
    }
    let Ok(cons) = Cons::try_from(arg) else {
        let Some((_, _, size)) = arinsal_term::raw::erts_get_bitstring(arg) else {
            return crate::native_hooks::from_raw(badarg());
        };
        if size % 8 != 0 {
            return crate::native_hooks::from_raw(badarg());
        } else if size > 0 {
            let cell = TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).list_from_iter([arg]);
            return crate::native_hooks::from_raw(crate::native_hooks::raw(cell));
        }
        return crate::native_hooks::from_raw(crate::native_hooks::raw(Term::NIL));
    };
    // Check for the `[bitstring()]` case.
    let (head, tail) = cons.pair();
    if tail == Term::NIL
        && let Some((_, _, size)) = arinsal_term::raw::erts_get_bitstring(head)
    {
        if size % 8 != 0 {
            return crate::native_hooks::from_raw(badarg());
        } else if size > 0 {
            return crate::native_hooks::from_raw(crate::native_hooks::raw(arg));
        }
        return crate::native_hooks::from_raw(crate::native_hooks::raw(Term::NIL));
    }
    let mut state = VecState {
        copy: CopyState::new(arg),
        result: Term::NIL,
        arg,
    };
    state.copy.iolist.set_reds_left(p);
    crate::native_hooks::from_raw(iolist_to_iovec_dispatch(p, reg, &mut state, None))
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
    crate::native_hooks::from_raw(
        mref.with_magic_payload_mut::<VecHolder, _>(|holder| {
            holder.copy.iolist.set_reds_left(p);
            iolist_to_iovec_dispatch(p, reg, &mut holder.0, Some(mref))
        })
        .unwrap_or_else(|| crate::natives::bif::bif_badarg(c_p).tagged_word()),
    )
}

/// `iolist_to_iovec_engine`.
// Port of erts/emulator/beam/erl_iolist.c (iolist_to_iovec_engine), OTP-29.1.1.
fn iolist_to_iovec_engine(state: &mut VecState, p: &mut crate::CP<'_>) -> IolistAction {
    // have_size == 0 until iolist_to_iovec_size finishes.
    if !state.copy.iolist.have_size {
        let action = generic_iolist_size::<IOL2V_COPY_THRESHOLD, 8>(&mut state.copy.iolist, p);
        if action != IolistAction::Ok {
            return action;
        }
        state.result = Term::NIL;
        state.copy.start_vec_result();
        // We cannot fail from here on. Allocate a common off-heap binary for all copied
        // components if need be.
        if state.copy.iolist.size > 0 {
            let (bin_ref, to_base) = TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
                .iolist_iovec_bin_ref(state.copy.iolist.size / 8);
            state.copy.set_vec_output(bin_ref, to_base);
        }
        state.copy.iolist.obj = state.arg;
        if state.copy.iolist.reds_left <= 0 {
            // Port of erts/emulator/beam/erl_iolist.c:1174 (BUMP_ALL_REDS), OTP-29.1.1.
            crate::natives::bif::bump_all_reds(p);
            return IolistAction::Yield;
        }
    }
    let action = generic_iolist_copy::<8>(&mut state.copy, p, IOL2V_COPY_THRESHOLD);
    if action == IolistAction::Ok {
        state.result = state.copy.take_vec_result();
    }
    action
}

/// `iolist_to_iovec_dispatch`: run the engine, then return the result, `BIF_TRAP1` to
/// `iolist_to_iovec_continue_export` with the state in a magic binary, or
/// `ERTS_BIF_ERROR_TRAPPED1`.
// Port of erts/emulator/beam/erl_iolist.c (iolist_to_iovec_dispatch), OTP-29.1.1.
fn iolist_to_iovec_dispatch(
    p: &mut crate::CP<'_>,
    reg: *mut Term,
    state: &mut VecState,
    mref: Option<Term>,
) -> u64 {
    let gc_disabled = mref.is_some();
    match iolist_to_iovec_engine(state, p) {
        IolistAction::Ok => {
            if gc_disabled {
                p.set_gc_enabled(true);
            }
            crate::native_hooks::raw(state.result)
        }
        IolistAction::Yield => {
            let mref = match mref {
                Some(mref) => mref,
                None => {
                    let parked = VecState {
                        copy: std::mem::replace(&mut state.copy, CopyState::new(state.arg)),
                        ..*state
                    };
                    create_holder(p, VecHolder::new(parked), ERTS_IOLIST_TO_IOVEC_STATE_SIZE)
                }
            };
            let x = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
            erts_bif_prep_trap(p, x, iolist_to_iovec_continue_export(), &[mref]);
            arinsal_term::THE_NON_VALUE
        }
        action => {
            let error = if action == IolistAction::Overflow {
                arinsal_term::exc::EXC_SYSTEM_LIMIT
            } else {
                arinsal_term::exc::EXC_BADARG
            };
            if gc_disabled && gc_enable(p) {
                crate::bif_traps::vbump_all_reds(p);
            }
            bif_error_trapped(
                p,
                reg,
                iolist_to_iovec_continue_export(),
                &[state.arg],
                error,
            )
            .tagged_word()
        }
    }
}

arinsal_term::magic_payload!(
    SizeHolder => iolist_size_destructor,
    L2bHolder => list_to_bitstring_destructor,
    VecHolder => iolist_to_iovec_destructor,
);
