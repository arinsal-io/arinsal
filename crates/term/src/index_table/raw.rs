//! Hash access for the owner-synchronized IndexTable of index.c, OTP-29.1.1.

use super::{Hash, HashBucket, HashFunctions, HashValue, IndexEntry, IndexTable};

// Port of hash.h:133-145 (hash_fetch), OTP-29.1.1.
#[inline(always)]
pub(super) fn matches_hash(bucket: &HashBucket, hash: HashValue) -> bool {
    // SAFETY: hash_fetch holds a shared borrow of the table. The stored hash is set before
    // its entry is linked and cannot change while the hash table is readable.
    unsafe { bucket.hvalue.as_ptr().read() == hash }
}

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
