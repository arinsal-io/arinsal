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
use arinsal_term::raw::{BinRef, Cons};
use arinsal_term::{MagicBin, Term, TermBuilder};

static IOLIST_SIZE_CONTINUE_EXPORT: std::sync::OnceLock<arinsal_term::ExportEntry> =
    std::sync::OnceLock::new();
static LIST_TO_BITSTRING_CONTINUE_EXPORT: std::sync::OnceLock<arinsal_term::ExportEntry> =
    std::sync::OnceLock::new();
static IOLIST_TO_IOVEC_CONTINUE_EXPORT: std::sync::OnceLock<arinsal_term::ExportEntry> =
    std::sync::OnceLock::new();

/// Initialize the private continuation exports owned by `erl_iolist.c`.
// Port of erts/emulator/beam/erl_iolist.c (`erts_init_iolist`), OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    crate::bif_traps::init_hidden_export(
        &IOLIST_SIZE_CONTINUE_EXPORT,
        "erts_internal",
        "iolist_size_continue",
        1,
        crate::bif_table::bif!(iolist_size_continue_1),
    );
    crate::bif_traps::init_hidden_export(
        &LIST_TO_BITSTRING_CONTINUE_EXPORT,
        "erts_internal",
        "list_to_bitstring_continue",
        1,
        crate::bif_table::bif!(list_to_bitstring_continue_1),
    );
    crate::bif_traps::init_hidden_export(
        &IOLIST_TO_IOVEC_CONTINUE_EXPORT,
        "erts_internal",
        "iolist_to_iovec_continue",
        1,
        crate::bif_table::bif!(iolist_to_iovec_continue_1),
    );
}

fn iolist_size_continue_export() -> &'static arinsal_term::ExportEntry {
    IOLIST_SIZE_CONTINUE_EXPORT
        .get()
        .expect("iolist_size_continue initialized")
}

fn list_to_bitstring_continue_export() -> &'static arinsal_term::ExportEntry {
    LIST_TO_BITSTRING_CONTINUE_EXPORT
        .get()
        .expect("list_to_bitstring_continue initialized")
}

fn iolist_to_iovec_continue_export() -> &'static arinsal_term::ExportEntry {
    IOLIST_TO_IOVEC_CONTINUE_EXPORT
        .get()
        .expect("iolist_to_iovec_continue initialized")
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
    iolist_to_buf_size: fn(&mut IolistState, &mut crate::Process) -> IolistAction,
    iolist_to_buf: fn(&mut CopyState, &mut crate::Process) -> IolistAction,
}

type L2bHolder = TrapContext<L2bState>;

/// `ErtsIOList2VecState`.
struct VecState {
    copy: CopyState,
    result: Term,
    arg: Term,
}

type VecHolder = TrapContext<VecState>;

/// `BUMP_REDS(c_p, reds)`.
pub(crate) fn charge(process: &mut crate::Process, reds: usize) {
    process.heap.abi.fcalls = process
        .heap
        .abi
        .fcalls
        .saturating_sub(i32::try_from(reds).unwrap_or(i32::MAX))
        .max(0);
}

/// `erts_set_gc_state(c_p, 1)`: whether delayed GC tasks were moved back to the system queue.
pub(crate) fn gc_enable(process: &mut crate::Process) -> bool {
    process.erts_set_gc_state_enable()
}

/// The magic reference of a new trap state: `erts_create_magic_binary` + `erts_mk_magic_ref`,
/// then `erts_set_gc_state(c_p, 0)`.
pub(crate) fn create_holder<T: arinsal_term::MagicPayload>(
    process: &mut crate::Process,
    holder: T,
    c_size: usize,
) -> Term {
    let state: MagicBin = MagicBin::with_erts_payload_size_and_refn(
        holder,
        c_size,
        arinsal_sched::unique::next_ref_words(),
    );
    let mut heap = ProcessHeapHandle(&mut process.heap);
    let mref = TermBuilder::new(&mut heap).magic_ref(state);
    process.set_gc_enabled(false);
    mref
}

/// `erlang:iolist_size/1`.
// Port of erts/emulator/beam/erl_iolist.c (iolist_size_1), OTP-29.1.1.
pub(crate) extern "C" fn iolist_size_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [arg] = crate::bif_table::bif_args::<1>(reg);
    let mut state = SizeState {
        iolist: IolistState::new(arg),
        accumulator: Term::NON_VALUE,
        arg,
    };
    state.iolist.set_reds_left(process);
    iolist_size_dispatch(process, reg, Term::NON_VALUE, &mut state)
}

