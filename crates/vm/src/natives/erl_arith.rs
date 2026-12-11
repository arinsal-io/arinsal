//! Arithmetic BIFs backed by the process heap.
//!
//! Port of erts/emulator/beam/erl_arith.c and big.c (arithmetic BIF bodies and integer parsers),
//! OTP-29.1.1. Each body uses `(c_p, reg, I)` and allocates through the active process heap.

use arinsal_arith::big;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::raw::Cons;
use arinsal_term::{ErtsCodePtr, Term, atoms};

fn arith_freason(error: arinsal_arith::ArithError) -> u64 {
    match error {
        arinsal_arith::ArithError::Badarith => arinsal_term::exc::EXC_BADARITH,
        arinsal_arith::ArithError::Badarg => arinsal_term::exc::EXC_BADARG,
        arinsal_arith::ArithError::SystemLimit => arinsal_term::exc::EXC_SYSTEM_LIMIT,
    }
}

// Port of erts/emulator/beam/erl_arith.c (erts_mixed_plus and peer arithmetic helpers), OTP-29.1.1.
fn run_arith(p: &mut crate::CP<'_>, operation: &'static str, args: &[Term]) -> Term {
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let result = match operation {
        "+" => arinsal_arith::add(args[0], args[1], &mut heap),
        "-" if args.len() == 1 => arinsal_arith::neg(args[0], &mut heap),
        "-" => arinsal_arith::sub(args[0], args[1], &mut heap),
        "/" => arinsal_arith::fdiv(args[0], args[1], &mut heap),
        "div" => arinsal_arith::int_div(args[0], args[1], &mut heap),
        "rem" => arinsal_arith::rem(args[0], args[1], &mut heap),
        "band" => arinsal_arith::band(args[0], args[1], &mut heap),
        "bor" => arinsal_arith::bor(args[0], args[1], &mut heap),
        "bxor" => arinsal_arith::bxor(args[0], args[1], &mut heap),
        "bsl" => arinsal_arith::bsl(args[0], args[1], &mut heap),
        "bsr" => arinsal_arith::bsr(args[0], args[1], &mut heap),
        "bnot" => arinsal_arith::bnot(args[0], &mut heap),
        "+1" => arinsal_arith::plus(args[0], &mut heap),
        _ => unreachable!(),
    };
    let charge = arinsal_arith::reduction_charge(operation, args);
    crate::natives::bif::bump_reds(p, i32::try_from(charge).unwrap_or(i32::MAX));
    match result {
        Ok(value) => value,
        Err(error) => {
            p.heap_mut().abi.exc.freason = arith_freason(error);
            Term::NON_VALUE
        }
    }
}

macro_rules! arithmetic_bif {
    ($name:ident, $function:literal, $arity:literal, $operation:literal, $source:literal) => {
        #[doc = concat!("`erlang:", $function, "/", stringify!($arity), "`.")]
        #[doc = concat!("Port of erts/emulator/beam/erl_arith.c (", $source, "), OTP-29.1.1.")]
        pub(crate) extern "C" fn $name(
            c_p: *mut ProcessHeader,
            reg: *mut Term,
            _i: arinsal_term::ErtsCodePtr,
        ) -> Term {
            let p = &mut crate::CP::bif_p(c_p);
            let args = crate::bif_table::bif_args::<$arity>(reg);
            run_arith(p, $operation, &args)
        }
    };
}

arithmetic_bif!(add_2, "+", 2, "+", "splus_2");
arithmetic_bif!(sub_2, "-", 2, "-", "sminus_2");
arithmetic_bif!(fdiv_2, "/", 2, "/", "div_2");
arithmetic_bif!(int_div_2, "div", 2, "div", "intdiv_2");
arithmetic_bif!(rem_2, "rem", 2, "rem", "rem_2");
arithmetic_bif!(band_2, "band", 2, "band", "band_2");
arithmetic_bif!(bor_2, "bor", 2, "bor", "bor_2");
arithmetic_bif!(bxor_2, "bxor", 2, "bxor", "bxor_2");
arithmetic_bif!(bsl_2, "bsl", 2, "bsl", "bsl_2");
arithmetic_bif!(bsr_2, "bsr", 2, "bsr", "bsr_2");
arithmetic_bif!(bnot_1, "bnot", 1, "bnot", "bnot_1");
arithmetic_bif!(neg_1, "-", 1, "-", "sminus_1");
arithmetic_bif!(plus_1, "+", 1, "+1", "splus_1");

