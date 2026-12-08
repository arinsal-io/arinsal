//! Port of erts/emulator/beam/erl_alloc_util.c (allocator instances and delayed frees).

use crate::alloc_util::{
    AllocError, AllocUtil, AllocUtilOptions, Allocation, AllocatorInfo, BLOCK_HEADER,
    BlockscanCursor, CarrierPool, Strategy, get_used_allctr_cpool, homecoming_carrier,
    is_sbc_blk_hdr, set_alloc_tag,
};
use crate::ddq::{DdHead, DdStatus, DdTail, node_info, set_node_info};
use crate::raw::WordView;
use crate::typed::ErtsAlcType;
use arinsal_erts_process::aux_work_tmo::erts_set_aux_work_timeout;
use arinsal_erts_process::erts_alloc_notify_delayed_dealloc;
use std::cell::{Cell, RefCell, UnsafeCell};
use std::collections::{BTreeMap, btree_map::Entry};
use std::sync::Mutex;

#[path = "raw/instances.rs"]
mod raw;

thread_local! {
    /// The allocator instance of this thread, shared by every allocator family.
    ///
    /// Port of the per-thread `alc_ix` word of erts (`erts_get_thr_alloc_ix` in
    /// erl_alloc.c), OTP-29.1.1: zero until the thread registers.
    static ALC_IX: Cell<usize> = const { Cell::new(0) };
    static CLAIM: RefCell<Option<InstanceClaim>> = const { RefCell::new(None) };
}

/// Claimed scheduler numbers and whether their owner participates in thread progress.
static CLAIMED: Mutex<BTreeMap<usize, bool>> = Mutex::new(BTreeMap::new());

/// `ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC`: the fix lists still hold blocks to give back.
// Port of erts/emulator/beam/erl_process.h (ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC_IX), OTP-29.1.1.
pub const ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC: u32 = 1 << 3;
/// `ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM`: the periodic pass that resets the shrink limits.
// Port of erts/emulator/beam/erl_process.h (ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM_IX),
// OTP-29.1.1.
pub const ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM: u32 = 1 << 4;

/// Releases a scheduler instance when its owning thread exits.
struct InstanceClaim(usize);

impl Drop for InstanceClaim {
    fn drop(&mut self) {
        ALC_IX.with(|ix| ix.set(0));
        CLAIMED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
    }
}

/// Per-thread allocator data (`ErtsThrAllocData`), embedded in scheduler and auxiliary-thread
/// auxiliary work data (`esdp->aux_work_data.alloc_data` / `awdp->alloc_data`) and passed
/// directly into [`erts_alloc_handle_delayed_dealloc`].
// Port of erts/emulator/beam/erl_alloc.h:110-114 (`ErtsThrAllocData`), OTP-29.1.1.
pub struct ErtsThrAllocData {
    deallctr: [Cell<Option<&'static Slot>>; crate::typed::ALLOCATOR_NAMES.len()],
    delayed_dealloc_handler: Cell<bool>,
    alc_ix: Cell<usize>,
}

impl ErtsThrAllocData {
    /// Unregistered allocator data (`deallctr[] = NULL`, `delayed_dealloc_handler = false`,
    /// `alc_ix = 0`).
    pub const fn new() -> Self {
        Self {
            deallctr: [const { Cell::new(None) }; crate::typed::ALLOCATOR_NAMES.len()],
            delayed_dealloc_handler: Cell::new(false),
            alc_ix: Cell::new(0),
        }
    }

    /// Allocator instance index populated when the thread registered (`alc_ix`).
    #[inline]
    pub fn alc_ix(&self) -> usize {
        self.alc_ix.get()
    }

    /// Whether this thread handles delayed deallocations (`delayed_dealloc_handler`).
    #[inline]
    pub fn is_delayed_dealloc_handler(&self) -> bool {
        self.delayed_dealloc_handler.get()
    }

    // Port of erts/emulator/beam/erl_alloc.c:1925-1941,1961-1971
    // (erts_alloc_register_scheduler, erts_alloc_register_delayed_dealloc_handler_thread),
    // OTP-29.1.1.
    fn populate(&self, ix: usize, delayed_dealloc_handler: bool) {
        self.delayed_dealloc_handler.set(delayed_dealloc_handler);
        self.alc_ix.set(ix);
        for (aix, slot_cell) in self.deallctr.iter().enumerate() {
            let slot = if delayed_dealloc_handler {
                crate::raw::allocator_entry(aix)
                    .ok()
                    .filter(|allocators| allocators.has_delayed_dealloc())
                    .and_then(|allocators| allocators.slot(ix))
            } else {
                None
            };
            slot_cell.set(slot);
        }
    }
}

impl Default for ErtsThrAllocData {
    fn default() -> Self {
        Self::new()
    }
}

/// The kind of thread that registers with the allocator, numbered as erts numbers its schedulers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThreadKind {
    /// Normal scheduler `no`, one based. It owns instance `no`.
    Scheduler(usize),
    /// Dirty CPU scheduler `no`, one based.
    DirtyCpu(usize),
    /// Dirty I/O scheduler `no`, one based.
    DirtyIo(usize),
}

/// Why a thread could not be registered.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RegisterError {
    /// The calling thread already registered.
    AlreadyRegistered,
    /// Scheduler numbers start at one.
    InvalidNumber,
    /// Another live thread owns this scheduler instance.
    InstanceTaken(usize),
}

/// Binds the calling thread to its allocator instance and returns the instance index.
///
/// Port of `erts_alloc_register_scheduler` in erl_alloc.c, OTP-29.1.1: normal scheduler `no` gets
/// instance `no`. A dirty scheduler gets instance 0 unless dirty allocator instances (`+Mdai`) are
/// configured; then dirty scheduler `no` of its type gets `schedulers + (no - 1) % dirty + 1`. Every
/// thread that never registers (aux, async, poll, main, NIF and driver threads) uses instance 0.
///
/// A scheduler instance has one owner. A second live thread asking for the same scheduler number
/// gets [`RegisterError::InstanceTaken`] and keeps using instance 0; the number is free again when
/// the owner exits.
pub fn register_thread(kind: ThreadKind) -> Result<usize, RegisterError> {
    if CLAIM.with(|claim| claim.borrow().is_some()) || thread_alloc_ix() != 0 {
        return Err(RegisterError::AlreadyRegistered);
    }
    let (schedulers, dirty) = crate::typed::configured().unwrap_or((0, 0));
    let (ix, claimed) = match kind {
        ThreadKind::Scheduler(0) | ThreadKind::DirtyCpu(0) | ThreadKind::DirtyIo(0) => {
            return Err(RegisterError::InvalidNumber);
        }
        ThreadKind::Scheduler(no) => (no, Some(no)),
        ThreadKind::DirtyCpu(no) | ThreadKind::DirtyIo(no) => (
            if dirty == 0 {
                0
            } else {
                schedulers + (no - 1) % dirty + 1
            },
            None,
        ),
    };
    if let Some(no) = claimed {
        let mut owners = CLAIMED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Entry::Vacant(owner) = owners.entry(no) else {
            return Err(RegisterError::InstanceTaken(no));
        };
        owner.insert(arinsal_thr_progress::is_managed_thread());
        CLAIM.with(|claim| *claim.borrow_mut() = Some(InstanceClaim(no)));
    }
    let scheduler = if matches!(kind, ThreadKind::Scheduler(_)) {
        NORMAL_SCHEDULER_BIT
    } else {
        0
    };
    let delayed_dealloc_handler = if scheduler != 0 {
        DELAYED_DEALLOC_HANDLER_BIT
    } else {
        0
    };
    ALC_IX.with(|current| current.set(ix | scheduler | delayed_dealloc_handler));
    Ok(ix)
}

/// Register a scheduler thread and populate its `ErtsThrAllocData` (`esdp->aux_work_data.alloc_data`).
///
/// Normal schedulers populate `deallctr[]` with all `tspec->enabled && tspec->dd` allocators;
/// dirty schedulers leave `deallctr[]` empty and `delayed_dealloc_handler` false.
// Port of erts/emulator/beam/erl_alloc.c:1896 (`erts_alloc_register_scheduler`), OTP-29.1.1.
pub fn erts_alloc_register_scheduler(
    kind: ThreadKind,
    alloc_data: &ErtsThrAllocData,
) -> Result<usize, RegisterError> {
    let ix = register_thread(kind)?;
    alloc_data.populate(ix, matches!(kind, ThreadKind::Scheduler(_)));
    Ok(ix)
}

/// Register the aux thread that drains the shared allocator instance at `ix`.
// Port of erts/emulator/beam/erl_alloc.c (erts_alloc_register_delayed_dealloc_handler_thread),
// OTP-29.1.1.
pub fn register_delayed_dealloc_handler_thread(ix: usize) {
    debug_assert!(
        ix == 0
            || crate::typed::configured()
                .is_some_and(|(normal, dirty)| normal < ix && ix <= normal + dirty)
    );
    ALC_IX.with(|current| current.set(ix | DELAYED_DEALLOC_HANDLER_BIT));
}