/// `erts_internal:iolist_size_continue/1`.
// Port of erts/emulator/beam/erl_iolist.c (iolist_size_continue), OTP-29.1.1.
pub(crate) extern "C" fn iolist_size_continue_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [mref] = crate::bif_table::bif_args::<1>(reg);
    mref.with_magic_payload_mut::<SizeHolder, _>(|holder| {
        holder.iolist.set_reds_left(process);
        iolist_size_dispatch(process, reg, mref, &mut holder.0)
    })
    .expect("iolist_size continuation owns its magic binary")
}

/// `iolist_size_accumulate`: add the bit count to the integer accumulator in bytes.
// Port of erts/emulator/beam/erl_iolist.c (iolist_size_accumulate), OTP-29.1.1.
fn iolist_size_accumulate(process: &mut crate::Process, state: &mut SizeState) -> bool {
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
        let mut heap = ProcessHeapHandle(&mut process.heap);
        let Ok(total) = arinsal_arith::big::plus_small(acc, bytes, &mut heap) else {
            return false;
        };
        state.accumulator = total;
        return true;
    }
    let mut heap = ProcessHeapHandle(&mut process.heap);
    state.accumulator = TermBuilder::new(&mut heap).int_from_u64(bytes);
    true
}

/// `iolist_size_dispatch`: the size, `BIF_TRAP1` to `iolist_size_continue_export`, or
/// `ERTS_BIF_ERROR_TRAPPED1` naming `iolist_size/1` with the original argument.
// Port of erts/emulator/beam/erl_iolist.c (iolist_size_dispatch), OTP-29.1.1.
fn iolist_size_dispatch(
    process: &mut crate::Process,
    reg: *mut u64,
    mut mref: Term,
    state: &mut SizeState,
) -> u64 {
    let gc_disabled = !mref.is_non_value();
    let error = loop {
        match generic_iolist_size::<NO_VEC, 8>(&mut state.iolist, process) {
            IolistAction::Yield => {
                if !gc_disabled {
                    let parked = SizeState {
                        iolist: IolistState {
                            estack: std::mem::take(&mut state.iolist.estack),
                            ..state.iolist
                        },
                        ..*state
                    };
                    mref = create_holder(
                        process,
                        SizeHolder::new(parked),
                        ERTS_IOLIST_SIZE_STATE_SIZE,
                    );
                }
                let x = crate::beam_common::erts_proc_sched_x_reg_array(process);
                erts_bif_prep_trap(process, x, iolist_size_continue_export(), &[mref]);
                return arinsal_term::THE_NON_VALUE;
            }
            IolistAction::Ok => {
                if iolist_size_accumulate(process, state) {
                    if gc_disabled {
                        process.set_gc_enabled(true);
                    }
                    return state.accumulator.tagged_word();
                }
                break arinsal_term::exc::EXC_SYSTEM_LIMIT;
            }
            IolistAction::Overflow => {
                // Retry the same cell after adding the full word to the integer accumulator.
                if !iolist_size_accumulate(process, state) {
                    break arinsal_term::exc::EXC_SYSTEM_LIMIT;
                }
            }
            IolistAction::Type => break arinsal_term::exc::EXC_BADARG,
        }
    };
    if gc_disabled && gc_enable(process) {
        crate::bif_traps::vbump_all_reds(process);
    }
    let bif = crate::bif_table::trap_export(
        const { crate::bif_table::bif_index("erlang", "iolist_size", 1) },
    );
    bif_error_trapped(process, reg, bif, &[state.arg], error)
}

// ---- list_to_bitstring family ------------------------------------------------------------

/// `binary:list_to_bin/1`.
// Port of erts/emulator/beam/erl_iolist.c (binary_list_to_bin_1), OTP-29.1.1.
pub(crate) extern "C" fn binary_list_to_bin_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    list_to_bitstring_bif(
        c_p,
        reg,
        crate::bif_table::BIF_BINARY_LIST_TO_BIN_1,
        8,
        false,
    )
}

