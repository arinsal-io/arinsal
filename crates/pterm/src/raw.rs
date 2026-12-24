// Port of erts/emulator/beam/erl_bif_persistent.c (hash_table, copy_table), OTP-29.1.1.

use super::{EraseContext, PutContext, PutNewConflict, Store, TableUpdate, lookup_hash};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_term::{
    LiteralAreaOwner, ShCopy, Term, copy_literal_areas, copy_shared_calculate, copy_shared_perform,
    exact_eq,
    raw::{BlockHeap, cleanup_off_heap},
};
use arinsal_thr_progress::raw::ErtsThrPrgrLaterOp;
use std::mem::{MaybeUninit, size_of};
use std::ptr::{self, NonNull};
use std::sync::{
    Mutex,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};

// Port of erl_bif_persistent.c (term_to_area, put_common) and global.h (ErtsLiteralArea).
#[repr(C)]
struct LiteralArea {
    off_heap: usize,
    end: *mut u64,
}

/// The literal areas one `erts_debug_foreach_persistent_term_off_heap` walk has reported, so a
/// area reachable from the table, the delete queue and the release queue is reported once.
// Port of erts/emulator/beam/erl_bif_persistent.c (accessed_literal_areas,
// erts_debug_have_accessed_literal_area, erts_debug_save_accessed_literal_area), OTP-29.1.1.
#[derive(Default)]
pub struct AccessedLiteralAreas(Vec<usize>);

impl AccessedLiteralAreas {
    /// `func(lap->off_heap)` unless the area at `area` was reported before.
    // Port of erts/emulator/beam/erl_bif_persistent.c (debug_area_off_heap), OTP-29.1.1.
    pub(super) fn debug_area_off_heap(&mut self, area: usize, func: &mut impl FnMut(usize)) {
        if !self.0.contains(&area) {
            // `area` is the address of a live literal-area header: the caller reached it from a
            // table bucket, a queued delete op or a release queue entry while thread progress
            // is blocked.
            func(
                literal_area(NonNull::new(area as *mut LiteralArea).expect("literal area address"))
                    .off_heap,
            );
            self.0.push(area);
        }
    }

    /// `ref->literal_area` of a release-queue entry, `lareas[i]` of the collector's areas.
    pub(super) fn literal_area_off_heap(
        &mut self,
        area: &LiteralAreaOwner,
        func: &mut impl FnMut(usize),
    ) {
        self.debug_area_off_heap(area.address(), func);
    }

    /// `ERTS_COPY_LITERAL_AREA()`, a published area the collector still owns.
    pub(super) fn copy_literal_area_off_heap(&mut self, func: &mut impl FnMut(usize)) {
        let area = arinsal_term::raw::copy_literal_area_ptr();
        if !area.is_null() {
            self.debug_area_off_heap(area.addr(), func);
        }
    }
}

/// One occupied bucket, pointing at the tuple at the head of its literal area.
#[derive(Clone, Copy)]
pub struct Bucket(Term);

impl Bucket {
    /// Read the persistent key and value from the live tuple.
    pub fn pair(self) -> (Term, Term) {
        // SAFETY: every occupied bucket holds a live two-tuple by construction.
        unsafe { arinsal_term::raw::Tuple2::from_validated(self.0) }.pair()
    }

    fn area(self) -> NonNull<LiteralArea> {
        // SAFETY: a bucket's tuple is the first object just after its literal-area header.
        let tuple = unsafe { self.0.raw_ptr() };
        let area = tuple.cast_mut().cast::<LiteralArea>().wrapping_sub(1);
        NonNull::new(area).expect("persistent tuple area")
    }

    /// The allocated size of the tuple's literal area.
    pub fn bytes(self) -> usize {
        self.range().1 - self.area().as_ptr().addr()
    }

    fn range(self) -> (usize, usize) {
        let area = self.area();
        let end = literal_area(area).end;
        (area.as_ptr().wrapping_add(1).addr(), end.addr())
    }
}

/// Unique owner of the bucket's area before publication and after deletion.
pub(super) struct Stored(Bucket);

impl Stored {
    // Port of erts/emulator/beam/erl_bif_persistent.c:736-759 (put_common: INITIALIZE_SHCOPY,
    // copy_literals = 1, copy_shared_calculate, ERTS_ALC_T_LITERAL area, copy_shared_perform),
    // OTP-29.1.1.
    pub(super) fn copy_tuple(key: Term, value: Term) -> Self {
        let mut heap = [2 << 6, key.tagged_word(), value.tagged_word()];
        let mut info = ShCopy::new(true, copy_literal_areas());
        // SAFETY: the local array is a live two-tuple whose elements are terms of the calling
        // process, which nothing else reads or moves until the perform below restores them.
        let (tuple, words) = unsafe {
            let tuple = Term::from_raw_bits(heap.as_mut_ptr().addr() as u64 | 2);
            (tuple, copy_shared_calculate(tuple, &mut info))
        };
        let bytes = size_of::<LiteralArea>() + words * size_of::<u64>();
        let area = allocate(ErtsAlcType::LITERAL, bytes).cast::<LiteralArea>();
        let start = area.as_ptr().wrapping_add(1).cast::<u64>();
        // SAFETY: the new area has exactly `words` fresh writable words after its header.
        let destination =
            unsafe { std::slice::from_raw_parts_mut(start.cast::<MaybeUninit<u64>>(), words) };
        let mut copy = BlockHeap::over_uninit(destination);
        // SAFETY: `tuple` and `info` come from the calculation above, with nothing run on the
        // term since; the header belongs to the allocation the copy fills.
        let term = unsafe {
            let term = copy_shared_perform(tuple, words, &mut info, &mut copy);
            area.as_ptr().write(LiteralArea {
                off_heap: copy.into_off_heap(),
                end: start.add(words),
            });
            term
        };
        debug_assert_eq!(term.tagged_word(), start.addr() as u64 | 2);
        arinsal_term::validate::note_stable_range(start.addr(), words * size_of::<u64>());
        Self(Bucket(term))
    }

