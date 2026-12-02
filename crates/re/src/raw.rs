//! Port of erts/emulator/beam/erl_bif_re.c (RestartContext, cleanup_restart_context_bin),
//! OTP-29.1.1.

use super::RunState;

/// The payload belongs to one process's `re_match_trap` continuation.
#[repr(transparent)]
pub(super) struct RestartContext(pub(super) Option<RunState>);

arinsal_term::magic_payload!(RestartContext => cleanup_restart_context_bin);
arinsal_term::exclusive_magic_payload!(RestartContext);
