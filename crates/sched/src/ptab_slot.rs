//! Port of erts/emulator/beam/erl_ptab.h (thread-progress-protected slots), OTP-29.1.1.

use crate::thr_progress::{ThrProgress, UnmanagedDelay};
use std::sync::Arc;

/// A scheduler's thread progress domain, shared with tables whose entries it protects.
#[derive(Clone)]
pub struct Progress(pub(crate) Arc<ThrProgress>);

impl Progress {
    /// Port of erl_thr_progress.h (erts_thr_progress_unmanaged_delay), OTP-29.1.1.
    /// A managed caller already delays this domain; an unmanaged caller takes a delay.
    #[inline]
    pub fn unmanaged_delay(&self) -> UnmanagedDelay<'_> {
        UnmanagedDelay::new(&self.0)
    }
}
