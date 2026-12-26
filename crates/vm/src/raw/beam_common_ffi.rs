//! Pointer operations for runtime symbols ported from OTP's C ABI.
// Port of erts/emulator/beam/erl_vm.h (Eterm pointer access) and beam_common.c,
// OTP-29.1.1.

use arinsal_beamasm::ProcessHeader;
use arinsal_term::Term;

/// The `freason` and `fvalue` fields updated by BIF_ERROR and erts_sanitize_freason.
// Port of erts/emulator/beam/bif.h (BIF_ERROR) and beam_common.c (erts_sanitize_freason),
// OTP-29.1.1.
#[inline(always)]
pub(crate) fn exception_fields<'a>(
    c_p: *mut ProcessHeader,
) -> &'a mut arinsal_term::exc::ExcFields {
    // SAFETY: the runtime entry passes the live process (never null), holds MAIN on it and
    // exclusively uses its exception fields for the call.
    unsafe { &mut (*c_p).exc }
}

/// Scans the RA-layout Erlang stack from `E` to `STACK_START(p)` and returns the first
/// continuation address outside a trace frame.
// Port of erts/emulator/beam/beam_common.c:413-435 (`erts_printable_return_address`),
// OTP-29.1.1.
pub(crate) fn printable_return_address(p: *const ProcessHeader, e: *const u64) -> usize {
    if p.is_null() || e.is_null() {
        return 0;
    }
    // SAFETY: the runtime symbol receives the active process header; `hend` is `STACK_START(p)`.
    let stack_bottom = unsafe { (*p).hend };
    if stack_bottom.is_null() || e.addr() >= stack_bottom.addr() {
        return 0;
    }

    let mut scanner = e;
    debug_assert!(arinsal_term::is_cp(read_word(scanner, 0)));
    while scanner.addr() < stack_bottom.addr() {
        let (return_address, frame) = erts_inspect_frame(scanner);
        debug_assert!(arinsal_term::is_cp(return_address as u64));
        if let Some(kind) = crate::trace::TraceFrameKind::of(return_address) {
            scanner = frame.wrapping_add(kind.data_words());
        } else {
            return return_address;
        }
    }

    debug_assert!(false, "No continuation pointer on the process stack");
    0
}

/// Inspects the Erlang stack frame at `frame`, returning `(return_address, frame_body)`.
// Port of erts/emulator/beam/beam_common.h:306-318 (erts_inspect_frame), OTP-29.1.1.
#[inline(always)]
pub(crate) fn erts_inspect_frame(frame: *const u64) -> (usize, *const u64) {
    debug_assert_frame(frame);
    frame_words(frame)
}

/// The assertions of `erts_inspect_frame`: a frame starts at `frame`.
// Port of erts/emulator/beam/beam_common.h:308-316 (erts_inspect_frame: the `ASSERT`s, and
// `is_CP` in the checked `cp_val` of both words), OTP-29.1.1.
#[inline(always)]
pub(crate) fn debug_assert_frame(frame: *const u64) {
    debug_assert!(arinsal_term::is_cp(read_word(frame, 0)));
    if cfg!(debug_assertions)
        && arinsal_term::erts_frame_layout() == arinsal_term::ErtsFrameLayout::FpRa
    {
        let fp = read_word(frame, 0) as usize;
        assert!(fp == 0 || frame.addr() < fp);
        assert!(arinsal_term::is_cp(read_word(frame, 1)));
    }
}

/// The words at `frame` read as `(return_address, frame_body)`, whether a frame starts there or
/// not. Everything but the scan of `gather_stacktrace` uses [`erts_inspect_frame`].
#[inline(always)]
pub(crate) fn frame_words(frame: *const u64) -> (usize, *const u64) {
    match arinsal_term::erts_frame_layout() {
        arinsal_term::ErtsFrameLayout::Ra => (read_word(frame, 0) as usize, frame.wrapping_add(1)),
        arinsal_term::ErtsFrameLayout::FpRa => {
            (read_word(frame, 1) as usize, frame.wrapping_add(2))
        }
    }
}

