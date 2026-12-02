// Port of erts/emulator/beam/erl_fun.c.

use arinsal_term::{ErtsCodeMfa, FunEntry};
use std::sync::atomic::Ordering;

/// Resolves a local closure's function MFA from its entry address at the active code index.
// Port of erts/emulator/beam/erl_fun.c:37-45 (erts_get_fun_mfa), OTP-29.1.1.
#[inline(never)]
pub(crate) fn erts_get_fun_mfa(entry: &FunEntry, code_ix: usize) -> Option<&'static ErtsCodeMfa> {
    // SAFETY: both callers pass erts_active_code_ix(), which is within addresses.
    let address = unsafe {
        entry
            .dispatch_target
            .addresses
            .get_unchecked(code_ix)
            .load(Ordering::Relaxed)
    };
    if address == arinsal_term::beam_unloaded_fun() {
        return None;
    }
    crate::beam_ranges::erts_find_function_from_pc(address)
}
