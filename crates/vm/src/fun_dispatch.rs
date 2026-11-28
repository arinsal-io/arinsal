//! Fun dispatch glue: the node export lookup behind `erts_export_get_or_make_stub` for terms
//! built outside a process.
use arinsal_term::FunEntry;
use std::sync::Arc;

/// The local-fun table entry point called directly by term construction.
// Port of erts/emulator/beam/erl_fun.c:299-309 (erts_fun_entry_get_or_make_stub), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_fun_entry_get_or_make_stub(candidate: Arc<FunEntry>) -> Arc<FunEntry> {
    crate::code_ix::global().intern_fun_entry(candidate)
}

/// Publishes the fun dispatch fragments as `beam_unloaded_fun` / `beam_save_calls_fun` and
/// the export lookup, before any fun entry of the node is created.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp (beamasm_init: beam_unloaded_fun and
// beam_save_calls_fun from the global fragments), OTP-29.1.1.
pub(crate) fn init(unloaded_fun: usize, save_calls_fun: usize) {
    arinsal_term::set_fun_dispatch_fragments(unloaded_fun, save_calls_fun);
}
