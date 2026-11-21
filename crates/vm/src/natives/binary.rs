//! `binary_to_list/1,3`, `bitstring_to_list/1` and `split_binary/2` of binary.c.
//!
//! Port of erts/emulator/beam/binary.c (binary_to_list_1, binary_to_list_3, binary_to_list,
//! binary_to_list_chunk, binary_to_list_continue, bitstring_to_list_1, split_binary_2),
//! OTP-29.1.1. Each BIF is `bif_table[].f` with `(c_p, reg, I)`. A list too long for the
//! reductions left is filled in chunks from its end: the state (`ErtsB2LState`) lives in a
//! magic binary, collection is disabled while parked, and the BIF `BIF_TRAP1`s to the hidden
//! `erts_internal:binary_to_list_continue/1`.

use crate::bif_traps::TrapContext;
use crate::natives::bif::{bif_badarg, bif_ret, bump_reds, erts_bif_yield};
use crate::natives::erl_bif_lists::{bif_reds_left, bif_trap, create_trap_state};
use arinsal_beamasm::ProcessHeader;
use arinsal_bifs::ProcessHeapHandle;
use arinsal_term::raw::BinRef;
use arinsal_term::{
    Term, TermBuilder, cons_at, erts_bin_bytes_to_list, heap_bits_size, write_heap_bitstring,
};

static BINARY_TO_LIST_CONTINUE_EXPORT: std::sync::OnceLock<arinsal_term::ExportEntry> =
    std::sync::OnceLock::new();

/// Initialize `binary_to_list_continue_export`.
// Port of erts/emulator/beam/binary.c:51 (`erts_init_binary`), OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    crate::bif_traps::init_hidden_export(
        &BINARY_TO_LIST_CONTINUE_EXPORT,
        "erts_internal",
        "binary_to_list_continue",
        1,
        crate::bif_table::bif!(binary_to_list_continue_1),
    );
}

fn binary_to_list_continue_export() -> &'static arinsal_term::ExportEntry {
    BINARY_TO_LIST_CONTINUE_EXPORT
        .get()
        .expect("binary_to_list_continue_export initialized by erl_init")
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
fn halloc(process: &mut crate::Process, words: usize) -> *mut u64 {
    process.heap.alloc_halloc(words)
}

/// `term_to_Uint`: a non-negative small or big integer that fits a word.
fn term_to_uint(term: Term) -> Option<usize> {
    match term.as_small() {
        Some(n) => usize::try_from(n).ok(),
        None => arinsal_term::raw::big_value(term).and_then(|n| usize::try_from(n).ok()),
    }
}

/// `int bump_reds = (size - 1)/ERTS_B2L_BYTES_PER_REDUCTION + 1`.
#[inline(always)]
fn b2l_bump_reds(size: usize) -> i32 {
    ((size.wrapping_sub(1) / B2L_BYTES_PER_REDUCTION) + 1) as i32
}

/// One-chunk decision of `binary_to_list_1` / `_3` / `bitstring_to_list_1`.
// Port of erts/emulator/beam/binary.c:329-341, OTP-29.1.1.
fn one_chunk_of(process: &crate::Process, size: usize) -> (usize, bool, bool) {
    let mut reds_left = bif_reds_left(process);
    let mut one_chunk = size < reds_left.saturating_mul(B2L_BYTES_PER_REDUCTION);
    let mut yield_now = false;
    if !one_chunk && size < B2L_MIN_EXEC_REDS * B2L_BYTES_PER_REDUCTION {
        if reds_left <= B2L_RESCHED_REDS {
            yield_now = true;
        } else {
            one_chunk = true;
            reds_left = B2L_MIN_EXEC_REDS;
        }
    }
    (reds_left, one_chunk, yield_now)
}

/// `erlang:binary_to_list/1`.
// Port of erts/emulator/beam/binary.c (binary_to_list_1), OTP-29.1.1.
pub(crate) extern "C" fn binary_to_list_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    let [bin] = crate::bif_table::bif_args::<1>(reg);
    let Ok(view) = BinRef::try_from(bin) else {
        return bif_badarg(c_p);
    };
    let offset = view.start_bit();
    let bits = view.bit_len();
    if bits == 0 {
        return crate::native_hooks::raw(Term::NIL);
    }
    if bits % 8 != 0 {
        return bif_badarg(c_p);
    }
    let base = view.window().as_ptr().wrapping_add(offset / 8);
    let bitoffs = offset % 8;
    let size = bits / 8;
    let (reds_left, one_chunk, yield_now) = one_chunk_of(process, size);
    if yield_now {
        return bif_ret(
            c_p,
            i,
            Err(erts_bif_yield(
                process,
                crate::bif_table::BIF_ERLANG_BINARY_TO_LIST_1,
                &[bin],
            )),
        );
    }
    let hp = halloc(process, 2 * size);
    binary_to_list(
        c_p,
        i,
        process,
        hp,
        Term::NIL,
        base,
        size,
        bitoffs,
        reds_left,
        one_chunk,
    )
}

