// Port of erts/emulator/beam/erl_fun.c.

use arinsal_term::{ErtsCodeMfa, FunEntry};

/// Resolve a local closure's function MFA in the active code index: the `ErtsCodeMfa` inside
/// the function's `ErtsCodeInfo`, not a copy.
// Port of erts/emulator/beam/erl_fun.c:37 (`erts_get_fun_mfa`), OTP-29.1.1.
pub(crate) fn erts_get_fun_mfa(entry: &FunEntry) -> Option<&'static ErtsCodeMfa> {
    let code_ix = crate::code_ix::erts_active_code_ix();
    let address = entry.dispatch_target.address(code_ix);
    if address == arinsal_term::beam_unloaded_fun() {
        return None;
    }
    let mfa = crate::native_bridge::erts_find_function_from_pc(address)?;
    Some(crate::natives::raw::code_mfa(mfa as usize))
}
