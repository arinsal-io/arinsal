//! Port of erts/emulator/beam/erl_db.c (meta_name_tab), OTP-29.1.1.

use crate::{Registry, TableLock, Tid};
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType, erts_alloc_enomem};
use arinsal_sched::ErtsThrPrgrLaterOp;
use arinsal_term::{Atom, Term};
use std::mem::{offset_of, size_of};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering};

pub(crate) const META_NAME_TAB_BUCKET_COUNT: usize = 8192;
const META_NAME_TAB_LOCK_COUNT: usize = 256;

pub(crate) type ScheduleCleanup = fn(fn(*mut ()), *mut (), *mut ErtsThrPrgrLaterOp, usize) -> bool;

#[repr(C)]
struct Entry {
    name: AtomicU64,
    table: AtomicPtr<TableLock>,
}

impl Entry {
    fn new(name: u64, table: *mut TableLock) -> Self {
        Self {
            name: AtomicU64::new(name),
            table: AtomicPtr::new(table),
        }
    }
}

#[repr(C)]
struct Entries {
    size: AtomicU32,
    capacity: u32,
    data: [Entry; 1],
}

#[repr(C)]
struct AllocatedEntries {
    later_op: ErtsThrPrgrLaterOp,
    entries: Entries,
}

#[repr(C)]
struct Bucket {
    entries: AtomicPtr<Entries>,
    inline: Entries,
}

#[repr(align(64))]
struct BucketLock(parking_lot::Mutex<()>);

/// ETS `meta_name_tab`. The registry is the sole writer and normal schedulers scan it.
pub struct NamedTableIndex {
    buckets: AllocBlock,
    locks: [BucketLock; META_NAME_TAB_LOCK_COUNT],
}

