//! Port of erts/emulator/beam/erl_db.c (meta_name_tab), OTP-29.1.1.

use crate::db::db_alloc::ets_misc_mem_add;
use crate::db::{DbTable, ErtsDbSpinCount, db_lock_free};
use crate::erl_process::erts_schedule_thr_prgr_later_cleanup_op;
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType, erts_alloc_enomem};
use arinsal_term::{Atom, Term};
use arinsal_thr_progress::ErtsThrPrgrLaterOp;
use arinsal_thr_progress::ethread::{ErtsMtx, EthrMutexGuard};
use std::mem::{offset_of, size_of};
use std::pin::Pin;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// `DB_DEF_MAX_TABS` (erl_db.h): the floor of `db_max_tabs`.
const DB_DEF_MAX_TABS: i32 = 8192;
const META_NAME_TAB_LOCK_COUNT: usize = 256;

#[repr(C)]
struct Entry {
    name: AtomicU64,
    table: AtomicPtr<DbTable>,
}

impl Entry {
    fn new(name: u64, table: *mut DbTable) -> Self {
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

// Port of erts/emulator/beam/erl_db.c:374 (meta_name_tab_locks): cache-line padded mutexes.
#[repr(align(64))]
struct BucketLock(ErtsMtx);

/// `meta_name_tab`: the bucket array, allocated once by [`init_db`] before any scheduler runs.
// Port of erts/emulator/beam/erl_db.c:395 (meta_name_tab), OTP-29.1.1.
static META_NAME_TAB: AtomicPtr<Bucket> = AtomicPtr::new(ptr::null_mut());
/// `meta_name_tab_mask`: bucket count minus one, sized by [`init_db`] from `db_max_tabs`.
// Port of erts/emulator/beam/erl_db.c:396 (meta_name_tab_mask), OTP-29.1.1.
static META_NAME_TAB_MASK: AtomicUsize = AtomicUsize::new(0);

// Port of erts/emulator/beam/erl_db.c:378 (meta_name_tab_locks), OTP-29.1.1.
static META_NAME_TAB_LOCKS: [BucketLock; META_NAME_TAB_LOCK_COUNT] =
    [const { BucketLock(ErtsMtx::new()) }; META_NAME_TAB_LOCK_COUNT];

/// `init_db(db_spin_count)`: the ETS rwlock spin count, then `meta_name_tab` sized from
/// `db_max_tabs`. The emulator calls this once from `erl_init` before the schedulers start.
// Port of erts/emulator/beam/erl_db.c:4732 (init_db), OTP-29.1.1.
pub fn init_db(schedulers: usize, db_spin_count: ErtsDbSpinCount) {
    // Internal limit.
    const MAX_SPIN_COUNT: i32 = (1 << 15) - 1;
    let schedulers = schedulers as i32;
    let spin_count = match db_spin_count {
        ErtsDbSpinCount::None => 0,
        ErtsDbSpinCount::VeryLow => 100,
        ErtsDbSpinCount::Low => (200 + schedulers * 50).min(1000),
        ErtsDbSpinCount::High => (2000 + schedulers * 100).min(15_000),
        ErtsDbSpinCount::VeryHigh => (15_000 + schedulers * 500).min(MAX_SPIN_COUNT),
        ErtsDbSpinCount::ExtremelyHigh => MAX_SPIN_COUNT,
        ErtsDbSpinCount::Normal => -1,
    };
    crate::db::ERTS_ETS_RWMTX_SPIN_COUNT.store(spin_count, Ordering::Relaxed);
    if !META_NAME_TAB.load(Ordering::Acquire).is_null() {
        return;
    }
    crate::db::match_spec::db_initialize_util();
    let user_requested = crate::db::USER_REQUESTED_DB_MAX_TABS.load(Ordering::Relaxed);
    let db_max_tabs = user_requested.max(DB_DEF_MAX_TABS);
    crate::db::DB_MAX_TABS.store(db_max_tabs, Ordering::Relaxed);
    // erts_fit_in_bits_int32(db_max_tabs - 1): at most 31 bits, below SMALL_BITS, so the
    // "Max limit for ets tabled too high" exit of erts cannot trigger on a 64-bit build.
    let bits = u32::BITS - ((db_max_tabs - 1) as u32).leading_zeros();
    let mask = (1usize << bits) - 1;
    META_NAME_TAB_MASK.store(mask, Ordering::Relaxed);
    let bucket_count = mask + 1;
    let bytes = bucket_count * size_of::<Bucket>();
    let buckets = AllocBlock::new(ErtsAlcType::DB_TABLES, bytes / size_of::<u64>())
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::DB_TABLES, bytes));
    let base = buckets.into_raw().cast::<Bucket>().as_ptr();
    for index in 0..bucket_count {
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
    if META_NAME_TAB
        .compare_exchange(ptr::null_mut(), base, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        // SAFETY: the losing allocation was never published.
        drop(unsafe {
            AllocBlock::from_raw(
                NonNull::new_unchecked(base.cast()),
                ErtsAlcType::DB_TABLES,
                bytes / size_of::<u64>(),
            )
        });
    } else {
        // erl_db.c:4802: the name table counts as ETS memory outside the tables.
        ets_misc_mem_add(bytes as isize);
    }
}

// Port of erts/emulator/beam/erl_db.c:404,417 (meta_name_tab_bucket_and_lock,
// meta_name_tab_bucket), OTP-29.1.1.
#[inline(always)]
fn meta_name_tab_bucket(name: Atom) -> (&'static Bucket, usize) {
    let index = name.0 as usize & META_NAME_TAB_MASK.load(Ordering::Relaxed);
    let base = META_NAME_TAB.load(Ordering::Relaxed);
    debug_assert!(!base.is_null());
    // SAFETY: init_db published the fixed, initialized bucket array before any table existed,
    // and it is never freed. Every masked index is within it.
    (unsafe { &*base.add(index) }, index)
}

// Port of erts/emulator/beam/erl_db.c:428 (meta_name_tab_lock: `erts_mtx_t *`), OTP-29.1.1.
pub(in crate::db) fn meta_name_tab_lock(name: Atom) -> Pin<&'static ErtsMtx> {
    debug_assert_ne!(arinsal_erts_process::erts_get_scheduler_id(), 0);
    Pin::static_ref(&META_NAME_TAB_LOCKS[name.0 as usize & (META_NAME_TAB_LOCK_COUNT - 1)].0)
}

