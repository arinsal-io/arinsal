//! The dirty job's access to the `ErtsNativeFunc` trap wrapper of a scheduled-out process.
//!
//! Port of erts/emulator/beam/erl_nfunc_sched.c (the `ErtsNativeFunc *` a dirty call carries),
//! OTP-29.1.1.

use arinsal_term::erl_nfunc_sched::ErtsNativeFunc;

/// The wrapper at `nep`, for the dirty job that runs while its process is scheduled out.
pub(crate) fn nfunc_at<'a>(nep: *mut ErtsNativeFunc) -> &'a mut ErtsNativeFunc {
    // SAFETY: `nep` is the process's `ERTS_PSD_NFUNC_TRAP_WRAPPER` block, which stays allocated
    // until erts_destroy_nfunc; its MAIN-lock holder (or the dirty job while the process is
    // dirty-running) is the only accessor.
    unsafe { &mut *nep }
}
