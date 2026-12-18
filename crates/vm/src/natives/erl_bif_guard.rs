//! The trapping `length/1` of erl_bif_guard.c.
//!
//! Port of erts/emulator/beam/erl_bif_guard.c (length_1, erlang_length_trap,
//! erts_trapping_length_1, min_2, max_2, abs_1, float_1, trunc_1, round_1, ceil_1, floor_1),
//! OTP-29.1.1. Each BIF is `bif_table[].f` with `(c_p, reg, I)`.
//! `length/1` is called from native code and `apply/3`; a list too long for the reductions left
//! traps to the hidden `erlang:length/3` (`erlang_length_export`, installed by
//! `erts_init_trap_export`) with `(List, Length, OriginalList)`.

use crate::erl_arith::FragmentOnlyHeap;
use crate::natives::bif::{bif_badarg, bif_trap_export};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::raw::Cons;
use arinsal_term::{ErtsCodePtr, Term, TermBuilder, TermKind, atoms};

static ERLANG_LENGTH_TRAP_EXPORT: crate::export::ExportStatic = crate::export::ExportStatic::new();

pub(crate) fn init_trap_exports() {
    crate::natives::bif::erts_init_trap_export(
        &ERLANG_LENGTH_TRAP_EXPORT,
        "erlang",
        "length",
        3,
        crate::bif_table::bif!(erlang_length_trap),
    );
}

fn erlang_length_trap_export() -> &'static arinsal_term::ExportEntry {
    ERLANG_LENGTH_TRAP_EXPORT.get()
}

/// `erlang:length/1`.
// Port of erts/emulator/beam/erl_bif_guard.c (length_1), OTP-29.1.1.
pub(crate) extern "C" fn length_1(c_p: *mut ProcessHeader, reg: *mut Term, i: ErtsCodePtr) -> Term {
    let [list] = crate::bif_table::bif_args::<1>(reg);
    let mut args = [list, Term::make_small(0), list];
    erlang_length_trap(c_p, args.as_mut_ptr(), i)
}

/// `erlang:length/3`, the hidden trap target of `length_1`.
// Port of erts/emulator/beam/erl_bif_guard.c (erlang_length_trap), OTP-29.1.1.
pub(crate) extern "C" fn erlang_length_trap(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let result = erts_trapping_length_1(c_p, reg);
    if result != Term::NON_VALUE {
        return result;
    }
    let p = &mut crate::CP::bif_p(c_p);
    let freason = p.heap().abi.exc.freason;
    if freason == arinsal_term::exc::TRAP {
        let args = crate::bif_table::bif_args::<3>(reg);
        return bif_trap_export(p, erlang_length_trap_export(), &args);
    }
    let [original] = crate::bif_table::bif_args::<1>(reg.wrapping_add(2));
    let bif =
        crate::bif_table::trap_export(const { crate::bif_table::bif_index("erlang", "length", 1) });
    let x = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
    crate::natives::bif::bif_error_trapped(p, x.as_mut_ptr(), bif, &[original], freason)
}

/// Trappable native-code length helper.
// Port of erts/emulator/beam/erl_bif_guard.c:270-312 (erts_trapping_length_1), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_trapping_length_1(c_p: *mut ProcessHeader, args: *mut Term) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [mut list, accumulator] = crate::bif_table::bif_args::<2>(args);
    // erl_term.h (unsigned_val): the caller supplies the tagged accumulator from the last slice.
    debug_assert!(accumulator.as_small().is_some());
    let mut count = accumulator.tagged_word() >> 4;
    let budget = super::erl_bif_lists::bif_reds_left(p) * 16;
    let mut remaining = budget;
    while let Some(cons) = Cons::list_val(list) {
        if remaining == 0 {
            crate::bif_table::set_bif_arg(args, 0, list);
            crate::bif_table::set_bif_arg(args, 1, Term::make_small(count as i64));
            p.heap_mut().abi.exc.freason = arinsal_term::exc::TRAP;
            crate::natives::bif::bump_all_reds(p);
            return Term::NON_VALUE;
        }
        list = cons.tail();
        count += 1;
        remaining -= 1;
    }
    if list != Term::NIL {
        return bif_badarg(c_p);
    }
    crate::natives::bif::bump_reds(p, ((budget - remaining) / 16) as i32);
    Term::make_small(count as i64)
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsTrappingLength1Fn =
    erts_trapping_length_1;

/// `erlang:min/2`.
// Port of erts/emulator/beam/erl_bif_guard.c (min_2), OTP-29.1.1.
pub(crate) extern "C" fn min_2(_c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let [a, b] = crate::bif_table::bif_args::<2>(reg);
    if arinsal_term::cmp(a, b) > 0 { b } else { a }
}

/// `erlang:max/2`.
// Port of erts/emulator/beam/erl_bif_guard.c (max_2), OTP-29.1.1.
pub(crate) extern "C" fn max_2(_c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let [a, b] = crate::bif_table::bif_args::<2>(reg);
    if arinsal_term::cmp(a, b) < 0 { b } else { a }
}