    fn into_bucket(self) -> Bucket {
        let bucket = self.0;
        std::mem::forget(self);
        bucket
    }

    pub(super) fn value(&self) -> Term {
        self.0.pair().1
    }

    // Port of erl_bif_persistent.c (delete_tuple -> erts_queue_release_literals).
    pub(super) fn into_literal_area(self) -> LiteralAreaOwner {
        let area = self.into_bucket().area();
        // SAFETY: Stored relinquished its unique ownership of the initialized literal block.
        unsafe { arinsal_term::raw::take_literal_area(area.cast()) }
    }
}

// Port of erts/emulator/beam/beam_bif_load.c (ErtsLiteralAreaRef,
// erts_queue_release_literals, rla_switch_area), OTP-29.1.1.
#[repr(C)]
struct ErtsLiteralAreaRef {
    literal_area: LiteralAreaOwner,
    next: usize,
}

#[derive(Default)]
pub(super) struct ReleaseLiteralAreaQueue {
    links: Mutex<ReleaseLiteralAreaLinks>,
}

#[derive(Default)]
struct ReleaseLiteralAreaLinks {
    first: usize,
    last: usize,
}

impl ReleaseLiteralAreaQueue {
    pub(super) fn push(&self, area: LiteralAreaOwner) {
        let bytes = size_of::<ErtsLiteralAreaRef>();
        let node = erts_alloc_fnf(ErtsAlcType::LITERAL_REF, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::LITERAL_REF, bytes))
            .cast::<ErtsLiteralAreaRef>();
        // SAFETY: the freshly allocated node is still private.
        unsafe {
            node.as_ptr().write(ErtsLiteralAreaRef {
                literal_area: area,
                next: 0,
            });
        }
        let mut links = self.links.lock().expect("literal release queue poisoned");
        if links.last == 0 {
            links.first = node.as_ptr() as usize;
        } else {
            // SAFETY: the queue lock protects the live tail link.
            unsafe { (*(links.last as *mut ErtsLiteralAreaRef)).next = node.as_ptr() as usize };
        }
        links.last = node.as_ptr() as usize;
    }

    fn pop(&self) -> Option<NonNull<ErtsLiteralAreaRef>> {
        let mut links = self.links.lock().expect("literal release queue poisoned");
        let node = NonNull::new(links.first as *mut ErtsLiteralAreaRef)?;
        // SAFETY: the head is still linked and protected by the queue lock.
        links.first = unsafe { (*node.as_ptr()).next };
        if links.first == 0 {
            links.last = 0;
        }
        Some(node)
    }

    // Port of erts/emulator/beam/beam_bif_load.c (erts_debug_foreach_release_literal_area_off_heap:
    // the `release_literal_areas.first` loop under `release_literal_areas.mtx`), OTP-29.1.1.
    pub(super) fn debug_foreach_off_heap(
        &self,
        accessed: &mut AccessedLiteralAreas,
        func: &mut impl FnMut(usize),
    ) {
        let links = self.links.lock().expect("literal release queue poisoned");
        let mut node = links.first;
        while node != 0 {
            // SAFETY: the queue lock keeps every linked node live.
            let node_ref = unsafe { &*(node as *const ErtsLiteralAreaRef) };
            accessed.literal_area_off_heap(&node_ref.literal_area, func);
            node = node_ref.next;
        }
    }

    pub(super) fn switch_area(&self) -> bool {
        let Some(node) = self.pop() else {
            return set_copy_literal_area(None);
        };
        // SAFETY: the collector has unlinked the node and owns the area it carries.
        let area = unsafe { node.as_ptr().read() }.literal_area;
        set_copy_literal_area(Some(area));
        erts_free(ErtsAlcType::LITERAL_REF, node.cast());
        true
    }
}

impl Drop for ReleaseLiteralAreaQueue {
    fn drop(&mut self) {
        while let Some(node) = self.pop() {
            // SAFETY: the detached node is exclusively owned by this queue.
            drop(unsafe { node.as_ptr().read() });
            erts_free(ErtsAlcType::LITERAL_REF, node.cast());
        }
    }
}

