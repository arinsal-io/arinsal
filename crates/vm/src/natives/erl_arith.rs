//! Arithmetic BIFs backed by the process heap.
//!
//! Port of erts/emulator/beam/erl_arith.c and big.c (arithmetic BIF bodies and integer parsers),
//! OTP-29.1.1. Each body uses `(c_p, reg, I)` and allocates through the active process heap.

use arinsal_arith::big;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::raw::Cons;
use arinsal_term::{ErtsCodePtr, HeapAlloc, Term, atoms};

macro_rules! arithmetic_bif {
    ($name:ident, $function:literal, $helper:ident, $source:literal) => {
        #[doc = concat!("`erlang:", $function, "/2`.")]
        #[doc = concat!("Port of erts/emulator/beam/erl_arith.c (", $source, "), OTP-29.1.1.")]
        pub(crate) extern "C" fn $name(
            c_p: *mut ProcessHeader,
            reg: *mut Term,
            _i: arinsal_term::ErtsCodePtr,
        ) -> Term {
            let [left, right] = crate::bif_table::bif_args::<2>(reg);
            crate::erl_arith::$helper(c_p, left, right)
        }
    };
}

arithmetic_bif!(add_2, "+", erts_mixed_plus, "splus_2");
arithmetic_bif!(sub_2, "-", erts_mixed_minus, "sminus_2");
arithmetic_bif!(mul_2, "*", erts_mixed_times, "stimes_2");
arithmetic_bif!(fdiv_2, "/", erts_mixed_div, "div_2");
arithmetic_bif!(bsl_2, "bsl", erts_bsl, "bsl_2");
arithmetic_bif!(bsr_2, "bsr", erts_bsr, "bsr_2");

/// `erlang:'div'/2`.
// Port of erts/emulator/beam/erl_arith.c (intdiv_2), OTP-29.1.1.
pub(crate) extern "C" fn int_div_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [left, right] = crate::bif_table::bif_args::<2>(reg);
    if right == Term::make_small(0) {
        return super::bif::bif_error(c_p, arinsal_term::exc::EXC_BADARITH);
    }
    if let (Some(a), Some(b)) = (left.as_small(), right.as_small())
        && let Some(result) = Term::small(a / b)
    {
        return result;
    }
    let (mut quotient, mut remainder) = (Term::NON_VALUE, Term::NON_VALUE);
    if crate::erl_arith::erts_int_div_rem(c_p, left, right, &mut quotient, &mut remainder) != 0 {
        quotient
    } else {
        Term::NON_VALUE
    }
}

/// `erlang:'rem'/2`.
// Port of erts/emulator/beam/erl_arith.c (rem_2), OTP-29.1.1.
pub(crate) extern "C" fn rem_2(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let [left, right] = crate::bif_table::bif_args::<2>(reg);
    if right == Term::make_small(0) {
        return super::bif::bif_error(c_p, arinsal_term::exc::EXC_BADARITH);
    }
    if let (Some(a), Some(b)) = (left.as_small(), right.as_small()) {
        return Term::make_small(a % b);
    }
    let (mut quotient, mut remainder) = (Term::NON_VALUE, Term::NON_VALUE);
    if crate::erl_arith::erts_int_div_rem(c_p, left, right, &mut quotient, &mut remainder) != 0 {
        remainder
    } else {
        Term::NON_VALUE
    }
}

/// `erlang:'band'/2`.
// Port of erts/emulator/beam/erl_arith.c (band_2), OTP-29.1.1.
pub(crate) extern "C" fn band_2(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let [left, right] = crate::bif_table::bif_args::<2>(reg);
    if let (Some(a), Some(b)) = (left.as_small(), right.as_small()) {
        return Term::make_small(a & b);
    }
    crate::erl_arith::erts_band(c_p, left, right)
}

/// `erlang:'bor'/2`.
// Port of erts/emulator/beam/erl_arith.c (bor_2), OTP-29.1.1.
pub(crate) extern "C" fn bor_2(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let [left, right] = crate::bif_table::bif_args::<2>(reg);
    if let (Some(a), Some(b)) = (left.as_small(), right.as_small()) {
        return Term::make_small(a | b);
    }
    crate::erl_arith::erts_bor(c_p, left, right)
}

/// `erlang:'bxor'/2`.
// Port of erts/emulator/beam/erl_arith.c (bxor_2), OTP-29.1.1.
pub(crate) extern "C" fn bxor_2(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let [left, right] = crate::bif_table::bif_args::<2>(reg);
    if let (Some(a), Some(b)) = (left.as_small(), right.as_small()) {
        return Term::make_small(a ^ b);
    }
    crate::erl_arith::erts_bxor(c_p, left, right)
}

