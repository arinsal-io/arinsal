//! Persistent terms and the literal-retirement handshake.
//!
//! Erased terms and purged module literals queue as retired areas. The literal-area
//! collector process (erts_literal_area_collector.erl) activates one at a time, sends every
//! process a copy request and, once every process answered, switches to the next area, which
//! releases the previous one. As in erts, no process is registered with the store: the
//! collector walks the process table.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use arinsal_bifs::{BifError, BifFn, Ctx};
use arinsal_term::{
    HeapAlloc, LiteralArea, Node, Term, TermBuilder, TermError, VecHeap, copy_term, exact_eq,
    global_atoms, internal_hash, size_object,
};
#[cfg(test)]
use crossbeam_epoch::pin;

static GLOBAL: OnceLock<Store> = OnceLock::new();

fn literal_trace() -> bool {
    static FLAG: OnceLock<bool> = OnceLock::new();
    *FLAG.get_or_init(|| std::env::var_os("ARINSAL_LITERAL_TRACE").is_some())
}

/// The persistent-term table of the node: one per OS process, as in erts.
pub fn global_store() -> &'static Store {
    GLOBAL.get_or_init(Store::new)
}

/// Initialize the node's persistent-term store with its normal scheduler count.
// Port of erts/emulator/beam/beam_bif_load.c (init_release_literal_areas), OTP-29.1.1.
pub fn init_global_store(schedulers: usize) -> &'static Store {
    let store = GLOBAL.get_or_init(|| Store::new_with_schedulers(schedulers));
    assert_eq!(store.block_counters.len(), schedulers);
    store
}

/// A stable table view held across a yielding `persistent_term:get/0` call.
pub struct Snapshot {
    allocated: usize,
    num_entries: usize,
    term: Arc<Vec<Arc<BucketChunk>>>,
}

impl Snapshot {
    /// Number of key/value pairs in the captured table.
    pub fn len(&self) -> usize {
        self.num_entries
    }

    /// Whether the captured table was empty.
    pub fn is_empty(&self) -> bool {
        self.num_entries == 0
    }

    /// Find the next occupied bucket from a persistent hash-table cursor.
    pub fn entry_from(&self, cursor: usize) -> Option<(usize, (Term, Term))> {
        (cursor..self.allocated).find_map(|index| {
            self.term[index / BUCKET_CHUNK_SIZE][index % BUCKET_CHUNK_SIZE]
                .as_ref()
                .map(|item| (index + 1, (item.key, item.value)))
        })
    }
}

struct Stored {
    area: LiteralArea,
    key: Term,
    value: Term,
}
#[allow(dead_code)]
fn assert_stored_send_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Stored>();
}

fn deref_table<'a>(ptr: *const Table) -> &'a Table {
    assert!(
        !ptr.is_null(),
        "persistent-term tables are installed before any load"
    );
    // SAFETY: Store::new and publish store a non-null Box with Release.
    // The table is not freed until reclaim_old_tables (after thread progress)
    // or Drop. Callers do not hold this reference across that reclaim.
    // Acquire loads synchronize with that publication.
    unsafe { &*ptr }
}

// Port of erts/emulator/beam/erl_bif_persistent.c:42 (Parameters for the hash table), OTP-29.1.1
const INITIAL_SIZE: usize = 8;
const LOAD_FACTOR: usize = 50;
const BUCKET_CHUNK_SIZE: usize = 256;

type BucketChunk = Vec<Option<Arc<Stored>>>;

#[derive(Clone)]
struct Table {
    allocated: usize,
    num_entries: usize,
    // Port of erts/emulator/beam/erl_bif_persistent.c:58 (hash_table), OTP-29.1.1
    term: Arc<Vec<Arc<BucketChunk>>>,
}

impl Table {
    fn new() -> Self {
        // Port of erts/emulator/beam/erl_bif_persistent.c:786 (create_initial_table), OTP-29.1.1
        Self {
            allocated: INITIAL_SIZE,
            num_entries: 0,
            term: Self::empty_buckets(INITIAL_SIZE),
        }
    }