pub(super) fn take_copy_literal_area() -> Option<LiteralAreaOwner> {
    let area = NonNull::new(arinsal_term::raw::copy_literal_area_ptr())?;
    // SAFETY: the collector is the only owner of the published pointer. It replaces
    // the pointer, then holds this allocation until the old block counters drain.
    Some(unsafe { arinsal_term::raw::take_literal_area(area) })
}

fn set_copy_literal_area(area: Option<LiteralAreaOwner>) -> bool {
    let area = area.map_or(ptr::null_mut(), LiteralAreaOwner::into_raw);
    // SAFETY: the collector serializes publication, and retains the old area in block_area.
    unsafe { arinsal_term::raw::publish_copy_literal_area(area) };
    !area.is_null()
}

/// The header of a live literal area.
fn literal_area<'a>(area: NonNull<LiteralArea>) -> &'a LiteralArea {
    // SAFETY: every caller holds a live literal area: a bucket, its unique owner, an
    // OldLiteral, or a walk that blocks thread progress.
    unsafe { &*area.as_ptr() }
}

impl Drop for Stored {
    fn drop(&mut self) {
        let area = self.0.area();
        // SAFETY: this is the unique owner of the live literal area and its off-heap chain.
        unsafe { cleanup_off_heap(literal_area(area).off_heap) };
        arinsal_term::validate::forget_stable_range(area.as_ptr().wrapping_add(1).addr());
        erts_free(ErtsAlcType::LITERAL, area.cast());
    }
}

fn allocate(ty: ErtsAlcType, bytes: usize) -> NonNull<u8> {
    erts_alloc_fnf(ty, bytes).unwrap_or_else(|_| erts_alloc_enomem(ty, bytes))
}

impl Store {
    /// Load the hash table for a trapped enumeration.
    ///
    /// # Safety
    /// The caller holds update permission until every use of the snapshot has finished.
    pub unsafe fn trap_table(&self) -> TableRef {
        self.active_table()
    }

    /// Save a put operation's state while the process holds update permission.
    ///
    /// # Safety
    /// The caller holds update permission throughout the lifetime of the copy context,
    /// and keeps its input terms live (with GC disabled while the context is parked).
    pub unsafe fn put_context(
        &self,
        key: Term,
        value: Term,
        only_new: bool,
    ) -> Result<Option<PutContext>, PutNewConflict> {
        self.prepare_put(key, value, only_new)
    }

    /// Save an erase operation's state while the process holds update permission.
    ///
    /// # Safety
    /// The caller holds update permission throughout the lifetime of the copy context.
    pub unsafe fn erase_context(&self, key: Term) -> Option<EraseContext> {
        self.prepare_erase(key)
    }

    /// Prepare a replacement for the complete table.
    ///
    /// # Safety
    /// The caller holds update permission until the prepared table is published.
    pub unsafe fn clear_context(&self) -> TableUpdate {
        self.prepare_clear()
    }

    /// Install the fast update fields or transfer the new table into the later op.
    ///
    /// # Safety
    /// The caller owns update permission and schedules the returned table for publication.
    pub unsafe fn schedule_update(&self, update: TableUpdate) -> *mut () {
        self.stage_update(update).cast()
    }

    pub(super) fn stage_update(&self, update: TableUpdate) -> *mut HashTable {
        if let Some(table) = update.new_table {
            return table.into_raw();
        }
        let term = update
            .fast_update_term
            .map_or(Term::NIL, |stored| stored.into_bucket().0);
        self.fast_update
            .index
            .store(update.fast_update_index, Ordering::Relaxed);
        self.fast_update
            .term
            .store(new_bucket(term), Ordering::Relaxed);
        self.active_table().as_ptr()
    }

    // Port of erl_bif_persistent.c (table_updater).
    pub(super) fn apply_update(&self, next: *mut HashTable) -> Option<DeleteOp> {
        let current = self.active_table();
        if next == current.as_ptr() {
            let index = self.fast_update.index.load(Ordering::Relaxed);
            // stage_update transferred ownership of the new literal to this store.
            let word = self.fast_update.term.load(Ordering::Relaxed);
            current.replace(index, word).map(DeleteOp::tuple)
        } else {
            self.table.store(next, Ordering::Release);
            Some(DeleteOp::table(Table::from_raw(current.as_ptr())))
        }
    }

    /// Publish the staged table change and return the delete operation to schedule.
    ///
    /// # Safety
    /// The caller holds update permission for this change and has reached the publication
    /// thread-progress point. It schedules any returned deletion on the same thread.
    pub unsafe fn table_updater(
        &self,
        data: *mut (),
    ) -> Option<(*mut (), *mut ErtsThrPrgrLaterOp, Option<usize>)> {
        self.apply_update(data.cast())
            .map(|op| self.delete_queue.append(op))
    }

    /// The off-heap list of every literal area of the active table, then of the tables and
    /// literals the delete queue holds, each once.
    // Port of erts/emulator/beam/erl_bif_persistent.c (erts_debug_foreach_persistent_term_off_heap:
    // `the_hash_table` and `delete_queue_head`), OTP-29.1.1.
    pub fn debug_foreach_table_off_heap(
        &self,
        accessed: &mut AccessedLiteralAreas,
        mut func: impl FnMut(usize),
    ) {
        self.active_table()
            .debug_foreach_off_heap(accessed, &mut func);
        self.delete_queue.debug_foreach(|op| {
            op.debug_foreach_off_heap(accessed, &mut func);
        });
    }

