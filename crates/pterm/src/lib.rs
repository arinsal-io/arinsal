//! Persistent terms and the literal-retirement handshake.
//!
//! Erased terms and purged module literals queue as retired areas. The literal-area
//! collector process (erts_literal_area_collector.erl) activates one at a time, sends every
//! process a copy request and, once every process answered, switches to the next area, which
//! releases the previous one. As in erts, no process is registered with the store: the
//! collector walks the process table.
// Port of erts/emulator/beam/erl_bif_persistent.c and beam_bif_load.c, OTP-29.1.1.
mod raw;

#[cfg(test)]
use arinsal_term_test_symbols as _;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::task::Poll;

#[cfg(test)]
use arinsal_term::TermBuilder;
use arinsal_term::{HeapAlloc, Term, TermError, VecHeap, copy_term, exact_eq, internal_hash};
pub use raw::{Bucket, TableRef};
use raw::{CopyTableCtx, CopyType, DeleteOp, DeleteQueue, FastUpdate, HashTable, Stored, Table};

static GLOBAL: OnceLock<Store> = OnceLock::new();

/// The persistent-term table of the node: one per OS process, as in erts.
// Port of erts/emulator/beam/erl_bif_persistent.c (erts_init_bif_persistent_term), OTP-29.1.1.
pub fn global_store() -> &'static Store {
    GLOBAL
        .get()
        .expect("persistent_term table initialized by erl_init")
}

/// Initialize the node's persistent-term store with its normal scheduler count.
// Port of erts/emulator/beam/erl_bif_persistent.c (erts_init_bif_persistent_term) and
// erts/emulator/beam/beam_bif_load.c (init_release_literal_areas), OTP-29.1.1.
pub fn init_global_store(schedulers: usize) -> &'static Store {
    let store = GLOBAL.get_or_init(|| Store::new_with_schedulers(schedulers));
    assert_eq!(store.block_counters.len(), schedulers);
    store
}

// Port of erts/emulator/beam/erl_bif_persistent.c:42 (Parameters for the hash table), OTP-29.1.1
const INITIAL_SIZE: usize = 8;
const LOAD_FACTOR: usize = 50;
impl TableRef {
    fn entries(self) -> impl Iterator<Item = (usize, Bucket)> {
        (0..self.allocated()).filter_map(move |index| self.bucket(index).map(|item| (index, item)))
    }

    // Port of erts/emulator/beam/erl_bif_persistent.c:46 (MUST_GROW), OTP-29.1.1
    fn must_grow(self) -> bool {
        100 * self.len() >= LOAD_FACTOR * self.allocated()
    }

    // Port of erts/emulator/beam/erl_bif_persistent.c:47 (MUST_SHRINK), OTP-29.1.1
    // Port of erts/emulator/beam/erl_bif_persistent.c:47 (MUST_SHRINK), OTP-29.1.1
    fn must_shrink(self) -> bool {
        200 * self.len() <= LOAD_FACTOR * self.allocated() && self.allocated() > INITIAL_SIZE
    }
}

// Port of erts/emulator/beam/erl_bif_persistent.c:1006 (lookup), OTP-29.1.1
#[inline]
fn lookup_hash(term: Term) -> u64 {
    internal_hash(term)
}

/// The per-call iteration allowance in `TRAPPING_COPY_TABLE`.
// Port of erts/emulator/beam/erl_bif_persistent.c (TRAPPING_COPY_TABLE), OTP-29.1.1.
pub struct CopyBudget {
    max_iterations: usize,
    iterations_done: usize,
}

impl CopyBudget {
    const ITERATIONS_PER_RED: usize = 32;

    /// Convert the running process's available reductions to bucket iterations.
    pub fn from_reds(reds: usize) -> Self {
        Self {
            max_iterations: reds * Self::ITERATIONS_PER_RED,
            iterations_done: 0,
        }
    }

    /// Reductions used by the copies in this call.
    pub fn reductions(&self) -> usize {
        self.iterations_done / Self::ITERATIONS_PER_RED
    }

    fn copy_table(&mut self, context: &mut CopyTableCtx) -> Option<Table> {
        let table = context.copy_table(self.max_iterations.max(1));
        self.iterations_done += context.total_iterations_done;
        table
    }
}

/// One call to `put_common`, including the state needed to resume a growing table.
// Port of erts/emulator/beam/erl_bif_persistent.c (ErtsPersistentTermPutCommonContext), OTP-29.1.1.
pub struct PutContext {
    hash_table: TableRef,
    key: Term,
    term: Term,
    entry_index: usize,
    copy: Option<CopyTableCtx>,
}

