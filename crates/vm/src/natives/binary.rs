//! `integer_to_binary/1,2`, `binary_to_list/1,3`, `bitstring_to_list/1` and `split_binary/2` of
//! binary.c.
//!
//! Port of erts/emulator/beam/binary.c (integer_to_binary, integer_to_binary_1,
//! integer_to_binary_2, binary_to_list_1, binary_to_list_3, binary_to_list,
//! binary_to_list_chunk, binary_to_list_continue, bitstring_to_list_1, split_binary_2),
//! OTP-29.1.1. Each BIF is `bif_table[].f` with `(c_p, reg, I)`. A list too long for the
//! reductions left is filled in chunks from its end: the state (`ErtsB2LState`) lives in a
//! magic binary, collection is disabled while parked, and the BIF `BIF_TRAP1`s to the hidden
//! `erts_internal:binary_to_list_continue/1`.

use crate::bif_traps::TrapContext;
use crate::natives::bif::bump_reds;
use crate::natives::bif::{bif_badarg, bif_trap_export, bif_yield};
use crate::natives::erl_arith::is_integer;
use crate::natives::erl_bif_lists::{bif_reds_left, create_trap_state};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{ErtsCodePtr, ProcessHeapHandle, TermBuilder};
use arinsal_term::{
    Term, cons_at, erts_bin_bytes_to_list, erts_extracted_bitstring_size, heap_bits_size, tuple2_at,
};

static BINARY_TO_LIST_CONTINUE_EXPORT: crate::export::ExportStatic =
    crate::export::ExportStatic::new();

/// Initialize `binary_to_list_continue_export`.
// Port of erts/emulator/beam/binary.c:51 (`erts_init_binary`), OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    crate::natives::bif::erts_init_trap_export(
        &BINARY_TO_LIST_CONTINUE_EXPORT,
        "erts_internal",
        "binary_to_list_continue",
        1,
        crate::bif_table::bif!(binary_to_list_continue_1),
    );
}

fn binary_to_list_continue_export() -> &'static arinsal_term::ExportEntry {
    BINARY_TO_LIST_CONTINUE_EXPORT.get()
}

/// `ERTS_B2L_BYTES_PER_REDUCTION`.
const B2L_BYTES_PER_REDUCTION: usize = 256;

/// `CONTEXT_REDS`, `B2L_MIN_EXEC_REDS` and `B2L_RESCHED_REDS`.
const CONTEXT_REDS: usize = crate::process::CONTEXT_REDS as usize;
const B2L_MIN_EXEC_REDS: usize = CONTEXT_REDS / 4;
const B2L_RESCHED_REDS: usize = CONTEXT_REDS / 40;

/// `sizeof(ErtsB2LState)` on a 64-bit build: the magic binary's `orig_size`.
// Port of erts/emulator/beam/binary.c (ErtsB2LState), OTP-29.1.1.
const ERTS_B2L_STATE_SIZE: usize = 40;

/// `ErtsB2LState`. Heap and source pointers are word-sized addresses; GC is disabled
/// while this lives in the magic binary, as in erts (`F_DISABLE_GC`).
// Port of erts/emulator/beam/binary.c:184-193 (ErtsB2LState), OTP-29.1.1.
struct ErtsB2LState {
    res: Term,
    hp: usize,
    bytes: usize,
    size: usize,
    bitoffs: usize,
}

type B2lHolder = TrapContext<ErtsB2LState>;

/// `HAlloc(p, words)`: young heap, else a heap fragment (`erts_heap_alloc`).
// Port of erts/emulator/beam/erl_vm.h:154-162 (HAlloc), OTP-29.1.1.
#[inline(always)]
fn halloc(p: &mut crate::CP<'_>, words: usize) -> *mut u64 {
    p.heap_mut().alloc_halloc(words)
}

/// `term_to_Uint`: a non-negative small or big integer that fits a word.
fn term_to_uint(term: Term) -> Option<usize> {
    match term.as_small() {
        Some(n) => usize::try_from(n).ok(),
        None => arinsal_arith::big::to_u64(term).and_then(|n| usize::try_from(n).ok()),
    }
}

