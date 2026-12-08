//! Rust ports of the erts bit-syntax runtime functions.
//!
//! Port of erts/emulator/beam/erl_bits.c, OTP-29.1.1.

use arinsal_beamasm::ProcessHeader;
use arinsal_bits::{MatchOps, SegFlags};
use arinsal_term::Term;

/// `make_list(0)`: the non-value list-tag sentinel consumed by the BeamAsm max-heap check.
const BS_GET_INTEGER_EXIT_SENTINEL: u64 = 1;

/// Creates the empty writable binary for a native `bs_init_writable`.
// Port of erts/emulator/beam/jit/arm/instr_bs.cpp:985-1000 and erl_bits.c:2002
// (erts_bs_init_writable), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_bs_init_writable(header: *mut ProcessHeader, size: u64) -> u64 {
    let p = &mut crate::CP::bif_p(header);
    let size = crate::native_hooks::from_raw(size).as_small();
    p.ensure_objv(8, &mut []);
    crate::native_hooks::raw(arinsal_bits::init_writable_with_size(size, p.heap_mut()))
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsBsInitWritableFn = erts_bs_init_writable;

/// Extracts an integer from a live native match context.
// Port of erts/emulator/beam/erl_bits.c:170-347 (erts_bs_get_integer_2), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_bs_get_integer_2(
    header: *mut ProcessHeader,
    num_bits: u64,
    flags: u32,
    sub_bits: *mut u64,
) -> u64 {
    let Some(context) = crate::raw::runtime_ffi::match_context(sub_bits) else {
        return crate::native_hooks::raw(Term::NON_VALUE);
    };
    if let Ok(small_bits) = usize::try_from(num_bits)
        && small_bits <= 59
    {
        return context
            .get_small_integer(small_bits, segment_flags(flags))
            .map(crate::native_hooks::raw)
            .unwrap_or_else(|| crate::native_hooks::raw(Term::NON_VALUE));
    }
    let p = &mut crate::CP::bif_p(header);
    get_integer_inner(p, context, num_bits, flags)
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsBsGetInteger2Fn = erts_bs_get_integer_2;

/// Extracts a bitstring slice and advances the match context after allocation.
// Port of erts/emulator/beam/erl_bits.c:401-427 (erts_bs_get_binary_2), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_bs_get_binary_2(
    header: *mut ProcessHeader,
    num_bits: u64,
    sub_bits: *mut u64,
) -> u64 {
    let p = &mut crate::CP::bif_p(header);
    let Some(context) = crate::raw::runtime_ffi::match_context(sub_bits) else {
        return crate::native_hooks::raw(Term::NON_VALUE);
    };
    let Ok(num_bits) = usize::try_from(num_bits) else {
        return crate::native_hooks::raw(Term::NON_VALUE);
    };
    let mut heap = crate::ProcessHeapHandle(p.heap_mut());
    match context.get_binary(num_bits, &mut heap) {
        Ok(Some(term)) => crate::native_hooks::raw(term),
        Ok(None) | Err(_) => crate::native_hooks::raw(Term::NON_VALUE),
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsBsGetBinary2Fn = erts_bs_get_binary_2;

/// Extracts a floating-point field from a live native match context.
// Port of erts/emulator/beam/erl_bits.c:550-609 (erts_bs_get_float_2), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_bs_get_float_2(
    header: *mut ProcessHeader,
    num_bits: u64,
    flags: u32,
    sub_bits: *mut u64,
) -> u64 {
    let p = &mut crate::CP::bif_p(header);
    let Some(context) = crate::raw::runtime_ffi::match_context(sub_bits) else {
        return crate::native_hooks::raw(Term::NON_VALUE);
    };
    let Ok(num_bits) = usize::try_from(num_bits) else {
        return crate::native_hooks::raw(Term::NON_VALUE);
    };
    let mut heap = crate::ProcessHeapHandle(p.heap_mut());
    let Some(term) = context
        .get_float(num_bits, segment_flags(flags), &mut heap)
        .ok()
        .flatten()
    else {
        return crate::native_hooks::raw(Term::NON_VALUE);
    };
    crate::native_hooks::raw(term)
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsBsGetFloat2Fn = erts_bs_get_float_2;

/// Extracts one UTF-8 scalar from a live native match context.
// Port of erts/emulator/beam/erl_bits.c:2129-2221 (erts_bs_get_utf8), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_bs_get_utf8(sub_bits: *mut u64) -> u64 {
    let Some(context) = crate::raw::runtime_ffi::match_context(sub_bits) else {
        return crate::native_hooks::raw(Term::NON_VALUE);
    };
    context
        .get_utf8()
        .map(crate::native_hooks::raw)
        .unwrap_or_else(|| crate::native_hooks::raw(Term::NON_VALUE))
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsBsGetUtf8Fn = erts_bs_get_utf8;

/// Extracts one UTF-16 scalar from a live native match context.
// Port of erts/emulator/beam/erl_bits.c:2224-2290 (erts_bs_get_utf16), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_bs_get_utf16(sub_bits: *mut u64, flags: u64) -> u64 {
    let Some(context) = crate::raw::runtime_ffi::match_context(sub_bits) else {
        return crate::native_hooks::raw(Term::NON_VALUE);
    };
    context
        .get_utf16(segment_flags(flags as u32))
        .map(crate::native_hooks::raw)
        .unwrap_or_else(|| crate::native_hooks::raw(Term::NON_VALUE))
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsBsGetUtf16Fn = erts_bs_get_utf16;

/// Integer extraction after the C ABI entry has entered the process.
// Port of erts/emulator/beam/erl_bits.c:170-347 (erts_bs_get_integer_2), OTP-29.1.1.
fn get_integer_inner(p: &mut crate::CP<'_>, context: Term, num_bits: u64, flags: u32) -> u64 {
    let Ok(num_bits) = usize::try_from(num_bits) else {
        return crate::native_hooks::raw(Term::NON_VALUE);
    };
    let mut heap = crate::ProcessHeapHandle(p.heap_mut());
    match context.get_integer(num_bits, segment_flags(flags), &mut heap) {
        Ok(Some(term)) => crate::native_hooks::raw(term),
        Ok(None) | Err(_) => crate::native_hooks::raw(Term::NON_VALUE),
    }
}

fn segment_flags(flags: u32) -> SegFlags {
    SegFlags {
        little: flags & 2 != 0,
        signed: flags & 4 != 0,
        native: flags & 16 != 0,
    }
}

/// Integer getter slow path, rooting large match contexts across `gc_test`.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:875-908 (beam_jit_bs_get_integer), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn beam_jit_bs_get_integer(
    header: *mut ProcessHeader,
    reg: *mut u64,
    context: u64,
    flags: u64,
    size: u64,
    live: u64,
) -> u64 {
    const SMALL_BITS: usize = 60;

    let p = &mut crate::CP::bif_p(header);
    let registers = crate::proc_create::raw::registers_at(reg);
    let (Ok(size), Ok(live)) = (usize::try_from(size), usize::try_from(live)) else {
        return crate::native_hooks::raw(Term::NON_VALUE);
    };
    let context = crate::native_hooks::from_raw(context);
    if !arinsal_term::is_match_context(context) {
        return crate::native_hooks::raw(Term::NON_VALUE);
    }
    if size >= SMALL_BITS {
        if context.remaining() < size || live >= registers.x_reg_array.len() {
            return crate::native_hooks::raw(Term::NON_VALUE);
        }
        registers.x_reg_array[live] = context;
        let words_needed = 1 + size.div_ceil(64);
        let Some(root_count) = live.checked_add(1) else {
            return crate::native_hooks::raw(Term::NON_VALUE);
        };
        p.ensure_native_roots(words_needed, &mut registers.x_reg_array[..root_count]);
        // Port of erts/emulator/beam/jit/beam_jit_common.cpp:900-902
        // (beam_jit_bs_get_integer): gc_test may kill the process; the empty-list sentinel makes
        // emit_bs_get_any_int enter do_schedule instead of continuing with a result.
        if p.process().erts_c_p_state_exiting() {
            return BS_GET_INTEGER_EXIT_SENTINEL;
        }
        let context = registers.x_reg_array[live];
        return get_integer_inner(p, context, size as u64, flags as u32);
    }
    get_integer_inner(p, context, size as u64, flags as u32)
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::BeamJitBsGetIntegerFn =
    beam_jit_bs_get_integer;