/// Register an auxiliary delayed-deallocation handler thread for allocator instance `ix` and
/// populate its `ErtsThrAllocData` (`awdp->alloc_data`).
// Port of erts/emulator/beam/erl_alloc.c:1946 (`erts_alloc_register_delayed_dealloc_handler_thread`),
// OTP-29.1.1.
pub fn erts_alloc_register_delayed_dealloc_handler_thread(
    alloc_data: &ErtsThrAllocData,
    ix: usize,
) {
    register_delayed_dealloc_handler_thread(ix);
    alloc_data.populate(ix, true);
}

/// Runs a bounded delayed-deallocation pass across every delayed-dealloc allocator registered in
/// `thr_alloc_data` (`awdp->alloc_data`).
///
/// Port of erts/emulator/beam/erl_alloc.c:1976 (`erts_alloc_handle_delayed_dealloc`), OTP-29.1.1:
/// walks `thr_alloc_data->deallctr[]` (only allocators with `tspec->enabled && tspec->dd`) and
/// calls `erts_alcu_check_delayed_dealloc` on each instance directly.
pub fn erts_alloc_handle_delayed_dealloc(thr_alloc_data: &ErtsThrAllocData) -> DdStatus {
    let mut status = DdStatus::default();
    for slot_cell in &thr_alloc_data.deallctr {
        if let Some(slot) = slot_cell.get() {
            let _ = slot.erts_alcu_check_delayed_dealloc(&mut status);
        }
    }
    status
}

/// The auxiliary work thread ID, from the allocator's delayed deallocation registration.
// Port of erts/emulator/beam/erl_process.c (get_aux_work_tid), OTP-29.1.1.
#[inline]
pub fn get_aux_work_tid() -> Option<usize> {
    let word = ALC_IX.with(Cell::get);
    (word & DELAYED_DEALLOC_HANDLER_BIT != 0).then_some(word & ALC_IX_MASK)
}

/// The allocator instance index the calling thread registered, 0 for a thread that did not.
///
/// Port of `erts_get_thr_alloc_ix` in erl_alloc.h, OTP-29.1.1. A scheduler reads this once and
/// hands the value down to the `*_at` allocation calls, the way erts passes `esdp->no` instead of
/// looking the scheduler up on every allocation.
#[inline]
pub fn thread_alloc_ix() -> usize {
    ALC_IX.with(Cell::get) & ALC_IX_MASK
}

/// Whether the calling thread is a normal scheduler eligible for scheduler-preferred pools.
pub fn thread_is_scheduler() -> bool {
    ALC_IX.with(Cell::get) & NORMAL_SCHEDULER_BIT != 0
}

/// [`thread_alloc_ix`] and [`thread_is_scheduler`] from one read of the thread's word, for the
/// message-reference paths that need both on every call.
#[inline]
pub fn thread_alloc_ix_and_scheduler() -> (usize, bool) {
    let word = ALC_IX.with(Cell::get);
    (word & ALC_IX_MASK, word & NORMAL_SCHEDULER_BIT != 0)
}

/// Set in a normal scheduler's thread word, above any allocator index.
const NORMAL_SCHEDULER_BIT: usize = 1 << 32;
const DELAYED_DEALLOC_HANDLER_BIT: usize = 1 << 33;
const ALC_IX_MASK: usize = !(NORMAL_SCHEDULER_BIT | DELAYED_DEALLOC_HANDLER_BIT);

struct Instance {
    /// `allctr->ix`: the instance number, which is also the aux work thread id of its owner.
    ix: usize,
    /// `allctr->fix_shrink_scheduled`: the aux work timeout runs the fix shrink of this instance.
    fix_shrink_scheduled: bool,
    allocator: AllocUtil,
    /// `allctr->fix`: the free lists of the fixed-size types, empty (erts' null) in every
    /// instance but those of `fix_alloc`.
    fix: Vec<FixList>,
    /// The dequeue side of the instance's delayed-dealloc queue (`ddq->head`).
    ddq: DdHead,
}

/// Number of fixed-size allocation types (`ERTS_ALC_NO_FIXED_SIZES`) the port knows.
pub const FIX_TYPES: usize = crate::typed::ALC_NO_FIXED_SIZES;

/// Longest free list of one fixed-size type.
///
/// Port of erts/emulator/beam/erl_alloc_util.c (`ERTS_ALCU_FIX_MAX_LIST_SZ`), OTP-29.1.1.
const FIX_MAX_LIST_SIZE: usize = 1000;

/// Free list of one fixed-size type in one instance.
///
/// Port of erts/emulator/beam/erl_alloc_util.h (`ErtsAlcFixList_t`), OTP-29.1.1.
/// Both modes thread the list through the first word of each free block.
#[derive(Default)]
pub(crate) struct FixList {
    /// `type_size` from `erts_alloc_init`. Unported startup sizes are initialized on first use.
    type_size: usize,
    /// Intrusive `fix->list` head, linked through the first payload word.
    list: usize,
    list_size: usize,
    /// `u.cpool.min_list_size` or `u.nocpool.max_used`.
    list_watermark: usize,
    /// `u.cpool.shrink_list` or `u.nocpool.limit`.
    list_limit: usize,
    /// Blocks still backed by carrier storage, including cached blocks.
    pub(crate) allocated: usize,
    /// Blocks held by callers.
    pub(crate) used: usize,
}

/// Delayed frees handled per owner-work pass.
///
/// Port of `ERTS_ALCU_DD_OPS_LIM_HIGH` in erl_alloc_util.c, OTP-29.1.1.
const OWNER_WORK_DD_LIMIT: usize = 20;

/// Delayed frees handled by an allocation or free on the owner (`ERTS_ALCU_HANDLE_DD_IN_OP`).
///
/// Port of `ERTS_ALCU_DD_OPS_LIM_LOW` in erl_alloc_util.c, OTP-29.1.1.
const DD_OPS_LIM_LOW: usize = 2;

// Port of erl_alloc_util.h (DEALLOC_FLG_FIX_SHRINK and DEALLOC_FLG_REDIRECTED), OTP-29.1.1.
pub(crate) const FIX_SHRINK: u32 = 1 << 0;
/// A logical free already counted by the delayed-deallocation handler.
pub(crate) const DEALLOC_FLG_REDIRECTED: u32 = 1 << 1;

/// An allocation type without an `ERTS_ALC_FIX_TYPE_IX`.
pub(crate) const NOT_FIX: usize = usize::MAX;

/// The allocator state of one instance, reachable through a shared reference.
///
/// Port of the `thread_safe` split of `erts_alcu_alloc_thr_pref` and friends (erl_alloc_util.c,
/// OTP-29.1.1): erts creates scheduler instances with `thread_safe = 0`, so their owner touches
/// them without a lock, and creates instance 0 (and the dirty instances) with `thread_safe = 1`.
/// Access follows the same split:
///
/// * instance 0, the dirty instances and every instance of a non thread specific allocator: under
///   [`Slot::lock`];
/// * a scheduler instance: the owner writes without a lock. A size query can read it while
///   the owner is stopped by thread progress or when the number is unclaimed.
struct OwnerCell(UnsafeCell<Instance>);

// SAFETY: the cell is only dereferenced under one of the two exclusion rules documented on
// `OwnerCell`, so at most one thread has a reference to the `Instance` at any time, and
// `Instance` (an `AllocUtil`) is `Send`.
#[allow(unsafe_code)]
unsafe impl Sync for OwnerCell {}

/// An allocator instance with its owner lock.
#[repr(C, align(128))]
struct Slot {
    /// `ERTS_ALC_IS_CPOOL_ENABLED(allctr)`: immutable after instance creation.
    cpool_enabled: bool,
    allctr: usize,
    state: OwnerCell,
}

impl Slot {
    /// `allctr->thread_safe`: false for scheduler-owned instances (`1..=scheduler_instances`),
    /// true for instance 0, dirty instances, and non-thread-specific allocators.
    #[inline(always)]
    fn thread_safe(&self) -> bool {
        crate::raw::allctr_thread_safe(self.allctr)
    }