/// `erlang:binary_to_list/3`.
// Port of erts/emulator/beam/binary.c (binary_to_list_3), OTP-29.1.1.
pub(crate) extern "C" fn binary_to_list_3(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    let [bin, start_arg, stop_arg] = crate::bif_table::bif_args::<3>(reg);
    let Ok(view) = BinRef::try_from(bin) else {
        return bif_badarg(c_p);
    };
    let offset = view.start_bit();
    let bits = view.bit_len();
    let base = view.window().as_ptr();
    let (Some(start), Some(stop)) = (term_to_uint(start_arg), term_to_uint(stop_arg)) else {
        return bif_badarg(c_p);
    };
    if bits % 8 != 0 {
        return bif_badarg(c_p);
    }
    let size = bits / 8;
    if start < 1 || start > size || stop < 1 || stop > size || stop < start {
        return bif_badarg(c_p);
    }
    if size == 0 {
        return crate::native_hooks::raw(Term::NIL);
    }
    let (reds_left, one_chunk, yield_now) = one_chunk_of(process, size);
    if yield_now {
        return bif_ret(
            c_p,
            i,
            Err(erts_bif_yield(
                process,
                crate::bif_table::BIF_ERLANG_BINARY_TO_LIST_3,
                &[bin, start_arg, stop_arg],
            )),
        );
    }
    let extracted = stop - start + 1;
    let base = base.wrapping_add(offset / 8).wrapping_add(start - 1);
    let hp = halloc(process, 2 * extracted);
    binary_to_list(
        c_p,
        i,
        process,
        hp,
        Term::NIL,
        base,
        extracted,
        offset % 8,
        reds_left,
        one_chunk,
    )
}

/// `erlang:bitstring_to_list/1`.
// Port of erts/emulator/beam/binary.c (bitstring_to_list_1), OTP-29.1.1.
pub(crate) extern "C" fn bitstring_to_list_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    let [bin] = crate::bif_table::bif_args::<1>(reg);
    let Ok(view) = BinRef::try_from(bin) else {
        return bif_badarg(c_p);
    };
    let base = view.window().as_ptr();
    let offset = view.start_bit();
    let bits = view.bit_len();
    if bits == 0 {
        return crate::native_hooks::raw(Term::NIL);
    }
    let cells = bits.div_ceil(8);
    let (reds_left, one_chunk, yield_now) = one_chunk_of(process, cells);
    if yield_now {
        return bif_ret(
            c_p,
            i,
            Err(erts_bif_yield(
                process,
                crate::bif_table::BIF_ERLANG_BITSTRING_TO_LIST_1,
                &[bin],
            )),
        );
    }
    let tail_bits = bits % 8;
    let (hp, tail) = if tail_bits == 0 {
        (halloc(process, 2 * cells), Term::NIL)
    } else {
        let mut hp = halloc(process, heap_bits_size(tail_bits) + 2 * cells);
        let last = write_heap_bitstring(hp, view.window(), offset + bits - tail_bits, tail_bits);
        hp = hp.wrapping_add(heap_bits_size(tail_bits));
        let tail = cons_at(hp, last, Term::NIL);
        hp = hp.wrapping_add(2);
        (hp, tail)
    };
    binary_to_list(
        c_p,
        i,
        process,
        hp,
        tail,
        base.wrapping_add(offset / 8),
        bits / 8,
        offset % 8,
        reds_left,
        one_chunk,
    )
}

