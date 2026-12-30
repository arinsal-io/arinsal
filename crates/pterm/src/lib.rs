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
mod tests;

// The erts functions the unit-tested code reaches are the VM's.
#[cfg(test)]
use arinsal_vm as _;

use std::sync::Mutex;
use std::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::task::Poll;

use arinsal_term::{LiteralAreaOwner, Term, TermError, exact_eq, internal_hash};
use arinsal_thr_progress::InitOnceStatic;
use arinsal_thr_progress::erts_cache_aligned;
pub use raw::{AccessedLiteralAreas, Bucket, TableRef};
use raw::{
    CopyTableCtx, CopyType, DeleteOp, DeleteQueue, FastUpdate, HashTable, ReleaseLiteralAreaQueue,
    Stored, Table,
};

erts_cache_aligned! {
    static GLOBAL: InitOnceStatic<Store> = InitOnceStatic::new();
}

/// The persistent-term table of the node: one per OS process, as in erts.
// Port of erts/emulator/beam/erl_bif_persistent.c (erts_init_bif_persistent_term), OTP-29.1.1.
pub fn global_store() -> &'static Store {
    GLOBAL.get()
}

/// Initialize the node's persistent-term store with its normal scheduler count.
// Port of erts/emulator/beam/erl_bif_persistent.c (erts_init_bif_persistent_term) and
// erts/emulator/beam/beam_bif_load.c (init_release_literal_areas), OTP-29.1.1.
pub fn init_global_store(schedulers: usize) {
    GLOBAL.init(Store::new_with_schedulers(schedulers));
}

// Port of erts/emulator/beam/erl_bif_persistent.c:42 (Parameters for the hash table), OTP-29.1.1
const INITIAL_SIZE: usize = 8;
const LOAD_FACTOR: usize = 50;
impl TableRef {
    // Port of erts/emulator/beam/erl_bif_persistent.c:46 (MUST_GROW), OTP-29.1.1
    fn must_grow(self) -> bool {
        100 * self.len() >= LOAD_FACTOR * self.allocated()
    }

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
        let entry = Stored::copy_tuple(self.key, self.term);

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

/// The `release_literal_areas` fields only the literal area collector changes.
struct Collector {
    /// `release_literal_areas.block_state`.
    block_state: RlaBlockState,
    /// `release_literal_areas.wait_sched_ix`.
    wait_sched_ix: usize,
    /// `release_literal_areas.block_area`.
    block_area: Option<LiteralAreaOwner>,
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

/// The persistent-term hash table (`the_hash_table`) and the literal areas waiting for release.
///
/// `get` reads the active table with no lock. Updates are the persistent_term BIFs': the process
/// holding update permission builds a [`PutContext`] or [`EraseContext`], stages the result with
/// [`Store::schedule_update`], and [`Store::table_updater`] publishes it after thread progress.
/// The replaced table or literal is deleted by [`Store::scheduled_deleter`] after a further
/// thread progress, so a term pointer returned by `get` stays valid until the reading process
/// yields.
pub struct Store {
    table: AtomicPtr<HashTable>,
    fast_update: FastUpdate,
    delete_queue: DeleteQueue,
    collector: Mutex<Collector>,
    retired: ReleaseLiteralAreaQueue,
    /// `release_literal_areas.bc`: one aligned counter pair per normal scheduler.
    block_counters: Box<[AlignedReleaseLiteralAreaBlockCounters]>,
    /// `release_literal_areas.block_ix`, read by schedulers without the collector lock.
    block_ix: std::sync::atomic::AtomicUsize,
    /// Areas waiting for process GC. Lock-free so collection can skip the scan.
    retired_len: AtomicUsize,
    retired_generation: AtomicU64,
    /// Areas whose last waiter has acknowledged them.
    freed: AtomicU64,
}

impl Store {
    fn lock_collector(&self) -> std::sync::MutexGuard<'_, Collector> {
        self.collector
            .lock()
            .expect("literal area collector state poisoned")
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
            collector: Mutex::new(Collector {
                block_state: RlaBlockState::None,
                wait_sched_ix: 0,
                block_area: None,
            }),
            retired: ReleaseLiteralAreaQueue::default(),
            block_counters: (0..schedulers)
                .map(|_| AlignedReleaseLiteralAreaBlockCounters::new())
                .collect(),
            block_ix: std::sync::atomic::AtomicUsize::new(0),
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
    // Port of erts/emulator/beam/erl_bif_persistent.c:359 (persistent_term_get), OTP-29.1.1
    pub fn get(&self, key: Term) -> Option<Term> {
        // Port of erts/emulator/beam/erl_bif_persistent.c:361 (`erts_atomic_read_nob`
        // of `the_hash_table`), OTP-29.1.1. The load is not pinned: `scheduled_deleter`
        // frees a replaced table only after thread progress, and `get` does not yield, so
        // it cannot overlap that free.
        self.active_table()
            .lookup(key)
            .1
            .map(|tuple| tuple.pair().1)
    }

    /// Read the published table's bucket capacity under scheduler thread progress.
    // Port of erts/emulator/beam/erl_bif_persistent.c (erts_debug_persistent_term_xtra_info),
    // OTP-29.1.1.
    pub fn allocated(&self) -> usize {
        self.active_table().allocated()
    }