    /// `allctr->mutex`.
    #[inline(always)]
    fn lock(&self) -> &'static parking_lot::Mutex<()> {
        crate::raw::allctr_mutex(self.allctr)
    }
    #[inline(always)]
    fn dd_tail(&self) -> &'static DdTail {
        crate::raw::allctr_delayed(self.allctr).1
    }

    #[inline(always)]
    fn has_delayed(&self, state: &Instance) -> bool {
        self.dd_tail().pending(&state.ddq)
    }

    /// Takes this instance for the calling thread, locking iff `self.thread_safe`.
    ///
    /// Port of the `allctr->thread_safe` guard in `erl_alloc_util.c`, OTP-29.1.1.
    #[allow(unsafe_code)]
    #[inline(always)]
    fn lock_instance(&self) -> InstanceGuard<'_> {
        if !self.thread_safe() {
            // SAFETY: `thread_safe == false` only on scheduler-owned instances, and the caller
            // is the registered owner (verified below in debug builds).
            let state = unsafe { &mut *self.state.0.get() };
            debug_assert!(
                owns_instance(state.ix),
                "scheduler instance {} touched by a thread that does not own it",
                state.ix
            );
            InstanceGuard { state, _lock: None }
        } else {
            let lock = self.lock().lock();
            // SAFETY: the instance lock is held, and every other access to a locked instance
            // takes it first.
            let state = unsafe { &mut *self.state.0.get() };
            InstanceGuard {
                state,
                _lock: Some(lock),
            }
        }
    }

    /// Port of `ERTS_ALCU_HANDLE_DD_IN_OP` in erl_alloc_util.c:2318, OTP-29.1.1.
    #[inline(never)]
    fn drain_delayed(&self, state: &mut Instance) -> Result<(), AllocError> {
        handle_delayed_dealloc::<true>(state, self.dd_tail(), DD_OPS_LIM_LOW, None)?;
        Ok(())
    }

    /// Port of `erts_alcu_check_delayed_dealloc` in erl_alloc_util.c:2303, OTP-29.1.1.
    #[inline(never)]
    fn erts_alcu_check_delayed_dealloc(&self, status: &mut DdStatus) -> Result<(), AllocError> {
        let mut state = self.lock_instance();
        handle_delayed_dealloc::<true>(
            &mut state,
            self.dd_tail(),
            OWNER_WORK_DD_LIMIT,
            Some(status),
        )?;
        Ok(())
    }
}

/// Exclusive access to an instance.
struct InstanceGuard<'a> {
    state: &'a mut Instance,
    _lock: Option<parking_lot::MutexGuard<'a, ()>>,
}

impl std::ops::Deref for InstanceGuard<'_> {
    type Target = Instance;

    #[inline(always)]
    fn deref(&self) -> &Instance {
        self.state
    }
}

impl std::ops::DerefMut for InstanceGuard<'_> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Instance {
        self.state
    }
}

