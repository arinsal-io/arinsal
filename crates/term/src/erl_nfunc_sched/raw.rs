//! Raw allocation of the `ErtsNativeFunc` trap wrapper and access to its variable-length
//! `argv`.
//!
//! Port of erts/emulator/beam/erl_nfunc_sched.c (erts_new_proc_nfunc, erts_destroy_nfunc:
//! `erts_alloc(ERTS_ALC_T_NFUNC_TRAP_WRAPPER, sizeof(ErtsNativeFunc) + (argc-1)*sizeof(Eterm))`),
//! OTP-29.1.1. The block is the `ErtsNativeFunc *` the process PSD slot holds.

use super::ErtsNativeFunc;
use crate::Term;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc, erts_free};
use std::ptr::NonNull;

// erts_alloc blocks are word aligned.
const _: () = assert!(std::mem::align_of::<ErtsNativeFunc>() <= std::mem::size_of::<usize>());

/// `nep = erts_alloc(ERTS_ALC_T_NFUNC_TRAP_WRAPPER, size)` with `nep->argc = -1` (unused marker)
/// and `nep->argv_size = argc`.
// Port of erts/emulator/beam/erl_nfunc_sched.c (erts_new_proc_nfunc), OTP-29.1.1.
pub fn erts_alloc_nfunc(argc: i32) -> NonNull<ErtsNativeFunc> {
    let words = usize::try_from(argc).expect("nonnegative native function arity");
    let size = std::mem::size_of::<ErtsNativeFunc>() + words * std::mem::size_of::<Term>();
    let nep = erts_alloc(ErtsAlcType::NFUNC_TRAP_WRAPPER, size).cast::<ErtsNativeFunc>();
    // erts leaves the block uninitialized; zeroing keeps every field a valid Rust value
    // (integers, null pointers) before erts_nfunc_schedule writes them.
    // SAFETY: the block is `size` bytes, uniquely owned and not yet published.
    unsafe { nep.cast::<u8>().write_bytes(0, size) };
    // SAFETY: the zeroed block is an initialized `ErtsNativeFunc`, uniquely owned here.
    let fields = unsafe { &mut *nep.as_ptr() };
    fields.argc = -1;
    fields.argv_size = argc;
    nep
}

/// `erts_free(ERTS_ALC_T_NFUNC_TRAP_WRAPPER, nep)`.
// Port of erts/emulator/beam/erl_nfunc_sched.c (erts_destroy_nfunc), OTP-29.1.1.
pub fn erts_free_nfunc(nep: NonNull<ErtsNativeFunc>) {
    erts_free(ErtsAlcType::NFUNC_TRAP_WRAPPER, nep.cast());
}

impl ErtsNativeFunc {
    /// `nep->argv[0 .. argv_size]`.
    pub fn argv_mut(&mut self) -> &mut [Term] {
        let size = usize::try_from(self.argv_size).expect("wrapper argv_size");
        // SAFETY: an `ErtsNativeFunc` only exists inside a block from `erts_alloc_nfunc` (its
        // private `argv` field forbids any other construction), which holds `argv_size`
        // argument words after the fixed part.
        unsafe { std::slice::from_raw_parts_mut(self.argv.as_mut_ptr(), size) }
    }
}

/// The wrapper whose `trampoline.call_bif_nif` is at `i` (`ERTS_I_BEAM_OP_TO_NFUNC(I)`).
pub fn i_beam_op_to_nfunc(i: usize) -> *mut ErtsNativeFunc {
    i.wrapping_sub(std::mem::offset_of!(
        ErtsNativeFunc,
        trampoline.call_bif_nif
    )) as *mut _
}

/// `ErtsContainerStruct(current, ErtsNativeFunc, trampoline.info.mfa)->func`, read from code
/// laid out like a wrapper (a `call_nif` sequence) or from a live wrapper.
pub fn container_func(current: usize) -> usize {
    let mfa_offset = std::mem::offset_of!(ErtsNativeFunc, trampoline.info.mfa);
    let func_offset = std::mem::offset_of!(ErtsNativeFunc, func);
    // SAFETY: `current` is the MFA of a function whose body is `call_nif` code
    // (load_nif_1st_finisher), of its `ErtsNifBeamStub`, or of a live wrapper; all hold the
    // `func` word at this offset.
    unsafe { *((current - mfa_offset + func_offset) as *const usize) }
}

/// `*(BeamInstr *) I`: the first word of the code at `i`.
pub fn code_word(i: usize) -> usize {
    if i == 0 {
        return 0;
    }
    // SAFETY: `i` is a process's `c_p->i`: live code or a live wrapper trampoline.
    unsafe { *(i as *const usize) }
}