    /// `erts_init_persistent_dumping()`: the `ErtsLiteralArea` addresses of every stored
    /// term (`erts_persistent_areas`, `erts_num_persistent_areas`), written over the active
    /// table's own bucket array. Only the crash dump calls this, with every other thread
    /// blocked; the table is not read as a table again.
    // Port of erts/emulator/beam/erl_bif_persistent.c (erts_init_persistent_dumping),
    // OTP-29.1.1.
    pub fn erts_init_persistent_dumping(&self) -> &'static mut [usize] {
        self.active_table().init_persistent_dumping()
    }

    fn active_table(&self) -> TableRef {
        TableRef::from_ptr(self.table.load(Ordering::Acquire))
    }

    // Port of erts/emulator/beam/erl_bif_persistent.c:695-735 (put_common), OTP-29.1.1.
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

    // Port of erts/emulator/beam/erl_bif_persistent.c:473-478 (persistent_term_erase_1),
    // OTP-29.1.1.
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

    // Port of erts/emulator/beam/erl_bif_persistent.c:560-563
    // (erts_internal_erase_persistent_terms_0), OTP-29.1.1.
    fn prepare_clear(&self) -> TableUpdate {
        let old = self.active_table();
        old.mark_for_deletion(0, old.allocated());
        TableUpdate::copied(Table::initial(INITIAL_SIZE))
    }

    fn retire(&self, old: Stored) -> bool {
        // Port of erts/emulator/beam/erl_bif_persistent.c:1293 (delete_tuple), OTP-29.1.1
        if old.value().is_pointer() {
            // Port of erts/emulator/beam/erl_bif_persistent.c (delete_tuple queues the
            // literal area with erts_queue_release_literals), OTP-29.1.1.
            self.retire_module_area(old.into_literal_area());
            true
        } else {
            false
        }
    }

    /// Retain a literal area until every process has copied its roots.
    // Port of erts/emulator/beam/beam_bif_load.c (erts_queue_release_literals), OTP-29.1.1.
    pub fn retire_module_area(&self, area: LiteralAreaOwner) {
        self.retired_len.fetch_add(1, Ordering::Release);
        self.retired.push(area);
        self.retired_generation.fetch_add(1, Ordering::Release);
    }
    /// Advance `erts_literal_area_collector_release_area_switch_0` to its next yield, trap, or
    /// return. The caller performs the thread-progress and process-trap actions for the result.
    // Port of erts/emulator/beam/beam_bif_load.c:1794-1952
    // (erts_literal_area_collector_release_area_switch_0), OTP-29.1.1.
    pub fn collector_switch(&self) -> RlaSwitch {
        let mut collector = self.lock_collector();
        loop {
            let (wait_ix, first_sched_ix) = match collector.block_state {
                RlaBlockState::None => {
                    let old_area = raw::take_copy_literal_area();
                    let new_area = self.retired.switch_area();
                    let had_old_area = old_area.is_some();
                    if let Some(old_area) = old_area {
                        let block_ix = self.block_ix.load(Ordering::Relaxed);
                        self.block_ix.store(1 - block_ix, Ordering::Relaxed);
                        collector.block_state = RlaBlockState::SwitchedIx;
                        debug_assert!(collector.block_area.is_none());
                        collector.block_area = Some(old_area);
                    }
                    if !had_old_area && !new_area {
                        return RlaSwitch::Done;
                    }
                    return RlaSwitch::Publish { new_area };
                }
                RlaBlockState::SwitchedIx => (1 - self.block_ix.load(Ordering::Relaxed), 0),
                RlaBlockState::Waiting => {
                    let wait_ix = 1 - self.block_ix.load(Ordering::Relaxed);
                    let sched_ix = collector.wait_sched_ix;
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

                collector.wait_sched_ix = sched_ix;
                collector.block_state = RlaBlockState::Waiting;
                // A newly queued area is handled before the old block area is released.
                if arinsal_term::raw::copy_literal_area_ptr().is_null()
                    && self.retired.switch_area()
                {
                    return RlaSwitch::Publish { new_area: true };
                }
                return RlaSwitch::Wait;
            }

            collector.block_state = RlaBlockState::None;
            drop(collector.block_area.take());
            self.retired_len.fetch_sub(1, Ordering::AcqRel);
            self.freed.fetch_add(1, Ordering::Relaxed);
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

    /// Number of retained areas queued for or awaiting collector release.
    pub fn retired_count(&self) -> usize {
        self.retired_len.load(Ordering::Acquire)
    }
}
impl Default for Store {
    fn default() -> Self {
        Self::new()
    }
}
impl Drop for Store {
    fn drop(&mut self) {
        // No reader is left: the queued deletions run without waiting for thread progress.
        for op in self.delete_queue.drain() {
            op.delete(|literal| {
                self.retire(literal);
            });
        }
        let current = self.active_table();
        current.mark_for_deletion(0, current.allocated());
        DeleteOp::table(Table::from_raw(current.as_ptr())).delete(drop);
    }
}