/// `int bump_reds = (size - 1)/ERTS_B2L_BYTES_PER_REDUCTION + 1`.
///
/// Matches C's `Uint` arithmetic narrowed to `int`: when `bitstring_to_list/1` handles a
/// 1..7-bit bitstring (`size == 0` full bytes), `(0usize.wrapping_sub(1) / 256) + 1` is
/// `0x0100_0000_0000_0000`, which truncates to `0i32` as in `binary.c`.
// Port of erts/emulator/beam/binary.c:218,265 (binary_to_list_chunk, binary_to_list), OTP-29.1.1.
#[inline(always)]
fn b2l_bump_reds(size: usize) -> i32 {
    ((size.wrapping_sub(1) / B2L_BYTES_PER_REDUCTION) + 1) as i32
}

/// Cold decision when `size >= reds_left * ERTS_B2L_BYTES_PER_REDUCTION`.
// Port of erts/emulator/beam/binary.c:331-342, OTP-29.1.1.
#[cold]
#[inline(never)]
fn multi_chunk_decision(reds_left: usize, size: usize) -> (usize, bool, bool) {
    if size < B2L_MIN_EXEC_REDS * B2L_BYTES_PER_REDUCTION {
        if reds_left <= B2L_RESCHED_REDS {
            return (reds_left, false, true);
        }
        return (B2L_MIN_EXEC_REDS, true, false);
    }
    (reds_left, false, false)
}

/// One-chunk decision of `binary_to_list_1` / `_3` / `bitstring_to_list_1`.
// Port of erts/emulator/beam/binary.c:329-342, OTP-29.1.1.
#[inline(always)]
fn one_chunk_of(p: &crate::CP<'_>, size: usize) -> (usize, bool, bool) {
    let reds_left = bif_reds_left(p);
    if size < reds_left.saturating_mul(B2L_BYTES_PER_REDUCTION) {
        (reds_left, true, false)
    } else {
        multi_chunk_decision(reds_left, size)
    }
}

/// `integer_to_binary(c_p, num, base)` of an integer `num`: its text in `base` as a new binary,
/// or `THE_NON_VALUE` when a bignum needs more reductions than are left on a normal scheduler
/// (the caller reschedules the BIF on a dirty CPU scheduler).
// Port of erts/emulator/beam/binary.c:82-117 (integer_to_binary), OTP-29.1.1.
#[inline(always)]
fn integer_to_binary(c_p: *mut ProcessHeader, num: Term, base: u32) -> Term {
    if let Some(value) = num.as_small() {
        let mut s = [std::mem::MaybeUninit::uninit(); 128];
        let digits = arinsal_arith::big::sint_to_buf(value, base, &mut s);
        TermBuilder::new(&mut ProcessHeapHandle(crate::CP::bif_p(c_p).heap_mut()))
            .new_binary_from_data(digits)
    } else {
        integer_to_binary_big(c_p, num, base as usize)
    }
}

/// The bignum branch of [`integer_to_binary`].
// Port of erts/emulator/beam/binary.c:94-114 (integer_to_binary, `else` branch), OTP-29.1.1.
#[cold]
#[inline(never)]
fn integer_to_binary_big(c_p: *mut ProcessHeader, num: Term, base: usize) -> Term {
    const DIGITS_PER_RED: usize = 16;
    let p = &mut crate::CP::bif_p(c_p);
    let digits = arinsal_arith::big::big_integer_estimate(num, base);
    if digits / DIGITS_PER_RED > bif_reds_left(p) {
        let sched_type = crate::erts_get_scheduler_data(|esdp| esdp.sched_type)
            .expect("a BIF runs on a scheduler");
        // This could take a very long time, tell the caller to reschedule us to a dirty CPU
        // scheduler if we aren't already on one.
        if sched_type == crate::SchedulerType::Normal {
            return Term::NON_VALUE;
        }
    } else {
        bump_reds(p, (digits / DIGITS_PER_RED) as i32);
    }
    let mut bytes = arinsal_arith::big::TmpBuf::filled(digits, 0_u8);
    let n = arinsal_arith::big::erts_big_to_binary_bytes(num, base, &mut bytes);
    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
        .new_binary_from_data(&bytes[digits - n..])
}