/// An existing unequal value rejected by `put_new/2`.
pub struct PutNewConflict;

impl PutContext {
    /// Continue the copy and prepare the literal for publication.
    // Port of erts/emulator/beam/erl_bif_persistent.c (put_common), OTP-29.1.1.
    pub fn step(&mut self, budget: &mut CopyBudget) -> Poll<Result<TableUpdate, TermError>> {
        let mut next = None;
        if let Some(copy) = &mut self.copy {
            let Some(table) = budget.copy_table(copy) else {
                return Poll::Pending;
            };
            self.hash_table = table.as_ref();
            self.entry_index = self.hash_table.lookup(self.key).0;
            next = Some(table);
        }
        let entry = Stored::copy_tuple(self.key, self.term)?;

        if let Some(table) = next {
            self.hash_table.add_entry();
            self.hash_table.install(self.entry_index, entry);
            Poll::Ready(Ok(TableUpdate::copied(table)))
        } else {
            if self.hash_table.bucket(self.entry_index).is_none() {
                self.hash_table.add_entry();
            }
            Poll::Ready(Ok(TableUpdate::fast(self.entry_index, Some(entry))))
        }
    }
}

/// One call to `persistent_term_erase_1`, including its temporary table and final rehash.
// Port of erts/emulator/beam/erl_bif_persistent.c (ErtsPersistentTermErase1Context), OTP-29.1.1.
pub struct EraseContext {
    old_table: TableRef,
    entry_index: usize,
    must_shrink: bool,
    tmp_table: Option<Table>,
    copy: Option<CopyTableCtx>,
}

impl EraseContext {
    /// Finish the exact temporary copy, then rehash the remaining entries.
    // Port of erts/emulator/beam/erl_bif_persistent.c (persistent_term_erase_1), OTP-29.1.1.
    pub fn step(&mut self, budget: &mut CopyBudget) -> Poll<TableUpdate> {
        let Some(copy) = &mut self.copy else {
            self.old_table.remove_entry();
            return Poll::Ready(TableUpdate::fast(self.entry_index, None));
        };
        if self.tmp_table.is_none() {
            let Some(tmp_table) = budget.copy_table(copy) else {
                return Poll::Pending;
            };
            let tmp = tmp_table.as_ref();
            tmp.clear_bucket(self.entry_index);
            tmp.remove_entry();
            let new_size = if self.must_shrink {
                tmp.allocated() / 2
            } else {
                tmp.allocated()
            };
            *copy = CopyTableCtx::new(tmp, new_size, CopyType::Rehash);
            self.tmp_table = Some(tmp_table);
        }
        let Some(new_table) = budget.copy_table(copy) else {
            return Poll::Pending;
        };
        drop(self.tmp_table.take());
        self.old_table.mark_for_deletion(self.entry_index, 1);
        Poll::Ready(TableUpdate::copied(new_table))
    }
}

/// Table or bucket staged for `table_updater`.
pub struct TableUpdate {
    new_table: Option<Table>,
    fast_update_index: usize,
    fast_update_term: Option<Stored>,
}

impl TableUpdate {
    fn fast(index: usize, term: Option<Stored>) -> Self {
        Self {
            new_table: None,
            fast_update_index: index,
            fast_update_term: term,
        }
    }

    fn copied(new_table: Table) -> Self {
        Self {
            new_table: Some(new_table),
            fast_update_index: 0,
            fast_update_term: None,
        }
    }
}

struct Pending {
    area: RetiredStorage,
}
#[derive(Clone)]
enum RetiredStorage {
    Persistent(Arc<Stored>),
    Module(Arc<VecHeap>),
}
impl RetiredStorage {
    fn pointer_ranges(&self) -> Vec<(usize, usize)> {
        match self {
            Self::Persistent(stored) => stored.pointer_ranges(),
            Self::Module(area) => area.pointer_ranges(),
        }
    }
}
struct Writer {
    /// `release_literal_areas.block_state`.
    block_state: RlaBlockState,
    /// `release_literal_areas.wait_sched_ix`.
    wait_sched_ix: usize,
    /// `release_literal_areas.block_area`.
    block_area: Option<Arc<ActiveArea>>,
    next_area: u64,
    retired: HashMap<u64, Pending>,
    retired_order: VecDeque<u64>,
}
/// Cache-line-separated `release_literal_areas.bc[sched_ix].u.block`.
// Port of erts/emulator/beam/beam_bif_load.c (ErtsAlignedReleaseLiteralAreaBlockCounters), OTP-29.1.1.
#[repr(align(64))]
struct AlignedReleaseLiteralAreaBlockCounters {
    counter: [AtomicUsize; 2],
}

