//! Pointer access for OTP's bit construction helpers.
// Port of erts/emulator/beam/erl_bits.c, erl_bits.h, and jit/beam_jit_common.cpp,
// OTP-29.1.1.

use arinsal_alloc::raw::BinaryView;
use arinsal_alloc::typed::BinaryBlock;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::raw::BinRef;
use arinsal_term::{HeapAlloc, Term, TermBuilder};

mod fmt;

const ERTS_ON_HEAP_BITS_LIMIT: usize = 64 * 8;
/// Heap bitstring subtag after masking out the shared sub-bitstring bit.
pub(crate) const ERTS_HEAP_BITS_TAG: u64 = 0x20;
/// Header bits inspected by `is_bitstring_header` in `erl_term.h`.
pub(crate) const ERTS_BITSTRING_HEADER_MASK: u64 = 63 & !4;
const ERTS_SUB_BITS_HEADER: u64 = (4 << 6) | 0x24;
const ERTS_HEADER_BIN_REF: u64 = (2 << 6) | 0x28;
const ERTS_BOXED_TAG: u64 = 2;
const ERTS_SUB_BITS_FLAG_MUTABLE: u64 = 1 << 0;
const ERTS_SUB_BITS_FLAG_VOLATILE: u64 = 1 << 1;
const ERTS_SUB_BITS_FLAG_MASK: u64 = ERTS_SUB_BITS_FLAG_MUTABLE | ERTS_SUB_BITS_FLAG_VOLATILE;
const ERTS_SUB_BITS_FLAGS_WRITABLE: u64 = ERTS_SUB_BITS_FLAG_MUTABLE | ERTS_SUB_BITS_FLAG_VOLATILE;
const ERTS_BINARY_FLAG_WRITABLE: u64 = 1 << 2;
const ERTS_BINARY_FLAG_ACTIVE_WRITER: u64 = 1 << 3;
const ERTS_BINARY_HEADER_WORDS: usize = 4;

