//! Raw ETS table-pointer access, kept at the boundary where erts stores `DbTable *` values.

use crate::{TableLock, Tid};
use arinsal_term::MagicWeak;

mod fixation;
pub use fixation::DetachedFixation;
pub(crate) use fixation::FixingProcs;
pub use fixation::ProcessFixations;

/// Resolve the `DbTable *` value read from `ERTS_PSD_ETS_OWNED_TABLES` to its magic tid.
///
/// # Safety
/// `address` must be a live `TableLock` allocation pointer protected by that table's owner-list
/// reference, with the owning process's PSD lock held by the caller.
// Port of erts/emulator/beam/erl_db.c (`ERTS_PSD_ETS_OWNED_TABLES`, `tid2tab`), OTP-29.1.1.
pub unsafe fn tid_from_table_address(address: usize) -> Option<Tid> {
    let lock = address as *const TableLock;
    // SAFETY: the caller guarantees this is a live table payload protected by the process PSD
    // lock and the table's live reference.
    let lock = unsafe { lock.as_ref() }?;
    let table = lock.read();
    let magic = table.btid.get().and_then(MagicWeak::upgrade)?;
    Some(Tid::from_magic(magic))
}