    fn empty_buckets(allocated: usize) -> Arc<Vec<Arc<BucketChunk>>> {
        let chunks = allocated.div_ceil(BUCKET_CHUNK_SIZE);
        Arc::new(
            (0..chunks)
                .map(|chunk| {
                    let len = (allocated - chunk * BUCKET_CHUNK_SIZE).min(BUCKET_CHUNK_SIZE);
                    Arc::new(vec![None; len])
                })
                .collect(),
        )
    }

    fn bucket(&self, index: usize) -> &Option<Arc<Stored>> {
        &self.term[index / BUCKET_CHUNK_SIZE][index % BUCKET_CHUNK_SIZE]
    }

    fn bucket_mut(&mut self, index: usize) -> &mut Option<Arc<Stored>> {
        let chunks = Arc::make_mut(&mut self.term);
        Arc::make_mut(&mut chunks[index / BUCKET_CHUNK_SIZE])
            .get_mut(index % BUCKET_CHUNK_SIZE)
            .expect("bucket index is within the allocated table")
    }

    fn entries(&self) -> impl Iterator<Item = (usize, &Arc<Stored>)> {
        self.term
            .iter()
            .flat_map(|chunk| chunk.iter())
            .enumerate()
            .filter_map(|(index, item)| item.as_ref().map(|item| (index, item)))
    }

    // Port of erts/emulator/beam/erl_bif_persistent.c:46 (MUST_GROW), OTP-29.1.1
    fn must_grow(&self) -> bool {
        100 * self.num_entries >= LOAD_FACTOR * self.allocated
    }

    // Port of erts/emulator/beam/erl_bif_persistent.c:47 (MUST_SHRINK), OTP-29.1.1
    // Port of erts/emulator/beam/erl_bif_persistent.c:47 (MUST_SHRINK), OTP-29.1.1
    fn must_shrink(&self) -> bool {
        200 * self.num_entries <= LOAD_FACTOR * self.allocated && self.allocated > INITIAL_SIZE
    }

    // Port of erts/emulator/beam/erl_bif_persistent.c:1005 (lookup), OTP-29.1.1
    fn lookup(&self, key: Term, hash: u64) -> usize {
        let mask = self.allocated - 1;
        let mut idx = hash as usize;
        loop {
            let i = idx & mask;
            let bucket = self.bucket(i);
            match bucket {
                None => return i,
                Some(stored) => {
                    if exact_eq(stored.key, key) {
                        return i;
                    }
                }
            }
            idx = idx.wrapping_add(1);
        }
    }
}