    /// The off-heap lists of the areas of the table a queued `table_updater` later op carries
    /// as `data` ([`Store::schedule_update`]); the caller blocks thread progress, so the table
    /// is live.
    // Port of erts/emulator/beam/erl_bif_persistent.c (debug_handle_table), OTP-29.1.1.
    pub fn debug_handle_table(
        &self,
        data: *mut (),
        accessed: &mut AccessedLiteralAreas,
        mut func: impl FnMut(usize),
    ) {
        TableRef::from_ptr(data.cast()).debug_foreach_off_heap(accessed, &mut func);
    }

    /// The off-heap lists of the literal areas waiting for release, then of the area the
    /// collector copies from and the one it blocks on.
    // Port of erts/emulator/beam/beam_bif_load.c (erts_debug_foreach_release_literal_area_off_heap),
    // OTP-29.1.1.
    pub fn debug_foreach_release_literal_area_off_heap(
        &self,
        accessed: &mut AccessedLiteralAreas,
        mut func: impl FnMut(usize),
    ) {
        self.retired.debug_foreach_off_heap(accessed, &mut func);
        accessed.copy_literal_area_off_heap(&mut func);
        if let Some(area) = &self.lock_collector().block_area {
            accessed.literal_area_off_heap(area, &mut func);
        }
    }

    /// Delete the ready prefix and return the number of literal areas queued for release.
    ///
    /// # Safety
    /// `data` is this store's scheduled delete op and its thread-progress point has passed.
    pub unsafe fn scheduled_deleter(&self, data: *mut ()) -> usize {
        self.run_deletes(data)
    }

    pub(super) fn run_deletes(&self, data: *mut ()) -> usize {
        let list = self.delete_queue.ready(data);
        let mut retired = 0;
        for op in list {
            op.delete(|literal| retired += usize::from(self.retire(literal)));
        }
        retired
    }
}

// Port of erl_bif_persistent.c (fast_update_index, fast_update_term).
#[derive(Default)]
pub(super) struct FastUpdate {
    index: AtomicUsize,
    term: AtomicU64,
}

/// The header preceding the inline array of atomic bucket words.
#[repr(C)]
pub(super) struct HashTable {
    pub(super) allocated: usize,
    pub(super) num_entries: AtomicUsize,
    pub(super) mask: usize,
    pub(super) first_to_delete: usize,
    pub(super) num_to_delete: usize,
    delete_op: DeleteNode,
}

// `offsetof(HashTable, term)` and `sizeof(OldLiteral)` on 64-bit: `info/0` and the cleanup
// sizes given to thread progress count them.
const _: () = assert!(size_of::<HashTable>() == 96);
const _: () = assert!(size_of::<OldLiteral>() == 72);

#[repr(C)]
enum DeleteType {
    Tuple,
    Table,
}

// Port of erl_bif_persistent.c (DeleteOp and OldLiteral).
#[repr(C)]
struct DeleteNode {
    kind: DeleteType,
    next: *mut DeleteNode,
    later_op: ErtsThrPrgrLaterOp,
    is_scheduled: i32,
}

impl DeleteNode {
    fn new(kind: DeleteType) -> Self {
        Self {
            kind,
            next: ptr::null_mut(),
            later_op: ErtsThrPrgrLaterOp::new(),
            is_scheduled: 1,
        }
    }
}

#[repr(C)]
struct OldLiteral {
    term: Term,
    area: NonNull<LiteralArea>,
    delete_op: DeleteNode,
}

/// A retired literal or table, with its embedded thread-progress operation.
pub struct DeleteOp(NonNull<DeleteNode>);

// SAFETY: this handle owns the node and its object until it is transferred to the locked queue.
unsafe impl Send for DeleteOp {}

impl DeleteOp {
    pub(super) fn table(table: Table) -> Self {
        let table = table.into_raw();
        // SAFETY: the former table allocation is now owned by this deletion operation.
        let op = unsafe { &raw mut (*table).delete_op };
        Self(NonNull::new(op).expect("table delete op"))
    }

    pub(super) fn tuple(stored: Stored) -> Self {
        let bucket = stored.into_bucket();
        let old =
            allocate(ErtsAlcType::RELEASE_LAREA, size_of::<OldLiteral>()).cast::<OldLiteral>();
        // SAFETY: the aligned block is fresh and large enough for OldLiteral.
        let op = unsafe {
            old.as_ptr().write(OldLiteral {
                term: bucket.0,
                area: bucket.area(),
                delete_op: DeleteNode::new(DeleteType::Tuple),
            });
            &raw mut (*old.as_ptr()).delete_op
        };
        Self(NonNull::new(op).expect("literal delete op"))
    }

    fn table_ref(&self) -> TableRef {
        // SAFETY: called for the Table variant, whose node is embedded in the HashTable header.
        let ptr = unsafe {
            self.0
                .as_ptr()
                .byte_sub(std::mem::offset_of!(HashTable, delete_op))
                .cast()
        };
        TableRef::from_ptr(ptr)
    }