/// True when the calling thread registered as the owner of scheduler instance `instance`.
fn owns_instance(instance: usize) -> bool {
    CLAIM
        .try_with(|claim| {
            claim
                .borrow()
                .as_ref()
                .is_some_and(|claim| claim.0 == instance)
        })
        .unwrap_or(false)
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
/// A stable allocation handle that follows its block when a carrier migrates.
pub struct InstanceAllocation {
    instance: usize,
    allocation: Allocation,
}

impl InstanceAllocation {
    /// Original allocator instance assigned when the block was created.
    pub const fn instance(self) -> usize {
        self.instance
    }

    pub(crate) fn from_parts(instance: usize, id: u64, size: usize) -> Self {
        Self {
            instance,
            allocation: Allocation::from_parts(id, size),
        }
    }

    pub(crate) fn from_payload(instance: usize, payload: *mut u64, size: usize) -> Self {
        // Port of erts/emulator/beam/erl_alloc_util.h:432 (ABLK_TO_MBC), OTP-29.1.1.
        Self {
            instance,
            allocation: Allocation::from_payload(payload, size),
        }
    }

    pub(crate) fn allocation_id(self) -> u64 {
        self.allocation.id()
    }
}

/// Owns allocator instances and the carrier pool between them.
///
/// The owner of a block is read from the `allctr` word of its carrier header, as erts'
/// `get_used_allctr` (erl_alloc_util.c:1736) does: a carrier that changes hands rewrites that word,
/// so no table follows the blocks.
///
/// Port of scheduler-specific allocator, delayed-free, and carrier-pool behavior
/// in `erl_alloc_util.c:2260-2299,3968-4030,4180-4200`, OTP-29.1.1.
pub struct ThreadSpecificAllocators {
    // parking_lot: the uncontended lock is one CAS, on every alloc and free of instance 0.
    instances: Box<[Slot]>,
    /// Instances `1..=scheduler_instances` belong to scheduler threads and take no lock.
    scheduler_instances: usize,
    /// The carrier pool of the scheduler instances (`allctr->cpool.sentinel`).
    cpool: &'static CarrierPool,
    thread_specific: bool,
    /// `set_au_allocator`: temp_alloc uses the thread-specific free entry.
    thread_specific_free: bool,
}

impl ThreadSpecificAllocators {
    /// Creates `instance_count` scheduler-local instances.
    /// Call after emulator allocator startup.
    pub fn new(
        instance_count: usize,
        thread_specific: bool,
        strategy: Strategy,
        options: AllocUtilOptions,
    ) -> Self {
        Self::new_for_type(
            instance_count,
            thread_specific,
            strategy,
            options,
            "eheap_alloc",
        )
    }

    /// Creates instances tagged with the selected ERTS allocator name.
    /// Call after emulator allocator startup.
    pub fn new_for_type(
        instance_count: usize,
        thread_specific: bool,
        strategy: Strategy,
        options: AllocUtilOptions,
        allocation_type: &'static str,
    ) -> Self {
        Self::new_with_global(
            instance_count,
            thread_specific,
            strategy,
            strategy,
            options,
            allocation_type,
        )
    }

    /// Like [`ThreadSpecificAllocators::new_for_type`], with a separate strategy for instance 0.
    /// Thread-safe temporary allocators use goodfit when the configured strategy is afit.
    /// An allocator started after `erts_alloc_init` shares the test pool, as the allocators of
    /// `erts_alc_test` op `0xf03` (`START_ALC`) do.
    pub fn new_with_global(
        instance_count: usize,
        thread_specific: bool,
        strategy: Strategy,
        global_strategy: Strategy,
        options: AllocUtilOptions,
        allocation_type: &'static str,
    ) -> Self {
        Self::new_with_pool(
            instance_count,
            thread_specific,
            strategy,
            global_strategy,
            options,
            allocation_type,
            CarrierPool::of(crate::alloc_util::ERTS_ALC_TEST_CPOOL_IX),
        )
    }

    /// Like [`ThreadSpecificAllocators::new_with_global`], with the carrier pool `cpool`
    /// (`init->cp`: the pool sentinel the scheduler instances share with the other allocators
    /// started on it).
    // Port of erl_alloc.c (start_au_allocator) and erl_alloc_util.h (erts_alcu_start),
    // OTP-29.1.1.
    pub fn new_with_pool(
        instance_count: usize,
        thread_specific: bool,
        strategy: Strategy,
        global_strategy: Strategy,
        options: AllocUtilOptions,
        allocation_type: &'static str,
        cpool: &'static CarrierPool,
    ) -> Self {
        let count = instance_count.max(1);
        // Port of erl_alloc.c (set_default_temp_alloc_opts, set_au_allocator), OTP-29.1.1.
        // temp_alloc has positive thr_spec and does not migrate carriers.
        let thread_specific_free = allocation_type == "temp_alloc";
        let scheduler_instances = if thread_specific {
            crate::typed::configured()
                .expect("erts_alloc_init published scheduler counts")
                .0
                .min(count - 1)
        } else {
            0
        };
        let allocators: Vec<AllocUtil> = (0..count)
            .map(|instance| {
                // Port of erts_alcu_start / erts_alloc_init, erl_alloc.c and erl_alloc_util.c,
                // OTP-29.1.1: only the scheduler instances are created with `ts = 0`, which the
                // carrier pool needs; instance 0 and the dirty instances are thread safe.
                let pooled = (1..=scheduler_instances).contains(&instance);
                // Port of erl_alloc.c (start_au_allocator): the shared positive-thr_spec
                // instances cannot use afit, whose free list is scheduler-local.
                let instance_strategy =
                    if thread_specific_free && !pooled && strategy == Strategy::Afit {
                        Strategy::GoodFit
                    } else if thread_specific && instance == 0 {
                        global_strategy
                    } else {
                        strategy
                    };
                let mut allocator = AllocUtil::new_for_instance(
                    instance_strategy,
                    options,
                    allocation_type,
                    instance,
                    !pooled,
                    (pooled && !thread_specific_free).then_some(cpool),
                );
                allocator.set_mseg_scheduler_specific(thread_specific);
                // Port of the `ix != 0 || init->mmbc0` condition in `erts_alcu_start`,
                // erl_alloc_util.c:6927-6944, OTP-29.1.1. `mmbc0` defaults on in
                // `ERTS_AU_INIT__`; `set_default_ets_alloc_opts` alone clears it (erl_alloc.c:402-412).
                if instance != 0 || allocation_type != "ets_alloc" {
                    allocator
                        .initialize_main_carrier()
                        .expect("failed to create allocator main carrier");
                }
                allocator
            })
            .collect();
        Self {
            scheduler_instances,
            instances: allocators
                .into_iter()
                .enumerate()
                .map(|(instance, allocator)| {
                    let allctr = allocator.owner_address();
                    let cpool_enabled = allocator.cpool_enabled();
                    let ddq = DdHead::new(allocator.dd_tail());
                    Slot {
                        cpool_enabled,
                        allctr,
                        state: OwnerCell(UnsafeCell::new(Instance {
                            ix: instance,
                            fix_shrink_scheduled: false,
                            allocator,
                            fix: fix_lists(allocation_type),
                            ddq,
                        })),
                    }
                })
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            cpool,
            thread_specific,
            thread_specific_free,
        }
    }

    /// Instances `1..=n` owned by scheduler threads.
    pub fn scheduler_instance_count(&self) -> usize {
        self.scheduler_instances
    }

    /// Number of instances, including the shared global instance at index zero.
    pub fn instance_count(&self) -> usize {
        self.instances.len()
    }

    /// `tspec->allctr[ix]`: the `Allctr_t` address of instance `ix`, which carrier owner words
    /// (`Carrier_t.allctr`) name.
    // Port of erts/emulator/beam/erl_alloc.h:162-169 (ErtsAllocatorThrSpec_t.allctr),
    // OTP-29.1.1.
    pub fn allctr(&self, ix: usize) -> usize {
        self.instances[ix].allctr
    }

    /// `allctr->cpool.sentinel`: the carrier pool the scheduler instances abandon carriers to
    /// and fetch them from, shared with every allocator started on it.
    // Port of erts/emulator/beam/erl_alloc_util.h (Allctr_t.cpool.sentinel), OTP-29.1.1.
    pub fn cpool(&self) -> &'static CarrierPool {
        self.cpool
    }

    /// `allctr->thread_safe` of instance `ix`: false for a scheduler instance, which its owner
    /// uses without taking `allctr->mutex`.
    // Port of erts/emulator/beam/erl_alloc_util.h (Allctr_t.thread_safe), OTP-29.1.1.
    pub fn thread_safe(&self, ix: usize) -> bool {
        self.instances[ix].thread_safe()
    }

    /// `allctr->mutex` of instance `ix`, taken by every user of a thread-safe instance.
    // Port of erts/emulator/beam/erl_alloc_util.h (Allctr_t.mutex), OTP-29.1.1.
    pub fn mutex(&self, ix: usize) -> &parking_lot::Mutex<()> {
        self.instances[ix].lock()
    }

    /// Whether this allocator owns scheduler-local instances (`ai->thr_spec`).
    #[inline(always)]
    pub(crate) fn is_thread_specific(&self) -> bool {
        self.thread_specific
    }

    /// Initialize a yielding blockscan cursor for `instance` without acquiring `instance`'s lock
    /// (immutable `allctr` owner address and `cpool_enabled` flag, matching `blockscan_dispatch`).
    // Port of erts/emulator/beam/erl_alloc_util.c:7453-7465 (`blockscan_dispatch`), OTP-29.1.1.
    pub(crate) fn init_blockscan(&self, instance: usize) -> Option<BlockscanCursor> {
        let slot = self.instances.get(instance)?;
        Some(BlockscanCursor::new(slot.allctr, slot.cpool_enabled))
    }

    /// Execute one yielding blockscan sweep tick on `instance`, locking iff `slot.thread_safe`
    /// (`blockscan_lock_helper` / `blockscan_unlock_helper`).
    // Port of erts/emulator/beam/erl_alloc_util.c:7298-7378
    // (`blockscan_lock_helper`, `blockscan_sweep_{cpool,mbcs,sbcs}`), OTP-29.1.1.
    pub(crate) fn blockscan_step_sweep(
        &self,
        instance: usize,
        f: impl FnOnce(&mut AllocUtil, bool) -> bool,
    ) -> bool {
        let slot = &self.instances[instance];
        let mut guard = slot.lock_instance();
        f(&mut guard.allocator, slot.thread_safe())
    }

    /// Whether this allocator uses delayed deallocations (`tspec->enabled && tspec->dd` in
    /// erl_alloc.c:916,1936,1966, OTP-29.1.1): thread-preferred allocators do; `temp_alloc`
    /// (`thr_spec > 0`) and non-thread-specific allocators (`thr_spec == 0`) do not.
    #[inline(always)]
    pub(crate) fn has_delayed_dealloc(&self) -> bool {
        self.thread_specific && !self.thread_specific_free
    }

    #[inline(always)]
    fn slot(&self, instance: usize) -> Option<&Slot> {
        self.instances.get(instance)
    }

    /// Allocates on the instance assigned to the current thread.
    pub fn alloc(&self, size: usize) -> Result<InstanceAllocation, AllocError> {
        self.alloc_with_ptr(size).map(|(handle, _)| handle)
    }

    /// Allocates and returns the stable payload pointer.
    #[inline]
    pub fn alloc_with_ptr(
        &self,
        size: usize,
    ) -> Result<(InstanceAllocation, *mut u64), AllocError> {
        self.alloc_with_ptr_at(thread_alloc_ix(), size)
    }

    /// [`ThreadSpecificAllocators::alloc_with_ptr`] for a caller that already knows its thread's
    /// allocator index (see [`thread_alloc_ix`]), so no thread-local read is needed.
    ///
    /// `ix` must be the index of the calling thread; any other value allocates on an instance the
    /// caller does not own, which a debug build rejects.
    #[inline(always)]
    pub fn alloc_with_ptr_at(
        &self,
        ix: usize,
        size: usize,
    ) -> Result<(InstanceAllocation, *mut u64), AllocError> {
        self.alloc_with_ptr_at_for(ErtsAlcType::UNDEF, ix, size)
    }

    #[inline(always)]
    pub(crate) fn alloc_with_ptr_at_for(
        &self,
        allocation_type: ErtsAlcType,
        ix: usize,
        size: usize,
    ) -> Result<(InstanceAllocation, *mut u64), AllocError> {
        let ptr = self.alloc_thr_spec_for(allocation_type, NOT_FIX, ix, size)?;
        let handle = InstanceAllocation::from_payload(self.instance_for(ix), ptr, size);
        Ok((handle, ptr))
    }

    /// Allocates `size` bytes on the instance of the calling thread, whose allocator index is
    /// `ix`, and returns the payload pointer, one word like the `void *` of erts.
    ///
    /// Port of `erts_alcu_alloc_thr_spec` / `erts_alcu_alloc_thr_pref` and
    /// `do_erts_alcu_alloc` (erl_alloc_util.c), OTP-29.1.1: an instance with fix lists serves the
    /// request from the list of the type, whose index among the fixed-size types
    /// (`ERTS_ALC_FIX_TYPE_IX`) is `fix_ix`; any other instance ignores it. `ix` must be the
    /// index of the calling thread; a debug build rejects others.
    #[inline]
    pub fn alloc_thr_spec(
        &self,
        fix_ix: usize,
        ix: usize,
        size: usize,
    ) -> Result<*mut u64, AllocError> {
        self.alloc_thr_spec_for(ErtsAlcType::UNDEF, fix_ix, ix, size)
    }

    #[inline]
    pub(crate) fn alloc_thr_spec_for(
        &self,
        allocation_type: ErtsAlcType,
        fix_ix: usize,
        ix: usize,
        size: usize,
    ) -> Result<*mut u64, AllocError> {
        let instance = self.instance_for(ix);
        debug_assert_eq!(instance, self.current_instance());
        let slot = &self.instances[instance];
        let mut state = slot.lock_instance();
        if self.has_delayed_dealloc() && slot.has_delayed(&state) {
            slot.drain_delayed(&mut state)?;
        }
        let Instance { allocator, fix, .. } = &mut *state;
        let ptr = if !fix.is_empty() {
            let fix = fix.get_mut(fix_ix).ok_or(AllocError::InvalidAllocation)?;
            if fix.type_size == 0 {
                fix.type_size = size;
            }
            if fix.type_size != size {
                return Err(AllocError::InvalidAllocation);
            }
            allocator.state_mut().inc_alloc_calls();
            if allocator.cpool_enabled() {
                fix_cpool_alloc(allocator, fix_ix, fix, size)?
            } else {
                fix_nocpool_alloc(allocator, fix, size)?
            }
        } else {
            let blk = allocator.alloc_blk(size)?;
            (blk + BLOCK_HEADER) as *mut u64
        };
        let atags = allocator.atags();
        if atags != 0 {
            set_alloc_tag(atags, ptr, allocation_type);
        }
        Ok(ptr)
    }

    /// Resizes an allocation on its current carrier-owning instance.
    pub fn realloc(
        &self,
        handle: InstanceAllocation,
        size: usize,
    ) -> Result<InstanceAllocation, AllocError> {
        self.realloc_with_ptr(handle, size)
            .map(|(handle, _)| handle)
    }

    /// Resizes an allocation and returns the handle and payload address it now has.
    ///
    /// Port of `erts_alcu_realloc_thr_pref` (erl_alloc_util.c), OTP-29.1.1: a block owned by the
    /// calling thread's instance is resized in place; a block owned by another instance is
    /// allocated afresh on the calling thread's instance, copied, and the old block is queued
    /// on its owner without taking the owner's lock.
    pub fn realloc_with_ptr(
        &self,
        handle: InstanceAllocation,
        size: usize,
    ) -> Result<(InstanceAllocation, *mut u64), AllocError> {
        self.realloc_with_ptr_for(ErtsAlcType::UNDEF, handle, size)
    }

    pub(crate) fn realloc_with_ptr_for(
        &self,
        allocation_type: ErtsAlcType,
        handle: InstanceAllocation,
        size: usize,
    ) -> Result<(InstanceAllocation, *mut u64), AllocError> {
        self.realloc_allocation(allocation_type, handle.allocation, size)
    }

    /// `erts_realloc(type, ptr, size)`: resizes the block at `payload`, whose owning instance
    /// comes from its carrier, so the caller keeps no handle. `old_size` is the size it was
    /// asked for. The block moves when `size` does not fit in place, so the new address is
    /// returned.
    pub(crate) fn realloc_payload(
        &self,
        allocation_type: ErtsAlcType,
        payload: *mut u64,
        old_size: usize,
        size: usize,
    ) -> Result<*mut u64, AllocError> {
        let allocation = Allocation::from_payload(payload, old_size);
        self.realloc_allocation(allocation_type, allocation, size)
            .map(|(_, ptr)| ptr)
    }

    fn realloc_allocation(
        &self,
        allocation_type: ErtsAlcType,
        allocation: Allocation,
        size: usize,
    ) -> Result<(InstanceAllocation, *mut u64), AllocError> {
        let (current, pref) = self.get_pref_allctr(thread_alloc_ix());
        let mut state = pref.lock_instance();
        if self.has_delayed_dealloc() && pref.has_delayed(&state) {
            pref.drain_delayed(&mut state)?;
        }
        // erl_alloc_util.c (realloc_thr_pref): delayed frees can abandon the carrier.
        // Read its owner and claim BUSY only after processing those frees.
        let mut busy = None;
        let used = get_used_allctr_cpool(pref.allctr, allocation.payload_address(), &mut busy);
        let resized = if used == pref.allctr {
            let result = state.allocator.realloc_busy(allocation, size, &mut busy);
            state.allocator.clear_busy_pool_carrier(busy);
            let resized = result?;
            let atags = state.allocator.atags();
            if atags != 0 {
                set_alloc_tag(
                    atags,
                    resized.payload_address() as *mut u64,
                    allocation_type,
                );
            }
            resized
        } else {
            let resized = state.allocator.alloc(size)?;
            let atags = state.allocator.atags();
            if atags != 0 {
                set_alloc_tag(
                    atags,
                    resized.payload_address() as *mut u64,
                    allocation_type,
                );
            }
            drop(state);
            let copy = size.min(allocation.size());
            let source = WordView::new(allocation.payload_address() as *mut u64, copy.div_ceil(8));
            let mut target = WordView::new(resized.payload_address() as *mut u64, copy.div_ceil(8));
            target.bytes_mut()[..copy].copy_from_slice(&source.bytes()[..copy]);
            Self::enqueue_dealloc(used, current, allocation_type, 0, allocation);
            resized
        };
        let ptr = resized.payload_address() as *mut u64;
        Ok((
            InstanceAllocation {
                instance: current,
                allocation: resized,
            },
            ptr,
        ))
    }

    /// Frees a block. Temporary allocations must be freed on their allocating instance.
    /// A thread-preferred allocator queues a foreign block for its owner.
    #[inline]
    pub fn free(&self, handle: InstanceAllocation) -> Result<(), AllocError> {
        self.free_at(thread_alloc_ix(), handle)
    }

    /// `erts_free(type, ptr)`: frees the block at `payload`, so the caller keeps no handle.
    /// Temporary allocations must be freed by the allocating thread.
    ///
    /// The block must be a live allocation of this allocator that the caller owns.
    // Port of erts/emulator/beam/erl_alloc.c (set_au_allocator), OTP-29.1.1.
    #[inline(never)]
    pub(crate) fn free_payload(
        &self,
        allocation_type: ErtsAlcType,
        payload: *mut u64,
    ) -> Result<(), AllocError> {
        let allocation = Allocation::from_payload(payload, 0);
        let ix = thread_alloc_ix();
        if self.thread_specific_free {
            self.free_thr_spec(self.instance_for(ix), allocation)
        } else {
            self.free_thr_pref(ix, allocation_type, allocation)
        }
    }

    /// [`ThreadSpecificAllocators::free`] for a caller that already knows its thread's allocator
    /// index (see [`thread_alloc_ix`]).
    ///
    /// `ix` must be the index of the calling thread; a debug build rejects any other value.
    #[inline]
    pub fn free_at(&self, ix: usize, handle: InstanceAllocation) -> Result<(), AllocError> {
        self.free_at_for(ix, ErtsAlcType::UNDEF, handle)
    }

    #[inline]
    pub(crate) fn free_at_for(
        &self,
        ix: usize,
        allocation_type: ErtsAlcType,
        handle: InstanceAllocation,
    ) -> Result<(), AllocError> {
        if self.thread_specific_free {
            let instance = self.instance_for(ix);
            assert_eq!(instance, handle.instance, "temporary allocation owner");
            self.free_thr_spec(instance, handle.allocation)
        } else {
            self.free_thr_pref(ix, allocation_type, handle.allocation)
        }
    }

    // Port of erts/emulator/beam/erl_alloc_util.c:6194 (erts_alcu_free_thr_spec), OTP-29.1.1.
    #[inline]
    fn free_thr_spec(&self, instance: usize, allocation: Allocation) -> Result<(), AllocError> {
        self.lock_instance(instance).allocator.free(allocation)
    }

    /// Frees `allocation` from the thread with allocator index `ix`: the owner frees it at once
    /// (fixed-size blocks go through their type's free list), any other thread queues it
    /// for the owner without taking the owner's lock.
    ///
    /// Port of erl_alloc_util.c:6216 (erts_alcu_free_thr_pref) with `get_used_allctr` and, for
    /// a fixed-size type, `fix_cpool_free`, OTP-29.1.1.
    #[inline(always)]
    fn free_thr_pref(
        &self,
        ix: usize,
        allocation_type: ErtsAlcType,
        allocation: Allocation,
    ) -> Result<(), AllocError> {
        let (current, pref) = self.get_pref_allctr(ix);
        debug_assert_eq!(current, self.current_instance());
        let mut busy = None;
        let used = get_used_allctr_cpool(pref.allctr, allocation.payload_address(), &mut busy);
        if used != pref.allctr {
            Self::enqueue_dealloc(used, current, allocation_type, 0, allocation);
            return Ok(());
        }
        // ERTS_ALC_TS_PREF_LOCK_IF_USED: only the preferred allocator can need a mutex.
        // Carrier pooling is enabled only on the scheduler-owned, unlocked instances.
        let mut state = self.lock_instance(current);
        do_erts_alcu_free(&mut state, allocation_type, allocation, &mut busy)?;
        state.allocator.clear_busy_pool_carrier(busy);
        Ok(())
    }

    /// Writes bytes into the payload of a live block.
    ///
    /// Handles are block addresses, so no instance is consulted and no lock is taken; the
    /// caller owns the live block, as with a pointer into an erts block.
    pub fn write(
        &self,
        handle: InstanceAllocation,
        offset: usize,
        bytes: &[u8],
    ) -> Result<(), AllocError> {
        let end = payload_range(handle, offset, bytes.len())?;
        let mut view = payload_view(handle);
        view.bytes_mut()[offset..end].copy_from_slice(bytes);
        Ok(())
    }

    /// Reads bytes from the payload of a live block, without consulting any instance.
    pub fn read(
        &self,
        handle: InstanceAllocation,
        offset: usize,
        out: &mut [u8],
    ) -> Result<(), AllocError> {
        let end = payload_range(handle, offset, out.len())?;
        out.copy_from_slice(&payload_view(handle).bytes()[offset..end]);
        Ok(())
    }

    /// Returns the payload address of a live block, without consulting any instance.
    pub fn allocation_ptr(&self, handle: InstanceAllocation) -> Result<*mut u64, AllocError> {
        Ok(handle.allocation.payload_address() as *mut u64)
    }

    /// Applies a dynamic `sbct` to every instance; true if any instance accepted it.
    ///
    /// Port of `erts_alloc_set_dyn_param` in erl_alloc.c and `erts_alcu_try_set_dyn_param` in
    /// erl_alloc_util.c, OTP-29.1.1: update each instance's threshold directly.
    pub fn try_set_dyn_sbct(&self, value: usize) -> bool {
        let mut ok = false;
        for instance in &self.instances {
            ok |= crate::raw::allctr_try_set_dyn_sbct(instance.allctr, value);
        }
        ok
    }

    /// Processes the delayed-free queue for one instance, on its owner.
    ///
    /// Port of `erts_alcu_check_delayed_dealloc` run by the owning scheduler, OTP-29.1.1.
    pub fn drain_deallocations(&self, instance: usize) -> Result<usize, AllocError> {
        assert!(!self.lock_free(instance) || owns_instance(instance));
        let slot = &self.instances[instance];
        let mut state = slot.lock_instance();
        let mut count = 0;
        let tail = slot.dd_tail();
        loop {
            let mut status = DdStatus::default();
            count += handle_delayed_dealloc::<false>(&mut state, tail, 0, Some(&mut status))?;
            if !tail.pending(&state.ddq) || !state.ddq.can_advance(tail) {
                break;
            }
        }
        Ok(count)
    }

    /// Runs one unbounded delayed-deallocation pass and reports the follow-up work it needs.
    ///
    /// Port of `erts_alcu_check_delayed_dealloc` and `handle_delayed_dealloc` in
    /// erl_alloc_util.c, OTP-29.1.1. The caller must re-arm owner work after thread progress when
    /// `need_thr_progress` is set, using the reported pending epoch when available.
    pub fn flush_deallocations(&self, instance: usize) -> Result<DdStatus, AllocError> {
        assert!(!self.lock_free(instance) || owns_instance(instance));
        let slot = &self.instances[instance];
        let mut state = slot.lock_instance();
        let mut status = DdStatus::default();
        handle_delayed_dealloc::<false>(&mut state, slot.dd_tail(), 0, Some(&mut status))?;
        Ok(status)
    }

    /// Runs up to [`OWNER_WORK_DD_LIMIT`] delayed frees for `instance`. The result tells whether frees remain behind the
    /// limit and whether queued blocks wait for thread progress.
    ///
    /// Port of `erts_alcu_check_delayed_dealloc` (erl_alloc_util.c:2303), OTP-29.1.1: the owner
    /// calls this from its aux work and keeps the flag set while queued frees remain. A thread
    /// that does not own a scheduler instance does nothing.
    pub fn handle_owner_work(
        &self,
        instance: usize,
        status: &mut DdStatus,
    ) -> Result<(), AllocError> {
        if self.lock_free(instance) && thread_alloc_ix() != instance {
            return Ok(());
        }
        self.instances[instance].erts_alcu_check_delayed_dealloc(status)
    }

    /// Stops a standalone instance after the owner has drained delayed deallocations.
    // Port of erl_alloc.c (erts_alc_test, 0xf04), OTP-29.1.1.
    pub fn stop(&self, instance: usize) {
        assert!(!self.lock_free(instance) || owns_instance(instance));
        let mut state = self.lock_instance(instance);
        assert!(!self.has_delayed(instance, &state));
        if state.fix_shrink_scheduled {
            sched_fix_shrink(&mut state, false);
        }
        state.allocator.stop();
    }

    /// [`ThreadSpecificAllocators::alloc_thr_spec`] of the fixed-size type `fix_ix`, returning
    /// the block handle that frees it along with the payload address.
    pub fn fix_alloc_with_ptr_at(
        &self,
        ix: usize,
        fix_ix: usize,
        size: usize,
    ) -> Result<(InstanceAllocation, *mut u64), AllocError> {
        self.fix_alloc_with_ptr_at_for(ErtsAlcType::from_fix_type_ix(fix_ix), ix, fix_ix, size)
    }

    pub(crate) fn fix_alloc_with_ptr_at_for(
        &self,
        allocation_type: ErtsAlcType,
        ix: usize,
        fix_ix: usize,
        size: usize,
    ) -> Result<(InstanceAllocation, *mut u64), AllocError> {
        let ptr = self.alloc_thr_spec_for(allocation_type, fix_ix, ix, size)?;
        let handle = InstanceAllocation::from_payload(self.instance_for(ix), ptr, size);
        Ok((handle, ptr))
    }

    /// Frees a block of fixed-size type `fix_ix` from the thread with allocator index `ix`: the
    /// owning instance puts it on its free list, another thread queues it for the owner.
    ///
    /// Port of erts/emulator/beam/erl_alloc_util.c (fix_cpool_free through
    /// erts_alcu_free_thr_pref and handle_delayed_dealloc), OTP-29.1.1.
    pub fn fix_free_at(
        &self,
        ix: usize,
        fix_ix: usize,
        handle: InstanceAllocation,
    ) -> Result<(), AllocError> {
        self.free_thr_pref(ix, ErtsAlcType::from_fix_type_ix(fix_ix), handle.allocation)
    }

    /// One shrink pass over the free lists of the calling thread's instance (allocator index
    /// `ix`), run from the owner's aux work with its fix alloc aux work flags `flgs` (0 flushes
    /// the lists); returns the aux work flags that can continue at once.
    // Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_fix_alloc_shrink), OTP-29.1.1.
    pub fn fix_shrink_at(&self, ix: usize, flgs: u32) -> Result<u32, AllocError> {
        let instance = self.instance_for(ix);
        let mut state = self.lock_instance(instance);
        erts_alcu_fix_alloc_shrink(&mut state, flgs)
    }

    /// Blocks of fixed-size type `fix_ix` in use and allocated (in use or on the free list) on
    /// `instance` (`erts_alloc_fix_info` `used` and `allocated`).
    pub fn fix_info(&self, instance: usize, fix_ix: usize) -> (usize, usize) {
        self.read_instance(instance, |state| {
            state
                .fix
                .get(fix_ix)
                .map_or((0, 0), |fix| (fix.used, fix.allocated))
        })
    }

    /// Bytes of fixed-size type `fix_ix` allocated and in use on `instance`: the block counts of
    /// [`ThreadSpecificAllocators::fix_info`] times the type size, as `sz_info_fix` reports them.
    // Port of erts/emulator/beam/erl_alloc_util.c:4897 (sz_info_fix), OTP-29.1.1.
    pub fn fix_bytes(&self, instance: usize, fix_ix: usize) -> (usize, usize) {
        self.read_instance(instance, |state| {
            state.fix.get(fix_ix).map_or((0, 0), |fix| {
                (
                    fix.type_size.wrapping_mul(fix.allocated),
                    fix.type_size.wrapping_mul(fix.used),
                )
            })
        })
    }

    /// Returns the allocator instance of the calling thread: the one it registered, else 0.
    ///
    /// Port of `erts_get_thr_alloc_ix` in erl_alloc.h, OTP-29.1.1. A registered number beyond this
    /// allocator's instance count also maps to 0.
    #[inline]
    pub fn current_instance(&self) -> usize {
        if !self.thread_specific {
            return 0;
        }
        self.instance_for(thread_alloc_ix())
    }

    /// The instance a thread with allocator index `ix` allocates on.
    #[inline(always)]
    fn instance_for(&self, ix: usize) -> usize {
        if self.thread_specific && ix < self.instances.len() {
            ix
        } else {
            0
        }
    }

    /// Port of erl_alloc_util.c (get_pref_allctr), OTP-29.1.1.
    #[inline(always)]
    fn get_pref_allctr(&self, ix: usize) -> (usize, &Slot) {
        let instance = self.instance_for(ix);
        (instance, &self.instances[instance])
    }

    /// Current size of allocated blocks across this allocator's instances.
    ///
    /// Port of `erts_alcu_foreign_size` (erl_alloc_util.c, OTP-29.1.1): shared instances are
    /// locked, and scheduler-local counters are read when exclusive scheduler access is ensured.
    // Port of erts/emulator/beam/erl_alloc_util.c:5952 (erts_alcu_current_size), OTP-29.1.1.
    pub(crate) fn current_blocks_size(&self) -> usize {
        self.instances
            .iter()
            .enumerate()
            .map(|(instance, _)| {
                self.read_instance(instance, |state| state.allocator.blocks_size())
            })
            .sum()
    }

    /// Returns allocator information with the shared `{mbcs_pool, ...}` section.
    ///
    /// Gathered on the owner of `instance`; see [`ThreadSpecificAllocators::drain_deallocations`].
    pub fn info(&self, instance: usize) -> AllocatorInfo {
        assert!(!self.lock_free(instance) || owns_instance(instance));
        self.lock_instance(instance).allocator.info()
    }

    // Port of erl_alloc_util.c (erts_alcu_current_size), OTP-29.1.1.
    fn read_instance<R>(&self, instance: usize, read: impl FnOnce(&Instance) -> R) -> R {
        if !self.lock_free(instance) || owns_instance(instance) {
            return read(&self.lock_instance(instance));
        }
        let claims = CLAIMED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        raw::read_stopped_instance(&self.instances[instance], instance, &claims, read)
    }

    /// Whether `instance` has queued frees to look at: blocks of the plain queue, or the
    /// delayed-dealloc queue of fixed-size blocks is not idle (`ddq_check_incoming` has a use).
    #[inline(always)]
    fn has_delayed(&self, instance: usize, state: &Instance) -> bool {
        self.instances[instance].has_delayed(state)
    }

    /// Queues a freed block on the instance that owns it, using the block as the queue node, and
    /// wakes the owner when the block went to the end of the queue.
    ///
    /// Port of `enqueue_dealloc_other_instance` and `erts_alcu_free_thr_pref`
    /// (erl_alloc_util.c, OTP-29.1.1): `cinit` is the difference of the two instance numbers
    /// (`used_allctr->dd.ix - pref_allctr->dd.ix`) that spreads racing enqueuers.
    #[inline(always)]
    fn enqueue_dealloc(
        owner: usize,
        current: usize,
        allocation_type: ErtsAlcType,
        flags: u32,
        allocation: Allocation,
    ) {
        // The payload holds the link, type and flags. Even the smallest block fits a
        // free-tree node.
        let payload = allocation.payload_address();
        set_node_info(payload, allocation_type, flags);
        let (instance, tail) = crate::raw::allctr_delayed(owner);
        if tail.enqueue(payload, instance.wrapping_sub(current)) {
            erts_alloc_notify_delayed_dealloc(instance);
        }
    }
}