/// `erts_schedule_bif(BIF_P, args, BIF_I, &BIF_TRAP_EXPORT(bif)->info.mfa, bif,
/// ERTS_SCHED_DIRTY_CPU, am_erlang, am_integer_to_binary, N)` of `integer_to_binary_1` /
/// `integer_to_binary_2` after [`integer_to_binary`] returned `THE_NON_VALUE`.
// Port of erts/emulator/beam/binary.c:129-141,166-180 (integer_to_binary_1,
// integer_to_binary_2), OTP-29.1.1.
#[cold]
#[inline(never)]
fn integer_to_binary_schedule<const N: usize>(
    c_p: *mut ProcessHeader,
    args: [Term; N],
    i: ErtsCodePtr,
    bif_number: usize,
    bif: crate::bif_table::Bif,
) -> u64 {
    let mfa = crate::bif_table::trap_export(bif_number).mfa();
    let entry = &crate::bif_table::BIF_TABLE[bif_number];
    crate::natives::bif::erts_schedule_bif(
        c_p,
        args.as_ptr(),
        i,
        mfa,
        bif,
        crate::SchedulerType::DirtyCpu,
        entry.module,
        entry.name,
        N as i32,
    )
}

/// `erlang:integer_to_binary/1`.
// Port of erts/emulator/beam/binary.c:119-145 (integer_to_binary_1), OTP-29.1.1.
pub(crate) extern "C" fn integer_to_binary_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    let [num] = crate::bif_table::bif_args::<1>(reg);
    if !is_integer(num) {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    let res = integer_to_binary(c_p, num, 10);
    if res.is_non_value() {
        return crate::native_hooks::from_raw(integer_to_binary_schedule(
            c_p,
            [num],
            i,
            crate::bif_table::BIF_INTEGER_TO_BINARY_1,
            integer_to_binary_1,
        ));
    }
    crate::native_hooks::from_raw(res.word())
}

/// `erlang:integer_to_binary/2`.
// Port of erts/emulator/beam/binary.c:147-184 (integer_to_binary_2), OTP-29.1.1.
pub(crate) extern "C" fn integer_to_binary_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    let [num, base] = crate::bif_table::bif_args::<2>(reg);
    let Some(base) = base.as_small().filter(|_| is_integer(num)) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    if !(2..=36).contains(&base) {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    let res = integer_to_binary(c_p, num, base as u32);
    if res.is_non_value() {
        return crate::native_hooks::from_raw(integer_to_binary_schedule(
            c_p,
            [num, Term::make_small(base)],
            i,
            crate::bif_table::BIF_INTEGER_TO_BINARY_2,
            integer_to_binary_2,
        ));
    }
    crate::native_hooks::from_raw(res.word())
}

/// `erlang:binary_to_list/1`.
// Port of erts/emulator/beam/binary.c (binary_to_list_1), OTP-29.1.1.
pub(crate) extern "C" fn binary_to_list_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [bin] = crate::bif_table::bif_args::<1>(reg);
    let Some((base, offset, bits)) = arinsal_term::raw::erts_get_bitstring(bin) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    if bits == 0 {
        return crate::native_hooks::from_raw(crate::native_hooks::raw(Term::NIL));
    }
    if bits % 8 != 0 {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    let base = base.wrapping_add(offset / 8);
    let bitoffs = offset % 8;
    let size = bits / 8;
    let (reds_left, one_chunk, yield_now) = one_chunk_of(p, size);
    if yield_now {
        return crate::native_hooks::from_raw(bif_yield(
            p,
            crate::bif_table::BIF_ERLANG_BINARY_TO_LIST_1,
            &[bin],
        ));
    }
    let hp = halloc(p, 2 * size);
    crate::native_hooks::from_raw(binary_to_list(
        c_p,
        i,
        p,
        hp,
        Term::NIL,
        base,
        size,
        bitoffs,
        reds_left,
        one_chunk,
    ))
}