    fn old_literal(&self) -> *mut OldLiteral {
        // SAFETY: called for the Tuple variant, whose node is embedded in an OldLiteral.
        unsafe {
            self.0
                .as_ptr()
                .byte_sub(std::mem::offset_of!(OldLiteral, delete_op))
                .cast()
        }
    }

    fn kind(&self) -> &DeleteType {
        // SAFETY: the handle owns the node, or the caller holds the delete queue lock, and the
        // node is not freed before its own delete runs.
        unsafe { &self.0.as_ref().kind }
    }

    /// The area of a Tuple node's `OldLiteral`.
    fn old_area(&self) -> NonNull<LiteralArea> {
        // SAFETY: a Tuple node is embedded in a live OldLiteral that owns its area until the
        // delete op runs.
        unsafe { (*self.old_literal()).area }
    }

    pub(super) fn delete(self, mut visit: impl FnMut(Stored)) {
        match self.kind() {
            DeleteType::Table => {
                let old = Table::from_raw(self.table_ref().as_ptr());
                old.as_ref().literals_to_delete().for_each(visit);
            }
            DeleteType::Tuple => {
                let old = self.old_literal();
                // SAFETY: this DeleteOp owns the old literal and its detached wrapper.
                let bucket = Bucket(unsafe { (*old).term });
                visit(Stored(bucket));
                erts_free(
                    ErtsAlcType::RELEASE_LAREA,
                    NonNull::new(old).unwrap().cast(),
                );
            }
        }
    }

    // Port of erts/emulator/beam/erl_bif_persistent.c (debug_delete_op_foreach_off_heap),
    // OTP-29.1.1.
    pub(super) fn debug_foreach_off_heap(
        &self,
        accessed: &mut AccessedLiteralAreas,
        func: &mut impl FnMut(usize),
    ) {
        match self.kind() {
            DeleteType::Table => self.table_ref().debug_foreach_off_heap(accessed, func),
            DeleteType::Tuple => {
                accessed.debug_area_off_heap(self.old_area().as_ptr().addr(), func)
            }
        }
    }

    pub(super) fn cleanup_bytes(&self) -> Option<usize> {
        match self.kind() {
            DeleteType::Table => {
                let table = self.table_ref();
                let (first, count) = table.deletion_range();
                match count {
                    0 => Some(table.bytes()),
                    1 => Some(table.bytes() + table.bucket(first).expect("deleted bucket").bytes()),
                    _ => None,
                }
            }
            DeleteType::Tuple => {
                let area = self.old_area();
                let end = literal_area(area).end;
                Some(end.addr() - area.as_ptr().addr() + size_of::<OldLiteral>())
            }
        }
    }
}

/// The pending deletion list of erl_bif_persistent.c.
#[derive(Default)]
pub(super) struct DeleteQueue(Mutex<DeleteQueueState>);

#[derive(Default)]
struct DeleteQueueState {
    head: Option<NonNull<DeleteNode>>,
    tail: Option<NonNull<DeleteNode>>,
}

// SAFETY: the list owns all its nodes and only traverses or mutates them under its mutex.
unsafe impl Send for DeleteQueueState {}

impl DeleteQueue {
    // Port of erl_bif_persistent.c (append_to_delete_queue).
    pub(super) fn append(&self, op: DeleteOp) -> (*mut (), *mut ErtsThrPrgrLaterOp, Option<usize>) {
        let bytes = op.cleanup_bytes();
        let mut queue = self.0.lock().unwrap();
        if let Some(tail) = queue.tail {
            // SAFETY: the tail belongs to the queue locked above and is still linked.
            unsafe { (*tail.as_ptr()).next = op.0.as_ptr() };
        } else {
            queue.head = Some(op.0);
        }
        queue.tail = Some(op.0);
        // SAFETY: the just-linked node cannot be freed before its own later op runs.
        let later_op = unsafe { &raw mut (*op.0.as_ptr()).later_op };
        (op.0.as_ptr().cast(), later_op, bytes)
    }

    // Port of erl_bif_persistent.c (list_to_delete).
    pub(super) fn ready(&self, data: *mut ()) -> DeleteList {
        let mut queue = self.0.lock().unwrap();
        let mut current = NonNull::new(data.cast::<DeleteNode>()).expect("scheduled delete op");
        // SAFETY: the scheduler holds this node live until its callback runs, and the queue
        // lock protects all is_scheduled and next fields.
        unsafe {
            debug_assert_ne!((*current.as_ptr()).is_scheduled, 0);
            (*current.as_ptr()).is_scheduled = 0;
            if queue.head != Some(current) {
                return DeleteList(None);
            }
            let first = current;
            while let Some(next) = NonNull::new((*current.as_ptr()).next) {
                if (*next.as_ptr()).is_scheduled != 0 {
                    break;
                }
                current = next;
            }
            queue.head = NonNull::new((*current.as_ptr()).next);
            (*current.as_ptr()).next = ptr::null_mut();
            if queue.head.is_none() {
                queue.tail = None;
            }
            DeleteList(Some(first))
        }
    }