/// Handles up to `ops_limit` queue entries (when `USE_LIMIT`) of `state`; returns the number of
/// blocks freed and updates `status` with follow-up aux work.
///
/// Port of `handle_delayed_dealloc` (erl_alloc_util.c:2074, OTP-29.1.1): a block is freed here, or
/// redirected to the instance that owns its carrier now; a homecoming marker takes the carrier
/// back. Fixed-size frees, ordinary frees and homecoming markers are taken from the same queue.
#[inline(always)]
fn handle_delayed_dealloc<const USE_LIMIT: bool>(
    state: &mut Instance,
    tail: &DdTail,
    ops_limit: usize,
    mut status: Option<&mut DdStatus>,
) -> Result<usize, AllocError> {
    let mut freed = 0;
    let mut need_thr_prgr = false;
    let mut need_mr_wrk = false;
    let mut have_checked_incoming = false;
    let mut ops = 0usize;
    'outer: loop {
        if USE_LIMIT {
            ops += 1;
            if ops > ops_limit {
                if state.ddq.has_dequeueable() {
                    need_mr_wrk = true;
                    if let Some(status) = status.as_deref_mut() {
                        status.more_work = true;
                    }
                }
                break;
            }
        }
        // `dequeue:` label in erl_alloc_util.c:2111.
        let node = loop {
            if let Some(node) = state.ddq.dequeue(tail) {
                break node;
            }
            if have_checked_incoming {
                break 'outer;
            }
            need_thr_prgr = state.ddq.check_incoming(tail);
            if need_thr_prgr && let Some(status) = status.as_deref_mut() {
                state.ddq.store_earliest_thr_prgr(status);
            }
            have_checked_incoming = true;
        };
        if let Some(carrier) = homecoming_carrier(node) {
            // A multiblock carrier that previously has been migrated away from us, sent
            // back because it became empty or was inserted into the pool.
            state.allocator.handle_homecoming(carrier);
            continue;
        }
        let (allocation_type, flags) = node_info(node);
        let flags = flags | DEALLOC_FLG_REDIRECTED;
        let allocation = Allocation::from_payload(node as *mut u64, 0);
        state.allocator.inc_free_calls();
        let released = if allocation_type.fix_type_ix() == NOT_FIX {
            state
                .allocator
                .dealloc_block(allocation, allocation_type, flags, None)?
        } else {
            handle_delayed_fix_dealloc(state, allocation_type, flags, allocation)?
        };
        freed += usize::from(released);
    }
    if let Some(status) = status.as_deref_mut()
        && !(need_thr_prgr || need_mr_wrk)
    {
        need_thr_prgr = state.ddq.check_incoming(tail);
        if need_thr_prgr {
            state.ddq.store_earliest_thr_prgr(status);
        }
    }
    if state.allocator.cpool_enabled() {
        state.allocator.check_pending_dealloc_carrier(status);
    }
    Ok(freed)
}

