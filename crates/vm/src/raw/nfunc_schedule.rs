// Port of erts/emulator/beam/erl_nfunc_sched.c, OTP-29.1.1.

use arinsal_term::Term;

/// Save the live X registers into the native trampoline's original argument buffer.
// Port of erts/emulator/beam/erl_nfunc_sched.c:106-116 (erts_nfunc_schedule), OTP-29.1.1.
pub(crate) fn save_argv(saved: &mut [Term], reg: *const Term) {
    // SAFETY: the saved arguments are in the native wrapper, disjoint from the live register
    // file which the caller keeps readable for at least saved.len() terms.
    unsafe { std::ptr::copy_nonoverlapping(reg, saved.as_mut_ptr(), saved.len()) };
}

/// Copy scheduled arguments into `reg` unless `argv` already points at its first register.
// Port of erts/emulator/beam/erl_nfunc_sched.c (erts_nfunc_schedule argument copy), OTP-29.1.1.
pub(crate) fn copy_argv(reg: *mut Term, argv: *const Term, len: usize) {
    if std::ptr::eq(reg, argv) {
        return;
    }
    for i in 0..len {
        // SAFETY: the caller passes readable arguments and writable registers for len terms.
        // A scheduled NIF may pass a suffix of the live register array as argv.
        unsafe { reg.add(i).write(argv.add(i).read()) };
    }
}