impl NamedTableIndex {
    // Port of erts/emulator/beam/erl_db.c:4801 (init_db), OTP-29.1.1.
    pub(crate) fn new() -> Self {
        let bytes = META_NAME_TAB_BUCKET_COUNT * size_of::<Bucket>();
        let mut buckets = AllocBlock::new(ErtsAlcType::DB_TABLES, bytes / size_of::<u64>())
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::DB_TABLES, bytes));
        let base = buckets.as_mut_ptr().cast::<Bucket>();
        for index in 0..META_NAME_TAB_BUCKET_COUNT {
            // SAFETY: DB_TABLES owns this entire array of aligned, as-yet uninitialized buckets.
            unsafe {
                let bucket = base.add(index);
                bucket.write(Bucket {
                    entries: AtomicPtr::new(&raw mut (*bucket).inline),
                    inline: Entries {
                        size: AtomicU32::new(0),
                        capacity: 1,
                        data: [Entry::new(Term::NIL.word(), ptr::null_mut())],
                    },
                });
            }
        }
        Self {
            buckets,
            locks: std::array::from_fn(|_| BucketLock(parking_lot::Mutex::new(()))),
        }
    }

    #[inline]
    fn bucket(&self, index: usize) -> &Bucket {
        // SAFETY: every masked index is within the fixed, initialized DB_TABLES allocation.
        unsafe { &*self.buckets.as_ptr().cast::<Bucket>().add(index) }
    }

    /// Resolve the current table for this name. The caller locks it and rechecks the name.
    ///
    /// # Safety
    /// The registry must stay live. If it can be mutated concurrently, the caller must stay on
    /// a normal scheduler through `use_table`, and all removed entries and tables must be
    /// released after thread progress in that scheduler's domain.
    // Port of erts/emulator/beam/erl_db.c:417,823 (meta_name_tab_bucket, db_get_table_aux),
    // OTP-29.1.1.
    #[inline]
    pub unsafe fn with_table<R>(
        &self,
        name: Atom,
        use_table: impl FnOnce(&TableLock) -> R,
    ) -> Option<R> {
        let index = name.0 as usize & (META_NAME_TAB_BUCKET_COUNT - 1);
        let entries = self.bucket(index).entries.load(Ordering::Acquire);
        let name = Term::atom(name).word();
        // SAFETY: the caller keeps the bucket vector and table allocations live through the
        // operation. The size load pairs with append publication. Atomics also cover the inline
        // slot being reused while an earlier reader is scanning it.
        unsafe {
            let size = (*entries).size.load(Ordering::Acquire);
            for index in 0..size {
                let slot = &*entry_at(entries, index);
                if slot.name.load(Ordering::Relaxed) == name {
                    let table = slot.table.load(Ordering::Relaxed);
                    return Some(use_table(&*table));
                }
            }
        }
        None
    }

    // Port of erts/emulator/beam/erl_db.c:1000 (insert_named_tab), OTP-29.1.1.
    pub(crate) fn insert(&self, name: Atom, table: &TableLock, schedule: ScheduleCleanup) -> bool {
        let index = name.0 as usize & (META_NAME_TAB_BUCKET_COUNT - 1);
        let bucket = self.bucket(index);
        let _lock = self.locks[index % META_NAME_TAB_LOCK_COUNT].0.lock();
        let current = bucket.entries.load(Ordering::Relaxed);
        let inline = ptr::from_ref(&bucket.inline).cast_mut();
        let name = Term::atom(name).word();
        let table = ptr::from_ref(table).cast_mut();
        // SAFETY: the bucket lock serializes writers. A published slot is only overwritten in
        // the inline vector, using atomic writes. Overflow entries are initialized before
        // publishing the new size or pointer with release ordering.
        unsafe {
            let size = (*current).size.load(Ordering::Relaxed);
            for i in 0..size {
                if (*entry_at(current, i)).name.load(Ordering::Relaxed) == name {
                    return false;
                }
            }
            if size < (*current).capacity {
                let slot = entry_at(current, size);
                if current == inline {
                    write_inline(slot, name, table);
                } else {
                    slot.write(Entry::new(name, table));
                }
                (*current).size.store(size + 1, Ordering::Release);
            } else {
                let new = allocate_entries(size + 1);
                for i in 0..size {
                    entry_at(new, i).write(copy_entry(entry_at(current, i)));
                }
                entry_at(new, size).write(Entry::new(name, table));
                bucket.entries.store(new, Ordering::Release);
                if current != inline {
                    retire_entries(current, schedule);
                }
            }
        }
        true
    }

    // Port of erts/emulator/beam/erl_db.c:1049 (remove_named_tab), OTP-29.1.1.
    pub(crate) fn remove(&self, name: Atom, schedule: ScheduleCleanup) -> bool {
        let index = name.0 as usize & (META_NAME_TAB_BUCKET_COUNT - 1);
        let bucket = self.bucket(index);
        let _lock = self.locks[index % META_NAME_TAB_LOCK_COUNT].0.lock();
        let current = bucket.entries.load(Ordering::Relaxed);
        let inline = ptr::from_ref(&bucket.inline).cast_mut();
        let name = Term::atom(name).word();
        // SAFETY: the bucket lock serializes writers. Readers may still scan the current vector
        // until the later op, so removal copies survivors or atomically reuses the inline slot.
        unsafe {
            let size = (*current).size.load(Ordering::Relaxed);
            let Some(removed) =
                (0..size).find(|&i| (*entry_at(current, i)).name.load(Ordering::Relaxed) == name)
            else {
                return false;
            };
            if current == inline {
                bucket.inline.size.store(0, Ordering::Relaxed);
            } else {
                let new = if size == 2 {
                    let survivor = &*entry_at(current, 1 - removed);
                    write_inline(
                        entry_at(inline, 0),
                        survivor.name.load(Ordering::Relaxed),
                        survivor.table.load(Ordering::Relaxed),
                    );
                    inline
                } else {
                    let new = allocate_entries(size - 1);
                    for i in 0..removed {
                        entry_at(new, i).write(copy_entry(entry_at(current, i)));
                    }
                    for i in removed..size - 1 {
                        entry_at(new, i).write(copy_entry(entry_at(current, i + 1)));
                    }
                    new
                };
                bucket.entries.store(new, Ordering::Release);
                retire_entries(current, schedule);
            }
        }
        true
    }
}

impl Drop for NamedTableIndex {
    fn drop(&mut self) {
        for index in 0..META_NAME_TAB_BUCKET_COUNT {
            let bucket = self.bucket(index);
            let entries = bucket.entries.load(Ordering::Relaxed);
            if !ptr::eq(entries, &bucket.inline) {
                // SAFETY: the last owner is tearing down the index, and this is the overflow
                // vector still owned by the bucket.
                free_entries(unsafe { allocated_entries(entries) }.cast());
            }
        }
    }
}

impl Registry {
    /// Resolve a registered table name while the registry is borrowed for reading.
    // Port of erts/emulator/beam/erl_db.c (ets_whereis_1, db_get_table_aux), OTP-29.1.1.
    pub fn whereis(&self, name: Atom) -> Option<Tid> {
        // SAFETY: the shared borrow excludes mutation of this registry, the index's sole
        // writer. Each published table is retained by the registry's table list.
        unsafe {
            self.named_tables
                .with_table(name, |table| Tid::from_magic(table.btid.clone()))
        }
    }
}

// Port of erts/emulator/beam/erl_db.c:951 (alloc_size_meta_name_tab_entries), OTP-29.1.1.
fn allocation_size(capacity: u32) -> usize {
    size_of::<AllocatedEntries>() + (capacity as usize - 1) * size_of::<Entry>()
}