// Port of erl_alloc_util.c (handle_delayed_fix_dealloc), OTP-29.1.1.
fn handle_delayed_fix_dealloc(
    state: &mut Instance,
    allocation_type: ErtsAlcType,
    flags: u32,
    allocation: Allocation,
) -> Result<bool, AllocError> {
    let fix_ix = allocation_type.fix_type_ix();
    if !state.allocator.cpool_enabled() {
        fix_nocpool_free(state, fix_ix, allocation)?;
        return Ok(true);
    }
    let mut busy = None;
    let header = WordView::new(allocation.id() as *mut u64, 1)
        .atomic_load(0, std::sync::atomic::Ordering::Relaxed)
        .expect("live block header") as usize;
    if !is_sbc_blk_hdr(header) {
        let pref = state.allocator.owner_address();
        let used = get_used_allctr_cpool(pref, allocation.payload_address(), &mut busy);
        if used != pref {
            debug_assert!(busy.is_none());
            state.allocator.dec_free_calls();
            ThreadSpecificAllocators::enqueue_dealloc(
                used,
                state.ix,
                allocation_type,
                flags,
                allocation,
            );
            return Ok(false);
        }
    }
    let result = fix_cpool_free(state, fix_ix, flags, allocation, &mut busy);
    state.allocator.clear_busy_pool_carrier(busy);
    result.map(|()| true)
}

// Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_start) and erl_alloc.c
// (set_default_fix_alloc_opts, erts_alloc_init), OTP-29.1.1.
fn fix_lists(allocator: &str) -> Vec<FixList> {
    if allocator != "fix_alloc" {
        return Vec::new();
    }
    let mut fix: Vec<_> = (0..FIX_TYPES).map(|_| FixList::default()).collect();
    fix[crate::typed::ErtsAlcType::MONITOR.fix_type_ix()].type_size = crate::typed::MONITOR_SIZE;
    fix[crate::typed::ErtsAlcType::MINDIRECTION.fix_type_ix()].type_size =
        crate::typed::MAGIC_INDIRECTION_SIZE;
    fix
}

// Port of erts/emulator/beam/erl_alloc_util.c (do_erts_alcu_free), OTP-29.1.1.
#[inline(always)]
fn do_erts_alcu_free(
    state: &mut Instance,
    allocation_type: ErtsAlcType,
    allocation: Allocation,
    busy: &mut Option<crate::raw::CarrierRef>,
) -> Result<(), AllocError> {
    let fix_ix = allocation_type.fix_type_ix();
    state.allocator.inc_free_calls();
    if fix_ix == NOT_FIX {
        state
            .allocator
            .free_block_for_type(allocation, allocation_type, busy)
    } else if state.allocator.cpool_enabled() {
        fix_cpool_free(state, fix_ix, 0, allocation, busy)
    } else {
        fix_nocpool_free(state, fix_ix, allocation)
    }
}

// Port of erts/emulator/beam/erl_alloc_util.c (fix_cpool_alloc), OTP-29.1.1.
#[inline(always)]
fn fix_cpool_alloc(
    allocator: &mut AllocUtil,
    fix_ix: usize,
    fix: &mut FixList,
    size: usize,
) -> Result<*mut u64, AllocError> {
    if let Some(payload) = fix_list_pop_payload(fix) {
        fix.list_watermark = fix.list_watermark.min(fix.list_size);
        fix.used = fix.used.wrapping_add(1);
        fix_cpool_check_shrink(allocator, fix_ix, fix, None)?;
        return Ok(payload as *mut u64);
    }
    let blk = allocator.state_mut().alloc_block(size)?;
    fix.used = fix.used.wrapping_add(1);
    fix.allocated = fix.allocated.wrapping_add(1);
    Ok((blk + BLOCK_HEADER) as *mut u64)
}

// Port of erts/emulator/beam/erl_alloc_util.c (fix_nocpool_alloc), OTP-29.1.1.
#[inline]
fn fix_nocpool_alloc(
    allocator: &mut AllocUtil,
    fix: &mut FixList,
    size: usize,
) -> Result<*mut u64, AllocError> {
    fix.used += 1;
    if let Some(payload) = fix_list_pop_payload(fix) {
        if fix.allocated > fix.list_limit
            && let Some(block) = fix_list_pop(fix)
        {
            allocator.free_block(block, &mut None)?;
            fix.allocated -= 1;
        }
        return Ok(payload as *mut u64);
    }
    fix.list_limit = fix.list_limit.max(fix.used);
    fix.list_watermark = fix.list_watermark.max(fix.used);
    fix.allocated += 1;
    match allocator.state_mut().alloc_block(size) {
        Ok(blk) => Ok((blk + BLOCK_HEADER) as *mut u64),
        Err(error) => {
            fix.allocated -= 1;
            fix.used -= 1;
            Err(error)
        }
    }
}

// Port of erts/emulator/beam/erl_alloc_util.c (fix_cpool_free), OTP-29.1.1.
#[inline]
fn fix_cpool_free(
    state: &mut Instance,
    fix_ix: usize,
    flags: u32,
    allocation: Allocation,
    busy: &mut Option<crate::raw::CarrierRef>,
) -> Result<(), AllocError> {
    // A carrier can migrate to another allocator family in the same pool. The neighboring
    // scheduler-owned fix allocator still owns the fixed-size statistics.
    let mut neighbor = if state.fix.is_empty() {
        let allctrs = crate::typed::allocator_for(crate::typed::ErtsAlcType::PROC)?;
        let ix = allctrs.instance_for(thread_alloc_ix());
        debug_assert!(allctrs.lock_free(ix));
        let fix_allctr = allctrs.lock_instance(ix);
        debug_assert!(fix_allctr.allocator.cpool_enabled());
        Some(fix_allctr)
    } else {
        None
    };
    let local = neighbor.is_none();
    let fix = neighbor
        .as_deref_mut()
        .map_or(&mut state.fix, |allctr| &mut allctr.fix)
        .get_mut(fix_ix)
        .ok_or(AllocError::InvalidAllocation)?;
    if flags & FIX_SHRINK == 0 {
        fix.used = fix.used.wrapping_sub(1);
    }
    if local && busy.is_none() && fix.list_limit == 0 && fix.list_size < FIX_MAX_LIST_SIZE {
        fix_list_push(fix, allocation);
        sched_fix_shrink(state, true);
        return Ok(());
    }
    state
        .allocator
        .free_block_for_type(allocation, ErtsAlcType::from_fix_type_ix(fix_ix), busy)?;
    fix.allocated = fix.allocated.wrapping_sub(1);
    fix_cpool_check_shrink(&mut state.allocator, fix_ix, fix, Some(busy))
}

