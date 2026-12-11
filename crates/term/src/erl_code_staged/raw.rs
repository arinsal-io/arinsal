//! Port of erts/emulator/beam/erl_code_staged.h, OTP-29.1.1.

use std::cell::UnsafeCell;
use std::marker::PhantomData;
use std::mem::{MaybeUninit, size_of};
use std::ptr::{self, NonNull};
use std::sync::atomic::Ordering;

use arinsal_alloc::typed::{erts_alloc, erts_free};

use super::StagedObject;
use crate::code_ix::{erts_active_code_ix, erts_staging_code_ix};
use crate::raw::rwmtx_data::{RwMtxData, RwMtxWriteGuard};
use crate::{
    ERTS_NUM_CODE_IX, HashEntry, HashFunctions, HashValue, IndexEntry, IndexSlot, IndexTable,
};

#[repr(C)]
struct Entry<T> {
    slot: IndexSlot,
    object: *const T,
}

impl<T> Entry<T> {
    fn new(object: *const T) -> Self {
        Self {
            slot: IndexSlot::new(),
            object,
        }
    }

    fn object(&self) -> &T {
        // SAFETY: the containing blob owns the initialized object.
        unsafe { &*self.object }
    }
}

impl<T> HashEntry for Entry<T> {}

impl<T> IndexEntry for Entry<T> {
    fn slot(&self) -> &IndexSlot {
        &self.slot
    }
}

#[repr(C)]
struct Blob<T> {
    object: MaybeUninit<T>,
    entryv: [Entry<T>; ERTS_NUM_CODE_IX],
}

struct Functions<S>(PhantomData<fn() -> S>);

// Port of erl_code_staged.h (ERTS_CODE_STAGED_TEMPLATE_T__, init_template).
struct Template<'a, S: StagedObject> {
    fields: &'a S::Template,
    source: Option<&'a Entry<S::Object>>,
}

impl<S: StagedObject> HashFunctions for Functions<S> {
    type Entry = Entry<S::Object>;
    type Template<'a> = Template<'a, S>;

    fn hash(&self, template: &Self::Template<'_>) -> HashValue {
        S::hash(template.fields)
    }

    fn cmp(&self, template: &Self::Template<'_>, entry: &Self::Entry) -> bool {
        S::matches(template.fields, entry.object())
    }

    // Port of erl_code_staged.h (alloc), OTP-29.1.1.
    fn alloc(&self, template: &Self::Template<'_>) -> *mut Self::Entry {
        let blob = if let Some(source) = template.source {
            source.object.cast_mut().cast::<Blob<S::Object>>()
        } else {
            let size = size_of::<Blob<S::Object>>();
            let blob = erts_alloc(S::OBJECT_ALLOC, size)
                .as_ptr()
                .cast::<Blob<S::Object>>();
            if let Some(bytes) = S::entry_bytes() {
                bytes.fetch_add(size, Ordering::Relaxed);
            }
            // SAFETY: the aligned blob allocation includes the object field.
            let object = unsafe { &raw mut (*blob).object };
            // SAFETY: this field is uninitialized and private until hash_put.
            unsafe { object.write(MaybeUninit::new(S::initialize(template.fields))) };
            // SAFETY: the preceding write initialized the object in its final location.
            let initialized = unsafe { &*object.cast::<S::Object>() };
            S::finish_initialize(initialized);
            // SAFETY: the aligned blob allocation includes the entry vector.
            let entryv = unsafe { &raw mut (*blob).entryv };
            // SAFETY: the entry vector is uninitialized and private until hash_put.
            unsafe { entryv.write(std::array::from_fn(|_| Entry::new(object.cast()))) };
            blob
        };
        // SAFETY: the object begins the blob, and entryv is initialized in every live blob.
        let entries = unsafe { &(*blob).entryv };
        let entry = entries
            .iter()
            .find(|entry| entry.slot.index() < 0)
            .expect("unused blob entry");
        ptr::from_ref(entry).cast_mut()
    }