/// `erlang:'bnot'/1`.
// Port of erts/emulator/beam/erl_arith.c (bnot_1), OTP-29.1.1.
pub(crate) extern "C" fn bnot_1(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let [arg] = crate::bif_table::bif_args::<1>(reg);
    if let Some(value) = arg.as_small() {
        return Term::make_small(!value);
    }
    crate::erl_arith::erts_bnot(c_p, arg)
}

/// `erlang:'-'/1`.
// Port of erts/emulator/beam/erl_arith.c (sminus_1), OTP-29.1.1.
pub(crate) extern "C" fn neg_1(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let [arg] = crate::bif_table::bif_args::<1>(reg);
    crate::erl_arith::erts_unary_minus(c_p, arg)
}

/// `erlang:'+'/1`.
// Port of erts/emulator/beam/erl_arith.c (splus_1), OTP-29.1.1.
pub(crate) extern "C" fn plus_1(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let [arg] = crate::bif_table::bif_args::<1>(reg);
    if arg.classify() == arinsal_term::TermKind::Number {
        arg
    } else {
        super::bif::bif_error(c_p, arinsal_term::exc::EXC_BADARITH)
    }
}

/// `is_integer(x)`: a small or a bignum.
// Port of erts/emulator/beam/erl_term.h (is_integer), OTP-29.1.1.
#[inline(always)]
pub(crate) fn is_integer(x: Term) -> bool {
    x.as_small().is_some() || x.is_big()
}

/// `integer_to_list(c_p, num, base)` of an integer `num` followed by the caller's
/// `if (is_non_value(res)) return erts_schedule_bif(...)`: only the bignum branch can return
/// `THE_NON_VALUE`, so the check and the reschedule are done in that branch, out of line, and
/// the small branch keeps no BIF state live across a call.
// Port of erts/emulator/beam/bif.c:3266-3311 (integer_to_list), OTP-29.1.1.
#[inline(always)]
fn integer_to_list<const N: usize>(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
    num: Term,
    base: usize,
    bif_number: usize,
    bif: crate::bif_table::Bif,
) -> Term {
    if let Some(value) = num.as_small() {
        let mut s = [std::mem::MaybeUninit::uninit(); 128];
        let digits = big::sint_to_buf(value, base as u32, &mut s);
        let need = 2 * digits.len();
        let mut hp = crate::CP::bif_p(c_p).heap_mut().alloc_halloc(need) as usize;
        big::buf_to_intlist(&mut hp, digits, Term::NIL)
    } else {
        integer_to_list_big::<N>(c_p, reg, i, num, base, bif_number, bif)
    }
}

/// The bignum branch of [`integer_to_list`] and, when it returns `THE_NON_VALUE`, the
/// `erts_schedule_bif(BIF_P, args, BIF_I, mfa, bif, ERTS_SCHED_DIRTY_CPU, am_erlang,
/// am_integer_to_list, arity)` of `integer_to_list_1` / `integer_to_list_2`.
// Port of erts/emulator/beam/bif.c:3282-3308 (integer_to_list, `else` branch) and
// bif.c:3323-3336,3358-3372 (integer_to_list_1, integer_to_list_2), OTP-29.1.1.
#[cold]
#[inline(never)]
fn integer_to_list_big<const N: usize>(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
    num: Term,
    base: usize,
    bif_number: usize,
    bif: crate::bif_table::Bif,
) -> Term {
    const DIGITS_PER_RED: usize = 16;
    let p = &mut crate::CP::bif_p(c_p);
    let digits = big::big_integer_estimate(num, base);
    if digits / DIGITS_PER_RED > crate::natives::erl_bif_lists::bif_reds_left(p) {
        // This could take a very long time, tell the caller to reschedule us to a dirty CPU
        // scheduler if we aren't already on one.
        let sched_type = crate::erts_get_scheduler_data(|esdp| esdp.sched_type)
            .expect("a BIF runs on a scheduler");
        if sched_type == crate::SchedulerType::Normal {
            // `args[0] = BIF_ARG_1; ...`: the arguments are read again from the BIF's registers.
            let args = crate::bif_table::bif_args::<N>(reg);
            let mfa = crate::bif_table::trap_export(bif_number).mfa();
            let entry = &crate::bif_table::BIF_TABLE[bif_number];
            return crate::natives::bif::erts_schedule_bif(
                c_p,
                args.as_ptr(),
                i,
                mfa,
                bif,
                crate::SchedulerType::DirtyCpu,
                entry.module,
                entry.name,
                N as i32,
            );
        }
    } else {
        super::bif::bump_reds(p, (digits / DIGITS_PER_RED) as i32);
    }
    let need = 2 * digits;
    let start = p.heap_mut().alloc_halloc(need);
    let mut hp = start as usize;
    let res = big::erts_big_to_list(num, base, &mut hp);
    p.heap_mut()
        .hrelease(start.wrapping_add(need), hp as *mut u64);
    res
}