/// `erlang:list_to_binary/1`.
// Port of erts/emulator/beam/erl_iolist.c (list_to_binary_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_binary_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    list_to_bitstring_bif(
        c_p,
        reg,
        crate::bif_table::BIF_ERLANG_LIST_TO_BINARY_1,
        8,
        false,
    )
}

/// `erlang:iolist_to_binary/1`.
// Port of erts/emulator/beam/erl_iolist.c (iolist_to_binary_1), OTP-29.1.1.
pub(crate) extern "C" fn iolist_to_binary_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    list_to_bitstring_bif(
        c_p,
        reg,
        crate::bif_table::BIF_ERLANG_IOLIST_TO_BINARY_1,
        8,
        true,
    )
}

/// `erlang:list_to_bitstring/1`.
// Port of erts/emulator/beam/erl_iolist.c (list_to_bitstring_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_bitstring_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    list_to_bitstring_bif(
        c_p,
        reg,
        crate::bif_table::BIF_ERLANG_LIST_TO_BITSTRING_1,
        1,
        false,
    )
}

/// `list_to_bitstring_bif`, with the `is_bitstring` head of `iolist_to_binary_1`.
// Port of erts/emulator/beam/erl_iolist.c (list_to_bitstring_bif, iolist_to_binary_1),
// OTP-29.1.1.
fn list_to_bitstring_bif(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    bif_number: usize,
    unit: usize,
    iolist_to_binary: bool,
) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [arg] = crate::bif_table::bif_args::<1>(reg);
    if iolist_to_binary && let Ok(view) = BinRef::try_from(arg) {
        return if view.bit_len() % 8 == 0 {
            crate::native_hooks::raw(arg)
        } else {
            crate::natives::bif::bif_badarg(c_p)
        };
    }
    let mut reds_left = process.heap.abi.fcalls;
    if reds_left < IOL2B_MIN_EXEC_REDS as i32 {
        if reds_left <= IOL2B_RESCHED_REDS as i32 {
            // ERTS_BIF_YIELD1(bif, c_p, arg): ERTS_VBUMP_ALL_REDS, then BIF_TRAP1 to itself.
            crate::bif_traps::vbump_all_reds(process);
            let x = crate::beam_common::erts_proc_sched_x_reg_array(process);
            erts_bif_prep_trap(
                process,
                x,
                crate::bif_table::trap_export(bif_number),
                &[arg],
            );
            return arinsal_term::THE_NON_VALUE;
        }
        // Allow a bit more reductions...
        reds_left = IOL2B_MIN_EXEC_REDS as i32;
    }
    if arg == Term::NIL {
        let built = {
            let mut heap = ProcessHeapHandle(&mut process.heap);
            TermBuilder::new(&mut heap).bitstring(&[], 0)
        };
        return match built {
            Ok(value) => crate::native_hooks::raw(value),
            Err(_) => crate::natives::bif::bif_system_limit(c_p),
        };
    }
    let Ok(cons) = Cons::try_from(arg) else {
        return crate::natives::bif::bif_badarg(c_p);
    };
    // Check for the `[bitstring()]` case.
    let (head, tail) = cons.pair();
    if let Ok(view) = BinRef::try_from(head)
        && tail == Term::NIL
        && view.bit_len() % unit == 0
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
    list_to_bitstring_dispatch(process, reg, &mut state, None)
}

/// `erts_internal:list_to_bitstring_continue/1`.
// Port of erts/emulator/beam/erl_iolist.c (list_to_bitstring_continue), OTP-29.1.1.
pub(crate) extern "C" fn list_to_bitstring_continue_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [mref] = crate::bif_table::bif_args::<1>(reg);
    mref.with_magic_payload_mut::<L2bHolder, _>(|holder| {
        holder.copy.iolist.set_reds_left(process);
        list_to_bitstring_dispatch(process, reg, &mut holder.0, Some(mref))
    })
    .unwrap_or_else(|| crate::natives::bif::bif_badarg(c_p))
}

// Port of erts/emulator/beam/erl_iolist.c:837 (list_to_binary_size), OTP-29.1.1.
fn list_to_binary_size(state: &mut IolistState, process: &mut crate::Process) -> IolistAction {
    generic_iolist_size::<NO_VEC, 8>(state, process)
}

