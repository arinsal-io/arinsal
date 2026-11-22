use arinsal_term::Term;

/// Copy scheduled arguments into `reg` unless `argv` already points at its first register.
// Port of erts/emulator/beam/erl_nfunc_sched.c (erts_nfunc_schedule argument copy), OTP-29.1.1.
pub(crate) fn copy_argv(reg: &mut [Term], argv: *const Term, len: usize) {
    debug_assert!(len <= reg.len());
    if len == 0 || std::ptr::eq(reg.as_ptr(), argv) {
        return;
    }
    // SAFETY: each caller passes an argument pointer valid for `len` terms; `reg` has at least
    // `len` slots. `ptr::copy` preserves the C loop's behavior if the ranges overlap.
    unsafe { std::ptr::copy(argv, reg.as_mut_ptr(), len) };
}