impl AlignedReleaseLiteralAreaBlockCounters {
    fn new() -> Self {
        Self {
            // init_release_literal_areas gives the collector one increment in each counter.
            counter: [AtomicUsize::new(1), AtomicUsize::new(1)],
        }
    }
}

/// `ErtsReleaseLiteralAreaBlockState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RlaBlockState {
    None,
    SwitchedIx,
    Waiting,
}

const RLA_BLOCK_MAGIC: u32 = 0xfed0_0000;
const RLA_BLOCK_MAGIC_MASK: u32 = 0xfff0_0000;

/// Result of one pass through `erts_literal_area_collector_release_area_switch_0`.
#[derive(Debug, PartialEq, Eq)]
pub enum RlaSwitch {
    /// `publish_new_info`: schedule `rla_resume` after thread progress and suspend the collector.
    Publish {
        /// A new area is active for the collector to handle.
        new_area: bool,
    },
    /// `BIF_RET(am_false)`: no old or new area remains.
    Done,
    /// `BIF_TRAP1(wait_release_literal_area_switch, copy_literals)`.
    Wait,
}

struct ActiveArea {
    id: u64,
    area: RetiredStorage,
    pointer_ranges: Arc<[(usize, usize)]>,
}

/// A process-independent persistent-term table.
///
/// Reads load the table pointer with acquire and do not pin an epoch. Writers
/// serialize, clone the table, and publish it atomically. The previous table is
/// freed only after thread progress, the same window erts uses for
/// `erts_schedule_thr_prgr_later_op`. Term pointers returned by reads stay
/// valid through the VM protocol described in this module.
pub struct Store {
    table: AtomicPtr<HashTable>,
    fast_update: FastUpdate,
    delete_queue: DeleteQueue,
    writer: Mutex<Writer>,
    /// `release_literal_areas.bc`: one aligned counter pair per normal scheduler.
    block_counters: Box<[AlignedReleaseLiteralAreaBlockCounters]>,
    /// `release_literal_areas.block_ix`, read by schedulers without the collector lock.
    block_ix: std::sync::atomic::AtomicUsize,
    active_area: RwLock<Option<Arc<ActiveArea>>>,
    /// Set before `active_area` becomes `Some`, cleared after it becomes `None`.
    /// Exit skips the lock when no literal release is in progress
    /// (erl_process.c:14374, `block_rla_ref` stays 0 for an immediate reason).
    active_set: AtomicBool,
    /// Areas waiting for process GC. Lock-free so collection can skip the scan.
    retired_len: AtomicUsize,
    retired_generation: AtomicU64,
    /// Areas whose last waiter has acknowledged them.
    freed: AtomicU64,
}