/// `erlang:binary_to_list/3`.
// Port of erts/emulator/beam/binary.c (binary_to_list_3), OTP-29.1.1.
pub(crate) extern "C" fn binary_to_list_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [bin, start_arg, stop_arg] = crate::bif_table::bif_args::<3>(reg);
    let Some((base, offset, bits)) = arinsal_term::raw::erts_get_bitstring(bin) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    let (Some(start), Some(stop)) = (term_to_uint(start_arg), term_to_uint(stop_arg)) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    if bits % 8 != 0 {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    let size = bits / 8;
    if start < 1 || start > size || stop < 1 || stop > size || stop < start {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    if size == 0 {
        return crate::native_hooks::from_raw(crate::native_hooks::raw(Term::NIL));
    }
    let (reds_left, one_chunk, yield_now) = one_chunk_of(p, size);
    if yield_now {
        return crate::native_hooks::from_raw(bif_yield(
            p,
            crate::bif_table::BIF_ERLANG_BINARY_TO_LIST_3,
            &[bin, start_arg, stop_arg],
        ));
    }
    let extracted = stop - start + 1;
    let base = base.wrapping_add(offset / 8).wrapping_add(start - 1);
    let hp = halloc(p, 2 * extracted);
    crate::native_hooks::from_raw(binary_to_list(
        c_p,
        i,
        p,
        hp,
        Term::NIL,
        base,
        extracted,
        offset % 8,
        reds_left,
        one_chunk,
    ))
}

/// `erlang:bitstring_to_list/1`.
// Port of erts/emulator/beam/binary.c (bitstring_to_list_1), OTP-29.1.1.
pub(crate) extern "C" fn bitstring_to_list_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [bin] = crate::bif_table::bif_args::<1>(reg);
    let Some((bytes, offset, size)) = arinsal_term::raw::erts_get_bitstring(bin) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    if size == 0 {
        return crate::native_hooks::from_raw(crate::native_hooks::raw(Term::NIL));
    }
    // One cell per byte, plus one more for the trailing bits if any.
    let cells = size.div_ceil(8);
    let (reds_left, one_chunk, yield_now) = one_chunk_of(p, cells);
    if yield_now {
        return crate::native_hooks::from_raw(bif_yield(
            p,
            crate::bif_table::BIF_ERLANG_BITSTRING_TO_LIST_1,
            &[bin],
        ));
    }
    let last_size = size % 8;
    let (hp, tail) = if last_size == 0 {
        (halloc(p, 2 * cells), Term::NIL)
    } else {
        let mut hp = halloc(p, heap_bits_size(last_size) + 2 * cells);
        let last = arinsal_term::raw::erts_build_heap_sub_bitstring(
            hp as usize,
            bytes as usize,
            offset + size - last_size,
            last_size,
        );
        hp = hp.wrapping_add(heap_bits_size(last_size));
        let tail = cons_at(hp, last, Term::NIL);
        hp = hp.wrapping_add(2);
        (hp, tail)
    };
    crate::native_hooks::from_raw(binary_to_list(
        c_p,
        i,
        p,
        hp,
        tail,
        bytes.wrapping_add(offset / 8),
        size / 8,
        offset % 8,
        reds_left,
        one_chunk,
    ))
}

/// `erlang:split_binary/2`.
// Port of erts/emulator/beam/binary.c (split_binary_2), OTP-29.1.1.
pub(crate) extern "C" fn split_binary_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [bin, at] = crate::bif_table::bif_args::<2>(reg);
    if let (Some(b), Some(split_at)) = (
        arinsal_term::raw::erts_get_bitstring_ref(bin),
        term_to_uint(at),
    ) && split_at <= b.size / 8
    {
        let split_at = split_at * 8;
        let heap_size = erts_extracted_bitstring_size(split_at)
            + erts_extracted_bitstring_size(b.size - split_at)
            + 3;
        let mut hp = halloc(p, heap_size);
        let left = crate::raw::erl_bits::erts_build_sub_bitstring(
            &raw mut hp,
            b.br_flags,
            b.br,
            b.base,
            b.offset as u64,
            split_at as u64,
        );
        let right = crate::raw::erl_bits::erts_build_sub_bitstring(
            &raw mut hp,
            b.br_flags,
            b.br,
            b.base,
            (b.offset + split_at) as u64,
            (b.size - split_at) as u64,
        );
        let tuple = tuple2_at(
            hp,
            arinsal_term::raw::term_from_bits(left),
            arinsal_term::raw::term_from_bits(right),
        );
        return crate::native_hooks::from_raw(crate::native_hooks::raw(tuple));
    }
    crate::native_hooks::from_raw(bif_badarg(c_p))
}

