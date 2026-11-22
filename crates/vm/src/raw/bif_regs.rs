use arinsal_term::Term;

/// Borrow the X registers passed through the native BIF ABI without copying them.
// Port of erts/emulator/beam/erl_nfunc_sched.c (erts_nfunc_schedule uses `esdp->registers`), OTP-29.1.1.
pub(crate) fn with_bif_reg<R>(reg: *mut u64, len: usize, f: impl FnOnce(&mut [Term]) -> R) -> R {
    debug_assert!(len <= arinsal_beamasm::common::args::MAX_REG as usize);
    if len == 0 {
        return f(&mut []);
    }
    // SAFETY: the native BIF ABI passes `reg` as the current scheduler's X register array,
    // whose allocation covers MAX_REG terms; `len` is the scheduled MFA/BIF arity.
    let registers = unsafe { std::slice::from_raw_parts_mut(reg.cast::<Term>(), len) };
    f(registers)
}
