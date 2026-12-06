//! Native function (BIF/NIF) trap wrapper: a call that reschedules itself keeps its original
//! state here while the process runs the trampoline.
//!
//! Port of erts/emulator/beam/erl_nfunc_sched.c and erl_nfunc_sched.h, OTP-29.1.1.

mod raw;
mod shadow;

use crate::proc_create::raw::ErtsPSD;
pub(crate) use arinsal_term::erl_nfunc_sched::{
    ErtsNativeFunc, NativeFuncBox, NfuncPtr, code_word, container_func, i_beam_op_to_nfunc,
};
use arinsal_term::{ErtsCodeMfa, ErtsCodePtr, Term};
pub(crate) use raw::{nfunc_argv, nfunc_at};
pub(crate) use shadow::{
    erts_flush_dirty_shadow_proc, erts_init_dirty_shadow_proc, erts_make_dirty_shadow_proc,
    shadow_next,
};
use std::sync::atomic::AtomicPtr;

/// `ERTS_PROC_GET_NFUNC_TRAP_WRAPPER(p)`.
pub(crate) fn get_nfunc_trap_wrapper(psd: &mut AtomicPtr<ErtsPSD>) -> Option<&mut NativeFuncBox> {
    crate::proc_create::raw::erts_psd_get_mut(
        psd,
        crate::proc_create::raw::ERTS_PSD_NFUNC_TRAP_WRAPPER,
    )
}

/// `ERTS_PROC_GET_NFUNC_TRAP_WRAPPER(p)` for a read.
pub(crate) fn nfunc_trap_wrapper(psd: &AtomicPtr<ErtsPSD>) -> Option<&NativeFuncBox> {
    crate::proc_create::raw::erts_psd_get(psd, crate::proc_create::raw::ERTS_PSD_NFUNC_TRAP_WRAPPER)
}

/// Port of erts/emulator/beam/erl_nfunc_sched.c (erts_new_proc_nfunc), OTP-29.1.1.
pub(crate) fn erts_new_proc_nfunc(psd: &mut AtomicPtr<ErtsPSD>, argc: usize) -> &mut NativeFuncBox {
    // ERTS_PROC_SET_NFUNC_TRAP_WRAPPER frees the old wrapper.
    crate::proc_create::raw::erts_psd_set(
        psd,
        crate::proc_create::raw::ERTS_PSD_NFUNC_TRAP_WRAPPER,
        Some(Box::new(NativeFuncBox::new(argc))),
    );
    get_nfunc_trap_wrapper(psd).expect("new process NIF wrapper")
}

/// Port of erts/emulator/beam/erl_nfunc_sched.c (erts_destroy_nfunc), OTP-29.1.1.
pub(crate) fn erts_destroy_nfunc(psd: &mut AtomicPtr<ErtsPSD>) {
    let nep = crate::proc_create::raw::erts_psd_set::<NativeFuncBox>(
        psd,
        crate::proc_create::raw::ERTS_PSD_NFUNC_TRAP_WRAPPER,
        None,
    );
    if let Some(mut nep) = nep.map(|nep| *nep)
        && nep.get().m != 0
    {
        crate::natives::nif::erts_nfunc_cleanup_nif_mod(nep.get_mut());
    }
}

/// Port of erts/emulator/beam/erl_nfunc_sched.h (erts_get_proc_nfunc), OTP-29.1.1.
pub(crate) fn erts_get_proc_nfunc(psd: &mut AtomicPtr<ErtsPSD>, argc: usize) -> &mut NativeFuncBox {
    let fits = get_nfunc_trap_wrapper(psd)
        .is_some_and(|nep| !(nep.get().argc < 0 && (nep.get().argv_size as usize) < argc));
    if !fits {
        return erts_new_proc_nfunc(psd, argc);
    }
    get_nfunc_trap_wrapper(psd).expect("wrapper checked above")
}

/// The process fields `erts_nfunc_schedule` writes: `c_p` on a normal scheduler, the dirty
/// shadow process on a dirty one.
pub(crate) struct UsedProc<'a> {
    pub(crate) i: &'a mut ErtsCodePtr,
    pub(crate) arity: &'a mut u8,
    pub(crate) freason: &'a mut u64,
}

/// Port of erts/emulator/beam/erl_nfunc_sched.c (erts_nfunc_schedule), OTP-29.1.1. `nep` is
/// `erts_get_proc_nfunc(c_p, mfa->arity)` (first schedule) or the wrapper in use; `reg` is
/// `esdp->registers->x_reg_array`. The caller does `ERTS_VBUMP_ALL_REDS` on a normal
/// scheduler.
#[allow(clippy::too_many_arguments)]
pub(crate) fn erts_nfunc_schedule(
    nep: &mut ErtsNativeFunc,
    first: Option<(&mut [Term], &ErtsCodeMfa, usize, *const ErtsCodeMfa)>,
    used_proc: UsedProc<'_>,
    (reg, reg_len): (*mut Term, usize),
    (instr, dfunc, ifunc): (usize, usize, usize),
    (module, func): (Term, Term),
    argv: (*const Term, usize),
) {
    if nep.argc < 0 {
        // First schedule; save things that might need to be restored.
        let (saved, mfa, pc, current) = first.expect("first erts_nfunc_schedule has an mfa");
        let arity = mfa.arity;
        debug_assert!(arity <= reg_len);
        crate::raw::nfunc_schedule::save_argv(&mut saved[..arity], reg);
        nep.pc = pc;
        nep.mfa = std::ptr::from_ref(mfa);
        nep.current = current;
        nep.argc = arity as i32;
        nep.m = 0;
    }
    debug_assert!(argv.1 <= reg_len);
    crate::raw::nfunc_schedule::copy_argv(reg, argv.0, argv.1);
    nep.trampoline.info.mfa.module = crate::native_hooks::raw(module);
    nep.trampoline.info.mfa.function = crate::native_hooks::raw(func);
    nep.trampoline.info.mfa.arity = argv.1;
    nep.trampoline.dfunc = dfunc;
    nep.func = ifunc;
    *used_proc.arity = argv.1 as u8;
    *used_proc.freason = arinsal_term::exc::TRAP;
    // call_bif || call_nif
    nep.trampoline.call_bif_nif[..std::mem::size_of::<usize>()]
        .copy_from_slice(&instr.to_ne_bytes());
    *used_proc.i = nep.trampoline_i();
}

