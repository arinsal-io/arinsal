//! Arithmetic BIFs backed by the process heap.
//!
//! Port of erts/emulator/beam/erl_arith.c and big.c (arithmetic BIF bodies and integer parsers),
//! OTP-29.1.1. Each body uses `(c_p, reg, I)` and allocates through the active process heap.

use super::bif::bif_ret;
use arinsal_arith::big;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::raw::Cons;
use arinsal_term::{Term, atoms};

fn arith_freason(error: arinsal_arith::ArithError) -> u64 {
    match error {
        arinsal_arith::ArithError::Badarith => arinsal_term::exc::EXC_BADARITH,
        arinsal_arith::ArithError::Badarg => arinsal_term::exc::EXC_BADARG,
        arinsal_arith::ArithError::SystemLimit => arinsal_term::exc::EXC_SYSTEM_LIMIT,
    }
}

fn finish(c_p: *mut ProcessHeader, i: u64, result: Result<Term, u64>) -> u64 {
    match result {
        Ok(value) => crate::native_hooks::raw(value),
        Err(freason) => bif_ret(c_p, i, Err(crate::VmError::Freason(freason))),
    }
}

fn run_arith(
    process: &mut crate::Process,
    operation: &'static str,
    args: &[Term],
) -> Result<Term, u64> {
    let (result, charge) = if operation == "*" {
        let mut heap = ProcessHeapHandle(&mut process.heap);
        let (result, charge) = arinsal_arith::mul_with_charge(args[0], args[1], &mut heap);
        (result, charge)
    } else {
        let mut heap = ProcessHeapHandle(&mut process.heap);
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
        (result, arinsal_arith::reduction_charge(operation, args))
    };
    process.heap.abi.fcalls = process
        .heap
        .abi
        .fcalls
        .saturating_sub(i32::try_from(charge).unwrap_or(i32::MAX))
        .max(0);
    result.map_err(arith_freason)
}

macro_rules! arithmetic_bif {
    ($name:ident, $function:literal, $arity:literal, $operation:literal, $source:literal) => {
        #[doc = concat!("`erlang:", $function, "/", stringify!($arity), "`.")]
        #[doc = concat!("Port of erts/emulator/beam/erl_arith.c (", $source, "), OTP-29.1.1.")]
        pub(crate) extern "C" fn $name(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
            let Some(process) = crate::native_hooks::process_from_header(c_p) else {
                return 0;
            };
            let args = crate::bif_table::bif_args::<$arity>(reg);
            let result = run_arith(process, $operation, &args);
            finish(c_p, i, result)
        }
    };
}

arithmetic_bif!(add_2, "+", 2, "+", "splus_2");
arithmetic_bif!(sub_2, "-", 2, "-", "sminus_2");
arithmetic_bif!(mul_2, "*", 2, "*", "stimes_2");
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

/// The `BIF_RET` / `BIF_ERROR` of `integer_to_list`; the text itself is built by
/// `arinsal_arith` (`Sint_to_buf` and `buf_to_intlist` for a small).
// Port of erts/emulator/beam/bif.c (integer_to_list), OTP-29.1.1.
#[inline(always)]
fn integer_to_list(
    c_p: *mut ProcessHeader,
    i: u64,
    result: Result<Term, arinsal_arith::ArithError>,
) -> u64 {
    match result {
        Ok(value) => crate::native_hooks::raw(value),
        Err(error) => finish(c_p, i, Err(arith_freason(error))),
    }
}

/// `erlang:integer_to_list/1`.
// Port of erts/emulator/beam/bif.c (integer_to_list_1), OTP-29.1.1.
pub(crate) extern "C" fn integer_to_list_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [num] = crate::bif_table::bif_args::<1>(reg);
    let result =
        arinsal_arith::integer_to_list_decimal(num, &mut ProcessHeapHandle(&mut process.heap));
    integer_to_list(c_p, i, result)
}

/// `erlang:integer_to_list/2`.
// Port of erts/emulator/beam/bif.c (integer_to_list_2), OTP-29.1.1.
pub(crate) extern "C" fn integer_to_list_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [num, base] = crate::bif_table::bif_args::<2>(reg);
    let result =
        arinsal_arith::integer_to_list(num, base, &mut ProcessHeapHandle(&mut process.heap));
    integer_to_list(c_p, i, result)
}

/// `erts_internal:list_to_integer/2`.
// Port of erts/emulator/beam/big.c:4258 (erts_internal_list_to_integer_2), OTP-29.1.1.
pub(crate) extern "C" fn list_to_integer_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [mut list, base] = crate::bif_table::bif_args::<2>(reg);
    if list == Term::NIL {
        return Term::atom(atoms::NO_INTEGER).word();
    }
    let Ok(first) = Cons::try_from(list) else {
        return Term::atom(atoms::NOT_A_LIST).word();
    };
    let Some(base) = base.as_small() else {
        return Term::atom(atoms::BADARG).word();
    };
    let base = base as usize;
    if !(2..=36).contains(&base) {
        return Term::atom(atoms::BADARG).word();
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
                    return Term::atom(atoms::NO_INTEGER).word();
                }
                return process.heap.halloc_tuple2(Term::make_small(0), list).word();
            }
            break;
        }
        zeros += 1;
        list = tail;
    }
    let Ok(mut cons) = Cons::try_from(list) else {
        if zeros == 0 {
            return Term::atom(atoms::NO_INTEGER).word();
        }
        return process.heap.halloc_tuple2(Term::make_small(0), list).word();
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
        return Term::atom(atoms::NO_INTEGER).word();
    }

    if digits > limit {
        return Term::atom(atoms::BIG).word();
    }

    let value = value as i64;
    let integer = Term::make_small(if negative { -value } else { value });
    process.heap.halloc_tuple2(integer, list).word()
}

/// `erts_internal:binary_to_integer/2`.
// Port of erts/emulator/beam/big.c:4231 (erts_internal_binary_to_integer_2), OTP-29.1.1.
pub(crate) extern "C" fn binary_to_integer_2(
    _c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let [input, base] = crate::bif_table::bif_args::<2>(reg);
    let Some(base) = base.as_small() else {
        return Term::atom(atoms::BADARG).word();
    };
    let base = base as usize;
    if !(2..=36).contains(&base) {
        return Term::atom(atoms::BADARG).word();
    }
    arinsal_term::erl_bits::with_aligned_bytes(input, |bytes| big::chars_to_integer(bytes, base))
        .unwrap_or(Term::atom(atoms::BADARG))
        .word()
}