/// The ordered name-bucket write locks held by `ets:rename/2`.
// Port of erts/emulator/beam/erl_db.c (ets_rename_2), OTP-29.1.1.
pub struct RenameNameLocks {
    _first: Option<EthrMutexGuard<'static>>,
    _second: Option<EthrMutexGuard<'static>>,
}

impl RenameNameLocks {
    /// Hold both writer locks in address order, once each, for a named table.
    ///
    /// # Safety
    /// The caller must be the normal scheduler performing `ets:rename/2`.
    pub unsafe fn lock(old: Option<Atom>, new: Atom) -> Self {
        let Some(old) = old else {
            return Self {
                _first: None,
                _second: None,
            };
        };
        let old = meta_name_tab_lock(old);
        let new = meta_name_tab_lock(new);
        let (first, second) = if ptr::from_ref(old.get_ref()) <= ptr::from_ref(new.get_ref()) {
            (old, new)
        } else {
            (new, old)
        };
        Self {
            _first: Some(first.lock()),
            _second: (!ptr::eq(first.get_ref(), second.get_ref())).then(|| second.lock()),
        }
    }
}

/// Resolve the current table for this name. The caller locks it and rechecks the name.
///
/// # Safety
/// If the table can be mutated concurrently, the caller must stay on a normal scheduler while
/// it scans and while it uses the returned table, and all removed entries and tables must be
/// released after thread progress in that scheduler's domain.
// Port of erts/emulator/beam/erl_db.c:417,823 (meta_name_tab_bucket, db_get_table_aux),
// OTP-29.1.1.
#[inline(always)]
pub unsafe fn meta_name_tab_lookup(name: Atom) -> Option<crate::db::DbTablePtr> {
    let (bucket, _) = meta_name_tab_bucket(name);
    let entries = bucket.entries.load(Ordering::Acquire);
    let name = Term::atom(name).word();
    // SAFETY: the caller keeps the bucket vector live through the scan. The size load pairs
    // with append publication. Atomics also cover the inline slot being reused while an
    // earlier reader is scanning it.
    unsafe {
        let size = (*entries).size.load(Ordering::Acquire);
        for index in 0..size {
            let slot = &*entry_at(entries, index);
            if slot.name.load(Ordering::Relaxed) == name {
                return NonNull::new(slot.table.load(Ordering::Relaxed)).map(crate::db::DbTablePtr);
            }
        }
    }
    None
}

// Port of erts/emulator/beam/erl_db.c:1000 (insert_named_tab), OTP-29.1.1.
pub(in crate::db) fn insert_named_tab(name: Atom, table: &DbTable, have_lock: bool) -> bool {
    debug_assert_ne!(arinsal_erts_process::erts_get_scheduler_id(), 0);
    let (bucket, _) = meta_name_tab_bucket(name);
    let _lock = (!have_lock && !db_lock_free()).then(|| meta_name_tab_lock(name).lock());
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
                retire_entries(current);
            }
        }
    }
    true
}

// Port of erts/emulator/beam/erl_db.c:1049 (remove_named_tab), OTP-29.1.1.
pub(in crate::db) fn remove_named_tab(name: Atom) -> bool {
    let (bucket, _) = meta_name_tab_bucket(name);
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
            retire_entries(current);
        }
    }
    true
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

unsafe fn write_inline(slot: *mut Entry, name: u64, table: *mut DbTable) {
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
unsafe fn retire_entries(entries: *mut Entries) {
    // SAFETY: an overflow vector removed under the writer lock belongs to this single later op.
    let (allocated, op, bytes) = unsafe {
        let allocated = allocated_entries(entries);
        (
            allocated,
            &raw mut (*allocated).later_op,
            allocation_size((*entries).capacity),
        )
    };
    erts_schedule_thr_prgr_later_cleanup_op(free_entries, allocated.cast(), op, bytes);
}

// Port of erts/emulator/beam/erl_db.c:956 (free_meta_name_tab_entries), OTP-29.1.1.
fn free_entries(data: *mut ()) {
    let allocation = data.cast::<AllocatedEntries>();
    // SAFETY: data is the live DB_NTAB_ENT allocation passed to the once-only cleanup callback.
    // Thread progress excludes all readers at this point.
    drop(unsafe {
        AllocBlock::from_raw(
            NonNull::new_unchecked(data.cast()),
            ErtsAlcType::DB_NTAB_ENT,
            allocation_size((*allocation).entries.capacity) / size_of::<u64>(),
        )
    });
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