    /// Every table or literal a queued op holds, for `debug_delete_op_foreach_off_heap`.
    // Port of erts/emulator/beam/erl_bif_persistent.c (erts_debug_foreach_persistent_term_off_heap:
    // the `delete_queue_head` loop under `delete_queue_mtx`), OTP-29.1.1.
    pub(super) fn debug_foreach(&self, f: impl FnMut(DeleteOp)) {
        let queue = self.0.lock().unwrap();
        DeleteList(queue.head).for_each(f);
    }

    /// Every queued op, for a store dropped with no reader left.
    pub(super) fn drain(&self) -> DeleteList {
        let mut queue = self.0.lock().unwrap();
        DeleteList(std::mem::take(&mut *queue).head)
    }
}

pub(super) struct DeleteList(Option<NonNull<DeleteNode>>);

impl Iterator for DeleteList {
    type Item = DeleteOp;

    fn next(&mut self) -> Option<DeleteOp> {
        let op = self.0?;
        // SAFETY: this iterator owns the detached nodes that have finished thread progress.
        self.0 = NonNull::new(unsafe { op.as_ref().next });
        Some(DeleteOp(op))
    }
}

/// The word of an empty bucket.
const EMPTY_BUCKET: u64 = Term::NIL.tagged_word() << HASH_BITS;
/// A bucket word is the tuple's 48-bit address above the 16 highest bits of the key's hash.
/// `literal_alloc`, where the tuples live, gets no address that needs more: the runtime ends when
/// the system returns one (crates/alloc/src/raw/mmap.rs, `obtained`).
const HASH_BITS: u32 = 16;

fn tagged_bucket(tuple: Term, hash: u64) -> u64 {
    debug_assert_eq!(tuple.tagged_word() >> (64 - HASH_BITS), 0);
    tuple.tagged_word() << HASH_BITS | hash >> (64 - HASH_BITS)
}

/// The bucket word of a `{Key, Value}` tuple or NIL.
fn new_bucket(value: Term) -> u64 {
    if value == Term::NIL {
        EMPTY_BUCKET
    } else {
        tagged_bucket(value, lookup_hash(Bucket(value).pair().0))
    }
}

fn bucket_term(word: u64) -> Term {
    // SAFETY: a bucket word holds NIL or the address of a live two-tuple above its hash bits.
    unsafe { Term::from_raw_bits(word >> HASH_BITS) }
}

/// The active or temporary table address protected by update permission and thread progress.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct TableRef(NonNull<HashTable>);

// SAFETY: the owner keeps the allocation live through update permission or thread progress.
// Shared reads access immutable header fields and atomic bucket words.
unsafe impl Send for TableRef {}
// SAFETY: the same shared read invariants apply on every scheduler.
unsafe impl Sync for TableRef {}

impl TableRef {
    pub(super) fn from_ptr(ptr: *mut HashTable) -> Self {
        Self(NonNull::new(ptr).expect("persistent-term table"))
    }

    pub(super) fn as_ptr(self) -> *mut HashTable {
        self.0.as_ptr()
    }

    pub(super) fn allocated(self) -> usize {
        // SAFETY: the active or temporary table is live and allocated is immutable.
        unsafe { (*self.as_ptr()).allocated }
    }

    // Port of erl_bif_persistent.c (sizeof_HashTable).
    /// Bytes in the live table header and inline bucket array.
    pub fn bytes(self) -> usize {
        size_of::<HashTable>() + self.allocated() * size_of::<AtomicU64>()
    }

    /// Number of occupied buckets.
    pub fn len(self) -> usize {
        // SAFETY: the active or temporary table is live and its count is atomic.
        unsafe { (*self.as_ptr()).num_entries.load(Ordering::Relaxed) }
    }