/// Port of erts/emulator/beam/erl_nfunc_sched.h (erts_check_nfunc_in_area), OTP-29.1.1.
pub(crate) fn erts_check_nfunc_in_area(
    psd: &AtomicPtr<ErtsPSD>,
    in_area: impl Fn(usize) -> bool,
) -> bool {
    let Some(nep) = nfunc_trap_wrapper(psd) else {
        return false;
    };
    let nep = nep.get();
    if nep.argc < 0 {
        return false;
    }
    in_area(nep.pc) || in_area(nep.mfa as usize) || in_area(nep.current as usize)
}

/// Port of erts/emulator/beam/erl_nfunc_sched.h (erts_nfunc_restore), OTP-29.1.1.
pub(crate) fn erts_nfunc_restore(current: &mut *const core::ffi::c_void, ep: &mut ErtsNativeFunc) {
    *current = ep.current.cast();
    ep.argc = -1; // Unused nif-export marker.
}

/// Port of erts/emulator/beam/erl_nfunc_sched.h (erts_nfunc_restore_error), OTP-29.1.1:
/// `pc`, the original MFA and arguments of the call for `handle_error`.
pub(crate) fn erts_nfunc_restore_error(
    c_p: &mut crate::CP<'_>,
    pc: &mut usize,
    reg: *mut u64,
    nif_mfa: &mut u64,
) {
    let mut current = c_p.heap().abi.current;
    let nep = get_nfunc_trap_wrapper(c_p.psd_mut()).expect("EXF_RESTORE_NFUNC with a wrapper");
    *pc = nep.get().pc;
    *nif_mfa = nep.get().mfa as u64;
    let argc = nep.get().argc.max(0) as usize;
    crate::raw::beam_common_ffi::copy_terms_to_registers(reg, &nep.argv_mut()[..argc]);
    erts_nfunc_restore(&mut current, nep.get_mut());
    c_p.heap_mut().abi.current = current;
}

/// Whether `c_p->i` is the trampoline of the process's wrapper in use:
/// `BeamIsOpCode(*c_p->i, op_call_nif_WWW)` for the dirty scheduler loop.
pub(crate) fn i_is_call_nif(psd: &AtomicPtr<ErtsPSD>, i: usize) -> bool {
    nfunc_trap_wrapper(psd)
        .is_some_and(|nep| nep.get().argc >= 0 && nep.get().trampoline_i().addr() == i)
        && code_word(i) == arinsal_term::OP_CALL_NIF_WWW
}

/// `erts_code_to_codemfa(c_p->i)` for `c_p->i` at the trampoline of the wrapper in use: the
/// trampoline's own `info.mfa`, which a later erts_nfunc_schedule rewrites in place.
pub(crate) fn trampoline_codemfa(psd: &AtomicPtr<ErtsPSD>, i: usize) -> Option<*const ErtsCodeMfa> {
    if !i_is_call_nif(psd, i) && !i_is_call_bif(psd, i) {
        return None;
    }
    Some(std::ptr::from_ref(
        &nfunc_trap_wrapper(psd)?.get().trampoline.info.mfa,
    ))
}

/// Whether `c_p->i` is the trampoline of the process's wrapper in use:
/// `BeamIsOpCode(*c_p->i, op_call_bif_W)` for the dirty scheduler loop.
pub(crate) fn i_is_call_bif(psd: &AtomicPtr<ErtsPSD>, i: usize) -> bool {
    nfunc_trap_wrapper(psd)
        .is_some_and(|nep| nep.get().argc >= 0 && nep.get().trampoline_i().addr() == i)
        && code_word(i) == arinsal_term::OP_CALL_BIF_W
}

/// The MFA of the trampoline `c_p->i` is at, when the process is about to run a scheduled
/// wrapper call (`call_nif` or `call_bif`).
pub(crate) fn trampoline_mfa(
    psd: &AtomicPtr<ErtsPSD>,
    i: usize,
) -> Option<(&'static str, &'static str, u32)> {
    if !i_is_call_nif(psd, i) && !i_is_call_bif(psd, i) {
        return None;
    }
    let mfa = &nfunc_trap_wrapper(psd)?.get().trampoline.info.mfa;
    let atoms = arinsal_term::global_atoms();
    let module = atoms.text(crate::native_hooks::from_raw(mfa.module).as_atom()?)?;
    let function = atoms.text(crate::native_hooks::from_raw(mfa.function).as_atom()?)?;
    Some((module, function, mfa.arity as u32))
}