impl Store {
    fn lock_writer(&self) -> std::sync::MutexGuard<'_, Writer> {
        self.writer.lock().expect("persistent-term writer poisoned")
    }
    /// Create an empty store.
    pub fn new() -> Self {
        Self::new_with_schedulers(1)
    }

    /// Create an empty store with one release-counter pair per normal scheduler.
    pub fn new_with_schedulers(schedulers: usize) -> Self {
        assert!(schedulers > 0);
        Self {
            table: AtomicPtr::new(Table::initial(INITIAL_SIZE).into_raw()),
            fast_update: FastUpdate::default(),
            delete_queue: DeleteQueue::default(),
            writer: Mutex::new(Writer {
                block_state: RlaBlockState::None,
                wait_sched_ix: 0,
                block_area: None,
                next_area: 1,
                retired: HashMap::new(),
                retired_order: VecDeque::new(),
            }),
            block_counters: (0..schedulers)
                .map(|_| AlignedReleaseLiteralAreaBlockCounters::new())
                .collect(),
            block_ix: std::sync::atomic::AtomicUsize::new(0),
            active_area: RwLock::new(None),
            active_set: AtomicBool::new(false),
            retired_len: AtomicUsize::new(0),
            retired_generation: AtomicU64::new(0),
            freed: AtomicU64::new(0),
        }
    }
    /// Whether any literal area is waiting for a process collection.
    pub fn has_retired(&self) -> bool {
        self.retired_len.load(Ordering::Acquire) != 0
    }
    /// Monotonic generation advanced whenever a new area needs collector work.
    pub fn retired_generation(&self) -> u64 {
        self.retired_generation.load(Ordering::Acquire)
    }
    /// Areas released after their last process acknowledged them.
    pub fn freed_literal_areas(&self) -> u64 {
        self.freed.load(Ordering::Relaxed)
    }
    /// Return the stored value pointer, with no copy or lock.
    #[inline]
    // Port of erts/emulator/beam/erl_bif_persistent.c:358 (persistent_term_get), OTP-29.1.1
    pub fn get(&self, key: Term) -> Option<Term> {
        // Port of erts/emulator/beam/erl_bif_persistent.c:358 (`erts_atomic_read_nob`
        // of `the_hash_table`), OTP-29.1.1. The load is not pinned: `publish` does
        // not destroy the previous table until `reclaim_old_tables`, which runs
        // only after thread progress or when this `Store` is dropped. `get` does
        // not yield, so it cannot overlap that reclaim.
        self.active_table()
            .lookup(key)
            .1
            .map(|tuple| tuple.pair().1)
    }

    fn active_table(&self) -> TableRef {
        TableRef::from_ptr(self.table.load(Ordering::Acquire))
    }

    /// Insert or replace a value. An exactly equal value is a no-op.
    // Port of erts/emulator/beam/erl_bif_persistent.c:314 (persistent_term_put_2), OTP-29.1.1
    pub fn put(&self, key: Term, value: Term) -> Result<(), TermError> {
        self.put_inner(key, value, false).map(|_| ())
    }
    /// Insert only if absent. Equal existing values also succeed, as in erts.
    /// Return false for an existing unequal value.
    // Port of erts/emulator/beam/erl_bif_persistent.c:319 (persistent_term_put_new_2), OTP-29.1.1
    pub fn put_new(&self, key: Term, value: Term) -> Result<bool, TermError> {
        self.put_inner(key, value, true)
    }
    fn put_inner(&self, key: Term, value: Term, only_new: bool) -> Result<bool, TermError> {
        let _writer = self.lock_writer();
        match self.prepare_put(key, value, only_new) {
            Ok(Some(mut context)) => {
                let Poll::Ready(update) = context.step(&mut CopyBudget::from_reds(usize::MAX / 64))
                else {
                    unreachable!("whole-table copy fits an unlimited budget");
                };
                self.publish_synchronously(update?);
                Ok(true)
            }
            Ok(None) => Ok(true),
            Err(PutNewConflict) => Ok(false),
        }
    }

    fn prepare_put(
        &self,
        key: Term,
        value: Term,
        only_new: bool,
    ) -> Result<Option<PutContext>, PutNewConflict> {
        let table = self.active_table();
        let (entry_index, old) = table.lookup(key);
        if let Some(old) = old {
            if exact_eq(old.pair().1, value) {
                return Ok(None);
            }
            if only_new {
                return Err(PutNewConflict);
            }
        }
        let copy = (old.is_none() && table.must_grow())
            .then(|| CopyTableCtx::new(table, table.allocated() * 2, CopyType::NoRehash));
        Ok(Some(PutContext {
            hash_table: table,
            key,
            term: value,
            entry_index,
            copy,
        }))
    }
    /// Remove a key; return whether it existed.
    // Port of erts/emulator/beam/erl_bif_persistent.c:417 (persistent_term_erase_1), OTP-29.1.1
    pub fn erase(&self, key: Term) -> bool {
        let _writer = self.lock_writer();
        let Some(mut context) = self.prepare_erase(key) else {
            return false;
        };
        let Poll::Ready(update) = context.step(&mut CopyBudget::from_reds(usize::MAX / 64)) else {
            unreachable!("whole-table copy fits an unlimited budget");
        };
        self.publish_synchronously(update);
        true
    }

    fn prepare_erase(&self, key: Term) -> Option<EraseContext> {
        let table = self.active_table();
        let (entry_index, bucket) = table.lookup(key);
        bucket?;
        let must_shrink = table.must_shrink();
        // Port of erts/emulator/beam/erl_bif_persistent.c (is_erasable), OTP-29.1.1.
        let is_erasable = table
            .bucket((entry_index + 1) & (table.allocated() - 1))
            .is_none();
        let copy = (must_shrink || !is_erasable)
            .then(|| CopyTableCtx::new(table, table.allocated(), CopyType::Temp));
        Some(EraseContext {
            old_table: table,
            entry_index,
            must_shrink,
            tmp_table: None,
            copy,
        })
    }

    /// Atomically erase all persistent terms, as `erts_internal:erase_persistent_terms/0`.
    // Port of erts/emulator/beam/erl_bif_persistent.c:1142 (mark_for_deletion), OTP-29.1.1
    pub fn clear(&self) {
        let _writer = self.lock_writer();
        self.publish_synchronously(self.prepare_clear());
    }

    fn prepare_clear(&self) -> TableUpdate {
        let old = self.active_table();
        old.mark_for_deletion(0, old.allocated());
        TableUpdate::copied(Table::initial(INITIAL_SIZE))
    }
    fn retire(&self, writer: &mut Writer, old: Stored) {
        // Port of erts/emulator/beam/erl_bif_persistent.c:1229 (delete_tuple), OTP-29.1.1
        if old.value().is_pointer() {
            // Port of erts/emulator/beam/erl_bif_persistent.c (delete_tuple queues the
            // literal area with erts_queue_release_literals), OTP-29.1.1.
            self.queue_release(writer, RetiredStorage::Persistent(Arc::new(old)));
        }
    }

    /// Retain a purged module's literal heap until every existing process has copied its roots.
    pub fn retire_module_area(&self, area: Arc<VecHeap>) {
        let mut writer = self.lock_writer();
        self.queue_release(&mut writer, RetiredStorage::Module(area));
    }

    /// Queue an area for the literal-area collector.
    ///
    /// Port of erts/emulator/beam/beam_bif_load.c (erts_queue_release_literals), OTP-29.1.1.
    fn queue_release(&self, writer: &mut Writer, area: RetiredStorage) {
        self.retired_len.fetch_add(1, Ordering::Release);
        let id = writer.next_area;
        writer.next_area += 1;
        writer.retired.insert(id, Pending { area });
        writer.retired_order.push_back(id);
        self.retired_generation.fetch_add(1, Ordering::Release);
    }
    fn publish_synchronously(&self, update: TableUpdate) {
        let next = self.stage_update(update);
        if let Some(old) = self.apply_update(next) {
            self.delete_queue.append(old);
        }
    }

    /// Drop old allocations queued by synchronous calls on a standalone store.
    ///
    /// Call only after thread progress (every scheduler has left `get`) or from
    /// `Drop`, when no reader can still hold a queued pointer.
    pub fn reclaim_old_tables(&self) {
        let pending = self.delete_queue.drain();
        let mut writer = self.lock_writer();
        for op in pending {
            op.delete(|literal| self.retire(&mut writer, literal));
        }
    }
    /// Snapshot count and allocated bytes, including the table and live areas.
    // Port of erts/emulator/beam/erl_bif_persistent.c:569 (persistent_term_info_0), OTP-29.1.1
    pub fn info(&self) -> (usize, usize) {
        let table = self.active_table();
        // Port of erts/emulator/beam/erl_bif_persistent.c:970 (memory), OTP-29.1.1
        let bytes = table.bytes()
            + table
                .entries()
                .map(|(_, tuple)| tuple.bytes())
                .sum::<usize>();
        (table.len(), bytes)
    }

    /// Bytes attributed to the hash table itself (`ERTS_ALC_T_PERSISTENT_TERM`).
    // Port of erts/emulator/beam/erl_bif_persistent.c (memory), OTP-29.1.1.
    pub fn table_bytes(&self) -> usize {
        self.active_table().bytes()
    }
    /// Visit a consistent snapshot of all key/value pairs.
    pub fn for_each(&self, mut visit: impl FnMut(Term, Term)) {
        let table = self.active_table();
        for (_, tuple) in table.entries() {
            let (key, value) = tuple.pair();
            visit(key, value);
        }
    }
    /// Advance `erts_literal_area_collector_release_area_switch_0` to its next yield, trap, or
    /// return. The caller performs the thread-progress and process-trap actions for the result.
    // Port of erts/emulator/beam/beam_bif_load.c:1794-1952
    // (erts_literal_area_collector_release_area_switch_0), OTP-29.1.1.
    pub fn collector_switch(&self) -> RlaSwitch {
        let mut writer = self.lock_writer();
        loop {
            let (wait_ix, first_sched_ix) = match writer.block_state {
                RlaBlockState::None => {
                    let old_area = self
                        .active_area
                        .write()
                        .expect("active literal area poisoned")
                        .take();
                    self.active_set.store(false, Ordering::Release);
                    let new_area = self.rla_switch_area(&mut writer);
                    let had_old_area = old_area.is_some();
                    if let Some(old_area) = old_area {
                        let block_ix = self.block_ix.load(Ordering::Relaxed);
                        self.block_ix.store(1 - block_ix, Ordering::Relaxed);
                        writer.block_state = RlaBlockState::SwitchedIx;
                        debug_assert!(writer.block_area.is_none());
                        writer.block_area = Some(old_area);
                    }
                    if !had_old_area && !new_area {
                        return RlaSwitch::Done;
                    }
                    return RlaSwitch::Publish { new_area };
                }
                RlaBlockState::SwitchedIx => (1 - self.block_ix.load(Ordering::Relaxed), 0),
                RlaBlockState::Waiting => {
                    let wait_ix = 1 - self.block_ix.load(Ordering::Relaxed);
                    let sched_ix = writer.wait_sched_ix;
                    // Restore the collector's increment before retrying the old-index scan.
                    self.block_counters[sched_ix].counter[wait_ix].fetch_add(1, Ordering::Relaxed);
                    (wait_ix, sched_ix)
                }
            };

            for sched_ix in 0..first_sched_ix {
                debug_assert_eq!(
                    self.block_counters[sched_ix].counter[wait_ix].load(Ordering::Relaxed),
                    1
                );
            }
            for sched_ix in first_sched_ix..self.block_counters.len() {
                let counter = &self.block_counters[sched_ix].counter[wait_ix];
                let block_count = counter.load(Ordering::Acquire);
                debug_assert!(block_count >= 1);
                if block_count == 1 {
                    continue;
                }
                let block_count = counter.fetch_sub(1, Ordering::Acquire) - 1;
                if block_count == 0 {
                    // The collector removed its own increment; restore it before continuing.
                    counter.fetch_add(1, Ordering::Relaxed);
                    continue;
                }

                writer.wait_sched_ix = sched_ix;
                writer.block_state = RlaBlockState::Waiting;
                let idle = self
                    .active_area
                    .read()
                    .expect("active literal area poisoned")
                    .is_none();
                // A newly queued area is handled before the old block area is released.
                if idle && self.rla_switch_area(&mut writer) {
                    return RlaSwitch::Publish { new_area: true };
                }
                return RlaSwitch::Wait;
            }

            writer.block_state = RlaBlockState::None;
            let block_area = writer.block_area.take().expect("block_area while switched");
            self.free_area(&mut writer, &block_area);
            #[cfg(debug_assertions)]
            for counters in &self.block_counters {
                debug_assert_eq!(counters.counter[wait_ix].load(Ordering::Relaxed), 1);
            }
        }
    }

    /// Block the release of literal areas until [`Store::unblock_release`].
    // Port of erts/emulator/beam/beam_bif_load.c (erts_block_release_literal_area), OTP-29.1.1.
    pub fn block_release(&self, sched_ix: usize) -> u32 {
        debug_assert!(sched_ix < self.block_counters.len());
        debug_assert!(sched_ix <= u16::MAX as usize);
        let block_ix = self.block_ix.load(Ordering::Relaxed);
        debug_assert!(block_ix < 2);
        let counter = &self.block_counters[sched_ix].counter[block_ix];
        counter.fetch_add(1, Ordering::Relaxed);
        RLA_BLOCK_MAGIC | ((block_ix as u32) << 16) | sched_ix as u32
    }

    /// Undo [`Store::block_release`]; `true` when the counter reached zero and the collector
    /// must be woken with `copy_literals`.
    // Port of erts/emulator/beam/beam_bif_load.c (erts_unblock_release_literal_area), OTP-29.1.1.
    pub fn unblock_release(&self, block: u32) -> bool {
        debug_assert_eq!(block & RLA_BLOCK_MAGIC_MASK, RLA_BLOCK_MAGIC);
        let block_ix = ((block >> 16) & 0xf) as usize;
        let sched_ix = (block & 0xffff) as usize;
        debug_assert!(block_ix < 2);
        let counter = &self.block_counters[sched_ix].counter[block_ix];
        let previous = counter.fetch_sub(1, Ordering::Release);
        debug_assert!(previous > 0);
        let count = previous - 1;
        count == 0
    }

    fn free_area(&self, writer: &mut Writer, active: &ActiveArea) {
        writer.retired.remove(&active.id);
        if writer.retired_order.front() == Some(&active.id) {
            writer.retired_order.pop_front();
        }
        self.note_area_freed();
    }

    /// `rla_switch_area`: remove the next queued area and make it the one processes copy.
    fn rla_switch_area(&self, writer: &mut Writer) -> bool {
        while let Some(id) = writer.retired_order.pop_front() {
            let Some(area) = writer.retired.get(&id).map(|pending| pending.area.clone()) else {
                continue;
            };
            let pointer_ranges: Arc<[(usize, usize)]> = Arc::from(area.pointer_ranges());
            let active = Arc::new(ActiveArea {
                id,
                pointer_ranges,
                area,
            });
            // Port of beam_bif_load.c `ERTS_SET_COPY_LITERAL_AREA`: the active area owner is
            // the single source of purge ranges read by copy.c's INITIALIZE macro.
            arinsal_term::publish_copy_literal_areas(Some(&active.pointer_ranges));
            self.active_set.store(true, Ordering::Release);
            *self
                .active_area
                .write()
                .expect("active literal area poisoned") = Some(active);
            return true;
        }
        arinsal_term::publish_copy_literal_areas(None);
        false
    }
    fn note_area_freed(&self) {
        self.retired_len.fetch_sub(1, Ordering::AcqRel);
        self.freed.fetch_add(1, Ordering::Relaxed);
    }
    /// Internal identifier for the area currently being copied by the collector.
    pub fn collector_area(&self) -> Option<u64> {
        self.active_area
            .read()
            .expect("active literal area poisoned")
            .as_ref()
            .map(|active| active.id)
    }
    /// Purge ranges of the literal area currently published by the collector; a copy views
    /// them with `LiteralAreas::from_purge_ranges`.
    // Port of erts/emulator/beam/global.h:1116 (INITIALIZE_LITERAL_PURGE_AREA), OTP-29.1.1.
    pub fn literal_areas(&self) -> Arc<[(usize, usize)]> {
        let active = self
            .active_area
            .read()
            .expect("active literal area poisoned");
        active.as_ref().map_or_else(
            || Arc::from([]),
            |active| Arc::clone(&active.pointer_ranges),
        )
    }
    /// Whether an area is active: the collector switches again only after every process
    /// handled it.
    pub fn collector_area_complete(&self) -> bool {
        self.active_set.load(Ordering::Acquire)
    }
    /// The active area, when it is `area_id`, for a process handling a copy request.
    pub fn retired_area(&self, area_id: u64) -> Option<RetiredArea> {
        let active = self
            .active_area
            .read()
            .expect("active literal area poisoned")
            .as_ref()
            .filter(|active| active.id == area_id)?
            .clone();
        Some(RetiredArea {
            id: area_id,
            _area: active.area.clone(),
            pointer_ranges: Arc::clone(&active.pointer_ranges),
        })
    }
    /// Record that a process handled the copy request for `area_id`, after copying
    /// `copied_roots` live references out of it.
    pub fn acknowledge_copied(&self, area_id: u64, _copied_roots: u64) -> bool {
        if self.collector_area() != Some(area_id) {
            return false;
        }
        true
    }
    /// Number of retained areas queued for or awaiting collector release.
    pub fn retired_count(&self) -> usize {
        self.lock_writer().retired.len()
    }
}
impl Default for Store {
    fn default() -> Self {
        Self::new()
    }
}
impl Drop for Store {
    fn drop(&mut self) {
        if let Ok(active_area) = self.active_area.get_mut()
            && let Some(active) = active_area.as_ref()
        {
            arinsal_term::clear_copy_literal_areas(&active.pointer_ranges);
        }
        self.reclaim_old_tables();
        let current = self.active_table();
        current.mark_for_deletion(0, current.allocated());
        DeleteOp::table(Table::from_raw(current.as_ptr())).delete(drop);
    }
}