    // Port of erl_code_staged.h (free), OTP-29.1.1.
    fn free(&self, obj: *mut Self::Entry) {
        // SAFETY: hash_erase unlinked this live entry under the staged write lock.
        let entry = unsafe { &*obj };
        entry.slot.reset();
        let blob = entry.object.cast_mut().cast::<Blob<S::Object>>();
        // SAFETY: the object is the blob's first field and the lock protects entryv membership.
        if unsafe { &(*blob).entryv }
            .iter()
            .all(|member| member.slot.index() == -1)
        {
            // SAFETY: no index links the blob, and the write lock serializes reclamation.
            unsafe { ptr::drop_in_place(entry.object.cast_mut()) };
            erts_free(S::OBJECT_ALLOC, NonNull::new(blob.cast()).unwrap());
            if let Some(bytes) = S::entry_bytes() {
                bytes.fetch_sub(size_of::<Blob<S::Object>>(), Ordering::Relaxed);
            }
        }
    }
}

/// `static ErtsStagedTable export_tables / fun_tables`: the storage of a file's staged table,
/// built in place by its `*_init` function during `erl_init` and read directly afterwards.
// Port of erts/emulator/beam/erl_code_staged.h (ERTS_CODE_STAGED_FUNC__(init), the
// `export_tables`/`fun_tables` statics of export.c and erl_fun.c), OTP-29.1.1.
pub struct StagedTableStatic<S: StagedObject>(UnsafeCell<MaybeUninit<StagedTable<S>>>);

// SAFETY: `init` writes the storage once on the main thread during `erl_init` before any reader
// or scheduler thread starts. After initialization the storage is never reassigned, and
// `StagedTable` synchronizes mutations.
unsafe impl<S: StagedObject> Sync for StagedTableStatic<S> {}

impl<S: StagedObject> StagedTableStatic<S> {
    /// Uninitialized storage, as a C static.
    pub const fn new() -> Self {
        Self(UnsafeCell::new(MaybeUninit::uninit()))
    }

    /// `staged_init`: build the tables in place.
    pub fn init(&self) {
        // SAFETY: the single init call runs in single-threaded `erl_init` before any reader.
        unsafe { self.0.get().write(MaybeUninit::new(StagedTable::new())) };
    }

    /// The initialized table.
    #[inline(always)]
    pub fn get(&self) -> &StagedTable<S> {
        // SAFETY: the cell belongs to this static and is immutable after init.
        let table = unsafe { &*self.0.get() };
        // SAFETY: `init` ran during `erl_init` before any lookup or staging operation.
        unsafe { table.assume_init_ref() }
    }
}

impl<S: StagedObject> Default for StagedTableStatic<S> {
    fn default() -> Self {
        Self::new()
    }
}

/// Per-index hash and index tables with the staged lock from `erl_code_staged.h`.
pub struct StagedTable<S: StagedObject> {
    tables: [IndexTable<Functions<S>>; ERTS_NUM_CODE_IX],
    lock: RwMtxData<()>,
}

// SAFETY: the staged lock protects changes to the staging table. Index rotation holds the same
// lock and waits for thread progress before a retired reader index can be written again.
unsafe impl<S: StagedObject> Sync for StagedTable<S> {}

impl<S: StagedObject> StagedTable<S> {
    /// `staged_init` in erl_code_staged.h.
    pub fn new() -> Self {
        Self {
            tables: std::array::from_fn(|_| {
                IndexTable::new(
                    S::TABLE_ALLOC,
                    S::TABLE_NAME,
                    S::TABLE_SIZE,
                    S::TABLE_LIMIT,
                    Functions(PhantomData),
                )
            }),
            lock: RwMtxData::new(()),
        }
    }

    #[inline(always)]
    fn table(&self, ix: usize) -> &IndexTable<Functions<S>> {
        &self.tables[ix]
    }

    /// `staged_info(to, to_arg)`: `index_info` of the active table and `hash_info` of the
    /// staging one, under the staged write lock unless `crash_dumping`.
    // Port of erts/emulator/beam/erl_code_staged.h (ERTS_CODE_STAGED_FUNC__(info)), OTP-29.1.1.
    pub fn info(&self, to: &mut impl std::io::Write, crash_dumping: bool) {
        let _lock = (!crash_dumping).then(|| self.write_lock());
        self.table(crate::code_ix::erts_active_code_ix())
            .index_info(to);
        self.table(crate::code_ix::erts_staging_code_ix())
            .hash_info(to);
    }