// Port of erts/emulator/beam/erl_db.c:983 (alloc_meta_name_tab_entries), OTP-29.1.1.
fn meta_name_tab_capacity(size: u32) -> u32 {
    // erts_fit_in_bits_uint counts the highest bit, so a power of two gets spare capacity.
    (1 << (u32::BITS - size.leading_zeros())).max(8)
}

// Port of erts/emulator/beam/erl_db.c:983 (alloc_meta_name_tab_entries), OTP-29.1.1.
fn allocate_entries(size: u32) -> *mut Entries {
    let capacity = meta_name_tab_capacity(size);
    let bytes = allocation_size(capacity);
    let allocation = AllocBlock::new(ErtsAlcType::DB_NTAB_ENT, bytes / size_of::<u64>())
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::DB_NTAB_ENT, bytes));
    let raw = allocation.into_raw().cast::<AllocatedEntries>().as_ptr();
    // SAFETY: this is a fresh allocation sized for this header followed by `capacity` slots.
    // The caller initializes the published prefix of the slots before publishing the vector.
    unsafe {
        (&raw mut (*raw).later_op).write(ErtsThrPrgrLaterOp::new());
        let entries = &raw mut (*raw).entries;
        (&raw mut (*entries).size).write(AtomicU32::new(size));
        (&raw mut (*entries).capacity).write(capacity);
        entries
    }
}

#[inline]
unsafe fn entry_at(entries: *mut Entries, index: u32) -> *mut Entry {
    // SAFETY: the caller supplies a live vector and a slot index within its allocation.
    unsafe {
        (&raw mut (*entries).data)
            .cast::<Entry>()
            .add(index as usize)
    }
}

unsafe fn copy_entry(source: *mut Entry) -> Entry {
    // SAFETY: the caller supplies an initialized slot in a vector protected from other writers.
    let source = unsafe { &*source };
    Entry::new(
        source.name.load(Ordering::Relaxed),
        source.table.load(Ordering::Relaxed),
    )
}

unsafe fn write_inline(slot: *mut Entry, name: u64, table: *mut TableLock) {
    // SAFETY: this is the initialized inline slot. Readers may concurrently access both atomics.
    let slot = unsafe { &*slot };
    slot.name.store(name, Ordering::Relaxed);
    slot.table.store(table, Ordering::Relaxed);
}

unsafe fn allocated_entries(entries: *mut Entries) -> *mut AllocatedEntries {
    // SAFETY: the caller supplies the vector of an overflow allocation, following the later op.
    unsafe {
        entries
            .byte_sub(offset_of!(AllocatedEntries, entries))
            .cast()
    }
}

// Port of erts/emulator/beam/erl_db.c:969 (schedule_meta_name_tab_entries_for_deletion),
// OTP-29.1.1.
unsafe fn retire_entries(entries: *mut Entries, schedule: ScheduleCleanup) {
    // SAFETY: an overflow vector removed under the writer lock belongs to this single later op.
    let (allocated, op, bytes) = unsafe {
        let allocated = allocated_entries(entries);
        (
            allocated,
            &raw mut (*allocated).later_op,
            allocation_size((*entries).capacity),
        )
    };
    assert!(schedule(free_entries, allocated.cast(), op, bytes));
}

// Port of erts/emulator/beam/erl_db.c:956 (free_meta_name_tab_entries), OTP-29.1.1.
fn free_entries(data: *mut ()) {
    let allocation = data.cast::<AllocatedEntries>();
    // SAFETY: data is the live DB_NTAB_ENT allocation passed to the once-only cleanup callback.
    // Thread progress (or the exclusive standalone registry) excludes all readers at this point.
    drop(unsafe {
        AllocBlock::from_raw(
            NonNull::new_unchecked(data.cast()),
            ErtsAlcType::DB_NTAB_ENT,
            allocation_size((*allocation).entries.capacity) / size_of::<u64>(),
        )
    });
}

// Standalone registries have one reader/writer borrow and no scheduler threads.
pub(crate) fn cleanup_without_schedulers(
    free: fn(*mut ()),
    data: *mut (),
    _: *mut ErtsThrPrgrLaterOp,
    _: usize,
) -> bool {
    free(data);
    true
}

#[cfg(test)]
mod tests {
    use super::meta_name_tab_capacity;
    use similar_asserts::assert_eq;

    #[test]
    fn named_bucket_capacity_matches_erts_growth() {
        assert_eq!(meta_name_tab_capacity(2), 8);
        assert_eq!(meta_name_tab_capacity(7), 8);
        assert_eq!(meta_name_tab_capacity(8), 16);
        assert_eq!(meta_name_tab_capacity(9), 16);
    }
}
