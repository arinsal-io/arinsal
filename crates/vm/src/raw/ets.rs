//! Raw ETS table pointers from process-specific data.

/// Reconstruct the table handle stored as `DbTable *` in `ERTS_PSD_ETS_OWNED_TABLES`.
// Port of erts/emulator/beam/erl_db.c (`erts_psd_get` in `erts_db_process_exiting`), OTP-29.1.1.
pub(crate) fn tid_from_owned_tables_word(word: usize) -> Option<arinsal_ets::Tid> {
    if word == 0 {
        return None;
    }
    // SAFETY: callers read this word while holding ERTS_PROC_LOCK_STATUS. Its table self-reference
    // remains live until the owner unlinks it from this PSD list under the same lock.
    unsafe { arinsal_ets::raw::tid_from_table_address(word) }
}

/// Reconstitute the current `ERTS_PSD_ETS_FIXED_TABLES` circular-list head.
pub(crate) fn process_fixations_from_word(word: usize) -> arinsal_ets::raw::ProcessFixations {
    if word == 0 {
        arinsal_ets::raw::ProcessFixations::new()
    } else {
        // SAFETY: callers read this word with ERTS_PROC_LOCK_MAIN. Nodes leave this list only
        // while the same lock is held, and each node remains allocated until then.
        unsafe { arinsal_ets::raw::ProcessFixations::from_word(word) }
    }
}