// Port of erts/emulator/beam/erl_alloc_util.c (fix_nocpool_free), OTP-29.1.1.
#[inline]
fn fix_nocpool_free(
    state: &mut Instance,
    fix_ix: usize,
    mut allocation: Allocation,
) -> Result<(), AllocError> {
    let fix = state
        .fix
        .get_mut(fix_ix)
        .ok_or(AllocError::InvalidAllocation)?;
    fix.used -= 1;
    if fix.allocated < fix.list_limit && fix.list_size < FIX_MAX_LIST_SIZE {
        fix_list_push(fix, allocation);
        sched_fix_shrink(state, true);
        return Ok(());
    }
    fix.allocated -= 1;
    if fix.list != 0 && fix.allocated > fix.list_limit {
        state.allocator.free_block(allocation, &mut None)?;
        allocation = fix_list_pop(fix).expect("nonempty fix list");
        fix.allocated -= 1;
    }
    state.allocator.free_block(allocation, &mut None)
}

/// Give one listed block back to its carrier while a shrink is pending.
///
/// Port of erts/emulator/beam/erl_alloc_util.c (fix_cpool_check_shrink), OTP-29.1.1.
#[inline(always)]
fn fix_cpool_check_shrink(
    allocator: &mut AllocUtil,
    fix_ix: usize,
    fix: &mut FixList,
    busy: Option<&mut Option<crate::raw::CarrierRef>>,
) -> Result<(), AllocError> {
    if fix.list_limit == 0 {
        return Ok(());
    }
    if fix.list_size == 0 {
        fix.list_limit = 0;
        return Ok(());
    }
    if let Some(busy) = busy {
        allocator.clear_busy_pool_carrier(busy.take());
    }
    fix.list_limit -= 1;
    let allocation = fix_list_pop(fix).expect("nonempty fix list");
    fix.list_watermark = fix.list_watermark.min(fix.list_size);
    allocator.dealloc_block(
        allocation,
        ErtsAlcType::from_fix_type_ix(fix_ix),
        FIX_SHRINK,
        Some(fix),
    )?;
    Ok(())
}

/// Links a fixed-size block through the first payload word, as `fix_cpool_free` does.
#[inline(always)]
fn fix_list_push(fix: &mut FixList, allocation: Allocation) {
    let payload = allocation.payload_address();
    WordView::new(payload as *mut u64, 1).write_word(0, fix.list as u64);
    fix.list = payload;
    fix.list_size += 1;
}

/// Pops the intrusive head and rebuilds allocator identity from its block header.
#[inline(always)]
fn fix_list_pop(fix: &mut FixList) -> Option<Allocation> {
    let payload = fix_list_pop_payload(fix)?;
    Some(Allocation::from_payload(payload as *mut u64, 0))
}

#[inline(always)]
fn fix_list_pop_payload(fix: &mut FixList) -> Option<usize> {
    let payload = fix.list;
    if payload == 0 {
        return None;
    }
    fix.list = WordView::new(payload as *mut u64, 1)
        .read_word(0)
        .expect("fix list link") as usize;
    fix.list_size -= 1;
    Some(payload)
}

/// Most blocks one shrink pass gives back per list.
///
/// Port of erts/emulator/beam/erl_alloc_util.c (`ERTS_ALC_FIX_MAX_SHRINK_OPS`), OTP-29.1.1.
const FIX_MAX_SHRINK_OPS: usize = 30;

/// Turns the aux work timeout of this instance's fix shrink on or off.
///
/// Port of erts/emulator/beam/erl_alloc_util.c (sched_fix_shrink), OTP-29.1.1.
fn sched_fix_shrink(state: &mut Instance, on: bool) {
    if on == state.fix_shrink_scheduled {
        return;
    }
    state.fix_shrink_scheduled = on;
    erts_set_aux_work_timeout(
        state.ix,
        ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM | ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC,
        on,
    );
}

// Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_fix_alloc_shrink), OTP-29.1.1.
fn erts_alcu_fix_alloc_shrink(state: &mut Instance, flgs: u32) -> Result<u32, AllocError> {
    if state.allocator.cpool_enabled() {
        fix_cpool_alloc_shrink(state, flgs)
    } else {
        fix_nocpool_alloc_shrink(state, flgs)
    }
}

// Port of erts/emulator/beam/erl_alloc_util.c (fix_cpool_alloc_shrink), OTP-29.1.1.
fn fix_cpool_alloc_shrink(state: &mut Instance, flgs: u32) -> Result<u32, AllocError> {
    let mut all_empty = true;
    let mut res = 0;
    let flush = flgs == 0;
    for (fix_ix, fix) in state.fix.iter_mut().enumerate() {
        if flush {
            fix.list_limit = fix.list_size;
        } else if flgs & ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM != 0 {
            fix.list_limit = fix.list_watermark;
            fix.list_watermark = fix.list_size;
        }
        let mut ops = 0;
        while ops < FIX_MAX_SHRINK_OPS || flush {
            ops += 1;
            if fix.list_limit == 0 {
                break;
            }
            let Some(allocation) = fix_list_pop(fix) else {
                fix.list_limit = 0;
                break;
            };
            fix.list_limit -= 1;
            state.allocator.dealloc_block(
                allocation,
                ErtsAlcType::from_fix_type_ix(fix_ix),
                FIX_SHRINK,
                Some(fix),
            )?;
        }
        fix.list_watermark = fix.list_watermark.min(fix.list_size);
        if fix.list_size != 0 {
            if fix.list_limit > 0 {
                res |= ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC;
            }
            all_empty = false;
        }
    }
    if all_empty {
        sched_fix_shrink(state, false);
    }
    Ok(res)
}

// Port of erts/emulator/beam/erl_alloc_util.c (fix_nocpool_alloc_shrink), OTP-29.1.1.
fn fix_nocpool_alloc_shrink(state: &mut Instance, flgs: u32) -> Result<u32, AllocError> {
    let mut all_empty = true;
    let mut res = 0;
    let flush = flgs == 0;
    for (fix_ix, fix) in state.fix.iter_mut().enumerate() {
        if flgs & ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM != 0 {
            fix.list_limit = fix.list_watermark.max(fix.used);
            fix.list_watermark = fix.used;
        }
        if flush {
            fix.list_limit = 0;
            fix.list_watermark = fix.used;
        }
        let mut ops = 0;
        while ops < FIX_MAX_SHRINK_OPS || flush {
            ops += 1;
            if !flush && fix.list_limit >= fix.allocated {
                break;
            }
            let Some(allocation) = fix_list_pop(fix) else {
                break;
            };
            state.allocator.dealloc_block(
                allocation,
                ErtsAlcType::from_fix_type_ix(fix_ix),
                0,
                None,
            )?;
            fix.allocated -= 1;
        }
        if fix.list_size != 0 {
            if fix.list_limit < fix.allocated {
                res |= ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC;
            }
            all_empty = false;
        }
    }
    if all_empty {
        sched_fix_shrink(state, false);
    }
    Ok(res)
}

#[allow(unsafe_code)]
impl ThreadSpecificAllocators {
    /// Whether `instance` is a scheduler instance, which its owner uses without a lock.
    #[inline(always)]
    fn lock_free(&self, instance: usize) -> bool {
        instance.wrapping_sub(1) < self.scheduler_instances
    }

    /// Takes the instance for the calling thread, which must be its owner when it is a scheduler
    /// instance and takes the instance lock otherwise.
    ///
    /// Port of the `thread_safe` branch of `erts_alcu_alloc_thr_pref` (erl_alloc_util.c,
    /// OTP-29.1.1): `ERTS_ALCU_FLG_THREAD_SAFE` allocators lock, scheduler instances do not.
    #[inline(always)]
    fn lock_instance(&self, instance: usize) -> InstanceGuard<'_> {
        self.instances[instance].lock_instance()
    }
}

/// End offset of `len` bytes at `offset` inside the payload, checked against the block size.
fn payload_range(
    handle: InstanceAllocation,
    offset: usize,
    len: usize,
) -> Result<usize, AllocError> {
    offset
        .checked_add(len)
        .filter(|end| *end <= handle.allocation.size())
        .ok_or(AllocError::OutOfBounds)
}

/// The payload of a live block as words. Payloads are word aligned and padded to whole words.
fn payload_view(handle: InstanceAllocation) -> WordView {
    WordView::new(
        handle.allocation.payload_address() as *mut u64,
        handle.allocation.size().div_ceil(8),
    )
}