// Port of erts/emulator/beam/erl_iolist.c:842 (list_to_binary_copy), OTP-29.1.1.
fn list_to_binary_copy(state: &mut CopyState, process: &mut crate::Process) -> IolistAction {
    generic_iolist_copy::<8>(state, process, NO_VEC)
}

// Port of erts/emulator/beam/erl_iolist.c:847 (list_to_bitstring_size), OTP-29.1.1.
fn list_to_bitstring_size(state: &mut IolistState, process: &mut crate::Process) -> IolistAction {
    generic_iolist_size::<NO_VEC, 1>(state, process)
}

// Port of erts/emulator/beam/erl_iolist.c:852 (list_to_bitstring_copy), OTP-29.1.1.
fn list_to_bitstring_copy(state: &mut CopyState, process: &mut crate::Process) -> IolistAction {
    generic_iolist_copy::<1>(state, process, NO_VEC)
}

/// `list_to_bitstring_engine`.
// Port of erts/emulator/beam/erl_iolist.c (list_to_bitstring_engine), OTP-29.1.1.
#[inline]
fn list_to_bitstring_engine(sp: &mut L2bState, process: &mut crate::Process) -> IolistAction {
    // have_size == 0 until iolist_to_buf_size finishes.
    if !sp.copy.iolist.have_size {
        let action = (sp.iolist_to_buf_size)(&mut sp.copy.iolist, process);
        if action != IolistAction::Ok {
            return action;
        }
        (sp.result, sp.copy.to_base) = TermBuilder::new(&mut ProcessHeapHandle(&mut process.heap))
            .bitstring_with_address(sp.copy.iolist.size)
            .expect("HAlloc");
        if sp.copy.iolist.size == 0 {
            return IolistAction::Ok;
        }
        sp.copy.iolist.obj = sp.arg;
        if sp.copy.iolist.reds_left <= 0 {
            process.heap.abi.fcalls = 0;
            return IolistAction::Yield;
        }
    }
    (sp.iolist_to_buf)(&mut sp.copy, process)
}

/// `list_to_bitstring_dispatch`: the result, `BIF_TRAP1` to `list_to_bitstring_continue_export`,
/// or `ERTS_BIF_ERROR_TRAPPED1` naming the BIF that was called.
// Port of erts/emulator/beam/erl_iolist.c (list_to_bitstring_dispatch), OTP-29.1.1.
fn list_to_bitstring_dispatch(
    process: &mut crate::Process,
    reg: *mut u64,
    state: &mut L2bState,
    mref: Option<Term>,
) -> u64 {
    let gc_disabled = mref.is_some();
    match list_to_bitstring_engine(state, process) {
        IolistAction::Ok => {
            if gc_disabled {
                process.set_gc_enabled(true);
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
                    create_holder(process, L2bHolder::new(parked), ERTS_L2B_STATE_SIZE)
                }
            };
            let x = crate::beam_common::erts_proc_sched_x_reg_array(process);
            erts_bif_prep_trap(process, x, list_to_bitstring_continue_export(), &[mref]);
            arinsal_term::THE_NON_VALUE
        }
        action => {
            let error = if action == IolistAction::Overflow {
                arinsal_term::exc::EXC_SYSTEM_LIMIT
            } else {
                arinsal_term::exc::EXC_BADARG
            };
            if gc_disabled && gc_enable(process) {
                crate::bif_traps::vbump_all_reds(process);
            }
            bif_error_trapped(process, reg, state.bif, &[state.arg], error)
        }
    }
}

// ---- iolist_to_iovec ---------------------------------------------------------------------