/// `binary_to_list`: the whole list in one chunk, or the first chunk of a trapped fill.
// Port of erts/emulator/beam/binary.c (binary_to_list), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn binary_to_list(
    c_p: *mut ProcessHeader,
    i: ErtsCodePtr,
    p: &mut crate::CP<'_>,
    hp: *mut u64,
    tail: Term,
    bytes: *const u8,
    size: usize,
    bitoffs: usize,
    reds_left: usize,
    one_chunk: bool,
) -> u64 {
    if one_chunk {
        bump_reds(p, b2l_bump_reds(size));
        let res = erts_bin_bytes_to_list(tail, hp as usize, bytes as usize, size, bitoffs);
        return crate::native_hooks::raw(res);
    }
    binary_to_list_trapped(c_p, i, p, hp, tail, bytes, size, bitoffs, reds_left)
}

#[allow(clippy::too_many_arguments)]
#[cold]
#[inline(never)]
fn binary_to_list_trapped(
    c_p: *mut ProcessHeader,
    i: ErtsCodePtr,
    p: &mut crate::CP<'_>,
    hp: *mut u64,
    tail: Term,
    bytes: *const u8,
    size: usize,
    bitoffs: usize,
    reds_left: usize,
) -> u64 {
    let sp = ErtsB2LState {
        res: tail,
        hp: hp as usize,
        bytes: bytes as usize,
        size,
        bitoffs,
    };
    let mref = create_trap_state(p, sp, ERTS_B2L_STATE_SIZE);
    binary_to_list_chunk(c_p, i, p, mref, reds_left, false)
}

/// `erts_internal:binary_to_list_continue/1`.
// Port of erts/emulator/beam/binary.c (binary_to_list_continue), OTP-29.1.1.
pub(crate) extern "C" fn binary_to_list_continue_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [mref] = crate::bif_table::bif_args::<1>(reg);
    let reds_left = bif_reds_left(p);
    crate::native_hooks::from_raw(binary_to_list_chunk(c_p, i, p, mref, reds_left, true))
}

/// `binary_to_list_chunk`: fill the next chunk from the end, then return the list or trap again.
// Port of erts/emulator/beam/binary.c (binary_to_list_chunk), OTP-29.1.1.
fn binary_to_list_chunk(
    c_p: *mut ProcessHeader,
    _i: ErtsCodePtr,
    p: &mut crate::CP<'_>,
    mref: Term,
    reds_left: usize,
    gc_disabled: bool,
) -> u64 {
    let mut size = reds_left
        .saturating_add(1)
        .saturating_mul(B2L_BYTES_PER_REDUCTION);
    let stepped = mref.with_magic_payload_mut::<B2lHolder, _>(|holder| {
        let sp = &mut holder.0;
        if size > sp.size {
            size = sp.size;
        }
        let bytes = (sp.bytes as *const u8).wrapping_add(sp.size - size) as usize;
        bump_reds(p, b2l_bump_reds(size));
        sp.res = erts_bin_bytes_to_list(sp.res, sp.hp, bytes, size, sp.bitoffs);
        sp.size -= size;
        sp.hp = (sp.hp as *mut u64).wrapping_add(2 * size) as usize;
        sp.size == 0
    });
    match stepped {
        Some(false) => {
            if !gc_disabled {
                p.set_gc_enabled(false);
            }
            bif_trap_export(p, binary_to_list_continue_export(), &[mref])
        }
        Some(true) => {
            let value = mref
                .with_magic_payload_mut::<B2lHolder, _>(|holder| holder.0.res)
                .unwrap_or(Term::NIL);
            if gc_disabled && p.erts_set_gc_state_enable() {
                crate::bif_traps::vbump_all_reds(p);
                let undefined = Term::atom(arinsal_term::atoms::UNDEFINED);
                return bif_trap_export(
                    p,
                    crate::natives::bif::bif_return_trap_export(),
                    &[value, undefined],
                );
            }
            crate::native_hooks::raw(value)
        }
        None => bif_badarg(c_p),
    }
}

arinsal_term::magic_payload!(
    B2lHolder => binary_to_list_destructor,
);