    /// Whether the table contains any buckets with terms.
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }

    /// The next occupied bucket and the index at which to resume scanning.
    pub fn entry_from(self, idx: usize) -> Option<(usize, Bucket)> {
        (idx..self.allocated())
            .find_map(|index| self.bucket(index).map(|bucket| (index + 1, bucket)))
    }

    // Port of erts/emulator/beam/erl_bif_persistent.c (debug_table_foreach_off_heap),
    // OTP-29.1.1.
    pub(super) fn debug_foreach_off_heap(
        self,
        accessed: &mut AccessedLiteralAreas,
        func: &mut impl FnMut(usize),
    ) {
        for index in 0..self.allocated() {
            if let Some(bucket) = self.bucket(index) {
                accessed.debug_area_off_heap(bucket.area().as_ptr().addr(), func);
            }
        }
    }

    pub(super) fn add_entry(self) {
        // SAFETY: the caller holds update permission for this live table.
        unsafe { (*self.as_ptr()).num_entries.fetch_add(1, Ordering::Relaxed) };
    }

    pub(super) fn remove_entry(self) {
        // SAFETY: the caller holds update permission for this live table.
        unsafe { (*self.as_ptr()).num_entries.fetch_sub(1, Ordering::Relaxed) };
    }

    fn bucket_ptr(self, index: usize) -> *mut AtomicU64 {
        debug_assert!(index < self.allocated());
        // SAFETY: index addresses one of the trailing bucket words in this live allocation.
        unsafe { self.as_ptr().add(1).cast::<AtomicU64>().add(index) }
    }

    // Port of erl_bif_persistent.c (set_bucket/get_bucket).
    fn init_bucket(self, index: usize, word: u64) {
        // SAFETY: copy_table initializes each bucket before any atomic access to that word.
        unsafe { self.bucket_ptr(index).write(AtomicU64::new(word)) };
    }

    fn bucket_word(self, index: usize) -> u64 {
        // SAFETY: the bucket has been initialized and the table is live.
        unsafe { (*self.bucket_ptr(index)).load(Ordering::Acquire) }
    }

    fn get_bucket(self, index: usize) -> Term {
        bucket_term(self.bucket_word(index))
    }

    fn set_bucket(self, index: usize, value: Term) {
        self.store_bucket(index, new_bucket(value));
    }

    fn store_bucket(self, index: usize, word: u64) {
        // SAFETY: the bucket has been initialized and the table is live.
        unsafe { (*self.bucket_ptr(index)).store(word, Ordering::Release) };
    }

    /// `erts_init_persistent_dumping`: overwrite the bucket words of this table with the
    /// `ErtsLiteralArea` addresses of its occupied buckets, packed at the front, and return
    /// them. The table is unusable afterwards; only a crash dump, with every other thread
    /// blocked, calls this.
    // Port of erts/emulator/beam/erl_bif_persistent.c (erts_init_persistent_dumping),
    // OTP-29.1.1.
    pub(super) fn init_persistent_dumping(self) -> &'static mut [usize] {
        let mut n = 0;
        for index in 0..self.allocated() {
            let bucket = self.get_bucket(index);
            if bucket.tagged_word() & 3 == 2 {
                let area = Bucket(bucket).area().as_ptr().addr();
                // SAFETY: slot `n <= index` was read already; the crash dump owns the table.
                unsafe { (*self.bucket_ptr(n)).store(area as u64, Ordering::Relaxed) };
                n += 1;
            }
        }
        // SAFETY: the first `n` bucket words now hold area addresses; the table is never freed
        // or read again as a table once the crash dump runs.
        unsafe { std::slice::from_raw_parts_mut(self.bucket_ptr(0).cast::<usize>(), n) }
    }

    pub(super) fn bucket(self, index: usize) -> Option<Bucket> {
        let term = self.get_bucket(index);
        (term != Term::NIL).then_some(Bucket(term))
    }

    pub(super) fn install(self, index: usize, value: Stored) {
        self.set_bucket(index, value.into_bucket().0);
    }

    pub(super) fn clear_bucket(self, index: usize) {
        self.set_bucket(index, Term::NIL);
    }

    fn replace(self, index: usize, word: u64) -> Option<Stored> {
        let old = self.get_bucket(index);
        self.store_bucket(index, word);
        (old != Term::NIL).then(|| Stored(Bucket(old)))
    }

    // Port of erl_bif_persistent.c (lookup).
    #[inline(always)]
    pub(super) fn lookup(self, key: Term) -> (usize, Option<Bucket>) {
        self.lookup_hashed(key, lookup_hash(key))
    }

    /// The bucket of `key`, or the empty one where it belongs. A key with other hash bits in its
    /// bucket word is passed over without a look at its tuple.
    // Port of erl_bif_persistent.c (lookup).
    #[inline(always)]
    fn lookup_hashed(self, key: Term, hash: u64) -> (usize, Option<Bucket>) {
        // SAFETY: mask is immutable and the table is live.
        let mask = unsafe { (*self.as_ptr()).mask };
        let mut index = hash as usize & mask;
        let hash_bits = (hash >> (64 - HASH_BITS)) as u16;
        loop {
            let word = self.bucket_word(index);
            if word == EMPTY_BUCKET {
                return (index, None);
            }
            if word as u16 == hash_bits {
                let bucket = Bucket(bucket_term(word));
                if exact_eq(key, bucket.pair().0) {
                    return (index, Some(bucket));
                }
            }
            index = (index + 1) & mask;
        }
    }

    pub(super) fn mark_for_deletion(self, first: usize, count: usize) {
        // SAFETY: only the updater changes deletion metadata, before handing it to the deleter.
        unsafe {
            ptr::addr_of_mut!((*self.as_ptr()).first_to_delete).write(first);
            ptr::addr_of_mut!((*self.as_ptr()).num_to_delete).write(count);
        }
    }

    pub(super) fn deletion_range(self) -> (usize, usize) {
        // SAFETY: only the deleter reads the metadata after the updater hands it off.
        unsafe {
            let table = self.as_ptr();
            ((*table).first_to_delete, (*table).num_to_delete)
        }
    }

    pub(super) fn literals_to_delete(self) -> impl Iterator<Item = Stored> {
        let (first, count) = self.deletion_range();
        (first..first + count).filter_map(move |index| self.bucket(index).map(Stored))
    }
}

/// Owns the table allocation. The persistent literals have their own deletion lifetime.
pub(super) struct Table(TableRef, ErtsAlcType);