    /// Staged write lock, also acquired by code-index rotation.
    pub fn write_lock(&self) -> RwMtxWriteGuard<'_, ()> {
        self.lock.write()
    }

    /// Lock-free `staged_get` with the caller's code index.
    #[inline]
    pub fn get(&self, fields: &S::Template, ix: usize) -> Option<&S::Object> {
        self.table(ix)
            .get(&Template {
                fields,
                source: None,
            })
            .map(Entry::object)
    }

    /// `staged_put`: the loader holding staging permission inserts into the staging index.
    pub fn put(&self, fields: &S::Template) -> &S::Object {
        let ix = erts_staging_code_ix();
        let _lock = self.write_lock();
        self.put_entry(
            &Template {
                fields,
                source: None,
            },
            ix,
        )
    }

    fn put_entry(&self, template: &Template<'_, S>, ix: usize) -> &S::Object {
        // SAFETY: the caller holds the staged write lock and ix is the staging index.
        unsafe { self.tables[ix].put_entry_shared(template) }.object()
    }

    /// `staged_upsert`: active lookup, staging lookup and, on a miss, staged insertion.
    pub fn upsert(&self, fields: &S::Template) -> &S::Object {
        let template = Template {
            fields,
            source: None,
        };
        let mut requires_insertion = false;
        loop {
            let active = erts_active_code_ix();
            if let Some(entry) = self.table(active).get(&template) {
                return entry.object();
            }
            if requires_insertion {
                let _lock = self.write_lock();
                if active == erts_active_code_ix() {
                    return self.put_entry(&template, erts_staging_code_ix());
                }
            } else {
                let _lock = self.lock.read();
                if active == erts_active_code_ix() {
                    if let Some(entry) = self.table(erts_staging_code_ix()).get(&template) {
                        return entry.object();
                    }
                    requires_insertion = true;
                }
            }
        }
    }

    /// `staged_start_staging`: copy the per-index field and share each active entry's blob.
    pub fn start_staging(&self, active: usize, staging: usize) {
        debug_assert_ne!(active, staging);
        let _lock = self.write_lock();
        let src = self.table(active);
        let dst_entries = self.table(staging).num_entries();
        for i in 0..src.num_entries() as usize {
            let entry = src.lookup_published(i).expect("active staged entry");
            S::stage(entry.object(), active, staging);
            // SAFETY: each indexed object is the first field of its live blob.
            let blob = unsafe { &*entry.object.cast::<Blob<S::Object>>() };
            let in_dst = blob.entryv.iter().any(|member| {
                let i = member.slot.index();
                i >= 0
                    && i < dst_entries
                    && self
                        .table(staging)
                        .lookup_published(i as usize)
                        .is_some_and(|dst| dst.object == entry.object)
            });
            if !in_dst {
                self.put_entry(
                    &Template {
                        fields: S::template(entry.object()),
                        source: Some(entry),
                    },
                    staging,
                );
            }
        }
    }

    /// `staged_list_size` for a selected code index.
    pub fn len(&self, ix: usize) -> usize {
        self.table(ix).num_entries() as usize
    }

    /// `staged_foreach` in index insertion order.
    pub fn objects(&self, ix: usize) -> impl DoubleEndedIterator<Item = &S::Object> {
        (0..self.len(ix)).map(move |i| {
            self.table(ix)
                .lookup_published(i)
                .expect("staged entry")
                .object()
        })
    }

    /// `staged_table_size` of all code indexes.
    pub fn table_bytes(&self) -> usize {
        let _lock = self.lock.read();
        (0..ERTS_NUM_CODE_IX)
            .map(|ix| self.table(ix).table_bytes())
            .sum()
    }
}

impl<S: StagedObject> Default for StagedTable<S> {
    fn default() -> Self {
        Self::new()
    }
}