/// `erlang:'*'/2`.
// Port of erts/emulator/beam/erl_arith.c:117-120 (stimes_2), OTP-29.1.1.
pub(crate) extern "C" fn mul_2(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let [x, y] = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(crate::erl_arith::erts_mixed_times(
        c_p,
        x.tagged_word(),
        y.tagged_word(),
    ))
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
) -> u64 {
    if let Some(value) = num.as_small() {
        let mut s = [std::mem::MaybeUninit::uninit(); 128];
        let digits = big::sint_to_buf(value, base as u32, &mut s);
        let need = 2 * digits.len();
        let mut hp = crate::CP::bif_p(c_p).heap_mut().alloc_halloc(need) as usize;
        big::buf_to_intlist(&mut hp, digits, Term::NIL).word()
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
) -> u64 {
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
    res.word()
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
        return crate::native_hooks::from_raw(super::bif::bif_badarg(c_p));
    }
    crate::native_hooks::from_raw(integer_to_list::<1>(
        c_p,
        reg,
        i,
        num,
        10,
        crate::bif_table::BIF_INTEGER_TO_LIST_1,
        integer_to_list_1,
    ))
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
        return crate::native_hooks::from_raw(super::bif::bif_badarg(c_p));
    };
    if !(2..=36).contains(&base) {
        return crate::native_hooks::from_raw(super::bif::bif_badarg(c_p));
    }
    crate::native_hooks::from_raw(integer_to_list::<2>(
        c_p,
        reg,
        i,
        num,
        base as usize,
        crate::bif_table::BIF_INTEGER_TO_LIST_2,
        integer_to_list_2,
    ))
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
        return crate::native_hooks::from_raw(Term::atom(atoms::NO_INTEGER).word());
    }
    let Ok(first) = Cons::try_from(list) else {
        return crate::native_hooks::from_raw(Term::atom(atoms::NOT_A_LIST).word());
    };
    let Some(base) = base.as_small() else {
        return crate::native_hooks::from_raw(Term::atom(atoms::BADARG).word());
    };
    let base = base as usize;
    if !(2..=36).contains(&base) {
        return crate::native_hooks::from_raw(Term::atom(atoms::BADARG).word());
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
                    return crate::native_hooks::from_raw(Term::atom(atoms::NO_INTEGER).word());
                }
                return crate::native_hooks::from_raw(
                    p.heap_mut().halloc_tuple2(Term::make_small(0), list).word(),
                );
            }
            break;
        }
        zeros += 1;
        list = tail;
    }
    let Ok(mut cons) = Cons::try_from(list) else {
        if zeros == 0 {
            return crate::native_hooks::from_raw(Term::atom(atoms::NO_INTEGER).word());
        }
        return crate::native_hooks::from_raw(
            p.heap_mut().halloc_tuple2(Term::make_small(0), list).word(),
        );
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
        return crate::native_hooks::from_raw(Term::atom(atoms::NO_INTEGER).word());
    }

    if digits > limit {
        return crate::native_hooks::from_raw(Term::atom(atoms::BIG).word());
    }

    let value = value as i64;
    let integer = Term::make_small(if negative { -value } else { value });
    crate::native_hooks::from_raw(p.heap_mut().halloc_tuple2(integer, list).word())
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
        return crate::native_hooks::from_raw(Term::atom(atoms::BADARG).word());
    };
    let base = base as usize;
    if !(2..=36).contains(&base) {
        return crate::native_hooks::from_raw(Term::atom(atoms::BADARG).word());
    }
    crate::native_hooks::from_raw(
        arinsal_term::erl_bits::with_aligned_bytes(input, |bytes| {
            big::chars_to_integer(bytes, base)
        })
        .unwrap_or(Term::atom(atoms::BADARG))
        .word(),
    )
}