/// `erlang:integer_to_list/1`.
// Port of erts/emulator/beam/bif.c:3313-3339 (integer_to_list_1), OTP-29.1.1.
pub(crate) extern "C" fn integer_to_list_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    let [num] = crate::bif_table::bif_args::<1>(reg);
    if !is_integer(num) {
        return super::bif::bif_badarg(c_p);
    }
    integer_to_list::<1>(
        c_p,
        reg,
        i,
        num,
        10,
        crate::bif_table::BIF_INTEGER_TO_LIST_1,
        integer_to_list_1,
    )
}

/// `erlang:integer_to_list/2`.
// Port of erts/emulator/beam/bif.c:3341-3375 (integer_to_list_2), OTP-29.1.1.
pub(crate) extern "C" fn integer_to_list_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    let [num, base] = crate::bif_table::bif_args::<2>(reg);
    let Some(base) = base.as_small().filter(|_| is_integer(num)) else {
        return super::bif::bif_badarg(c_p);
    };
    if !(2..=36).contains(&base) {
        return super::bif::bif_badarg(c_p);
    }
    integer_to_list::<2>(
        c_p,
        reg,
        i,
        num,
        base as usize,
        crate::bif_table::BIF_INTEGER_TO_LIST_2,
        integer_to_list_2,
    )
}

/// `erts_internal:list_to_integer/2`.
// Port of erts/emulator/beam/big.c:4258 (erts_internal_list_to_integer_2), OTP-29.1.1.
pub(crate) extern "C" fn list_to_integer_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [mut list, base] = crate::bif_table::bif_args::<2>(reg);
    if list == Term::NIL {
        return Term::atom(atoms::NO_INTEGER);
    }
    let Ok(first) = Cons::try_from(list) else {
        return Term::atom(atoms::NOT_A_LIST);
    };
    let Some(base) = base.as_small() else {
        return Term::atom(atoms::BADARG);
    };
    let base = base as usize;
    if !(2..=36).contains(&base) {
        return Term::atom(atoms::BADARG);
    }

    let (head, tail) = first.pair();
    let negative = head == Term::make_small(i64::from(b'-'));
    if negative || head == Term::make_small(i64::from(b'+')) {
        list = tail;
    }

    let mut zeros = 0;
    while let Ok(cons) = Cons::try_from(list) {
        let (head, tail) = cons.pair();
        let Some(ch) = head.as_small() else {
            break;
        };
        let ch = ch as u8;
        if ch != b'0' {
            if !big::c2int_is_valid_char(ch, base) {
                if zeros == 0 {
                    return Term::atom(atoms::NO_INTEGER);
                }
                return p.heap_mut().halloc_tuple2(Term::make_small(0), list);
            }
            break;
        }
        zeros += 1;
        list = tail;
    }
    let Ok(mut cons) = Cons::try_from(list) else {
        if zeros == 0 {
            return Term::atom(atoms::NO_INTEGER);
        }
        return p.heap_mut().halloc_tuple2(Term::make_small(0), list);
    };

    let limit = big::digits_per_small(base);
    let mut value = 0_usize;
    let mut digits = 0;
    while digits <= limit {
        let (head, tail) = cons.pair();
        let Some(ch) = head.as_small() else {
            break;
        };
        let ch = ch as u8;
        if !big::c2int_is_valid_char(ch, base) {
            break;
        }
        value = value * base + usize::from(big::c2int_digit_from_base(ch));
        digits += 1;
        list = tail;
        let Ok(next) = Cons::try_from(list) else {
            break;
        };
        cons = next;
    }
    if digits == 0 {
        return Term::atom(atoms::NO_INTEGER);
    }

    if digits > limit {
        return Term::atom(atoms::BIG);
    }

    let value = value as i64;
    let integer = Term::make_small(if negative { -value } else { value });
    p.heap_mut().halloc_tuple2(integer, list)
}

/// `erts_internal:binary_to_integer/2`.
// Port of erts/emulator/beam/big.c:4231 (erts_internal_binary_to_integer_2), OTP-29.1.1.
pub(crate) extern "C" fn binary_to_integer_2(
    _c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [input, base] = crate::bif_table::bif_args::<2>(reg);
    let Some(base) = base.as_small() else {
        return Term::atom(atoms::BADARG);
    };
    let base = base as usize;
    if !(2..=36).contains(&base) {
        return Term::atom(atoms::BADARG);
    }
    arinsal_term::erl_bits::with_aligned_bytes(input, |bytes| big::chars_to_integer(bytes, base))
        .unwrap_or(Term::atom(atoms::BADARG))
}
