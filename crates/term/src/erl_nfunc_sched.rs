//! `ErtsNativeFunc`: the native function (BIF/NIF) trap wrapper a call that reschedules
//! itself keeps its original state in while the process runs the trampoline, kept in
//! `ERTS_PSD_NFUNC_TRAP_WRAPPER` of the process.
//!
//! Port of erts/emulator/beam/erl_nfunc_sched.h (ErtsNativeFunc, erts_setup_nfunc_rootset) and
//! the jit/beam_asm.h sizes its trampoline uses, OTP-29.1.1.

#[allow(unsafe_code)]
mod raw;

use crate::{ErtsCodeInfo, ErtsCodeMfa, ErtsCodePtr, Term};
pub use raw::{code_word, container_func, erts_alloc_nfunc, erts_free_nfunc, i_beam_op_to_nfunc};

/// Number of bytes emitted at a function's first label for tracing and NIF loading.
// Port of erts/emulator/beam/jit/beam_asm.h:124-130 (BEAM_ASM_FUNC_PROLOGUE_SIZE), OTP-29.1.1.
#[cfg(target_arch = "aarch64")]
pub const BEAM_ASM_FUNC_PROLOGUE_SIZE: usize = 12;
/// Number of bytes emitted at a function's first label for tracing and NIF loading.
// Port of erts/emulator/beam/jit/beam_asm.h:124-130 (BEAM_ASM_FUNC_PROLOGUE_SIZE), OTP-29.1.1.
#[cfg(not(target_arch = "aarch64"))]
pub const BEAM_ASM_FUNC_PROLOGUE_SIZE: usize = 8;

/// Size in bytes of an `ErtsNativeFunc`/`call_nif` prologue (`call_bif_nif`).
// Port of erts/emulator/beam/jit/beam_asm.h:132-137 (BEAM_ASM_NFUNC_SIZE), OTP-29.1.1.
#[cfg(target_arch = "aarch64")]
pub const BEAM_ASM_NFUNC_SIZE: usize = BEAM_ASM_FUNC_PROLOGUE_SIZE + 4;
/// Size in bytes of an `ErtsNativeFunc`/`call_nif` prologue (`call_bif_nif`).
// Port of erts/emulator/beam/jit/beam_asm.h:132-137 (BEAM_ASM_NFUNC_SIZE), OTP-29.1.1.
#[cfg(not(target_arch = "aarch64"))]
pub const BEAM_ASM_NFUNC_SIZE: usize = BEAM_ASM_FUNC_PROLOGUE_SIZE + 8;

/// `ErtsNativeFunc.trampoline`: laid out like the head of a `call_nif` sequence, so
/// `dispatch_nif` reaches `call_nif_shared` with `I = &call_bif_nif`.
#[repr(C)]
pub struct Trampoline {
    /// `info`: the MFA `c_p->current` names while the call is scheduled.
    pub info: ErtsCodeInfo,
    /// `call_bif_nif`: the `call_bif` / `call_nif` instruction code.
    pub call_bif_nif: [u8; BEAM_ASM_NFUNC_SIZE],
    /// `dfunc`: the direct function the instruction calls.
    pub dfunc: usize,
}

/// `ErtsNativeFunc` (erl_nfunc_sched.h). `argc >= 0` while in use, `< 0` when not.
#[repr(C)]
pub struct ErtsNativeFunc {
    /// `trampoline`: what `c_p->i` points into while the call is scheduled.
    pub trampoline: Trampoline,
    /// `struct erl_module_nif *`: a `dynlib_refc` reference to the NIF library, or 0 for a BIF.
    pub m: usize,
    /// Indirect NIF or BIF to execute.
    pub func: usize,
    /// `current` as set when originally called.
    pub current: *const ErtsCodeMfa,
    /// `pc` to return to.
    pub pc: usize,
    /// `mfa` of the original call.
    pub mfa: *const ErtsCodeMfa,
    /// `argc`: the saved arguments, `< 0` when the wrapper is unused.
    pub argc: i32,
    /// `argv_size`: the room in `argv`.
    pub argv_size: i32,
    /// `argv`: the saved arguments of the original call, `argv_size` words allocated by
    /// [`erts_alloc_nfunc`]; private so no wrapper exists outside such a block.
    argv: [Term; 0],
}

// `call_nif_shared` reads `Func` at I+16 and `NifMod` at I+24; `static_schedule_dirty_nif`
// reads `func` at I+32 (erl_nfunc_sched.h with BEAMASM, beam_asm.h BEAM_ASM_NFUNC_SIZE).
const _: () = {
    let i = std::mem::offset_of!(ErtsNativeFunc, trampoline.call_bif_nif);
    assert!(std::mem::offset_of!(ErtsNativeFunc, trampoline.info.mfa) + 24 == i);
    assert!(std::mem::offset_of!(ErtsNativeFunc, trampoline.dfunc) == i + 16);
    assert!(std::mem::offset_of!(ErtsNativeFunc, m) == i + 24);
    assert!(std::mem::offset_of!(ErtsNativeFunc, func) == i + 32);
};

impl ErtsNativeFunc {
    /// `&nep->trampoline.call_bif_nif`, the `c_p->i` of a scheduled call.
    pub fn trampoline_i(&self) -> ErtsCodePtr {
        ErtsCodePtr::from_ptr(std::ptr::from_ref(&self.trampoline.call_bif_nif).cast())
    }
}

/// Port of erts/emulator/beam/erl_nfunc_sched.h (erts_setup_nfunc_rootset), OTP-29.1.1: the
/// saved arguments of a wrapper in use are GC roots.
pub fn erts_setup_nfunc_rootset(nep: Option<&mut ErtsNativeFunc>) -> Option<&mut [Term]> {
    let nep = nep?;
    let argc = usize::try_from(nep.argc).ok().filter(|&argc| argc > 0)?;
    Some(&mut nep.argv_mut()[..argc])
}