/// Extract a bitstring from the current match and advance its start.
// Port of erts/emulator/beam/erl_bits.c:401 (erts_bs_get_binary_2), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_bs_get_binary_2(p: *mut ProcessHeader, num_bits: u64, sb: *mut u64) -> Term {
    // SAFETY: the JIT passed a live match context, reserved the result words and
    // synchronized HTOP. The running process owns the heap and context.
    unsafe {
        let start = sb.add(2).read();
        let end = sb.add(3).read();
        if end - start < num_bits {
            return Term::NON_VALUE;
        }
        let origin = sb.add(4).read();
        let base = sb.add(1).read() & !ERTS_SUB_BITS_FLAG_MASK;
        let result = arinsal_term::raw::erts_build_sub_bitstring(
            &mut (*p).htop,
            origin & 3,
            (origin & !3) as *const u64,
            base as *const u8,
            start as usize,
            num_bits as usize,
        );
        sb.add(2).write(start + num_bits);
        result
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsBsGetBinary2Fn = erts_bs_get_binary_2;

/// `NBYTES` in erts/emulator/beam/erl_bits.h:27, OTP-29.1.1.
fn nbytes(bits: u64) -> u64 {
    bits.wrapping_add(7) >> 3
}

/// `GROW_PROC_BIN_SIZE` in erts/emulator/beam/erl_bits.c:72, OTP-29.1.1.
fn grow_proc_bin_size(size: usize) -> usize {
    if size > (1 << 24) {
        (1.2 * size as f64) as usize
    } else {
        size.wrapping_mul(2)
    }
}

/// Uses the two-word `ErlBitsState` supplied by BeamAsm.
fn with_state<R>(state: *mut u64, body: impl FnOnce(&mut [u64; 2]) -> R) -> Option<R> {
    if state.is_null() || !(state as usize).is_multiple_of(core::mem::align_of::<u64>()) {
        return None;
    }
    // SAFETY: `ErlBitsState` is two aligned words owned by the current scheduler; the C helper
    // ABI supplies that live state for the duration of this call.
    Some(body(unsafe { &mut *state.cast::<[u64; 2]>() }))
}

fn with_destination<R>(
    state: &mut [u64; 2],
    end_bits: usize,
    body: impl FnOnce(&mut [u8]) -> R,
) -> Option<R> {
    let bytes = end_bits.div_ceil(8);
    if bytes == 0 {
        return Some(body(&mut []));
    }
    let address = usize::try_from(state[0]).ok()?;
    if address == 0 {
        return None;
    }
    // SAFETY: BeamAsm allocated the current bitstring before these field helpers; `end_bits`
    // is the current cursor plus the validated field size, within that allocation.
    Some(body(unsafe {
        std::slice::from_raw_parts_mut(address as *mut u8, bytes)
    }))
}

fn charge_binary_reductions(p: &mut crate::CP<'_>, bits: usize) {
    let reductions = (bits / (8 * 1024)).min(i32::MAX as usize) as i32;
    crate::natives::bif::bump_reds(p, reductions);
}

/// The body of `erts_bs_put_integer_be` / `erts_bs_put_integer_le`: format `arg` at
/// `EBS->erts_bin_offset` and advance it; 0 when `arg` is not an integer.
// Port of erts/emulator/beam/erl_bits.c:926-1156 (erts_bs_put_integer_be,
// erts_bs_put_integer_le), OTP-29.1.1.
#[inline(always)]
fn put_integer(ebs: *mut u64, arg: Term, num_bits: u64, little: bool) -> i32 {
    if num_bits == 0 {
        return i32::from(arg.as_small().is_some() || arg.bignum_digit_count().is_some());
    }
    let num_bits = num_bits as usize;
    with_state(ebs, |state| {
        let bin_offset = state[1] as usize;
        let end = bin_offset.checked_add(num_bits)?;
        let put = with_destination(state, end, |dst| {
            fmt::put_integer(
                &mut dst[bin_offset / 8..],
                bin_offset & 7,
                arg,
                num_bits,
                little,
            )
        })?;
        if put {
            state[1] = end as u64;
        }
        Some(i32::from(put))
    })
    .flatten()
    .unwrap_or(0)
}

/// `erts_bs_put_integer_be`: write the integer and advance `ErlBitsState` on success.
// Port of erts/emulator/beam/erl_bits.c:926-1030 (erts_bs_put_integer_be), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_bs_put_integer_be(ebs: *mut u64, value: Term, num_bits: u64) -> i32 {
    put_integer(ebs, value, num_bits, false)
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsBsPutIntegerBeFn =
    erts_bs_put_integer_be;

/// `erts_bs_put_integer_le`: write the integer and advance `ErlBitsState` on success.
// Port of erts/emulator/beam/erl_bits.c:1031-1156 (erts_bs_put_integer_le), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_bs_put_integer_le(ebs: *mut u64, value: Term, num_bits: u64) -> i32 {
    put_integer(ebs, value, num_bits, true)
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsBsPutIntegerLeFn =
    erts_bs_put_integer_le;

/// `erts_bs_put_utf16`: encode one scalar in the current destination byte order.
// Port of erts/emulator/beam/erl_bits.c:1222-1280 (erts_bs_put_utf16), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_bs_put_utf16(ebs: *mut u64, value: Term, flags: u64) -> i32 {
    let Some(val) = value.as_small() else {
        return 0;
    };
    let val = val as u64;
    if val > 0x10FFFF || (0xD800..=0xDFFF).contains(&val) {
        return 0;
    }
    let little = flags & 2 != 0;
    let encode = |dst: &mut [u8]| {
        if val < 0x10000 {
            let w = (val as u16).to_be_bytes();
            dst[..2].copy_from_slice(&if little { [w[1], w[0]] } else { w });
        } else {
            let val = val - 0x10000;
            let w1 = (0xD800 | (val >> 10)) as u16;
            let w2 = (0xDC00 | (val & 0x3FF)) as u16;
            let (w1, w2) = if little {
                (w1.to_le_bytes(), w2.to_le_bytes())
            } else {
                (w1.to_be_bytes(), w2.to_be_bytes())
            };
            dst[..4].copy_from_slice(&[w1[0], w1[1], w2[0], w2[1]]);
        }
    };
    let num_bits = if val < 0x10000 { 16 } else { 32 };
    with_state(ebs, |state| {
        let bin_offset = state[1] as usize;
        let end = bin_offset.checked_add(num_bits)?;
        with_destination(state, end, |dst| {
            if bin_offset & 7 == 0 {
                // We can write directly into the destination binary.
                encode(&mut dst[bin_offset / 8..]);
            } else {
                // Unaligned destination binary: a temporary buffer, then copy the bits.
                let mut tmp_buf = [0u8; 4];
                encode(&mut tmp_buf);
                arinsal_term::erl_bits::copy_binary_to_buffer(
                    dst, bin_offset, &tmp_buf, 0, num_bits,
                )
                .ok()?;
            }
            Some(())
        })??;
        state[1] = end as u64;
        Some(1)
    })
    .flatten()
    .unwrap_or(0)
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsBsPutUtf16Fn = erts_bs_put_utf16;

/// `copy_binary_to_buffer` of `num_bits` from `source` at `EBS->erts_bin_offset`, then advance
/// the offset: the shared body of the binary put helpers.
// Port of erts/emulator/beam/erl_bits.c:1285-1332 (erts_bs_put_binary, erts_bs_put_binary_all)
// and jit/beam_jit_common.cpp:1043-1057 (beam_jit_bs_put_binary_all), OTP-29.1.1.
#[inline(always)]
fn put_bits(ebs: *mut u64, source: BinRef<'_>, num_bits: usize) -> Option<()> {
    with_state(ebs, |state| {
        let offset = state[1] as usize;
        // SAFETY: `erts_current_bin` (state[0]) is the bitstring BeamAsm's
        // `beam_jit_bs_init_bits` allocated for the whole construction: the size pass sized it
        // for every segment, so `offset + num_bits` lies within it, and the prefix up to
        // `offset` is initialized. `source` is a live bitstring of at least `num_bits` bits
        // from `start_bit` (the callers' size checks), disjoint from the fresh destination.
        // `copy_binary_to_buffer` touches neither buffer for an empty source.
        unsafe {
            arinsal_term::raw::copy_binary_to_buffer_raw(
                state[0] as *mut u8,
                offset,
                source.window().as_ptr(),
                source.start_bit(),
                num_bits,
            )
        };
        state[1] = (offset + num_bits) as u64;
    })
}

/// `erts_bs_put_binary`: copy the requested range, set `fvalue` on type/size failure, and charge
/// the reductions for bits copied.
// Port of erts/emulator/beam/erl_bits.c:1285-1310 (erts_bs_put_binary), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_bs_put_binary(
    ebs: *mut u64,
    c_p: *mut ProcessHeader,
    value: Term,
    num_bits: u64,
) -> i32 {
    let p = &mut crate::CP::bif_p(c_p);
    let Ok(source) = BinRef::try_from(value) else {
        p.heap_mut().abi.exc.fvalue = value;
        return 0;
    };
    let num_bits = num_bits as usize;
    if num_bits > source.bit_len() {
        p.heap_mut().abi.exc.fvalue = value;
        return 0;
    }
    if put_bits(ebs, source, num_bits).is_none() {
        p.heap_mut().abi.exc.fvalue = value;
        return 0;
    }
    charge_binary_reductions(p, num_bits);
    1
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsBsPutBinaryFn = erts_bs_put_binary;

/// `erts_bs_put_binary_all`: validate its unit, copy the full bitstring, and charge reductions.
// Port of erts/emulator/beam/erl_bits.c:1311-1332 (erts_bs_put_binary_all), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_bs_put_binary_all(
    ebs: *mut u64,
    c_p: *mut ProcessHeader,
    value: Term,
    unit: u64,
) -> i32 {
    let p = &mut crate::CP::bif_p(c_p);
    // The preceding size calculation guarantees a bitstring (erts ASSERTs it).
    let Ok(source) = BinRef::try_from(value) else {
        p.heap_mut().abi.exc.fvalue = value;
        return 0;
    };
    let size = source.bit_len();
    if unit != 1 && !(size as u64).is_multiple_of(unit) {
        p.heap_mut().abi.exc.fvalue = value;
        return 0;
    }
    if put_bits(ebs, source, size).is_none() {
        p.heap_mut().abi.exc.fvalue = value;
        return 0;
    }
    charge_binary_reductions(p, size);
    1
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsBsPutBinaryAllFn =
    erts_bs_put_binary_all;

/// BeamAsm's already-validated full-bitstring copy.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:1043-1057 (beam_jit_bs_put_binary_all),
// OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn beam_jit_bs_put_binary_all(ebs: *mut u64, c_p: *mut ProcessHeader, value: Term) {
    let p = &mut crate::CP::bif_p(c_p);
    let Ok(source) = BinRef::try_from(value) else {
        return;
    };
    let size = source.bit_len();
    if put_bits(ebs, source, size).is_some() {
        charge_binary_reductions(p, size);
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::BeamJitBsPutBinaryAllFn =
    beam_jit_bs_put_binary_all;

/// The low bytes of a little-endian float image in an eight-byte buffer.
fn widen<const N: usize>(bytes: [u8; N]) -> [u8; 8] {
    let mut out = [0u8; 8];
    out[..N].copy_from_slice(&bytes);
    out
}

/// `erts_bs_put_float`: write a float and preserve its specific fvalue failure.
// Port of erts/emulator/beam/erl_bits.c:1341-1637 (erts_bs_put_float), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_bs_put_float(
    ebs: *mut u64,
    c_p: *mut ProcessHeader,
    value: Term,
    num_bits: u64,
    flags: i32,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    // `big_to_double(arg, &f64) < 0` is `no_float`; anything but a number is `type`.
    let double = |arg: Term| -> Result<f64, &'static str> {
        if let Some(f) = arg.float_value() {
            Ok(f)
        } else if let Some(i) = arg.as_small() {
            Ok(i as f64)
        } else if arg.bignum_digit_count().is_some() {
            arinsal_arith::big::to_double(arg).ok_or("no_float")
        } else {
            Err("type")
        }
    };
    // The value's bytes in machine (little-endian) order.
    let converted = match num_bits {
        64 => double(value).map(f64::to_le_bytes),
        // `(float) signed_val(arg)` for a small, else `(float)` of the double.
        32 => match value.as_small() {
            Some(i) => Ok(i as f32),
            None => double(value).map(|f| f as f32),
        }
        .map(|f| widen(f.to_le_bytes())),
        16 => double(value).map(|f| widen(arinsal_bits::f64_to_f16(f).to_le_bytes())),
        _ => {
            p.heap_mut().abi.exc.fvalue = crate::atom_cache::put("invalid");
            return Term::small(num_bits as i64).unwrap_or(Term::NON_VALUE);
        }
    };
    let mut bytes = match converted {
        Ok(bytes) => bytes,
        Err(reason) => {
            p.heap_mut().abi.exc.fvalue = crate::atom_cache::put(reason);
            return value;
        }
    };
    let num_bits = num_bits as usize;
    let bytes = &mut bytes[..num_bits / 8];
    // `BIT_IS_MACHINE_ENDIAN(flags)`; otherwise the bytes are reversed into `tmp_buf`.
    if flags & 2 == 0 {
        bytes.reverse();
    }
    let put = with_state(ebs, |state| {
        let bin_offset = state[1] as usize;
        let end = bin_offset.checked_add(num_bits)?;
        with_destination(state, end, |dst| {
            arinsal_term::erl_bits::copy_binary_to_buffer(dst, bin_offset, bytes, 0, num_bits).ok()
        })??;
        state[1] = end as u64;
        Some(())
    })
    .flatten();
    match put {
        Some(()) => Term::NON_VALUE,
        None => value,
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsBsPutFloatFn = erts_bs_put_float;

/// `erts_bs_put_string`: copy literal bytes at the current bit offset.
// Port of erts/emulator/beam/erl_bits.c:1641-1656 (erts_bs_put_string), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_bs_put_string(ebs: *mut u64, source: *const u8, num_bytes: u64) {
    let num_bits = num_bytes as usize * 8;
    let _ = with_state(ebs, |state| {
        let offset = state[1] as usize;
        // SAFETY: the module string table owns `num_bytes` bytes at `source` for this generated
        // call, and `erts_current_bin` (state[0]) was sized by the construction's size pass to
        // hold them at `offset`, with the prefix up to `offset` initialized.
        unsafe {
            arinsal_term::raw::copy_binary_to_buffer_raw(
                state[0] as *mut u8,
                offset,
                source,
                0,
                num_bits,
            )
        };
        state[1] = (offset + num_bits) as u64;
    });
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsBsPutStringFn = erts_bs_put_string;

const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsBsStartMatch3Fn =
    arinsal_term::raw::erts_bs_start_match_3;

fn set_bs_append_error(p: &mut crate::CP<'_>, detail: &str, reason: &str) {
    p.heap_mut().abi.exc.freason = match reason {
        "system_limit" => arinsal_beamasm::exc::EXC_SYSTEM_LIMIT,
        _ => arinsal_beamasm::exc::EXC_BADARG,
    };
    p.heap_mut().abi.exc.fvalue = crate::atom_cache::put(detail);
}

/// `erts_bs_append_checked` uses the scheduler bit state associated with `reg`.
// Port of erts/emulator/beam/erl_bits.c:1725-1917 (erts_bs_append_checked), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_bs_append_checked(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    live: u64,
    build_size_in_bits: u64,
    extra_words: u64,
    unit: u64,
) -> Term {
    let registers = crate::proc_create::raw::registers_at(reg.cast());
    {
        let p = &mut crate::CP::bif_p(c_p);
        let ebs = &mut registers.erl_bits_state;
        let x = &mut registers.x_reg_array;
        let build_size_in_bits = build_size_in_bits as usize;
        let unit = unit as usize;
        let live = live as usize;
        let extra_words = extra_words as usize;
        arinsal_term::validate::check_heap_bits_if_active(p.heap(), "bs_append_checked entry");
        let source = x[live];
        let Some(header) = source
            .header()
            .filter(|header| header & ERTS_BITSTRING_HEADER_MASK == ERTS_HEAP_BITS_TAG)
        else {
            set_bs_append_error(p, "type", "badarg");
            return Term::NON_VALUE;
        };

        let writable = if header == ERTS_SUB_BITS_HEADER {
            // SAFETY: the exact header proves the SUB_BITS layout. The writable flags are set
            // only on a process-owned sub-bits whose original is a BinRef to an ordinary Binary.
            unsafe {
                let sub_bits = source.raw_ptr().cast_mut();
                let flags = *sub_bits.add(1);
                if flags & ERTS_SUB_BITS_FLAG_MASK == ERTS_SUB_BITS_FLAGS_WRITABLE {
                    let original = *sub_bits.add(4).cast::<Term>();
                    let bin_ref = original.raw_ptr().cast_mut();
                    debug_assert_eq!(*bin_ref, ERTS_HEADER_BIN_REF);
                    let binary = *bin_ref.add(1) as *mut u64;
                    (*binary & ERTS_BINARY_FLAG_WRITABLE != 0)
                        .then_some((sub_bits, original, bin_ref, binary))
                } else {
                    None
                }
            }
        } else {
            None
        };
        if let Some((sub_bits, original, bin_ref, mut binary)) = writable {
            // SAFETY: the live writable bitstring starts at the aligned Binary payload.
            let position = unsafe {
                debug_assert_eq!(*sub_bits.add(2), 0);
                *sub_bits.add(3) as usize
            };
            if unit > 1
                && !(if unit == 8 {
                    position & 7 == 0
                } else {
                    position.is_multiple_of(unit)
                })
            {
                set_bs_append_error(p, "unit", "badarg");
                return Term::NON_VALUE;
            }

            if build_size_in_bits == 0 {
                if p.heap_mut().reserve_native_halloc(0, extra_words).is_none() {
                    p.erts_garbage_collect(extra_words, &mut x[..live + 1]);
                    if p.process().erts_c_p_state_exiting() {
                        return Term::NON_VALUE;
                    }
                }
                *ebs = [0, 5];
                return x[live];
            }

            let Some(new_bits) = position.checked_add(build_size_in_bits) else {
                set_bs_append_error(p, "size", "system_limit");
                return Term::NON_VALUE;
            };
            let new_len = new_bits.div_ceil(8);

            // Port of erl_bits.c (`erts_bs_append_checked`): clear the prior writer and
            // account the new visible size before any binary growth.
            // SAFETY: The live checked SUB_BITS remains stationary until HAlloc. This clears
            // its mutable bit while preserving the old payload pointer and volatile bit.
            unsafe {
                let word = *sub_bits.add(1);
                *sub_bits.add(1) = word & !ERTS_SUB_BITS_FLAG_MUTABLE;
            }
            p.heap_mut().update_writable_binary_overhead_at(
                source,
                bin_ref as usize,
                position,
                new_bits,
            );
            // SAFETY: the process owns the writable Binary. No other owner can change its
            // flags or capacity, and it has yet to be reallocated.
            let old_capacity = unsafe {
                *binary |= ERTS_BINARY_FLAG_ACTIVE_WRITER;
                *binary.add(3) as usize
            };
            if new_len > old_capacity {
                // SAFETY: the BinRef retains the live Binary until reallocation.
                let view = unsafe { BinaryView::from_header(binary) };
                let mut allocation = BinaryBlock::borrow_from_view(view);
                let new_size = grow_proc_bin_size(new_len);
                allocation.realloc(new_size);
                binary = allocation.header_ptr().cast_mut();
                // SAFETY: `bin_ref` is the live BinRef that owns this uniquely writable
                // allocation; realloc completed before this pointer is published.
                unsafe { *bin_ref.add(1) = binary as u64 };
                charge_binary_reductions(p, position);
            }
            // SAFETY: binary points to the BinRef's live, uniquely writable allocation.
            unsafe { *binary.add(1) = new_len as u64 };
            let data_address = binary.wrapping_add(ERTS_BINARY_HEADER_WORDS) as usize;

            *ebs = [data_address as u64, position as u64];
            x[live] = original;
            let used_words = 5usize;
            let heap_need = used_words.wrapping_add(extra_words);
            let reservation = match p.heap_mut().reserve_native_halloc(used_words, extra_words) {
                Some(reservation) => reservation,
                None => {
                    p.erts_garbage_collect(heap_need, &mut x[..live + 1]);
                    if p.process().erts_c_p_state_exiting() {
                        return Term::NON_VALUE;
                    }
                    p.heap_mut()
                        .reserve_native_halloc(used_words, extra_words)
                        .expect("GC leaves the requested HeapWordsLeft reservation")
                }
            };
            let owner = x[live];
            let term = reservation
                .allocate()
                .writable_sub_bitstring(owner, data_address, new_bits);
            arinsal_term::validate::check_heap_bits_if_active(
                p.heap(),
                "bs_append_checked writable exit",
            );
            term
        } else {
            let reservation = match p.heap_mut().reserve_native_halloc(8, extra_words) {
                Some(reservation) => Some(reservation),
                None => {
                    let fresh_request = 8_usize.wrapping_add(extra_words);
                    p.erts_garbage_collect(fresh_request, &mut x[..live + 1]);
                    if p.process().erts_c_p_state_exiting() {
                        return Term::NON_VALUE;
                    }
                    None
                }
            };
            let source = x[live];
            if build_size_in_bits == 0 {
                let bits = arinsal_term::raw::BinRef::try_from(source)
                    .map(arinsal_term::raw::BinRef::bit_len)
                    .unwrap_or(0);
                if unit > 1 && !bits.is_multiple_of(unit) {
                    set_bs_append_error(p, "unit", "badarg");
                    return Term::NON_VALUE;
                }
                *ebs = [0, 5];
                return source;
            }
            let reservation = match reservation {
                Some(reservation) => reservation,
                None => p
                    .heap_mut()
                    .reserve_native_halloc(8, extra_words)
                    .expect("GC leaves the requested HeapWordsLeft reservation"),
            };
            match TermBuilder::<arinsal_term::ProcessHeap>::append_nonwritable(
                reservation,
                source,
                build_size_in_bits,
                unit,
            ) {
                Ok((term, data_address, offset_bits)) => {
                    *ebs = [data_address as u64, offset_bits as u64];
                    charge_binary_reductions(p, offset_bits);
                    term
                }
                Err(error) => {
                    let (detail, reason) = if error == arinsal_term::TermError::SystemLimit {
                        ("size", "system_limit")
                    } else if unit > 1 {
                        ("unit", "badarg")
                    } else {
                        ("type", "badarg")
                    };
                    set_bs_append_error(p, detail, reason);
                    Term::NON_VALUE
                }
            }
        }
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsBsAppendCheckedFn =
    erts_bs_append_checked;

/// Private append of `extra_bits` into the unique writable `bin`.
///
/// Cannot fail on this 64-bit BeamAsm path: the size was validated by the caller,
/// `HeapFragOnlyAlloc` and `erts_bin_realloc` never return failure to the caller.
// Port of erts/emulator/beam/erl_bits.c:1928-2017 (`erts_bs_private_append_checked`), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_bs_private_append_checked(
    ebs: *mut u64,
    c_p: *mut ProcessHeader,
    bin: Term,
    extra_bits: u64,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    // SAFETY: BeamAsm `am_private_append` passes the live scheduler `ErlBitsState`, a
    // `HEADER_SUB_BITS` whose `orig` is a `HEADER_BIN_REF`, and that BinRef's `Binary`.
    // `sb->start == 0` and overflow are erts ASSERTs on BEAMASM; realloc and
    // `HeapFragOnlyAlloc` cannot fail back to this caller.
    unsafe {
        let sb = (bin.word() - ERTS_BOXED_TAG) as *mut u64;
        debug_assert_eq!(sb.read(), ERTS_SUB_BITS_HEADER);
        let orig = sb.add(4).read();
        let br = (orig - ERTS_BOXED_TAG) as *mut u64;
        debug_assert_eq!(br.read(), ERTS_HEADER_BIN_REF);
        debug_assert_eq!(sb.add(2).read(), 0);
        let old_position = sb.add(3).read();
        ebs.add(1).write(old_position);
        debug_assert!(u64::MAX - extra_bits >= old_position);
        let new_position = old_position.wrapping_add(extra_bits);
        let used_size = nbytes(new_position) as usize;
        let mut header = br.add(1).read() as *mut u64;
        let orig_size = header.add(3).read() as usize;
        let view = BinaryView::from_header(header);
        p.heap_mut().update_writable_binary_overhead_at(
            bin,
            br as usize,
            old_position as usize,
            new_position as usize,
        );
        let (result, current_bin) = if view.has_flags(ERTS_BINARY_FLAG_WRITABLE) {
            debug_assert_eq!(sb.add(1).read() & 3, ERTS_SUB_BITS_FLAGS_WRITABLE);
            debug_assert_eq!(header.add(2).read(), 1);
            if orig_size < used_size {
                let new_size = grow_proc_bin_size(used_size);
                let mut allocation = BinaryBlock::borrow_from_view(view);
                allocation.realloc(new_size);
                header = allocation.header_ptr().cast_mut();
                br.add(1).write(header as u64);
                charge_binary_reductions(p, old_position as usize);
            }
            sb.add(3).write(new_position);
            let view = BinaryView::from_header(header);
            view.set_flags(ERTS_BINARY_FLAG_ACTIVE_WRITER);
            view.set_apparent_size(used_size);
            (bin, view.bytes_ptr() as u64)
        } else {
            let new_size = grow_proc_bin_size(used_size);
            let copy = orig_size.min(new_size);
            let prefix = view.bytes(copy).expect("orig_bytes of the traced Binary");
            let (term, data_address) = TermBuilder::new(p.heap_mut())
                .writable_binary_copy_in_fragment_with_address(
                    prefix,
                    new_position as usize,
                    new_size,
                )
                .expect("HeapFragOnlyAlloc never fails");
            charge_binary_reductions(p, old_position as usize);
            (term, data_address as u64)
        };
        debug_assert!({
            let flags = (current_bin as *const u8)
                .wrapping_sub(4 * core::mem::size_of::<u64>())
                .cast::<u64>()
                .read();
            flags & ERTS_BINARY_FLAG_WRITABLE != 0
        });
        ebs.write(current_bin);
        result
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsBsPrivateAppendCheckedFn =
    erts_bs_private_append_checked;

/// `erts_build_sub_bitstring` copies small ranges and otherwise allocates a `SUB_BITS` pointing
/// at the supplied `BinRef`.
// Port of erts/emulator/beam/erl_bits.c:2635-2673 (erts_build_sub_bitstring), OTP-29.1.1.
#[inline(never)]
#[unsafe(no_mangle)]
pub extern "C" fn erts_build_sub_bitstring(
    hp: *mut *mut u64,
    br_flags: u64,
    br: *const u64,
    base: *const u8,
    offset: u64,
    size: u64,
) -> Term {
    // SAFETY: BeamAsm passes a live reserved cursor and the source's ERTS_GET_BITSTRING_REF
    // outputs, and holds the running process's MAIN lock.
    unsafe {
        arinsal_term::raw::erts_build_sub_bitstring(
            &mut *hp,
            br_flags,
            br,
            base,
            offset as usize,
            size as usize,
        )
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsBuildSubBitstringFn =
    erts_build_sub_bitstring;

/// `erts_cmp_bits` compares the exact ranges and returns the first byte/bit difference.
// Port of erts/emulator/beam/erl_bits.h:560-577 and erl_bits.c:2293-2375
// (`erts_cmp_bits` / `erts_cmp_bits__`), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_cmp_bits(
    a_ptr: *const u8,
    a_offset: u64,
    b_ptr: *const u8,
    b_offset: u64,
    size: u64,
) -> i32 {
    if size == 0 {
        return 0;
    }
    let (Ok(a_offset), Ok(b_offset), Ok(size)) = (
        usize::try_from(a_offset),
        usize::try_from(b_offset),
        usize::try_from(size),
    ) else {
        return 0;
    };
    let (Some(a_len), Some(b_len)) = (
        a_offset.checked_add(size).map(|bits| bits.div_ceil(8)),
        b_offset.checked_add(size).map(|bits| bits.div_ceil(8)),
    ) else {
        return 0;
    };
    if a_ptr.is_null() || b_ptr.is_null() {
        return 0;
    }
    // SAFETY: erts' comparison caller passes live binary bases and the bit offsets/length name
    // ranges inside them for this non-allocating helper call.
    let (a, b) = unsafe {
        (
            std::slice::from_raw_parts(a_ptr, a_len),
            std::slice::from_raw_parts(b_ptr, b_len),
        )
    };
    arinsal_bits::cmp_bits(a, a_offset, b, b_offset, size)
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsCmpBitsFn = erts_cmp_bits;

/// `beam_jit_bs_field_size_argument_error` distinguishes an oversized positive size from badarg.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:792-803
// (beam_jit_bs_field_size_argument_error), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn beam_jit_bs_field_size_argument_error(c_p: *mut ProcessHeader, size: Term) {
    let p = &mut crate::CP::bif_p(c_p);
    let nonnegative_integer = size.as_small().is_some_and(|value| value >= 0)
        || (size.bignum_digit_count().is_some() && !size.is_negative_bignum());
    p.heap_mut().abi.exc.freason = if nonnegative_integer {
        arinsal_beamasm::exc::EXC_SYSTEM_LIMIT
    } else {
        arinsal_beamasm::exc::EXC_BADARG
    };
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::BeamJitBsFieldSizeArgumentErrorFn =
    beam_jit_bs_field_size_argument_error;

// Port of erts/emulator/beam/jit/beam_jit_common.cpp:769 (test_bin_vheap), OTP-29.1.1.
fn test_bin_vheap(p: &mut crate::CP<'_>, roots: &mut [Term], binary_words: u64, need: usize) {
    let heap = p.heap();
    if heap.free_words() < need + arinsal_term::s_reserved()
        || heap.bin_vheap_used() + binary_words >= heap.bin_vheap_block_size()
    {
        let cost = p.garbage_collect_nobump(roots, need, heap.abi.fcalls);
        p.heap_mut().abi.fcalls -= cost;
    }
}

/// Initializes `ErlBitsState` for the binary construction emitted by BeamAsm.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:816-858 (beam_jit_bs_init_bits), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn beam_jit_bs_init_bits(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    ebs: *mut u64,
    num_bits: u64,
    alloc: u64,
    live: u32,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let bits = usize::try_from(num_bits).expect("bit count fits a machine word");
    let alloc = usize::try_from(alloc).expect("allocation fits a machine word");
    let heap_words = if bits <= ERTS_ON_HEAP_BITS_LIMIT {
        arinsal_term::heap_bits_size(bits)
    } else {
        crate::dist::ERL_REFC_BITS_SIZE
    };
    let need = alloc + heap_words;
    with_state(ebs, |state| state[1] = 0).expect("BeamAsm supplies the scheduler's ErlBitsState");
    let registers = crate::proc_create::raw::registers_at(reg.cast());
    let roots = &mut registers.x_reg_array[..live as usize];
    if bits <= ERTS_ON_HEAP_BITS_LIMIT {
        crate::beam_jit_common::gc_test(p, roots, 0, need);
    } else {
        test_bin_vheap(p, roots, nbytes(num_bits) / 8, need);
    }
    let mut heap = crate::ProcessHeapHandle(p.heap_mut());
    let (term, address) = TermBuilder::new(&mut heap).bitstring_with_address(bits);
    with_state(ebs, |state| state[0] = address as u64)
        .expect("BeamAsm supplies the scheduler's ErlBitsState");
    term
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::BeamJitBsInitBitsFn = beam_jit_bs_init_bits;

/// Returns a bitstring's size in bits or `-1` when the term is not a bitstring.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:1011 (`beam_jit_bs_bit_size`), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn beam_jit_bs_bit_size(term: Term) -> i64 {
    arinsal_bits::bit_size(term)
        .and_then(|bits| i64::try_from(bits).ok())
        .unwrap_or(-1)
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::BeamJitBsBitSizeFn = beam_jit_bs_bit_size;

/// Builds `badarg` or `system_limit` extended error info for a binary construction failure.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:911-1010
// (`beam_jit_bs_construct_fail_info`), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn beam_jit_bs_construct_fail_info(
    c_p: *mut ProcessHeader,
    packed: u64,
    arg3: Term,
    arg1: Term,
) {
    use arinsal_term::atoms;
    let p = &mut crate::CP::bif_p(c_p);
    let segment = (packed >> 10) as i64;
    let op = match (packed >> 7) & 7 {
        1 => atoms::FLOAT,
        2 => atoms::INTEGER,
        3 => atoms::UTF8,
        4 => atoms::UTF16,
        5 => atoms::UTF32,
        _ => atoms::BINARY,
    };
    let value = match (packed >> 2) & 3 {
        0 => arg1,
        1 => arg3,
        _ => p.heap().abi.exc.fvalue,
    };
    let reason = match packed & 3 {
        1 => arinsal_beamasm::exc::EXC_SYSTEM_LIMIT,
        2 => {
            let nonnegative = value.as_small().is_some_and(|value| value >= 0)
                || (value.bignum_digit_count().is_some() && !value.is_negative_bignum());
            if nonnegative {
                arinsal_beamasm::exc::EXC_SYSTEM_LIMIT
            } else {
                arinsal_beamasm::exc::EXC_BADARG
            }
        }
        _ => arinsal_beamasm::exc::EXC_BADARG,
    };
    let info = match (packed >> 4) & 7 {
        0 => p.heap().abi.exc.fvalue,
        1 => Term::atom(atoms::TYPE),
        2 => Term::atom(atoms::SIZE),
        3 => Term::atom(atoms::UNIT),
        _ => Term::atom(if arinsal_bits::bit_size(value).is_some() {
            atoms::SHORT
        } else {
            atoms::TYPE
        }),
    };
    // HAlloc(c_p, MAP3_SZ + 5): the cause tuple and the three-key flatmap.
    let (cause, error_info) = p.heap_mut().halloc(10 + 5).split_at(5);
    let cause = cause.tuple4_at(
        Term::small(segment).expect("a bit-syntax segment index is a small"),
        Term::atom(op),
        info,
        value,
    );
    let error_info = error_info.map3_at(
        [
            Term::atom(atoms::CAUSE),
            Term::atom(atoms::FUNCTION),
            Term::atom(atoms::MODULE),
        ],
        [
            cause,
            Term::atom(atoms::FORMAT_BS_FAIL),
            Term::atom(atoms::ERL_ERTS_ERRORS),
        ],
    );
    p.heap_mut().abi.exc.fvalue = error_info;
    p.heap_mut().abi.exc.freason = reason | arinsal_beamasm::exc::EXF_HAS_EXT_INFO;
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::BeamJitBsConstructFailInfoFn =
    beam_jit_bs_construct_fail_info;