/// `erlang:split_binary/2`.
// Port of erts/emulator/beam/binary.c (split_binary_2), OTP-29.1.1.
pub(crate) extern "C" fn split_binary_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    let [bin, at] = crate::bif_table::bif_args::<2>(reg);
    let (Ok(view), Some(split_at)) = (
        BinRef::try_from(bin),
        at.as_small().and_then(|n| usize::try_from(n).ok()),
    ) else {
        return bif_badarg(c_p);
    };
    let size = view.bit_len();
    if split_at > size / 8 {
        return bif_badarg(c_p);
    }
    let split_bits = split_at * 8;
    let mut heap = ProcessHeapHandle(&mut process.heap);
    let mut builder = TermBuilder::new(&mut heap);
    // `erts_build_sub_bitstring`: a binary whose size is not a whole number of bytes keeps
    // its trailing bits in the right part.
    let aligned = size.is_multiple_of(8);
    let sub = |builder: &mut TermBuilder<'_, _>, start: usize, bits: usize| {
        if aligned {
            builder.sub_binary_bif(bin, start, bits)
        } else {
            builder.sub_binary(bin, start, bits)
        }
    };
    let built = sub(&mut builder, 0, split_bits)
        .and_then(|left| {
            sub(&mut builder, split_bits, size - split_bits).map(|right| (left, right))
        })
        .and_then(|(left, right)| builder.tuple(&[left, right]));
    match built {
        Ok(tuple) => crate::native_hooks::raw(tuple),
        Err(_) => bif_ret(c_p, i, Err(system_limit())),
    }
}

/// `binary_to_list`: the whole list in one chunk, or the first chunk of a trapped fill.
// Port of erts/emulator/beam/binary.c (binary_to_list), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn binary_to_list(
    c_p: *mut ProcessHeader,
    i: u64,
    process: &mut crate::Process,
    hp: *mut u64,
    tail: Term,
    bytes: *const u8,
    size: usize,
    bitoffs: usize,
    reds_left: usize,
    one_chunk: bool,
) -> u64 {
    if one_chunk {
        bump_reds(process, b2l_bump_reds(size));
        let res = erts_bin_bytes_to_list(tail, hp as usize, bytes as usize, size, bitoffs);
        return crate::native_hooks::raw(res);
    }
    let sp = ErtsB2LState {
        res: tail,
        hp: hp as usize,
        bytes: bytes as usize,
        size,
        bitoffs,
    };
    match create_trap_state(process, sp, ERTS_B2L_STATE_SIZE) {
        Ok(mref) => binary_to_list_chunk(c_p, i, process, mref, reds_left, false),
        Err(error) => bif_ret(c_p, i, Err(error)),
    }
}

/// `erts_internal:binary_to_list_continue/1`.
// Port of erts/emulator/beam/binary.c (binary_to_list_continue), OTP-29.1.1.
pub(crate) extern "C" fn binary_to_list_continue_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    let [mref] = crate::bif_table::bif_args::<1>(reg);
    let reds_left = bif_reds_left(process);
    binary_to_list_chunk(c_p, i, process, mref, reds_left, true)
}

/// `binary_to_list_chunk`: fill the next chunk from the end, then return the list or trap again.
// Port of erts/emulator/beam/binary.c (binary_to_list_chunk), OTP-29.1.1.
fn binary_to_list_chunk(
    c_p: *mut ProcessHeader,
    i: u64,
    process: &mut crate::Process,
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
        bump_reds(process, b2l_bump_reds(size));
        sp.res = erts_bin_bytes_to_list(sp.res, sp.hp, bytes, size, sp.bitoffs);
        sp.size -= size;
        sp.hp = (sp.hp as *mut u64).wrapping_add(2 * size) as usize;
        sp.size == 0
    });
    match stepped {
        Some(false) => {
            if !gc_disabled {
                process.set_gc_enabled(false);
            }
            let trap = bif_trap(binary_to_list_continue_export(), vec![mref]);
            bif_ret(c_p, i, Err(trap))
        }
        Some(true) => {
            let value = mref
                .with_magic_payload_mut::<B2lHolder, _>(|holder| holder.0.res)
                .unwrap_or(Term::NIL);
            if gc_disabled && process.erts_set_gc_state_enable() {
                crate::bif_traps::vbump_all_reds(process);
                let undefined = Term::atom(arinsal_term::atoms::UNDEFINED);
                let trap = bif_trap(
                    crate::natives::sys::bif_return_trap_export(),
                    vec![value, undefined],
                );
                return bif_ret(c_p, i, Err(trap));
            }
            crate::native_hooks::raw(value)
        }
        None => bif_ret(c_p, i, Err(crate::natives::bif::badarg())),
    }
}

fn system_limit() -> crate::VmError {
    crate::VmError::Trap(crate::exceptions::Trap::error(Term::atom(
        arinsal_term::atoms::SYSTEM_LIMIT,
    )))
}

arinsal_term::magic_payload!(
    B2lHolder => binary_to_list_destructor,
);
