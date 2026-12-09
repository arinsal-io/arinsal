//! Hash access for the owner-synchronized IndexTable of index.c, OTP-29.1.1.

use super::{Hash, HashFunctions, IndexEntry, IndexTable};
use crate::raw::rwmtx_data::RwMtxData;

impl<F: HashFunctions<Entry: IndexEntry>> IndexTable<F> {
    pub(super) fn hash(&self) -> &Hash {
        // SAFETY: this table is !Sync. The staged owner synchronizes access to its hash.
        unsafe { &*self.htable.get() }
    }

    /// Port of index.c (index_put_entry) for a staged writer. Index enumeration can run
    /// concurrently because it only uses the independently published segment slots.
    ///
    /// # Safety
    /// The caller excludes structural readers and all other writers of the hash.
    pub(crate) unsafe fn put_entry_shared(&self, tmpl: &F::Template<'_>) -> &F::Entry {
        // SAFETY: the caller holds the lock for this hash and leaves the index shared.
        let addr = unsafe { &mut *self.htable.get() }.put(&self.fun, tmpl);
        self.publish_entry(addr)
    }
}

impl<F: HashFunctions<Entry: IndexEntry>> IndexTable<F, RwMtxData<Hash>> {
    /// The hash without the table lock: `atom_info` skips `atom_read_lock` while crash dumping.
    pub(crate) fn hash_crash_dumping(&self) -> &Hash {
        // SAFETY: the caller is the crash-dumping thread; every other scheduler and thread is
        // suspended (erl_crash_dump.c sys_thr_suspend scheme), so no writer changes the hash
        // while this shared reference lives, as erts reads `erts_atom_table` unlocked then.
        unsafe { &*self.htable.data_ptr() }
    }
}