/// `erlang:iolist_to_iovec/1`.
// Port of erts/emulator/beam/erl_iolist.c (iolist_to_iovec_1), OTP-29.1.1.
pub(crate) extern "C" fn iolist_to_iovec_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [arg] = crate::bif_table::bif_args::<1>(reg);
    let badarg = || crate::natives::bif::bif_badarg(c_p);
    // `[]`, `Bin` and `[Bin]` need no traversal.
    let single = if arg == Term::NIL {
        return crate::native_hooks::raw(Term::NIL);
    } else if let Ok(view) = BinRef::try_from(arg) {
        (view.bit_len(), arg, false)
    } else if let Ok(cons) = Cons::try_from(arg) {
        let (head, tail) = cons.pair();
        match BinRef::try_from(head) {
            Ok(view) if tail == Term::NIL => (view.bit_len(), head, true),
            _ => (0, Term::NIL, false),
        }
    } else {
        return badarg();
    };
    if single.1 != Term::NIL {
        let (bits, bin, listed) = single;
        if bits % 8 != 0 {
            return badarg();
        }
        if bits == 0 {
            return crate::native_hooks::raw(Term::NIL);
        }
        if listed {
            return crate::native_hooks::raw(arg);
        }
        let cell =
            TermBuilder::new(&mut ProcessHeapHandle(&mut process.heap)).list_from_iter([bin]);
        return match cell {
            Ok(value) => crate::native_hooks::raw(value),
            Err(_) => crate::natives::bif::bif_system_limit(c_p),
        };
    }
    let mut state = VecState {
        copy: CopyState::new(arg),
        result: Term::NIL,
        arg,
    };
    state.copy.iolist.set_reds_left(process);
    iolist_to_iovec_dispatch(process, reg, &mut state, None)
}

/// `erts_internal:iolist_to_iovec_continue/1`.
// Port of erts/emulator/beam/erl_iolist.c (iolist_to_iovec_continue), OTP-29.1.1.
pub(crate) extern "C" fn iolist_to_iovec_continue_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [mref] = crate::bif_table::bif_args::<1>(reg);
    mref.with_magic_payload_mut::<VecHolder, _>(|holder| {
        holder.copy.iolist.set_reds_left(process);
        iolist_to_iovec_dispatch(process, reg, &mut holder.0, Some(mref))
    })
    .unwrap_or_else(|| crate::natives::bif::bif_badarg(c_p))
}

/// `iolist_to_iovec_engine`.
// Port of erts/emulator/beam/erl_iolist.c (iolist_to_iovec_engine), OTP-29.1.1.
fn iolist_to_iovec_engine(state: &mut VecState, process: &mut crate::Process) -> IolistAction {
    // have_size == 0 until iolist_to_iovec_size finishes.
    if !state.copy.iolist.have_size {
        let action =
            generic_iolist_size::<IOL2V_COPY_THRESHOLD, 8>(&mut state.copy.iolist, process);
        if action != IolistAction::Ok {
            return action;
        }
        state.result = Term::NIL;
        state.copy.start_vec_result();
        // We cannot fail from here on. Allocate a common off-heap binary for all copied
        // components if need be.
        if state.copy.iolist.size > 0 {
            let (bin_ref, to_base) = TermBuilder::new(&mut ProcessHeapHandle(&mut process.heap))
                .iolist_iovec_bin_ref(state.copy.iolist.size / 8);
            state.copy.set_vec_output(bin_ref, to_base);
        }
        state.copy.iolist.obj = state.arg;
        if state.copy.iolist.reds_left <= 0 {
            process.heap.abi.fcalls = 0;
            return IolistAction::Yield;
        }
    }
    let action = generic_iolist_copy::<8>(&mut state.copy, process, IOL2V_COPY_THRESHOLD);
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
    process: &mut crate::Process,
    reg: *mut u64,
    state: &mut VecState,
    mref: Option<Term>,
) -> u64 {
    let gc_disabled = mref.is_some();
    match iolist_to_iovec_engine(state, process) {
        IolistAction::Ok => {
            if gc_disabled {
                process.set_gc_enabled(true);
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
                    create_holder(
                        process,
                        VecHolder::new(parked),
                        ERTS_IOLIST_TO_IOVEC_STATE_SIZE,
                    )
                }
            };
            let x = crate::beam_common::erts_proc_sched_x_reg_array(process);
            erts_bif_prep_trap(process, x, iolist_to_iovec_continue_export(), &[mref]);
            arinsal_term::THE_NON_VALUE
        }
        action => {
            let error = if action == IolistAction::Overflow {
                arinsal_term::exc::EXC_SYSTEM_LIMIT
            } else {
                arinsal_term::exc::EXC_BADARG
            };
            if gc_disabled && gc_enable(process) {
                crate::bif_traps::vbump_all_reds(process);
            }
            bif_error_trapped(
                process,
                reg,
                iolist_to_iovec_continue_export(),
                &[state.arg],
                error,
            )
        }
    }
}

arinsal_term::magic_payload!(
    SizeHolder => iolist_size_destructor,
    L2bHolder => list_to_bitstring_destructor,
    VecHolder => iolist_to_iovec_destructor,
);
