//! Raw ETS table pointers from process-specific data.

/// Retain the table pointer stored in `ERTS_PSD_ETS_OWNED_TABLES` as the list's direct identity.
// Port of erts/emulator/beam/erl_db.c (`erts_psd_get` in `erts_db_process_exiting`), OTP-29.1.1.
pub(crate) fn owned_table_from_word(word: usize) -> Option<arinsal_ets::OwnedTable> {
    if word == 0 {
        return None;
    }
    // SAFETY: callers read this word while holding ERTS_PROC_LOCK_STATUS. Its owner-list links
    // keep the table allocation live until the owner unlinks it under the same lock.
    unsafe { arinsal_ets::raw::owned_table_from_address(word) }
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