/// A retired area held alive while the VM scans process roots.
pub struct RetiredArea {
    id: u64,
    _area: RetiredStorage,
    pointer_ranges: Arc<[(usize, usize)]>,
}
impl RetiredArea {
    /// Stable retirement ID to pass to `Store::acknowledge`.
    pub fn id(&self) -> u64 {
        self.id
    }
    /// Word count used by `erts_garbage_collect_literals` for the retired area.
    // Port of erts/emulator/beam/beam_bif_load.c:1129 (erts_copy_literals_gc), OTP-29.1.1.
    pub fn used_words(&self) -> usize {
        match &self._area {
            RetiredStorage::Persistent(stored) => stored.used_words(),
            RetiredStorage::Module(area) => area.used_words(),
        }
    }
    /// Whether a term pointer directly belongs to this area.
    pub fn contains(&self, term: Term) -> bool {
        if !term.is_pointer() {
            return false;
        }
        let address = (term.tagged_word() & !7) as usize;
        self.pointer_ranges
            .iter()
            .any(|&(start, end)| address >= start && address < end)
    }
    /// Copy a direct reference into the process heap; callers scan nested roots.
    pub fn copy_root<H: HeapAlloc>(&self, term: Term, heap: &mut H) -> Result<Term, TermError> {
        if self.contains(term) {
            copy_term(term, heap)
        } else {
            Ok(term)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arinsal_term::VecHeap;

    #[test]
    fn the_collector_activates_queued_areas_in_order_and_releases_on_the_next_switch() {
        arinsal_difftest::start_test_allocators();
        let store = Store::new();
        let key = Term::small(2).unwrap();
        let mut heap = VecHeap::new();
        let value = TermBuilder::new(&mut heap).tuple(&[key]).unwrap();
        store.put(key, value).unwrap();
        store.put(key, key).unwrap();
        store.reclaim_old_tables();
        let mut area = VecHeap::new_literal();
        let literal = TermBuilder::new(&mut area)
            .tuple(&[Term::small(23).unwrap()])
            .unwrap();
        store.retire_module_area(Arc::new(area));
        similar_asserts::assert_eq!(store.retired_count(), 2);

        similar_asserts::assert_eq!(
            store.collector_switch(),
            RlaSwitch::Publish { new_area: true }
        );
        assert!(
            arinsal_term::LiteralAreas::from_purge_ranges(&store.literal_areas()).has_purge_area()
        );
        assert!(
            arinsal_term::LiteralAreas::from_purge_ranges(&store.literal_areas())
                .keeps(literal.tagged_word() & !7)
        );
        assert!(arinsal_term::copy_literal_areas().has_purge_area());
        assert!(arinsal_term::copy_literal_areas().keeps(literal.tagged_word() & !7));
        let first = store.collector_area().unwrap();
        assert!(store.collector_area_complete());
        assert!(store.retired_area(first).is_some());
        assert!(store.acknowledge_copied(first, 0));
        similar_asserts::assert_eq!(
            store.collector_switch(),
            RlaSwitch::Publish { new_area: true }
        );
        assert!(
            !arinsal_term::LiteralAreas::from_purge_ranges(&store.literal_areas())
                .keeps(literal.tagged_word() & !7)
        );
        let second = store.collector_area().unwrap();
        similar_asserts::assert_eq!(first == second, false);
        assert!(store.retired_area(first).is_none());
        assert!(!store.acknowledge_copied(first, 0));
        assert!(store.retired_area(second).unwrap().contains(literal));
        assert!(store.has_retired());
        similar_asserts::assert_eq!(
            store.collector_switch(),
            RlaSwitch::Publish { new_area: false }
        );
        similar_asserts::assert_eq!(store.collector_switch(), RlaSwitch::Done);
        assert!(!store.has_retired());
        assert!(!store.collector_area_complete());
        assert!(
            !arinsal_term::LiteralAreas::from_purge_ranges(&store.literal_areas()).has_purge_area()
        );
        assert!(!arinsal_term::copy_literal_areas().has_purge_area());
        similar_asserts::assert_eq!(store.freed_literal_areas(), 2);
    }

    #[test]
    fn immediate_values_need_no_collection() {
        arinsal_difftest::start_test_allocators();
        let store = Store::new();
        let key = Term::small(1).unwrap();
        store.put(key, Term::small(5).unwrap()).unwrap();
        assert!(store.erase(key));
        store.reclaim_old_tables();
        assert!(!store.has_retired());
        similar_asserts::assert_eq!(store.collector_switch(), RlaSwitch::Done);
    }

    #[test]
    fn retired_storage_drops_after_the_switch_and_thread_progress() {
        arinsal_difftest::start_test_allocators();
        let store = Store::new();
        let key = Term::small(1).unwrap();
        let mut heap = VecHeap::new();
        let value = TermBuilder::new(&mut heap).tuple(&[key]).unwrap();
        store.put(key, value).unwrap();
        store.put(key, Term::small(2).unwrap()).unwrap();
        assert!(
            !store.has_retired(),
            "publication precedes thread-progress deletion"
        );
        store.reclaim_old_tables();
        similar_asserts::assert_eq!(
            store.collector_switch(),
            RlaSwitch::Publish { new_area: true }
        );
        let weak = {
            let writer = store.writer.lock().unwrap();
            let (_, pending) = writer.retired.iter().next().unwrap();
            let RetiredStorage::Persistent(stored) = &pending.area else {
                unreachable!("persistent-term test stores a persistent area")
            };
            Arc::downgrade(stored)
        };
        assert!(weak.upgrade().is_some());
        similar_asserts::assert_eq!(
            store.collector_switch(),
            RlaSwitch::Publish { new_area: false }
        );
        similar_asserts::assert_eq!(store.collector_switch(), RlaSwitch::Done);
        assert!(
            weak.upgrade().is_none(),
            "literal collection kept the replaced term's old area"
        );
    }
}