/// `void copy_in_registers(Process *c_p, Eterm *reg)`: process_main's schedule-in load of
/// the saved argument registers into the scheduler's register array (`schedule_next`).
// Port of erts/emulator/beam/beam_common.c:336 (copy_in_registers), OTP-29.1.1.
#[unsafe(no_mangle)]
pub(crate) extern "C" fn copy_in_registers(c_p: *mut ProcessHeader, reg: *mut u64) {
    // SAFETY: the running process holds MAIN, its arg_reg points to at least arity
    // initialized words, and the scheduler's X register array is disjoint.
    unsafe {
        std::ptr::copy_nonoverlapping((*c_p).arg_reg, reg, usize::from((*c_p).arity));
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::CopyInRegistersFn = copy_in_registers;

/// `void copy_out_registers(Process *c_p, Eterm *reg)`: process_main's schedule-out save of
/// the `c_p->arity` live registers (`context_switch_simplified`).
// Port of erts/emulator/beam/beam_common.c:306-334 (copy_out_registers), OTP-29.1.1.
#[unsafe(no_mangle)]
pub(crate) extern "C" fn copy_out_registers(c_p: *mut ProcessHeader, reg: *mut u64) {
    // SAFETY: the scheduler holds MAIN, which gives exclusive access to these saved-register
    // fields. The scheduler owns reg, with at least arity initialized X registers.
    unsafe {
        crate::proc_create::raw::copy_out_registers(
            (*c_p).arity,
            &mut (*c_p).max_arg_reg,
            &mut (*c_p).arg_reg,
            (&raw mut (*c_p).def_arg_reg).cast(),
            reg,
        );
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::CopyOutRegistersFn = copy_out_registers;

/// `void erts_hibernate(Process *c_p, Eterm *regs, int arity)`.
// Port of erts/emulator/beam/beam_common.c:1568-1602 (`erts_hibernate`), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_hibernate(c_p: *mut ProcessHeader, regs: *mut u64, arity: i32) {
    let Ok(arity) = usize::try_from(arity) else {
        return;
    };
    let p = &mut crate::CP::bif_p(c_p);
    let registers = crate::proc_create::raw::registers_at(regs);
    crate::beam_common::erts_hibernate(p, &mut registers.x_reg_array, arity);
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsHibernateFn = erts_hibernate;

/// Reads a caller-owned word at `index`.
pub(crate) fn read_word(words: *const u64, index: usize) -> u64 {
    // SAFETY: generated BeamAsm operations pass aligned operand, X-register, or stack arrays;
    // their encoded indexes name live words for the duration of this runtime call.
    unsafe { words.add(index).read() }
}

/// Reads one Eterm slot from a live X register array or stack frame.
pub(crate) fn read_term(terms: *const Term, index: usize) -> Term {
    // SAFETY: callers select an initialized term slot in their live register array or frame.
    unsafe { terms.add(index).read() }
}

/// Writes one caller-owned Eterm slot, returning false when the output is null.
pub(crate) fn write_word(output: *mut u64, value: u64) -> bool {
    if output.is_null() {
        return false;
    }
    // SAFETY: the runtime symbol's C ABI contract supplies one writable Eterm output slot.
    unsafe { output.write(value) };
    true
}

/// Store an Eterm in the caller's result slot.
// Port of erts/emulator/beam/erl_map.c (erts_maps_update) and erl_arith.c (erts_int_div_rem),
// OTP-29.1.1.
pub(crate) fn write_term(output: *mut Term, value: Term) {
    // SAFETY: the C runtime callers supply writable Eterm slots for their results.
    unsafe { output.write(value) };
}

/// Copies the saved NIF arguments into the live X-register array.
// Port of erts/emulator/beam/erl_nfunc_sched.h (`erts_nfunc_restore_error`), OTP-29.1.1.
pub(crate) fn copy_terms_to_registers(registers: *mut u64, values: &[Term]) {
    // SAFETY: `reg` is the active scheduler X-register array passed to handle_error; NIF argv is
    // a separate live wrapper buffer and the error restore copies exactly `argc` Eterms.
    unsafe {
        std::ptr::copy_nonoverlapping(values.as_ptr(), registers.cast::<Term>(), values.len())
    }
}

/// Installs the exception result expected by the generated catch handler.
// Port of erts/emulator/beam/beam_common.c:373 (`exception_tag`) and :541-544
// (`handle_error`), OTP-29.1.1.
pub(crate) fn write_error_registers(registers: *mut u64, reason: Term, trace: Term, freason: u64) {
    use arinsal_term::{atoms, exc};
    static EXCEPTION_TAG: [Term; 3] = [
        Term::atom(atoms::ERROR),
        Term::atom(atoms::EXIT),
        Term::atom(atoms::THROW),
    ];
    // SAFETY: the native exception ABI passes a live X-register array with at least X0..X3.
    // The primary exception encodes one of EXTAG_ERROR, EXTAG_EXIT, or EXTAG_THROWN.
    unsafe {
        let registers = registers.cast::<Term>();
        registers.write(Term::NON_VALUE);
        registers.add(1).write(reason);
        registers.add(2).write(trace);
        registers
            .add(3)
            .write(*EXCEPTION_TAG.get_unchecked(exc::exc_class(freason) as usize));
    }
}

/// Gives a runtime root range to a closure while keeping its raw-pointer borrow local.
pub(crate) fn with_mut_terms<R>(
    words: *mut u64,
    len: usize,
    body: impl FnOnce(&mut [arinsal_term::Term]) -> R,
) -> Option<R> {
    if len == 0 {
        return Some(body(&mut []));
    }
    if words.is_null() {
        return None;
    }
    // SAFETY: `erts_garbage_collect_nobump` receives `objv` and `nobj` from generated code; the
    // live register array contains `nobj` aligned, writable Eterm slots throughout collection.
    Some(body(unsafe {
        std::slice::from_raw_parts_mut(words.cast::<arinsal_term::Term>(), len)
    }))
}

/// Copies the stable MFA fields from an export entry supplied to `save_calls`.
// Port of erts/emulator/beam/export.h (`Export.info.mfa`), OTP-29.1.1.
pub(crate) fn export_mfa(address: usize) -> Option<(arinsal_term::Atom, arinsal_term::Atom, u32)> {
    if address == 0 {
        return None;
    }
    // SAFETY: `save_calls` receives an Export pointer whose code index keeps the entry stable
    // while its address is copied into this process's saved-calls ring.
    let export = unsafe { &*(address as *const arinsal_term::ExportEntry) };
    let mfa = &export.info.mfa;
    Some((
        mfa.module.as_atom()?,
        mfa.function.as_atom()?,
        mfa.arity as u32,
    ))
}

/// Reads the `ErtsCodeMFA` at `info`: the `bif_mfa` that `handle_error` and the BIF error
/// paths receive from native code (`Export.info.mfa` or a file-static MFA of instr_*.cpp).
// Port of erts/emulator/beam/beam_common.c (handle_error, save_stacktrace read `bif_mfa`),
// OTP-29.1.1.
pub(crate) fn code_mfa(info: u64) -> Option<(arinsal_term::Atom, arinsal_term::Atom, u32)> {
    let info = usize::try_from(info).ok()?;
    if info == 0 || !info.is_multiple_of(core::mem::align_of::<arinsal_term::ErtsCodeMfa>()) {
        return None;
    }
    let mfa = info as *mut arinsal_term::ErtsCodeMfa;
    // SAFETY: callers keep the MFA alive. Runnable profiling can sample `p->u.initial` without
    // MAIN, so read its module word atomically against exit's write to `p->u.terminate`.
    // The function and arity words are immutable after publication.
    let (module, function, arity) = unsafe {
        use std::sync::atomic::{AtomicU64, Ordering};
        (
            arinsal_term::Term::from_raw_bits(
                AtomicU64::from_ptr((&raw mut (*mfa).module).cast()).load(Ordering::Relaxed),
            ),
            (*mfa).function,
            (*mfa).arity,
        )
    };
    Some((module.as_atom()?, function.as_atom()?, arity as u32))
}

/// The fun view of a term native code handed to the runtime; the process heap holding it is
/// live for the whole runtime call.
#[cfg(test)]
mod saved_register_abi_tests {
    use super::*;
    use similar_asserts::assert_eq;

    #[test]
    fn native_register_copy_uses_inline_then_grown_storage() {
        let mut process = crate::boot::test_empty_process();
        let c_p = (&raw mut *process).cast::<ProcessHeader>();
        let source: [u64; 12] =
            std::array::from_fn(|i| Term::small(i as i64).unwrap().tagged_word());
        let dead = Term::NIL.tagged_word();
        // SAFETY: this test is the sole owner of the in-place process and both register arrays.
        unsafe {
            let inline = (&raw mut (*c_p).def_arg_reg).cast::<u64>();
            for (arity, capacity) in [(0, 6), (6, 6), (7, 7), (12, 12), (2, 12), (0, 12)] {
                (*c_p).arity = arity;
                let mut dest = [dead; 12];
                copy_out_registers(c_p, source.as_ptr().cast_mut());
                copy_in_registers(c_p, dest.as_mut_ptr());
                let live = usize::from(arity);
                assert_eq!((*c_p).arity, arity);
                assert_eq!((*c_p).max_arg_reg, capacity);
                if capacity == 6 {
                    assert_eq!((*c_p).arg_reg, inline);
                } else {
                    assert!((*c_p).arg_reg != inline);
                }
                assert_eq!(dest[..live], source[..live]);
                assert_eq!(dest[live..], [dead; 12][live..]);
                if arity >= 6 {
                    assert_eq!((*c_p).def_arg_reg[5].tagged_word(), source[5]);
                }
            }
        }
    }
}
