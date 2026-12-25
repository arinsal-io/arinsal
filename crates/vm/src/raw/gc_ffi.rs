//! The C ABI symbol of `erts_gc_after_bif_call_lhf`, which the BIF call fragments call by
//! name (`runtime_call<..., erts_gc_after_bif_call_lhf>`).
//!
//! Port of erts/emulator/beam/erl_gc.c (erts_gc_after_bif_call_lhf), OTP-29.1.1.

use arinsal_beamasm::ProcessHeader;

/// The process in whose BIF or NIF call native code is.
#[inline(always)]
fn c_p<'a>(p: *const ProcessHeader) -> &'a ProcessHeader {
    // SAFETY: the caller runs the live process under MAIN, with its cursors in the process.
    unsafe { &*p }
}

/// The `live_hf_end` saved before invoking a BIF.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:598, OTP-29.1.1.
#[inline(always)]
pub(crate) fn mbuf(p: *const ProcessHeader) -> usize {
    c_p(p).mbuf.head_addr()
}

/// `HEAP_TOP(c_p)`.
#[inline(always)]
pub(crate) fn htop(p: *const ProcessHeader) -> *mut u64 {
    c_p(p).htop
}

/// The BIF epilogue also runs for `F_DISABLE_GC` to record the fragment boundary.
// Port of erts/emulator/beam/erl_gc.h:140-142 (ERTS_IS_GC_AFTER_BIF_DESIRED), OTP-29.1.1.
#[inline(always)]
pub(crate) fn gc_after_bif_desired(p: *const ProcessHeader) -> bool {
    // SAFETY: the BIF has returned, MAIN is still held and both cursors are current.
    unsafe {
        arinsal_term::raw::is_gc_desired_internal(
            p,
            (*p).htop,
            (*p).stop,
            arinsal_term::pflags::F_DISABLE_GC,
        )
    }
}

/// The GC check at the end of `beam_jit_remove_message`, where HTOP and E are still in registers.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:1173-1180, OTP-29.1.1.
#[inline(always)]
pub(crate) fn is_gc_desired_at(p: *const ProcessHeader, htop: *const u64, e: *const u64) -> bool {
    // SAFETY: the receive helper holds MAIN and supplies both live cursor values.
    unsafe { arinsal_term::raw::is_gc_desired_internal(p, htop, e, arinsal_term::PFlags::EMPTY) }
}

/// `Eterm erts_gc_after_bif_call_lhf(Process *p, ErlHeapFragment *live_hf_end, Eterm result,
/// Eterm *regs, Uint arity)`. `c_p` is the running process and `regs` its X register array
/// (`load_x_reg_array`), as every BIF call fragment passes them.
// Port of erts/emulator/beam/erl_gc.c:418-478 (erts_gc_after_bif_call_lhf), OTP-29.1.1.
#[unsafe(no_mangle)]
pub(crate) extern "C" fn erts_gc_after_bif_call_lhf(
    c_p: *mut ProcessHeader,
    live_hf_end: usize,
    result: arinsal_term::Term,
    regs: *mut arinsal_term::Term,
    arity: u64,
) -> arinsal_term::Term {
    let p = &mut crate::CP::bif_p(c_p);
    let registers = crate::proc_create::raw::registers_at(regs.cast());
    crate::erl_gc::erts_gc_after_bif_call_lhf(
        p,
        live_hf_end,
        result,
        &mut registers.x_reg_array,
        arity as usize,
    )
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsGcAfterBifCallLhfFn =
    erts_gc_after_bif_call_lhf;