/// `size/1`: tuple arity or the byte size of a bitstring.
// Port of erts/emulator/beam/erl_bif_guard.c (size_1), OTP-29.1.1.
pub(crate) extern "C" fn size_1(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [term] = crate::bif_table::bif_args::<1>(reg);
    let size = match term.classify() {
        TermKind::Tuple | TermKind::Record => arinsal_term::raw::Tuple::try_from(term)
            .ok()
            .map(|tuple| tuple.arity()),
        TermKind::Bitstring => arinsal_term::raw::BinRef::try_from(term)
            .ok()
            .map(|bits| bits.bit_len() / 8),
        _ => None,
    };
    let Some(size) = size else {
        return bif_badarg(c_p);
    };
    let mut heap = FragmentOnlyHeap(p.heap_mut());
    TermBuilder::new(&mut heap).int_from_u64(size as u64)
}

/// `is_integer/3`: integer bounds are validated before the subject is examined.
// Port of erts/emulator/beam/erl_bif_guard.c (is_integer_3), OTP-29.1.1.
pub(crate) extern "C" fn is_integer_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [term, lower, upper] = crate::bif_table::bif_args::<3>(reg);
    let is_integer = |t: Term| t.as_small().is_some() || t.is_big();
    if !is_integer(lower) || !is_integer(upper) {
        return bif_badarg(c_p);
    }
    if !is_integer(term) {
        return Term::atom(atoms::FALSE);
    }
    // `CMP_LE` on both bounds: erts_cmp reads the integers where they are.
    Term::atom(
        if arinsal_term::cmp(lower, term) <= 0 && arinsal_term::cmp(term, upper) <= 0 {
            atoms::TRUE
        } else {
            atoms::FALSE
        },
    )
}

/// A one-argument number BIF of erl_bif_guard.c: the result on a heap fragment, or
/// `BIF_ERROR(BIF_P, BADARG)`.
#[inline(always)]
fn number_bif(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    body: impl FnOnce(Term, &mut FragmentOnlyHeap<'_>) -> arinsal_arith::ArithResult,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [arg] = crate::bif_table::bif_args::<1>(reg);
    let mut heap = FragmentOnlyHeap(p.heap_mut());
    match body(arg, &mut heap) {
        Ok(value) => value,
        Err(_) => bif_badarg(c_p),
    }
}

/// `erlang:abs/1`.
// Port of erts/emulator/beam/erl_bif_guard.c (abs_1), OTP-29.1.1.
pub(crate) extern "C" fn abs_1(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    number_bif(c_p, reg, |a, heap| arinsal_arith::abs(a, heap))
}

/// `erlang:float/1`.
// Port of erts/emulator/beam/erl_bif_guard.c (float_1), OTP-29.1.1.
pub(crate) extern "C" fn float_1(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    number_bif(c_p, reg, |a, heap| arinsal_arith::to_float(a, heap))
}

/// `erlang:trunc/1`.
// Port of erts/emulator/beam/erl_bif_guard.c (trunc_1), OTP-29.1.1.
pub(crate) extern "C" fn trunc_1(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    number_bif(c_p, reg, |a, heap| arinsal_arith::trunc(a, heap))
}

/// `erlang:round/1`.
// Port of erts/emulator/beam/erl_bif_guard.c (round_1), OTP-29.1.1.
pub(crate) extern "C" fn round_1(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    number_bif(c_p, reg, |a, heap| arinsal_arith::round(a, heap))
}

/// `erlang:ceil/1`.
// Port of erts/emulator/beam/erl_bif_guard.c (ceil_1), OTP-29.1.1.
pub(crate) extern "C" fn ceil_1(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    number_bif(c_p, reg, |a, heap| arinsal_arith::ceil(a, heap))
}

/// `erlang:floor/1`.
// Port of erts/emulator/beam/erl_bif_guard.c (floor_1), OTP-29.1.1.
pub(crate) extern "C" fn floor_1(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    number_bif(c_p, reg, |a, heap| arinsal_arith::floor(a, heap))
}

/// `erlang:byte_size/1`.
// Port of erts/emulator/beam/erl_bif_guard.c (byte_size_1), OTP-29.1.1.
pub(crate) extern "C" fn byte_size_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    bitstring_size(c_p, reg, |bits| bits.div_ceil(8))
}

/// `erlang:bit_size/1`.
// Port of erts/emulator/beam/erl_bif_guard.c (bit_size_1), OTP-29.1.1.
pub(crate) extern "C" fn bit_size_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    bitstring_size(c_p, reg, |bits| bits)
}

fn bitstring_size(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    size: impl FnOnce(usize) -> usize,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [bin] = crate::bif_table::bif_args::<1>(reg);
    let Some(bits) = arinsal_term::erl_bits::bitstring_bit_len(bin) else {
        // erl_bif_guard.c (bit_size_1, byte_size_1): BIF_ERROR(BIF_P, BADARG).
        return bif_badarg(c_p);
    };
    let value = size(bits);
    match Term::small(value as i64) {
        Some(small) => small,
        None => {
            // `erts_make_integer` of a size above the small range.
            let mut heap = FragmentOnlyHeap(p.heap_mut());
            TermBuilder::new(&mut heap).int_from_u64(value as u64)
        }
    }
}