impl Table {
    fn allocate(allocated: usize, num_entries: usize, ty: ErtsAlcType) -> Self {
        let bytes = size_of::<HashTable>() + allocated * size_of::<AtomicU64>();
        let ptr = allocate(ty, bytes).cast::<HashTable>().as_ptr();
        // SAFETY: this is a fresh allocation with room for the header.
        unsafe {
            ptr.write(HashTable {
                allocated,
                num_entries: AtomicUsize::new(num_entries),
                mask: allocated - 1,
                first_to_delete: 0,
                num_to_delete: 0,
                delete_op: DeleteNode::new(DeleteType::Table),
            });
        }
        Self(TableRef::from_ptr(ptr), ty)
    }

    // Port of erl_bif_persistent.c (create_initial_table).
    pub(super) fn initial(allocated: usize) -> Self {
        let table = Self::allocate(allocated, 0, ErtsAlcType::PERSISTENT_TERM);
        for index in 0..allocated {
            table.0.init_bucket(index, EMPTY_BUCKET);
        }
        table
    }

    pub(super) fn as_ref(&self) -> TableRef {
        self.0
    }

    pub(super) fn into_raw(self) -> *mut HashTable {
        let ptr = self.0.as_ptr();
        std::mem::forget(self);
        ptr
    }

    pub(super) fn from_raw(ptr: *mut HashTable) -> Self {
        Self(TableRef::from_ptr(ptr), ErtsAlcType::PERSISTENT_TERM)
    }
}

impl Drop for Table {
    fn drop(&mut self) {
        erts_free(self.1, self.0.0.cast());
    }
}

// Port of erl_bif_persistent.c (ErtsPersistentTermCpyTableLocation).
#[derive(Clone, Copy)]
enum CopyLocation {
    Start,
    Exact,
    Initialize,
    Rehash,
}

// Port of erl_bif_persistent.c (ErtsPersistentTermCpyTableType).
#[derive(Clone, Copy)]
pub(super) enum CopyType {
    NoRehash,
    Rehash,
    Temp,
}

// Port of erl_bif_persistent.c (ErtsPersistentTermCpyTableCtx).
pub(super) struct CopyTableCtx {
    old_table: TableRef,
    new_size: usize,
    copy_type: CopyType,
    max_iterations: usize,
    location: CopyLocation,
    iterations_done: usize,
    pub(super) total_iterations_done: usize,
    new_table: Option<Table>,
}

impl CopyTableCtx {
    pub(super) fn new(old_table: TableRef, new_size: usize, copy_type: CopyType) -> Self {
        Self {
            old_table,
            new_size,
            copy_type,
            max_iterations: 0,
            location: CopyLocation::Start,
            iterations_done: 0,
            total_iterations_done: 0,
            new_table: None,
        }
    }

    // Port of erl_bif_persistent.c (copy_table).
    pub(super) fn copy_table(&mut self, max_iterations: usize) -> Option<Table> {
        self.max_iterations = max_iterations;
        self.total_iterations_done = 0;
        let old_size = self.old_table.allocated();
        if matches!(self.location, CopyLocation::Start) {
            let ty = match self.copy_type {
                CopyType::Temp => ErtsAlcType::PERSISTENT_TERM_TMP,
                _ => ErtsAlcType::PERSISTENT_TERM,
            };
            self.new_table = Some(Table::allocate(self.new_size, self.old_table.len(), ty));
            self.location =
                if old_size == self.new_size && !matches!(self.copy_type, CopyType::Rehash) {
                    CopyLocation::Exact
                } else {
                    CopyLocation::Initialize
                };
        }
        let new = self
            .new_table
            .as_ref()
            .expect("copy table allocated")
            .as_ref();
        if matches!(self.location, CopyLocation::Exact) {
            let end = (self.iterations_done + self.max_iterations).min(self.new_size);
            for index in self.iterations_done..end {
                new.init_bucket(index, self.old_table.bucket_word(index));
            }
            self.total_iterations_done = end - self.iterations_done;
            if end < self.new_size {
                self.iterations_done = end;
                return None;
            }
            self.iterations_done = 0;
            return self.new_table.take();
        }
        if matches!(self.location, CopyLocation::Initialize) {
            let end = (self.iterations_done + self.max_iterations).min(self.new_size);
            for index in self.iterations_done..end {
                new.init_bucket(index, EMPTY_BUCKET);
            }
            self.total_iterations_done = end - self.iterations_done;
            self.max_iterations -= self.total_iterations_done;
            if end < self.new_size {
                self.iterations_done = end;
                return None;
            }
            self.iterations_done = 0;
            self.location = CopyLocation::Rehash;
        }
        let end = (self.iterations_done + self.max_iterations).min(old_size);
        for index in self.iterations_done..end {
            if let Some(bucket) = self.old_table.bucket(index) {
                let key = bucket.pair().0;
                let hash = lookup_hash(key);
                let index = new.lookup_hashed(key, hash).0;
                new.store_bucket(index, tagged_bucket(bucket.0, hash));
            }
        }
        self.total_iterations_done += end - self.iterations_done;
        if end < old_size {
            self.iterations_done = end;
            return None;
        }
        self.iterations_done = 0;
        self.new_table.take()
    }
}
