//! The dirty job's access to the `ErtsNativeFunc` trap wrapper of a scheduled-out process.
//!
//! Port of erts/emulator/beam/erl_nfunc_sched.c (the `ErtsNativeFunc *` a dirty call carries),
//! OTP-29.1.1.

use arinsal_term::Term;
use arinsal_term::erl_nfunc_sched::ErtsNativeFunc;

/// The wrapper at `nep`, for the dirty job that runs while its process is scheduled out.
pub(crate) fn nfunc_at<'a>(nep: *mut ErtsNativeFunc) -> &'a mut ErtsNativeFunc {
    // SAFETY: `nep` is the process's `ERTS_PSD_NFUNC_TRAP_WRAPPER`, which stays allocated while
    // the process is dirty-running; only the dirty job touches it then.
    unsafe { &mut *nep }
}

/// `nep->argv[0 .. argv_size]` of the wrapper at `nep`.
pub(crate) fn nfunc_argv<'a>(nep: *mut ErtsNativeFunc) -> &'a mut [Term] {
    // SAFETY: `nep` is a live wrapper allocated by `NativeFuncBox::new` with `argv_size` words.
    unsafe {
        let size = (*nep).argv_size.max(0) as usize;
        std::slice::from_raw_parts_mut(std::ptr::addr_of_mut!((*nep).argv).cast::<Term>(), size)
    }
}
