//! Code-index globals and reads from code without a VM crate dependency.
//! Port of erts/emulator/beam/code_ix.c and code_ix.h, OTP-29.1.1.

use arinsal_thr_progress::erts_cache_aligned;
use std::sync::atomic::{AtomicU32, Ordering};

#[allow(unsafe_code)]
mod raw;

erts_cache_aligned! {
    /// `the_active_code_index` (code_ix.c); BeamAsm embeds its address in generated code.
    /// A Rust item, not an exported C symbol, so LTO keeps every access a direct load.
    #[allow(non_upper_case_globals)]
    pub static the_active_code_index: AtomicU32 = AtomicU32::new(0);
}

erts_cache_aligned! {
    /// `the_staging_code_index`, changed under the staged table write locks.
    #[allow(non_upper_case_globals)]
    pub static the_staging_code_index: AtomicU32 = AtomicU32::new(0);
}

/// `erts_active_code_ix()` from code_ix.h.
#[inline(always)]
pub fn erts_active_code_ix() -> usize {
    raw::active(Ordering::Acquire)
}

/// Reads the active index on a runtime thread already covered by the code barrier.
// Port of erts/emulator/beam/code_ix.h:362-365 (erts_active_code_ix), OTP-29.1.1.
#[inline(always)]
pub fn erts_active_code_ix_nob() -> usize {
    raw::active(Ordering::Relaxed)
}

/// Publishes the real code index after the staging code barrier.
// Port of erts/emulator/beam/code_ix.c:159-160 (erts_commit_staging_code_ix), OTP-29.1.1.
pub fn set_active_code_ix(ix: u32) {
    assert!((ix as usize) < crate::ERTS_NUM_CODE_IX);
    the_active_code_index.store(ix, Ordering::Release);
}

/// `erts_staging_code_ix()` from code_ix.h.
#[inline]
pub fn erts_staging_code_ix() -> usize {
    the_staging_code_index.load(Ordering::Acquire) as usize
}
