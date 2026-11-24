//! Raw ETS table pointers.
// Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.

/// Resolve an atom on a normal scheduler through its thread-progress-protected name bucket.
// Port of erts/emulator/beam/erl_db.c (meta_name_tab_bucket, db_get_table_aux), OTP-29.1.1.
#[inline]
pub(crate) fn with_named_table<R>(
    index: &arinsal_ets::NamedTableIndex,
    name: arinsal_term::Atom,
    use_table: impl FnOnce(&arinsal_ets::TableLock) -> R,
) -> Option<R> {
    debug_assert_ne!(arinsal_sched::erts_get_scheduler_id(), 0);
    // SAFETY: ETS BIFs run on this runtime's normal scheduler. Their table operation
    // finishes before the scheduler can report progress and free an unlinked allocation.
    unsafe { index.with_table(name, use_table) }
}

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