// Port of erts/emulator/beam/erl_bif_persistent.c:1006 (lookup), OTP-29.1.1
#[inline]
fn lookup_hash(term: Term) -> u64 {
    internal_hash(term)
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
            Self::Persistent(stored) => stored.area.pointer_ranges(),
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

/// The scheduler and block index returned by `erts_block_release_literal_area`.
#[derive(Debug)]
pub struct RlaBlock(u32);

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
    table: AtomicPtr<Table>,
    /// Tables replaced by `publish`, freed by [`Store::reclaim_old_tables`].
    old_tables: Mutex<Vec<usize>>,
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
    /// Published table updates; a change tells the caller to wait for thread progress.
    updates: AtomicU64,
    /// `updater_process`: the process holding the update permission, 0 when free.
    updater: AtomicU64,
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
            table: AtomicPtr::new(Box::into_raw(Box::new(Table::new()))),
            old_tables: Mutex::new(Vec::new()),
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
            updates: AtomicU64::new(0),
            updater: AtomicU64::new(0),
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
    /// Monotonic count of published table updates (`put`, `erase`, `clear`).
    pub fn table_updates(&self) -> u64 {
        self.updates.load(Ordering::Acquire)
    }
    /// Areas released after their last process acknowledged them.
    pub fn freed_literal_areas(&self) -> u64 {
        self.freed.load(Ordering::Relaxed)
    }
    /// Return the stored value pointer, with no copy or lock.
    #[inline]
    // Port of erts/emulator/beam/erl_bif_persistent.c:358 (persistent_term_get), OTP-29.1.1
    pub fn get(&self, key: Term) -> Option<Term> {
        let hash = lookup_hash(key);
        // Port of erts/emulator/beam/erl_bif_persistent.c:358 (`erts_atomic_read_nob`
        // of `the_hash_table`), OTP-29.1.1. The load is not pinned: `publish` does
        // not destroy the previous table until `reclaim_old_tables`, which runs
        // only after thread progress or when this `Store` is dropped. `get` does
        // not yield, so it cannot overlap that reclaim.
        let table = deref_table(self.table.load(Ordering::Acquire));
        let idx = table.lookup(key, hash);
        table.bucket(idx).as_ref().map(|item| item.value)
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
        let hash = lookup_hash(key);
        let mut writer = self.lock_writer();
        let current = self.table.load(Ordering::Acquire);
        let current_table = deref_table(current);

        let idx = current_table.lookup(key, hash);
        if let Some(old) = current_table.bucket(idx) {
            if exact_eq(old.value, value) {
                // Port of erts/emulator/beam/erl_bif_persistent.c:726 (same value), OTP-29.1.1
                return Ok(true);
            }
            if only_new {
                return Ok(false);
            }
        }

        let mut area = LiteralArea::with_capacity_words(size_object(key) + size_object(value) + 3);
        let key = area.copy_from(key)?;
        let value = area.copy_from(value)?;
        area.builder().tuple(&[key, value])?;
        let entry = Arc::new(Stored { area, key, value });

        // Port of erts/emulator/beam/erl_bif_persistent.c:275 (TRAPPING_COPY_TABLE), OTP-29.1.1
        let mut next = if current_table.bucket(idx).is_none() && current_table.must_grow() {
            let mut new_table = Table {
                allocated: current_table.allocated * 2,
                num_entries: current_table.num_entries,
                term: Table::empty_buckets(current_table.allocated * 2),
            };
            // Port of erts/emulator/beam/erl_bif_persistent.c:1100 (copy_table_place_3), OTP-29.1.1
            for (_, item) in current_table.entries() {
                let new_idx = new_table.lookup(item.key, lookup_hash(item.key));
                *new_table.bucket_mut(new_idx) = Some(Arc::clone(item));
            }
            new_table
        } else {
            current_table.clone()
        };

        let new_idx = next.lookup(key, hash);
        if let Some(old) = next.bucket_mut(new_idx).replace(entry) {
            self.retire(&mut writer, old);
        } else {
            next.num_entries += 1;
        }

        // Port of erts/emulator/beam/erl_bif_persistent.c:275 (TRAPPING_COPY_TABLE), OTP-29.1.1
        // Table copying is completed before publication; the frozen BIF ABI has no trap result.
        self.publish(next, current);
        Ok(true)
    }
    /// Remove a key; return whether it existed.
    // Port of erts/emulator/beam/erl_bif_persistent.c:417 (persistent_term_erase_1), OTP-29.1.1
    pub fn erase(&self, key: Term) -> bool {
        let hash = lookup_hash(key);
        let mut writer = self.lock_writer();
        let current = self.table.load(Ordering::Acquire);
        let current_table = deref_table(current);

        let idx = current_table.lookup(key, hash);
        if current_table.bucket(idx).is_none() {
            return false;
        }

        // Port of erts/emulator/beam/erl_bif_persistent.c:1025 (is_erasable), OTP-29.1.1
        let is_erasable = current_table
            .bucket((idx + 1) & (current_table.allocated - 1))
            .is_none();

        let mut next;
        let old;

        if !current_table.must_shrink() && is_erasable {
            // Port of erts/emulator/beam/erl_bif_persistent.c:478 (fast erase), OTP-29.1.1
            next = current_table.clone();
            old = next.bucket_mut(idx).take().unwrap();
            next.num_entries -= 1;
        } else {
            // Rehash
            let new_size = if current_table.must_shrink() {
                current_table.allocated / 2
            } else {
                current_table.allocated
            };
            next = Table {
                allocated: new_size,
                num_entries: current_table.num_entries - 1,
                term: Table::empty_buckets(new_size),
            };
            old = current_table.bucket(idx).clone().unwrap();

            for (i, stored) in current_table.entries() {
                if i != idx {
                    let new_idx = next.lookup(stored.key, lookup_hash(stored.key));
                    *next.bucket_mut(new_idx) = Some(Arc::clone(stored));
                }
            }
        }
        self.retire(&mut writer, old);
        self.publish(next, current);
        true
    }
    /// Atomically erase all persistent terms, as `erts_internal:erase_persistent_terms/0`.
    // Port of erts/emulator/beam/erl_bif_persistent.c:1142 (mark_for_deletion), OTP-29.1.1
    pub fn clear(&self) {
        let mut writer = self.lock_writer();
        let current = self.table.load(Ordering::Acquire);
        for (_, stored) in deref_table(current).entries() {
            self.retire(&mut writer, Arc::clone(stored));
        }
        self.publish(Table::new(), current);
    }
    fn retire(&self, writer: &mut Writer, old: Arc<Stored>) {
        // Port of erts/emulator/beam/erl_bif_persistent.c:1229 (delete_tuple), OTP-29.1.1
        if old.value.is_pointer() {
            // Port of erts/emulator/beam/erl_bif_persistent.c (delete_tuple queues the
            // literal area with erts_queue_release_literals), OTP-29.1.1.
            self.queue_release(writer, RetiredStorage::Persistent(old));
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
    fn publish(&self, next: Table, current: *mut Table) {
        self.table
            .store(Box::into_raw(Box::new(next)), Ordering::Release);
        self.updates.fetch_add(1, Ordering::Release);
        // Port of erts/emulator/beam/erl_bif_persistent.c:1175 (`table_updater` frees
        // the old table from a thread-progress later op, not from the publisher),
        // OTP-29.1.1. The pointer stays live for any `get` that already loaded it.
        self.old_tables
            .lock()
            .expect("persistent-term old tables poisoned")
            .push(current as usize);
    }

    /// Drop tables queued by [`Store::publish`].
    ///
    /// Call only after thread progress (every scheduler has left `get`) or from
    /// `Drop`, when no reader can still hold a queued pointer.
    pub fn reclaim_old_tables(&self) {
        let pending = std::mem::take(
            &mut *self
                .old_tables
                .lock()
                .expect("persistent-term old tables poisoned"),
        );
        for bits in pending {
            // SAFETY: `bits` is a Box `publish` replaced. No `get` still holds it:
            // the caller waited for thread progress, or this `Store` is being dropped.
            unsafe { drop(Box::from_raw(bits as *mut Table)) };
        }
    }
    /// Snapshot count and allocated bytes, including the table and live areas.
    // Port of erts/emulator/beam/erl_bif_persistent.c:569 (persistent_term_info_0), OTP-29.1.1
    pub fn info(&self) -> (usize, usize) {
        let table = deref_table(self.table.load(Ordering::Acquire));
        // Port of erts/emulator/beam/erl_bif_persistent.c:970 (memory), OTP-29.1.1
        let bytes = 96 // sizeof(HashTable) + offsetof(HashTable, term) is 96 in erl
            + (table.allocated - 1) * 8 // term array inside HashTable
            + table
                .entries()
                .map(|(_, item)| 16 + item.area.used_words() * 8) // size of literal area struct + words
                .sum::<usize>();
        (table.num_entries, bytes)
    }
    /// Visit a consistent snapshot of all key/value pairs.
    pub fn for_each(&self, mut visit: impl FnMut(Term, Term)) {
        let table = deref_table(self.table.load(Ordering::Acquire));
        for (_, item) in table.entries() {
            visit(item.key, item.value);
        }
    }
    /// Capture the current table without retaining the table epoch guard.
    pub fn snapshot(&self) -> Snapshot {
        let table = deref_table(self.table.load(Ordering::Acquire));
        Snapshot {
            allocated: table.allocated,
            num_entries: table.num_entries,
            term: Arc::clone(&table.term),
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
                if literal_trace() {
                    eprintln!("literal_wait sched={sched_ix} ix={wait_ix} count={block_count}");
                }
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
    pub fn block_release(&self, sched_ix: usize) -> RlaBlock {
        debug_assert!(sched_ix < self.block_counters.len());
        debug_assert!(sched_ix <= u16::MAX as usize);
        let block_ix = self.block_ix.load(Ordering::Relaxed);
        debug_assert!(block_ix < 2);
        let counter = &self.block_counters[sched_ix].counter[block_ix];
        let count = counter.fetch_add(1, Ordering::Relaxed) + 1;
        if literal_trace() {
            eprintln!("literal_block sched={sched_ix} ix={block_ix} count={count}");
        }
        RlaBlock(RLA_BLOCK_MAGIC | ((block_ix as u32) << 16) | sched_ix as u32)
    }

    /// Undo [`Store::block_release`]; `true` when the counter reached zero and the collector
    /// must be woken with `copy_literals`.
    // Port of erts/emulator/beam/beam_bif_load.c (erts_unblock_release_literal_area), OTP-29.1.1.
    pub fn unblock_release(&self, block: RlaBlock) -> bool {
        debug_assert_eq!(block.0 & RLA_BLOCK_MAGIC_MASK, RLA_BLOCK_MAGIC);
        let block_ix = ((block.0 >> 16) & 0xf) as usize;
        let sched_ix = (block.0 & 0xffff) as usize;
        debug_assert!(block_ix < 2);
        let counter = &self.block_counters[sched_ix].counter[block_ix];
        let previous = counter.fetch_sub(1, Ordering::Release);
        debug_assert!(previous > 0);
        let count = previous - 1;
        if literal_trace() {
            eprintln!("literal_unblock sched={sched_ix} ix={block_ix} count={count}");
        }
        count == 0
    }

    fn free_area(&self, writer: &mut Writer, active: &ActiveArea) {
        arinsal_term::set_literal_purge_area(&active.pointer_ranges, false);
        if literal_trace() {
            eprintln!("literal_release area={}", active.id);
        }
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
            let active = Arc::new(ActiveArea {
                id,
                pointer_ranges: Arc::from(area.pointer_ranges()),
                area,
            });
            // `ERTS_SET_COPY_LITERAL_AREA`: literal-aware copies now copy this area.
            arinsal_term::set_literal_purge_area(&active.pointer_ranges, true);
            self.active_set.store(true, Ordering::Release);
            *self
                .active_area
                .write()
                .expect("active literal area poisoned") = Some(active);
            if literal_trace() {
                eprintln!("literal_switch area={id}");
            }
            return true;
        }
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
    pub fn acknowledge_copied(&self, area_id: u64, copied_roots: u64) -> bool {
        if self.collector_area() != Some(area_id) {
            return false;
        }
        if literal_trace() {
            eprintln!("literal_ack area={area_id} copied={copied_roots}");
        }
        true
    }
    /// Take the global update permission for process `owner` (a nonzero process
    /// identifier); `true` when it already holds it.
    // Port of erts/emulator/beam/erl_bif_persistent.c (try_seize_update_permission),
    // OTP-29.1.1. A process that fails yields and retries instead of joining a wait queue.
    pub fn try_seize_update_permission(&self, owner: u64) -> bool {
        match self
            .updater
            .compare_exchange(0, owner, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => true,
            Err(current) => current == owner,
        }
    }
    /// Release the update permission if process `owner` holds it.
    // Port of erts/emulator/beam/erl_bif_persistent.c (release_update_permission), OTP-29.1.1.
    pub fn release_update_permission(&self, owner: u64) {
        // Only the updater clears the word; every other process reads it and leaves its
        // cache line shared.
        if self.updater.load(Ordering::Acquire) != owner {
            return;
        }
        let _ = self
            .updater
            .compare_exchange(owner, 0, Ordering::AcqRel, Ordering::Acquire);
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
        self.reclaim_old_tables();
        let current = self.table.load(Ordering::Relaxed);
        // SAFETY: dropping Store requires exclusive ownership; no reader can still use it.
        unsafe { drop(Box::from_raw(current)) };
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

struct HeapAdapter<'a, H: HeapAlloc + ?Sized>(&'a mut H);
impl<H: HeapAlloc + ?Sized> HeapAlloc for HeapAdapter<'_, H> {
    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        self.0.alloc(words)
    }
    fn retain_binary(&mut self, binary: Arc<arinsal_term::RefcBinary>) {
        self.0.retain_binary(binary);
    }
    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_term::OwnedBinaryRef>,
    ) {
        HeapAlloc::link_bin_ref(self.0, bin_ref, writable, overhead_words, owner)
    }
    fn retain_writable_binary(&mut self, binary: Arc<arinsal_term::WritableBinary>) {
        self.0.retain_writable_binary(binary)
    }
    fn supports_writable_binary(&self) -> bool {
        self.0.supports_writable_binary()
    }
    fn add_bin_vheap(&mut self, words: u64) {
        self.0.add_bin_vheap(words)
    }
    fn retain_writable_binary_with_apparent_size(
        &mut self,
        binary: Arc<arinsal_term::WritableBinary>,
        apparent_size_bits: usize,
    ) {
        self.0
            .retain_writable_binary_with_apparent_size(binary, apparent_size_bits)
    }
    fn update_writable_binary_overhead(
        &mut self,
        source: Term,
        old_size_bits: usize,
        new_size_bits: usize,
    ) {
        self.0
            .update_writable_binary_overhead(source, old_size_bits, new_size_bits)
    }
    fn link_external_binary(
        &mut self,
        bin_ref: *mut u64,
        binary: Arc<arinsal_term::ExternalBinary>,
    ) {
        self.0.link_external_binary(bin_ref, binary)
    }
    fn supports_external_binary(&self) -> bool {
        self.0.supports_external_binary()
    }
    fn link_node(&mut self, thing: *mut u64, node: Node) {
        self.0.link_node(thing, node);
    }
    fn link_magic_ref(&mut self, thing: *mut u64, owner: arinsal_term::MagicBin) {
        self.0.link_magic_ref(thing, owner)
    }
    fn supports_magic(&self) -> bool {
        self.0.supports_magic()
    }
}
fn system_limit(_: TermError) -> BifError {
    BifError::SystemLimit
}
fn number(ctx: &mut Ctx<'_>, number: usize) -> Result<Term, BifError> {
    TermBuilder::new(&mut HeapAdapter(&mut ctx.heap))
        .int_from_i128(number as i128)
        .map_err(system_limit)
}
fn put_in(store: &Store, _: &mut Ctx<'_>, args: &[Term]) -> Result<Term, BifError> {
    // Port of erts/emulator/beam/erl_bif_persistent.c:314 (persistent_term_put_2), OTP-29.1.1
    store.put(args[0], args[1]).map_err(system_limit)?;
    Ok(Term::atom(arinsal_term::atoms::OK))
}
fn put_new_in(store: &Store, _: &mut Ctx<'_>, args: &[Term]) -> Result<Term, BifError> {
    // Port of erts/emulator/beam/erl_bif_persistent.c:319 (persistent_term_put_new_2), OTP-29.1.1
    if !store.put_new(args[0], args[1]).map_err(system_limit)? {
        return Err(BifError::BADARG);
    }
    Ok(Term::atom(arinsal_term::atoms::OK))
}
fn get_one_in(store: &Store, _: &mut Ctx<'_>, args: &[Term]) -> Result<Term, BifError> {
    // Port of erts/emulator/beam/erl_bif_persistent.c:380 (persistent_term_get_1), OTP-29.1.1
    store.get(args[0]).ok_or(BifError::BADARG)
}
fn get_two_in(store: &Store, _: &mut Ctx<'_>, args: &[Term]) -> Result<Term, BifError> {
    // Port of erts/emulator/beam/erl_bif_persistent.c:390 (persistent_term_get_2), OTP-29.1.1
    Ok(store.get(args[0]).unwrap_or(args[1]))
}
fn erase_in(store: &Store, _: &mut Ctx<'_>, args: &[Term]) -> Result<Term, BifError> {
    // Port of erts/emulator/beam/erl_bif_persistent.c:417 (persistent_term_erase_1), OTP-29.1.1
    let atom = if store.erase(args[0]) {
        arinsal_term::atoms::TRUE
    } else {
        arinsal_term::atoms::FALSE
    };
    Ok(Term::atom(atom))
}
fn info_in(store: &Store, ctx: &mut Ctx<'_>, _: &[Term]) -> Result<Term, BifError> {
    // Port of erts/emulator/beam/erl_bif_persistent.c:569 (persistent_term_info_0), OTP-29.1.1
    let (count, memory) = store.info();
    let count = number(ctx, count)?;
    let memory = number(ctx, memory)?;
    let atoms = global_atoms();
    arinsal_maps::from_list(
        &[
            (Term::atom(atoms.intern("count").expect("OTP atom")), count),
            (
                Term::atom(atoms.intern("memory").expect("OTP atom")),
                memory,
            ),
        ],
        &mut ctx.heap,
    )
    .map_err(|_| BifError::SystemLimit)
}
fn get_all_in(store: &Store, ctx: &mut Ctx<'_>, _: &[Term]) -> Result<Term, BifError> {
    let mut result = Ok(Term::NIL);
    store.for_each(|key, value| {
        if let Ok(tail) = result {
            result = (|| {
                let key = copy_term(key, &mut HeapAdapter(&mut ctx.heap)).map_err(system_limit)?;
                let pair = TermBuilder::new(&mut HeapAdapter(&mut ctx.heap))
                    .tuple(&[key, value])
                    .map_err(system_limit)?;
                TermBuilder::new(&mut HeapAdapter(&mut ctx.heap))
                    .cons(pair, tail)
                    .map_err(system_limit)
            })();
        }
    });
    result
}
fn erase_all_in(store: &Store, _: &mut Ctx<'_>, _: &[Term]) -> Result<Term, BifError> {
    store.clear();
    Ok(Term::atom(arinsal_term::atoms::TRUE))
}
fn put(ctx: &mut Ctx<'_>, args: &[Term]) -> Result<Term, BifError> {
    put_in(global_store(), ctx, args)
}
fn put_new(ctx: &mut Ctx<'_>, args: &[Term]) -> Result<Term, BifError> {
    put_new_in(global_store(), ctx, args)
}
fn get_one(ctx: &mut Ctx<'_>, args: &[Term]) -> Result<Term, BifError> {
    get_one_in(global_store(), ctx, args)
}
fn get_two(ctx: &mut Ctx<'_>, args: &[Term]) -> Result<Term, BifError> {
    get_two_in(global_store(), ctx, args)
}
fn erase(ctx: &mut Ctx<'_>, args: &[Term]) -> Result<Term, BifError> {
    erase_in(global_store(), ctx, args)
}
fn info(ctx: &mut Ctx<'_>, args: &[Term]) -> Result<Term, BifError> {
    info_in(global_store(), ctx, args)
}
fn get_all(ctx: &mut Ctx<'_>, args: &[Term]) -> Result<Term, BifError> {
    get_all_in(global_store(), ctx, args)
}
fn erase_all(ctx: &mut Ctx<'_>, args: &[Term]) -> Result<Term, BifError> {
    erase_all_in(global_store(), ctx, args)
}
/// A persistent-term BIF that operates on a given node's store.
pub type StoreBif = fn(&Store, &mut Ctx<'_>, &[Term]) -> Result<Term, BifError>;

/// Resolve the persistent-term BIFs listed in OTP 29.1.1 `bif.tab` for a node's store.
pub fn lookup_in(module: &str, name: &str, arity: u8) -> Option<StoreBif> {
    match (module, name, arity) {
        ("persistent_term", "put", 2) => Some(put_in),
        ("persistent_term", "put_new", 2) => Some(put_new_in),
        ("persistent_term", "get", 1) => Some(get_one_in),
        ("persistent_term", "get", 2) => Some(get_two_in),
        ("persistent_term", "get", 0) => Some(get_all_in),
        ("persistent_term", "erase", 1) => Some(erase_in),
        ("persistent_term", "info", 0) => Some(info_in),
        ("erts_internal", "erase_persistent_terms", 0) => Some(erase_all_in),
        _ => None,
    }
}

/// Resolve the persistent-term BIFs listed in OTP 29.1.1 `bif.tab`.
pub fn lookup(module: &str, name: &str, arity: u8) -> Option<BifFn> {
    match (module, name, arity) {
        ("persistent_term", "put", 2) => Some(put),
        ("persistent_term", "put_new", 2) => Some(put_new),
        ("persistent_term", "get", 1) => Some(get_one),
        ("persistent_term", "get", 2) => Some(get_two),
        ("persistent_term", "get", 0) => Some(get_all),
        ("persistent_term", "erase", 1) => Some(erase),
        ("persistent_term", "info", 0) => Some(info),
        ("erts_internal", "erase_persistent_terms", 0) => Some(erase_all),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arinsal_term::VecHeap;

    #[test]
    fn the_collector_activates_queued_areas_in_order_and_releases_on_the_next_switch() {
        let store = Store::new();
        let key = Term::small(2).unwrap();
        let mut heap = VecHeap::new();
        let value = TermBuilder::new(&mut heap).tuple(&[key]).unwrap();
        store.put(key, value).unwrap();
        store.put(key, key).unwrap();
        let mut area = VecHeap::new();
        let literal = TermBuilder::new(&mut area)
            .tuple(&[Term::small(23).unwrap()])
            .unwrap();
        store.retire_module_area(Arc::new(area));
        similar_asserts::assert_eq!(store.retired_count(), 2);

        similar_asserts::assert_eq!(
            store.collector_switch(),
            RlaSwitch::Publish { new_area: true }
        );
        let first = store.collector_area().unwrap();
        assert!(store.collector_area_complete());
        assert!(store.retired_area(first).is_some());
        assert!(store.acknowledge_copied(first, 0));
        similar_asserts::assert_eq!(
            store.collector_switch(),
            RlaSwitch::Publish { new_area: true }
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
        similar_asserts::assert_eq!(store.freed_literal_areas(), 2);
    }

    #[test]
    fn immediate_values_need_no_collection() {
        let store = Store::new();
        let key = Term::small(1).unwrap();
        store.put(key, Term::small(5).unwrap()).unwrap();
        assert!(store.erase(key));
        assert!(!store.has_retired());
        similar_asserts::assert_eq!(store.collector_switch(), RlaSwitch::Done);
    }

    #[test]
    fn update_permission_belongs_to_one_process() {
        let store = Store::new();
        assert!(store.try_seize_update_permission(7));
        assert!(store.try_seize_update_permission(7));
        assert!(!store.try_seize_update_permission(8));
        store.release_update_permission(8);
        assert!(!store.try_seize_update_permission(8));
        store.release_update_permission(7);
        assert!(store.try_seize_update_permission(8));
    }

    #[test]
    fn retired_storage_drops_after_the_switch_and_thread_progress() {
        let store = Store::new();
        let key = Term::small(1).unwrap();
        let mut heap = VecHeap::new();
        let value = TermBuilder::new(&mut heap).tuple(&[key]).unwrap();
        store.put(key, value).unwrap();
        store.put(key, Term::small(2).unwrap()).unwrap();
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
        // The replaced table still owns an `Arc` of the retired area until thread
        // progress frees it. This test has no concurrent reader, so reclaim here.
        store.reclaim_old_tables();
        for _ in 0..32 {
            let guard = pin();
            guard.flush();
            if weak.upgrade().is_none() {
                return;
            }
            drop(guard);
            std::thread::yield_now();
        }
        assert!(
            weak.upgrade().is_none(),
            "epoch-retired table kept old area"
        );
    }
}
