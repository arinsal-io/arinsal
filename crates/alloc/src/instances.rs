//! Port of erts/emulator/beam/erl_alloc_util.c (allocator instances and delayed frees).

#[cfg(test)]
use crate::alloc_util::CRR_ALCTR_FLG_IN_POOL;
#[cfg(test)]
use crate::alloc_util::get_used_allctr;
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
use std::sync::{Arc, Mutex};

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

    #[cfg(test)]
    pub(crate) fn registered_deallctr_names(&self) -> Vec<&'static str> {
        self.deallctr
            .iter()
            .enumerate()
            .filter_map(|(aix, slot_cell)| {
                slot_cell.get().map(|_| crate::typed::ALLOCATOR_NAMES[aix])
            })
            .collect()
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
    lock: parking_lot::Mutex<()>,
    /// `allctr->thread_safe`: false for scheduler-owned instances (`1..=scheduler_instances`),
    /// true for instance 0, dirty instances, and non-thread-specific allocators.
    thread_safe: bool,
    /// `ERTS_ALC_IS_CPOOL_ENABLED(allctr)`: immutable after instance creation.
    cpool_enabled: bool,
    allctr: usize,
    state: OwnerCell,
}

impl Slot {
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
        if !self.thread_safe {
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
            let lock = self.lock.lock();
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
    #[cfg(test)]
    cpool: Arc<CarrierPool>,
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
            CarrierPool::new(),
        )
    }

    // Port of erl_alloc.c (start_au_allocator), OTP-29.1.1.
    pub(crate) fn new_with_pool(
        instance_count: usize,
        thread_specific: bool,
        strategy: Strategy,
        global_strategy: Strategy,
        options: AllocUtilOptions,
        allocation_type: &'static str,
        cpool: Arc<CarrierPool>,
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
                    (pooled && !thread_specific_free).then(|| Arc::clone(&cpool)),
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
                        lock: parking_lot::Mutex::new(()),
                        thread_safe: !(1..=scheduler_instances).contains(&instance),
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
            #[cfg(test)]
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
        f(&mut guard.allocator, slot.thread_safe)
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

    /// Returns the number of frees waiting for the instance, fixed-size blocks included.
    #[cfg(test)]
    pub fn pending_deallocations(&self, instance: usize) -> usize {
        self.dd_tail(instance).queued()
    }

    #[cfg(test)]
    fn pooled_carrier_count(&self) -> usize {
        self.cpool.len()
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

    #[cfg(test)]
    #[inline(always)]
    fn dd_tail(&self, instance: usize) -> &DdTail {
        self.instances[instance].dd_tail()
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc_util::CRR_ALCTR_FLG_HOMECOMING;
    use crate::test_progress::{Schedulers, advance, register_current};
    use arinsal_erts_process::{ERTS_SSI_AUX_WORK_DD, ssi};
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::Duration;

    /// Registration is process wide, so tests that register threads must not overlap.
    static REGISTRATION: Mutex<()> = Mutex::new(());

    fn registration() -> std::sync::MutexGuard<'static, ()> {
        let guard = REGISTRATION
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::typed::configure(3, 0).unwrap();
        ssi::init_sched_sleep_info(3, 0);
        guard
    }

    /// [`four_instances`] of `fix_alloc`, the allocator with fix lists.
    fn four_fix_instances() -> Arc<ThreadSpecificAllocators> {
        Arc::new(ThreadSpecificAllocators::new_for_type(
            4,
            true,
            Strategy::AoffCbf,
            AllocUtilOptions::default(),
            "fix_alloc",
        ))
    }

    fn four_instances() -> Arc<ThreadSpecificAllocators> {
        Arc::new(ThreadSpecificAllocators::new(
            4,
            true,
            Strategy::AoffCbf,
            AllocUtilOptions::default(),
        ))
    }

    #[test]
    #[ignore = "timing: cargo test --release -p arinsal_alloc instance_cycle_bench -- --ignored --nocapture"]
    fn instance_cycle_bench() {
        let _serial = registration();
        let allocators = four_instances();
        thread::spawn(move || {
            assert_eq!(register_thread(ThreadKind::Scheduler(1)), Ok(1));
            let mut state = 0x2545_f491_4f6c_dd1d_u64;
            let mut next = move || {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state
            };
            let cycles: usize = std::env::var("FRAG_CYCLES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(200_000);
            let mut live = Vec::with_capacity(32);
            let started = std::time::Instant::now();
            for _ in 0..cycles {
                for _ in 0..26 {
                    live.push(allocators.alloc(8 + (next() % 12) as usize * 8).unwrap());
                }
                for handle in live.drain(..) {
                    allocators.free(handle).unwrap();
                }
            }
            let nanos = started.elapsed().as_nanos() as f64;
            eprintln!(
                "instance layer: {:.2} ns per alloc+free pair",
                nanos / (cycles as f64 * 26.0)
            );
        })
        .join()
        .unwrap();
    }

    #[test]
    #[ignore = "timing: cargo test --release -p arinsal_alloc cross_thread_handle_bench -- --ignored --nocapture"]
    fn cross_thread_handle_bench() {
        // The signal node pattern: one scheduler allocates a batch, another frees it. Reports the
        // allocating side (which also drains the frees queued for it) and the freeing side apart.
        let _serial = registration();
        for fixed in [false, true] {
            let allocators = if fixed {
                four_fix_instances()
            } else {
                four_instances()
            };
            let (tx, rx) = std::sync::mpsc::channel::<Vec<InstanceAllocation>>();
            let (back_tx, back_rx) = std::sync::mpsc::channel::<()>();
            let producer = Arc::clone(&allocators);
            let consumer = Arc::clone(&allocators);
            let (rounds, batch) = (2_000usize, 200usize);
            let a = thread::spawn(move || {
                assert_eq!(register_thread(ThreadKind::Scheduler(1)), Ok(1));
                let mut total = std::time::Duration::ZERO;
                for _ in 0..rounds {
                    let started = std::time::Instant::now();
                    let blocks: Vec<_> = (0..batch)
                        .map(|_| {
                            if fixed {
                                producer.fix_alloc_with_ptr_at(1, 0, 80).unwrap().0
                            } else {
                                producer.alloc(80).unwrap()
                            }
                        })
                        .collect();
                    total += started.elapsed();
                    tx.send(blocks).unwrap();
                    back_rx.recv().unwrap();
                }
                total.as_nanos() as f64 / (rounds * batch) as f64
            });
            let b = thread::spawn(move || {
                assert_eq!(register_thread(ThreadKind::Scheduler(2)), Ok(2));
                let mut total = std::time::Duration::ZERO;
                for blocks in rx {
                    let started = std::time::Instant::now();
                    for handle in blocks {
                        if fixed {
                            consumer.fix_free_at(2, 0, handle).unwrap();
                        } else {
                            consumer.free(handle).unwrap();
                        }
                    }
                    total += started.elapsed();
                    back_tx.send(()).unwrap();
                }
                total.as_nanos() as f64 / (rounds * batch) as f64
            });
            let (pa, pb) = (a.join().unwrap(), b.join().unwrap());
            eprintln!(
                "{}: alloc side {pa:.1} ns/block, free side {pb:.1} ns/block",
                if fixed { "fix list" } else { "general" }
            );
        }
    }

    #[test]
    #[ignore = "timing: cargo test --release -p arinsal_alloc same_thread_fix_cycle_bench -- --ignored --nocapture"]
    fn same_thread_fix_cycle_bench() {
        let _serial = registration();
        let allocators = four_fix_instances();
        thread::spawn(move || {
            assert_eq!(register_thread(ThreadKind::Scheduler(1)), Ok(1));
            for _ in 0..10_000 {
                let payload = allocators.alloc_thr_spec(0, 1, 80).unwrap();
                allocators.free_payload(ErtsAlcType::PROC, payload).unwrap();
            }
            let cycles = 10_000_000usize;
            let started = std::time::Instant::now();
            for index in 0..cycles {
                let payload = allocators.alloc_thr_spec(0, 1, 80).unwrap();
                std::hint::black_box(payload);
                allocators.free_payload(ErtsAlcType::PROC, payload).unwrap();
                std::hint::black_box(index);
            }
            let work = started.elapsed().as_secs_f64() * 1e9;
            let started = std::time::Instant::now();
            for index in 0..cycles {
                std::hint::black_box(index);
            }
            let empty = started.elapsed().as_secs_f64() * 1e9;
            eprintln!(
                "fix alloc+free: {:.2} ns/pair",
                (work - empty) / cycles as f64
            );
        })
        .join()
        .unwrap();
    }

    #[test]
    #[ignore = "timing: cargo test --release -p arinsal_alloc cross_thread_cycle_bench -- --ignored --nocapture"]
    fn cross_thread_cycle_bench() {
        let _serial = registration();
        let allocators = four_fix_instances();
        let (tx, rx) = std::sync::mpsc::channel::<Vec<usize>>();
        let (back_tx, back_rx) = std::sync::mpsc::channel::<()>();
        let producer = Arc::clone(&allocators);
        let consumer = Arc::clone(&allocators);
        let (rounds, batch) = (2_000usize, 200usize);
        let allocating = thread::spawn(move || {
            assert_eq!(register_thread(ThreadKind::Scheduler(1)), Ok(1));
            let mut total = std::time::Duration::ZERO;
            for _ in 0..rounds {
                let started = std::time::Instant::now();
                let payloads = (0..batch)
                    .map(|_| producer.alloc_thr_spec(0, 1, 80).unwrap() as usize)
                    .collect();
                total += started.elapsed();
                tx.send(payloads).unwrap();
                back_rx.recv().unwrap();
            }
            total.as_secs_f64() * 1e9 / (rounds * batch) as f64
        });
        let freeing = thread::spawn(move || {
            assert_eq!(register_thread(ThreadKind::Scheduler(2)), Ok(2));
            let mut total = std::time::Duration::ZERO;
            for payloads in rx {
                let started = std::time::Instant::now();
                for payload in payloads {
                    consumer
                        .free_payload(ErtsAlcType::PROC, payload as *mut u64)
                        .unwrap();
                }
                total += started.elapsed();
                back_tx.send(()).unwrap();
            }
            total.as_secs_f64() * 1e9 / (rounds * batch) as f64
        });
        eprintln!(
            "cross-thread fix: alloc {:.2} ns/block, free {:.2} ns/block",
            allocating.join().unwrap(),
            freeing.join().unwrap()
        );
    }

    #[test]
    fn owner_instance_has_no_lock() {
        let _serial = registration();
        let allocators = four_instances();
        assert!(!allocators.lock_free(0));
        for instance in 1..4 {
            assert!(allocators.lock_free(instance));
        }
        let worker = Arc::clone(&allocators);
        thread::spawn(move || {
            assert_eq!(register_thread(ThreadKind::Scheduler(2)), Ok(2));
            let handle = worker.alloc(100).unwrap();
            assert_eq!(handle.instance(), 2);
            {
                let state = worker.lock_instance(2);
                assert!(state._lock.is_none());
                assert!(!worker.instances[2].lock.is_locked());
            }
            {
                let state = worker.lock_instance(0);
                assert!(state._lock.is_some());
                assert!(worker.instances[0].lock.is_locked());
            }
            worker.free(handle).unwrap();
        })
        .join()
        .unwrap();
    }

    #[test]
    fn foreign_frees_are_never_lost() {
        const OWNERS: usize = 3;
        const ROUNDS: usize = 2000;
        let _serial = registration();
        arinsal_thr_progress::erts_thr_progress_pre_init();
        let progress = arinsal_thr_progress::init(OWNERS, OWNERS, 0);
        let allocators = four_instances();
        let start = Arc::new(Barrier::new(OWNERS));
        let all_freed = Arc::new(Barrier::new(OWNERS));
        let drained = Arc::new(Barrier::new(OWNERS));
        let (senders, receivers): (Vec<_>, Vec<_>) = (0..OWNERS)
            .map(|_| mpsc::channel::<InstanceAllocation>())
            .unzip();
        let mut receivers: Vec<_> = receivers.into_iter().map(Some).collect();
        let workers: Vec<_> = (0..OWNERS)
            .map(|index| {
                let allocators = Arc::clone(&allocators);
                let progress = Arc::clone(&progress);
                let next = senders[(index + 1) % OWNERS].clone();
                let inbox = receivers[index].take().unwrap();
                let (start, all_freed, drained) = (
                    Arc::clone(&start),
                    Arc::clone(&all_freed),
                    Arc::clone(&drained),
                );
                thread::spawn(move || {
                    let own = index + 1;
                    assert_eq!(register_thread(ThreadKind::Scheduler(own)), Ok(own));
                    crate::test_progress::register(&progress, index);
                    start.wait();
                    let mut kept = Vec::new();
                    for round in 0..ROUNDS {
                        for n in 0..24 {
                            let size = if n == 0 && round % 16 == 0 {
                                300_000
                            } else {
                                8 + (n * 40 + round) % 600
                            };
                            let handle = allocators.alloc(size).unwrap();
                            assert_eq!(handle.instance(), own);
                            if n % 3 == 0 {
                                kept.push(handle);
                            } else {
                                next.send(handle).unwrap();
                            }
                        }
                        while let Ok(handle) = inbox.try_recv() {
                            allocators.free(handle).unwrap();
                        }
                        for handle in kept.drain(..) {
                            allocators.free(handle).unwrap();
                        }
                        if round % 7 == 0 {
                            allocators
                                .handle_owner_work(own, &mut DdStatus::default())
                                .unwrap();
                            arinsal_thr_progress::erts_thr_progress_update();
                        }
                    }
                    drop(next);
                    while let Ok(handle) =
                        arinsal_thr_progress::thread_progress_wait(|| inbox.recv())
                    {
                        allocators.free(handle).unwrap();
                    }
                    arinsal_thr_progress::thread_progress_wait(|| all_freed.wait());
                    while allocators.pending_deallocations(own) != 0 {
                        allocators
                            .handle_owner_work(own, &mut DdStatus::default())
                            .unwrap();
                        arinsal_thr_progress::erts_thr_progress_update();
                    }
                    allocators.drain_deallocations(own).unwrap();
                    arinsal_thr_progress::thread_progress_wait(|| drained.wait());
                    let size = allocators.info(own).mbcs.blocks_size
                        + allocators.info(own).sbcs.blocks_size;
                    allocators.stop(own);
                    size
                })
            })
            .collect();
        drop(senders);
        let scheduler_blocks: usize = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .sum();
        for instance in 0..allocators.instance_count() {
            assert_eq!(allocators.pending_deallocations(instance), 0);
        }
        let global = allocators.info(0);
        similar_asserts::assert_eq!(
            scheduler_blocks + global.mbcs.blocks_size + global.sbcs.blocks_size,
            0
        );
        allocators.stop(0);
    }

    #[test]
    fn unregistered_threads_use_instance_zero() {
        let _serial = registration();
        let allocators = four_instances();
        for _ in 0..3 {
            let worker_allocators = Arc::clone(&allocators);
            let handle = thread::spawn(move || {
                let handle = worker_allocators.alloc(24).unwrap();
                worker_allocators.free(handle).unwrap();
                handle.instance()
            })
            .join()
            .unwrap();
            assert_eq!(handle, 0);
        }
        assert_eq!(allocators.current_instance(), 0);
    }

    #[test]
    fn registered_scheduler_thread_gets_its_own_instance() {
        let _serial = registration();
        let allocators = four_instances();
        for no in [3, 1, 2] {
            let worker_allocators = Arc::clone(&allocators);
            let (registered, current, instance) = thread::spawn(move || {
                let registered = register_thread(ThreadKind::Scheduler(no));
                let handle = worker_allocators.alloc(24).unwrap();
                worker_allocators.free(handle).unwrap();
                (
                    registered,
                    worker_allocators.current_instance(),
                    handle.instance(),
                )
            })
            .join()
            .unwrap();
            assert_eq!(registered, Ok(no));
            assert_eq!(current, no);
            assert_eq!(instance, no);
        }
    }

    #[test]
    fn scheduler_beyond_instance_count_falls_back_to_zero() {
        let _serial = registration();
        let allocators = four_instances();
        let worker_allocators = Arc::clone(&allocators);
        let instance = thread::spawn(move || {
            register_thread(ThreadKind::Scheduler(7)).unwrap();
            let handle = worker_allocators.alloc(24).unwrap();
            worker_allocators.free(handle).unwrap();
            handle.instance()
        })
        .join()
        .unwrap();
        assert_eq!(instance, 0);
    }

    #[test]
    fn duplicate_scheduler_registration_is_rejected() {
        let _serial = registration();
        let owner_ready = Arc::new(Barrier::new(2));
        let second_done = Arc::new(Barrier::new(2));
        let owner = {
            let (owner_ready, second_done) = (Arc::clone(&owner_ready), Arc::clone(&second_done));
            thread::spawn(move || {
                assert_eq!(register_thread(ThreadKind::Scheduler(2)), Ok(2));
                assert_eq!(
                    register_thread(ThreadKind::Scheduler(3)),
                    Err(RegisterError::AlreadyRegistered)
                );
                owner_ready.wait();
                second_done.wait();
            })
        };
        owner_ready.wait();
        let second = thread::spawn(|| {
            let taken = register_thread(ThreadKind::Scheduler(2));
            let other = register_thread(ThreadKind::Scheduler(3));
            (taken, other)
        })
        .join()
        .unwrap();
        assert_eq!(second, (Err(RegisterError::InstanceTaken(2)), Ok(3)));
        second_done.wait();
        owner.join().unwrap();
        let reused = thread::spawn(|| register_thread(ThreadKind::Scheduler(2)))
            .join()
            .unwrap();
        assert_eq!(reused, Ok(2));
        let zero = thread::spawn(|| register_thread(ThreadKind::Scheduler(0)))
            .join()
            .unwrap();
        assert_eq!(zero, Err(RegisterError::InvalidNumber));
    }

    #[test]
    fn dirty_threads_share_instance_zero() {
        let _serial = registration();
        let allocators = four_instances();
        let workers: Vec<_> = [
            ThreadKind::DirtyCpu(1),
            ThreadKind::DirtyCpu(2),
            ThreadKind::DirtyIo(1),
        ]
        .into_iter()
        .map(|kind| {
            let worker_allocators = Arc::clone(&allocators);
            thread::spawn(move || {
                assert_eq!(register_thread(kind), Ok(0));
                let handle = worker_allocators.alloc(24).unwrap();
                worker_allocators.free(handle).unwrap();
                handle.instance()
            })
        })
        .collect();
        for worker in workers {
            assert_eq!(worker.join().unwrap(), 0);
        }
    }

    #[test]
    fn owner_notifications_set_delayed_work_on_the_addressed_sleep_info() {
        use arinsal_erts_process::erts_alloc_ensure_handle_delayed_dealloc_call;
        let entries = ssi::init_sched_sleep_info(3, 1);
        erts_alloc_notify_delayed_dealloc(3);
        erts_alloc_ensure_handle_delayed_dealloc_call(4);
        let flags = entries
            .iter()
            .map(|entry| entry.aux_work.load(Ordering::Relaxed))
            .collect::<Vec<_>>();
        similar_asserts::assert_eq!(flags, [0, 0, 0, ERTS_SSI_AUX_WORK_DD, ERTS_SSI_AUX_WORK_DD]);
    }

    #[test]
    fn fixed_size_frees_from_many_threads_all_reach_the_owner() {
        // Two scheduler threads and an unmanaged thread free fixed-size blocks of instance 1
        // at once; the owner finds every one back on its free list through the ddq protocol.
        let _serial = registration();
        let allocators = four_fix_instances();
        let per_thread = 3_000usize;
        let (ready_sender, ready) = mpsc::channel::<Vec<Vec<InstanceAllocation>>>();
        let (go_sender, go) = mpsc::channel::<()>();
        let owner = {
            let allocators = Arc::clone(&allocators);
            thread::spawn(move || {
                assert_eq!(register_thread(ThreadKind::Scheduler(1)), Ok(1));
                register_current();
                let mut parts = vec![Vec::new(), Vec::new(), Vec::new()];
                for part in &mut parts {
                    for _ in 0..per_thread {
                        part.push(allocators.fix_alloc_with_ptr_at(1, 0, 80).unwrap().0);
                    }
                }
                ready_sender.send(parts).unwrap();
                go.recv().unwrap();
                let mut rounds = 0;
                while allocators.fix_bytes(1, 0).1 != 0 {
                    allocators
                        .handle_owner_work(1, &mut DdStatus::default())
                        .unwrap();
                    allocators.drain_deallocations(1).unwrap();
                    advance();
                    rounds += 1;
                    assert!(rounds < 1_000, "queued blocks never reach the owner");
                }
                similar_asserts::assert_eq!(
                    allocators.info(1).calls.free_calls,
                    (3 * per_thread) as u64,
                    "logical frees include blocks kept for reuse"
                );
                let before_shrink = allocators.fix_bytes(1, 0);
                allocators.fix_shrink_at(1, 0).unwrap();
                similar_asserts::assert_eq!(
                    allocators.info(1).calls.free_calls,
                    (3 * per_thread) as u64,
                    "shrinking the list releases blocks already counted on free"
                );
                similar_asserts::assert_eq!(allocators.fix_bytes(1, 0), (0, 0));
                before_shrink
            })
        };
        let mut parts = ready.recv().unwrap();
        let senders: Vec<_> = (0..3)
            .map(|index| {
                let allocators = Arc::clone(&allocators);
                let blocks = parts.remove(0);
                thread::spawn(move || {
                    // The third thread never registers: an unmanaged enqueuer on instance 0.
                    let ix = if index < 2 {
                        register_thread(ThreadKind::Scheduler(index + 2)).unwrap()
                    } else {
                        0
                    };
                    for handle in blocks {
                        allocators.fix_free_at(ix, 0, handle).unwrap();
                    }
                })
            })
            .collect();
        for sender in senders {
            sender.join().unwrap();
        }
        go_sender.send(()).unwrap();
        let (allocated, used) = owner.join().unwrap();
        similar_asserts::assert_eq!(used, 0);
        // The free list keeps at most FIX_MAX_LIST_SIZE blocks; the others went back to the carrier.
        similar_asserts::assert_eq!(allocated, 80 * FIX_MAX_LIST_SIZE);
        similar_asserts::assert_eq!(allocators.pending_deallocations(1), 0);
    }

    #[test]
    fn passed_index_allocates_on_the_owner_and_queues_a_foreign_free() {
        let _serial = registration();
        let allocators = four_instances();
        let schedulers = Schedulers::new(3);
        let owner_allocators = Arc::clone(&allocators);
        let (handle, ptr) = schedulers.run(0, move || {
            let ix = thread_alloc_ix();
            similar_asserts::assert_eq!(ix, 1);
            let (handle, ptr) = owner_allocators.alloc_with_ptr_at(ix, 64).unwrap();
            similar_asserts::assert_eq!(handle.instance(), 1);
            similar_asserts::assert_eq!(ptr, owner_allocators.allocation_ptr(handle).unwrap());
            let (second, _) = owner_allocators.alloc_with_ptr_at(ix, 64).unwrap();
            owner_allocators.free_at(ix, second).unwrap();
            similar_asserts::assert_eq!(owner_allocators.pending_deallocations(1), 0);
            (handle, ptr as usize)
        });
        assert_ne!(ptr, 0);
        let foreign_allocators = Arc::clone(&allocators);
        schedulers.run(1, move || {
            similar_asserts::assert_eq!(thread_alloc_ix(), 2);
            foreign_allocators
                .free_at(thread_alloc_ix(), handle)
                .unwrap();
        });
        similar_asserts::assert_eq!(allocators.pending_deallocations(1), 1);
        let owner_allocators = Arc::clone(&allocators);
        schedulers.run(0, move || {
            similar_asserts::assert_eq!(drain_with_progress(&owner_allocators, 1, advance), 1);
            similar_asserts::assert_eq!(owner_allocators.info(1).mbcs.blocks, 0);
            owner_allocators.stop(1);
        });
        for ix in 2..=3 {
            let allocators = Arc::clone(&allocators);
            schedulers.run(ix - 1, move || allocators.stop(ix));
        }
        allocators.stop(0);
    }

    #[test]
    fn cross_instance_free_is_delayed_until_owner_drains() {
        let _serial = registration();
        let allocators = Arc::new(ThreadSpecificAllocators::new(
            2,
            true,
            Strategy::AoffCbf,
            AllocUtilOptions::default(),
        ));
        register_current();
        let allocation = allocators.alloc(24).unwrap();
        let owner = allocation.instance;
        assert_eq!(owner, 0);
        let barrier = Arc::new(Barrier::new(2));
        let worker_allocators = Arc::clone(&allocators);
        let worker_barrier = Arc::clone(&barrier);
        let worker = thread::spawn(move || {
            assert_eq!(register_thread(ThreadKind::Scheduler(1)), Ok(1));
            worker_barrier.wait();
            worker_barrier.wait();
            worker_allocators.free(allocation).unwrap();
            worker_allocators.pending_deallocations(owner)
        });
        barrier.wait();
        barrier.wait();
        assert_eq!(worker.join().unwrap(), 1);
        similar_asserts::assert_eq!(drain_with_progress(&allocators, owner, advance), 1);
    }

    #[test]
    fn block_stats_lock_the_shared_instance() {
        let _serial = registration();
        let allocators = four_instances();
        let live = allocators.alloc(1000).unwrap();
        let held = allocators.lock_instance(0);
        let worker_allocators = Arc::clone(&allocators);
        let (started_tx, started_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            started_tx.send(()).unwrap();
            result_tx
                .send(worker_allocators.current_blocks_size())
                .unwrap();
        });
        started_rx.recv().unwrap();
        assert!(result_rx.recv_timeout(Duration::from_millis(20)).is_err());
        drop(held);
        let size = result_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        worker.join().unwrap();
        assert!(size >= 1000, "blocks size {size}");
        allocators.free(live).unwrap();
        similar_asserts::assert_eq!(allocators.current_blocks_size(), 0);
        allocators.stop(0);
    }

    #[test]
    fn dyn_sbct_applies_to_the_next_allocation_of_every_instance() {
        let _serial = registration();
        let allocators = four_instances();
        let schedulers = Schedulers::new(3);
        let before = allocators.alloc(10_000).unwrap();
        assert_eq!(allocators.info(0).sbcs.blocks, 0);
        assert!(!allocators.try_set_dyn_sbct(100));
        assert!(allocators.try_set_dyn_sbct(8192));
        let after = allocators.alloc(10_000).unwrap();
        let info = allocators.info(0);
        assert_eq!(info.sbcs.blocks, 1);
        assert_eq!(info.options.sbct, 8192);
        allocators.free(before).unwrap();
        allocators.free(after).unwrap();
        for ix in 1..=3 {
            let allocators = Arc::clone(&allocators);
            schedulers.run(ix - 1, move || {
                let allocation = allocators.alloc(10_000).unwrap();
                let info = allocators.info(ix);
                similar_asserts::assert_eq!((info.options.sbct, info.sbcs.blocks), (8192, 1));
                allocators.free(allocation).unwrap();
                allocators.stop(ix);
            });
        }
        allocators.stop(0);
    }

    #[test]
    fn info_and_drain_for_scheduler_instance_run_on_the_owner() {
        let _serial = registration();
        let allocators = four_instances();
        let scheduler = Schedulers::new(1);
        let owner = Arc::clone(&allocators);
        let handles = scheduler.run(0, move || {
            let handles = std::array::from_fn::<_, 3, _>(|_| owner.alloc(24).unwrap());
            let info = owner.info(1);
            similar_asserts::assert_eq!((info.instance, info.calls.alloc_calls), (1, 3));
            handles
        });
        for handle in &handles[..2] {
            allocators.free(*handle).unwrap();
        }
        let owner = Arc::clone(&allocators);
        scheduler.run(0, move || {
            similar_asserts::assert_eq!(drain_with_progress(&owner, 1, advance), 2);
            similar_asserts::assert_eq!(owner.pending_deallocations(1), 0);
            similar_asserts::assert_eq!(owner.info(1).mbcs.blocks, 1);
            owner.free(handles[2]).unwrap();
            owner.stop(1);
        });
        allocators.stop(0);
    }

    #[test]
    fn owner_work_drains_a_bounded_number_of_frees_and_asks_again() {
        let _serial = registration();
        let allocators = four_instances();
        let (ready_sender, ready) = mpsc::channel();
        let (done_sender, done) = mpsc::channel::<()>();
        let owner = {
            let allocators = Arc::clone(&allocators);
            thread::spawn(move || {
                assert_eq!(register_thread(ThreadKind::Scheduler(1)), Ok(1));
                register_current();
                let handles: Vec<_> = (0..25).map(|_| allocators.alloc(24).unwrap()).collect();
                ready_sender.send(handles).unwrap();
                done.recv().unwrap();
                // ddq protocol: blocks become dequeueable once `unref_end` passes them, so the
                // first passes may free nothing; every pass frees at most the limit.
                let mut passes = Vec::new();
                let mut left = allocators.pending_deallocations(1);
                while left != 0 && passes.len() < 16 {
                    let mut status = DdStatus::default();
                    allocators.handle_owner_work(1, &mut status).unwrap();
                    let now = allocators.pending_deallocations(1);
                    passes.push((left - now, status.more_work));
                    left = now;
                    advance();
                }
                (passes, left)
            })
        };
        let handles = ready.recv().unwrap();
        for handle in handles {
            allocators.free(handle).unwrap();
        }
        assert_eq!(allocators.pending_deallocations(1), 25);
        done_sender.send(()).unwrap();
        let (passes, left) = owner.join().unwrap();
        assert_eq!(left, 0, "{passes:?}");
        assert!(
            passes
                .iter()
                .all(|(freed, _)| *freed <= OWNER_WORK_DD_LIMIT),
            "{passes:?}"
        );
        // A pass that stopped at the limit asked for another one.
        assert!(
            passes
                .iter()
                .any(|(freed, more)| *freed == OWNER_WORK_DD_LIMIT && *more),
            "{passes:?}"
        );
    }

    #[test]
    fn non_thread_specific_mode_uses_instance_zero() {
        let _serial = registration();
        let allocators =
            ThreadSpecificAllocators::new(4, false, Strategy::Afit, AllocUtilOptions::default());
        assert_eq!(allocators.current_instance(), 0);
        let allocation = allocators.alloc(32).unwrap();
        assert_eq!(allocation.instance, 0);
        allocators.free(allocation).unwrap();
    }

    fn pooling_allocators(instances: usize) -> (Arc<ThreadSpecificAllocators>, Schedulers) {
        let options = AllocUtilOptions {
            sbct: 32 * 1024 * 1024,
            mmbcs: 4096,
            smbcs: 4096,
            lmbcs: 4096,
            mbcgs: 1,
            acul: 99,
            acful: 90,
            acnl: 8,
            acfml: 16,
            cpool: Some('H'),
            ..AllocUtilOptions::default()
        };
        let schedulers = Schedulers::new(instances - 1);
        let allocators = Arc::new(ThreadSpecificAllocators::new(
            instances,
            true,
            Strategy::AoffCbf,
            options,
        ));
        (allocators, schedulers)
    }

    fn drain_with_progress(
        allocators: &ThreadSpecificAllocators,
        instance: usize,
        progress: impl Fn(),
    ) -> usize {
        let mut freed = 0;
        while allocators.pending_deallocations(instance) != 0 {
            freed += allocators.drain_deallocations(instance).unwrap();
            progress();
        }
        freed
    }

    fn drain_pool_owner(
        schedulers: &Schedulers,
        allocators: &Arc<ThreadSpecificAllocators>,
        instance: usize,
    ) -> usize {
        let allocators = Arc::clone(allocators);
        schedulers.run(instance - 1, move || {
            drain_with_progress(&allocators, instance, advance)
        })
    }

    #[test]
    fn foreign_fixed_block_is_charged_to_the_neighboring_fix_allocator() {
        let _serial = registration();
        register_current();
        similar_asserts::assert_eq!(register_thread(ThreadKind::Scheduler(1)), Ok(1));

        let ty = crate::typed::ErtsAlcType::PROC;
        let fix_ix = ty.fix_type_ix();
        let fixed = crate::typed::allocator_for(ty).unwrap();
        let foreign = ThreadSpecificAllocators::new_with_pool(
            2,
            true,
            Strategy::AoffCbf,
            Strategy::AoffCbf,
            AllocUtilOptions {
                mmbcs: 0,
                acul: 60,
                acnl: 1000,
                cpool: Some('F'),
                ..AllocUtilOptions::default()
            },
            "std_alloc",
            Arc::clone(&fixed.cpool),
        );
        let mut blocks: Vec<_> = (0..256)
            .map(|_| fixed.fix_alloc_with_ptr_at(1, fix_ix, 4096).unwrap().0)
            .collect();
        let carrier = |block: &InstanceAllocation| {
            get_used_allctr(block.allocation.payload_address()).carrier
        };
        let main = carrier(&blocks[0]);
        let ix = blocks
            .iter()
            .position(|block| carrier(block) != main)
            .unwrap();
        let live = blocks.remove(ix);
        let live_carrier = carrier(&live);
        // The list is LIFO. Shrink the other carriers first so abandonment can run on
        // the carrier still holding the live fixed-size block.
        blocks.sort_by_key(|block| carrier(block) != live_carrier);
        for block in blocks {
            fixed.fix_free_at(1, fix_ix, block).unwrap();
        }
        fixed.fix_shrink_at(1, 0).unwrap();
        similar_asserts::assert_eq!(fixed.fix_info(1, fix_ix), (1, 1));
        similar_asserts::assert_eq!(fixed.pooled_carrier_count(), 1);
        similar_asserts::assert_eq!(foreign.info(1).mbcs.carriers, 0);

        let new_block = foreign.alloc(4096).unwrap();
        let payload = live.allocation.payload_address();
        similar_asserts::assert_eq!(
            get_used_allctr(payload).owner(),
            foreign.instances[1].allctr
        );
        fixed.free_payload(ty, payload as *mut u64).unwrap();
        similar_asserts::assert_eq!(drain_with_progress(&foreign, 1, advance), 1);
        similar_asserts::assert_eq!(fixed.fix_info(1, fix_ix), (0, 0));
        foreign.free(new_block).unwrap();
        drain_with_progress(fixed, 1, advance);
        foreign.stop(1);
    }

    #[test]
    fn blockscan_carrier_info_reports_shared_pool_mixed_allocator_blocks() {
        let _serial = registration();
        register_current();
        similar_asserts::assert_eq!(register_thread(ThreadKind::Scheduler(1)), Ok(1));

        let ty = crate::typed::ErtsAlcType::PROC;
        let fix_ix = ty.fix_type_ix();
        let fixed = crate::typed::allocator_for(ty).unwrap();
        let foreign = ThreadSpecificAllocators::new_with_pool(
            2,
            true,
            Strategy::AoffCbf,
            Strategy::AoffCbf,
            AllocUtilOptions {
                mmbcs: 0,
                acul: 60,
                acnl: 1000,
                cpool: Some('F'),
                ..AllocUtilOptions::default()
            },
            "std_alloc",
            Arc::clone(&fixed.cpool),
        );
        let mut blocks: Vec<_> = (0..256)
            .map(|_| fixed.fix_alloc_with_ptr_at(1, fix_ix, 4096).unwrap().0)
            .collect();
        let carrier = |block: &InstanceAllocation| {
            get_used_allctr(block.allocation.payload_address()).carrier
        };
        let main = carrier(&blocks[0]);
        let ix = blocks
            .iter()
            .position(|block| carrier(block) != main)
            .unwrap();
        let live = blocks.remove(ix);
        let live_carrier = carrier(&live);
        blocks.sort_by_key(|block| carrier(block) != live_carrier);
        for block in blocks {
            fixed.fix_free_at(1, fix_ix, block).unwrap();
        }
        fixed.fix_shrink_at(1, 0).unwrap();

        // While the carrier is in the pool, scanning `fixed` must report it with `in_pool = true`.
        let fix_alloc_ix = crate::typed::ALLOCATOR_NAMES
            .iter()
            .position(|&name| name == "fix_alloc")
            .unwrap();
        let std_alloc_ix = crate::typed::ALLOCATOR_NAMES
            .iter()
            .position(|&name| name == "std_alloc")
            .unwrap();
        let mut cursor = fixed.init_blockscan(1).unwrap();
        let mut pooled_nodes = Vec::new();
        while cursor.next_op != Some(crate::BlockscanOp::Finish) {
            fixed.blockscan_step_sweep(1, |allocator, thread_safe| {
                allocator.blockscan_step_sweep_carriers(
                    &mut cursor,
                    thread_safe,
                    false,
                    1024,
                    8,
                    &mut |node| pooled_nodes.push(node),
                )
            });
        }
        assert!(
            pooled_nodes
                .iter()
                .any(|n| n.in_pool && n.alloc_count[fix_alloc_ix] == 1),
            "expected pooled fix_alloc carrier with 1 live block, got {pooled_nodes:?}"
        );

        // Fetch the carrier into `foreign` (`std_alloc`) and allocate a `std_alloc` block in it.
        let new_block = foreign.alloc(4096).unwrap();
        let mut fcursor = foreign.init_blockscan(1).unwrap();
        let mut mixed_nodes = Vec::new();
        while fcursor.next_op != Some(crate::BlockscanOp::Finish) {
            foreign.blockscan_step_sweep(1, |allocator, thread_safe| {
                allocator.blockscan_step_sweep_carriers(
                    &mut fcursor,
                    thread_safe,
                    false,
                    1024,
                    8,
                    &mut |node| mixed_nodes.push(node),
                )
            });
        }
        assert!(
            mixed_nodes.iter().any(|n| !n.in_pool
                && n.alloc_count[fix_alloc_ix] == 1
                && n.alloc_size[fix_alloc_ix] >= 4096
                && n.alloc_count[std_alloc_ix] == 1
                && n.alloc_size[std_alloc_ix] >= 4096),
            "expected migrated carrier with both fix_alloc and std_alloc blocks, got {mixed_nodes:?}"
        );

        fixed
            .free_payload(ty, live.allocation.payload_address() as *mut u64)
            .unwrap();
        similar_asserts::assert_eq!(drain_with_progress(&foreign, 1, advance), 1);
        foreign.free(new_block).unwrap();
        drain_with_progress(fixed, 1, advance);
        foreign.stop(1);
    }

    /// Scheduler instance 1 owns `live` in a non-main carrier, then drains 100 free operations so
    /// `check_abandon_carrier` can run after the `alloc_block` counter reset.
    fn pooled_carrier(
        allocators: &Arc<ThreadSpecificAllocators>,
        schedulers: &Schedulers,
    ) -> (InstanceAllocation, InstanceAllocation) {
        let allocators = Arc::clone(allocators);
        schedulers.run(0, move || {
            // AoffCbf puts the triggers in the lower carrier, which is then abandoned to the
            // pool with `live` in it. mmap places carriers downward on Linux and upward on
            // Darwin, so `live` is allocated second on Linux and first on Darwin.
            #[cfg(not(target_vendor = "apple"))]
            let (first, live) = {
                let first = allocators.alloc(15_500_000).unwrap();
                (first, allocators.alloc(14_000_000).unwrap())
            };
            #[cfg(target_vendor = "apple")]
            let (first, live) = {
                let live = allocators.alloc(14_000_000).unwrap();
                (allocators.alloc(15_500_000).unwrap(), live)
            };
            assert!(live.allocation_id() < first.allocation_id());
            allocators.write(live, 0, b"carrier migration").unwrap();
            let triggers: Vec<_> = (0..100).map(|_| allocators.alloc(4096).unwrap()).collect();
            for trigger in triggers {
                allocators.free(trigger).unwrap();
            }
            similar_asserts::assert_eq!(allocators.pooled_carrier_count(), 1);
            (first, live)
        })
    }

    #[test]
    fn abandoned_carrier_migrates_and_its_header_names_the_owner() {
        let _serial = registration();
        let (allocators, schedulers) = pooling_allocators(3);
        let (first, live) = pooled_carrier(&allocators, &schedulers);
        let owner_allocators = Arc::clone(&allocators);
        let pool_info = schedulers.run(0, move || owner_allocators.info(1).mbcs_pool.unwrap());
        assert_eq!(pool_info.carriers, 1);
        assert_eq!(pool_info.blocks, 1);
        // Instance 0 is thread safe, so it has no carrier pool (erts_alcu_start, `ts`).
        assert!(allocators.info(0).mbcs_pool.is_none());

        let worker_allocators = Arc::clone(&allocators);
        schedulers.run(1, move || {
            let mut bytes = [0; 17];
            let used = get_used_allctr(live.allocation.payload_address());
            similar_asserts::assert_eq!(
                (used.owner(), used.flags()),
                (worker_allocators.instances[1].allctr, CRR_ALCTR_FLG_IN_POOL)
            );
            worker_allocators.read(live, 0, &mut bytes).unwrap();
            similar_asserts::assert_eq!(&bytes, b"carrier migration");
            let next = worker_allocators.alloc(1_500_000).unwrap();
            let triggers: Vec<_> = (0..99)
                .map(|_| worker_allocators.alloc(4096).unwrap())
                .collect();
            similar_asserts::assert_eq!(worker_allocators.pooled_carrier_count(), 0);
            let used = get_used_allctr(live.allocation.payload_address());
            similar_asserts::assert_eq!(
                (used.owner(), used.flags()),
                (worker_allocators.instances[2].allctr, 0)
            );
            advance();
            // Abandoned by another instance: back in the pool, and sent home.
            worker_allocators.free(next).unwrap();
            for trigger in triggers {
                worker_allocators.free(trigger).unwrap();
            }
            similar_asserts::assert_eq!(worker_allocators.pooled_carrier_count(), 1);
            let used = get_used_allctr(live.allocation.payload_address());
            similar_asserts::assert_eq!(
                (used.owner(), used.flags()),
                (
                    worker_allocators.instances[1].allctr,
                    CRR_ALCTR_FLG_IN_POOL | CRR_ALCTR_FLG_HOMECOMING
                )
            );
            worker_allocators.read(live, 0, &mut bytes).unwrap();
            similar_asserts::assert_eq!(&bytes, b"carrier migration");
        });
        similar_asserts::assert_eq!(allocators.pending_deallocations(1), 1);
        similar_asserts::assert_eq!(drain_pool_owner(&schedulers, &allocators, 1), 0);
        similar_asserts::assert_eq!(allocators.pending_deallocations(1), 0);
        let used = get_used_allctr(live.allocation.payload_address());
        similar_asserts::assert_eq!(
            (used.owner(), used.flags()),
            (allocators.instances[1].allctr, CRR_ALCTR_FLG_IN_POOL)
        );
        similar_asserts::assert_eq!(allocators.pooled_carrier_count(), 1);
        let worker = Arc::clone(&allocators);
        let pool_info = schedulers.run(1, move || worker.info(2).mbcs_pool.unwrap());
        similar_asserts::assert_eq!(pool_info.fetch.count, 1);
        similar_asserts::assert_eq!(pool_info.fetch.giga, 0);
        let home = Arc::clone(&allocators);
        schedulers.run(0, move || {
            // The origin frees into its pooled carrier in place; the emptied carrier leaves
            // the pool.
            home.free(live).unwrap();
            similar_asserts::assert_eq!(home.pooled_carrier_count(), 0);
            home.free(first).unwrap();
        });
    }

    #[test]
    fn foreign_free_of_pooled_block_is_queued_on_origin() {
        let _serial = registration();
        let (allocators, schedulers) = pooling_allocators(3);
        let (first, live) = pooled_carrier(&allocators, &schedulers);
        let worker_allocators = Arc::clone(&allocators);
        let queued = schedulers.dispatch(1, move || {
            worker_allocators.free(live).unwrap();
            (
                worker_allocators.pending_deallocations(1),
                worker_allocators.pooled_carrier_count(),
            )
        });
        assert_eq!(
            queued
                .recv_timeout(Duration::from_secs(5))
                .expect("a foreign free must not wait for the origin"),
            (1, 1)
        );
        similar_asserts::assert_eq!(drain_pool_owner(&schedulers, &allocators, 1), 1);
        assert_eq!(allocators.pending_deallocations(1), 0);
        assert_eq!(allocators.pooled_carrier_count(), 0);
        let home = Arc::clone(&allocators);
        schedulers.run(0, move || home.free(first).unwrap());
    }

    #[test]
    fn foreign_free_does_not_fetch_the_pooled_carrier() {
        let _serial = registration();
        let (allocators, schedulers) = pooling_allocators(3);
        let (first, live) = pooled_carrier(&allocators, &schedulers);
        let worker_allocators = Arc::clone(&allocators);
        schedulers.run(1, move || worker_allocators.free(live).unwrap());
        assert_eq!(allocators.pooled_carrier_count(), 1);
        let worker = Arc::clone(&allocators);
        assert_eq!(
            schedulers.run(1, move || worker.info(2).mbcs_pool.unwrap().fetch.count),
            0
        );
        drain_pool_owner(&schedulers, &allocators, 1);
        let home = Arc::clone(&allocators);
        schedulers.run(0, move || home.free(first).unwrap());
    }

    #[test]
    fn homecoming_goes_through_the_origin_queue() {
        let _serial = registration();
        let (allocators, schedulers) = pooling_allocators(3);
        let (first, live) = pooled_carrier(&allocators, &schedulers);
        let worker_allocators = Arc::clone(&allocators);
        let result = schedulers.dispatch(1, move || {
            let next = worker_allocators.alloc(1_500_000).unwrap();
            let triggers: Vec<_> = (0..99)
                .map(|_| worker_allocators.alloc(4096).unwrap())
                .collect();
            advance();
            worker_allocators.free(next).unwrap();
            for trigger in triggers {
                worker_allocators.free(trigger).unwrap();
            }
            let sent_home = (
                worker_allocators.pooled_carrier_count(),
                worker_allocators.pending_deallocations(1),
            );
            worker_allocators.free(live).unwrap();
            (sent_home, worker_allocators.pending_deallocations(1))
        });
        let (sent_home, queued) = result
            .recv_timeout(Duration::from_secs(5))
            .expect("sending a carrier home must not wait for the origin");
        similar_asserts::assert_eq!(sent_home, (1, 1));
        similar_asserts::assert_eq!(queued, 2);
        similar_asserts::assert_eq!(drain_pool_owner(&schedulers, &allocators, 1), 1);
        similar_asserts::assert_eq!(allocators.pending_deallocations(1), 0);
        similar_asserts::assert_eq!(allocators.pooled_carrier_count(), 0);
        let home = Arc::clone(&allocators);
        schedulers.run(0, move || home.free(first).unwrap());
    }

    #[test]
    fn homecoming_notifies_the_origin_owner() {
        let _serial = registration();
        let (allocators, schedulers) = pooling_allocators(3);
        let (first, live) = pooled_carrier(&allocators, &schedulers);
        let home_flags = &ssi::aligned_sched_sleep_info()[1].aux_work;
        home_flags.fetch_and(!ERTS_SSI_AUX_WORK_DD, Ordering::Relaxed);
        let worker_allocators = Arc::clone(&allocators);
        let queued = schedulers.run(1, move || {
            let next = worker_allocators.alloc(1_500_000).unwrap();
            let triggers: Vec<_> = (0..99)
                .map(|_| worker_allocators.alloc(4096).unwrap())
                .collect();
            advance();
            worker_allocators.free(next).unwrap();
            for trigger in triggers {
                worker_allocators.free(trigger).unwrap();
            }
            worker_allocators.pending_deallocations(1)
        });
        similar_asserts::assert_eq!(queued, 1);
        similar_asserts::assert_eq!(
            home_flags.load(Ordering::Relaxed) & ERTS_SSI_AUX_WORK_DD,
            ERTS_SSI_AUX_WORK_DD
        );
        drain_pool_owner(&schedulers, &allocators, 1);
        let home = Arc::clone(&allocators);
        schedulers.run(0, move || {
            home.free(live).unwrap();
            home.free(first).unwrap();
        });
    }

    #[test]
    fn last_block_of_a_carrier_abandoned_again_goes_to_the_origin() {
        let _serial = registration();
        let (allocators, schedulers) = pooling_allocators(3);
        let (first, live) = pooled_carrier(&allocators, &schedulers);
        let worker_allocators = Arc::clone(&allocators);
        let queued = schedulers.run(1, move || {
            let next = worker_allocators.alloc(1_500_000).unwrap();
            let triggers: Vec<_> = (0..99)
                .map(|_| worker_allocators.alloc(4096).unwrap())
                .collect();
            advance();
            for trigger in triggers {
                worker_allocators.free(trigger).unwrap();
            }
            // Instance 2 owns the carrier; freeing `live` abandons it again and sends it home.
            worker_allocators.free(live).unwrap();
            let used = get_used_allctr(next.allocation.payload_address());
            similar_asserts::assert_eq!(
                (used.owner(), used.flags()),
                (
                    worker_allocators.instances[1].allctr,
                    CRR_ALCTR_FLG_IN_POOL | CRR_ALCTR_FLG_HOMECOMING
                )
            );
            // Its last block now belongs to the origin, which gets it through its queue.
            worker_allocators.free(next).unwrap();
            worker_allocators.pending_deallocations(1)
        });
        similar_asserts::assert_eq!(queued, 2, "the homecoming carrier and its last block");
        similar_asserts::assert_eq!(drain_pool_owner(&schedulers, &allocators, 1), 1);
        similar_asserts::assert_eq!(allocators.pending_deallocations(1), 0);
        similar_asserts::assert_eq!(allocators.pooled_carrier_count(), 0);
        let home = Arc::clone(&allocators);
        schedulers.run(0, move || home.free(first).unwrap());
    }

    #[test]
    fn block_queued_on_origin_is_redirected_when_the_carrier_moved_on() {
        let _serial = registration();
        let (allocators, schedulers) = pooling_allocators(4);
        let (first, live) = pooled_carrier(&allocators, &schedulers);
        let freer_allocators = Arc::clone(&allocators);
        schedulers.run(1, move || freer_allocators.free(live).unwrap());
        assert_eq!(allocators.pending_deallocations(1), 1);
        let taker_allocators = Arc::clone(&allocators);
        let next = schedulers.run(2, move || taker_allocators.alloc(1_500_000).unwrap());
        assert_eq!(allocators.pooled_carrier_count(), 0);
        similar_asserts::assert_eq!(drain_pool_owner(&schedulers, &allocators, 1), 0);
        assert_eq!(allocators.pending_deallocations(1), 0);
        assert_eq!(allocators.pending_deallocations(3), 1);
        similar_asserts::assert_eq!(drain_pool_owner(&schedulers, &allocators, 3), 1);
        let taker_allocators = Arc::clone(&allocators);
        schedulers.run(2, move || taker_allocators.free(next).unwrap());
        let home = Arc::clone(&allocators);
        schedulers.run(0, move || home.free(first).unwrap());
    }

    /// Every place that takes an instance lock, with the reason the caller owns the instance.
    #[test]
    fn instance_locks_are_taken_only_by_the_owner_paths() {
        let source = include_str!("instances.rs");
        let production = &source[..source.find("#[cfg(test)]\nmod tests").unwrap()];
        let mut sites = Vec::new();
        let mut current = "";
        for line in production.lines() {
            let line = line.trim_start();
            if let Some(rest) = line
                .strip_prefix("pub fn ")
                .or_else(|| line.strip_prefix("pub(crate) fn "))
                .or_else(|| line.strip_prefix("fn "))
            {
                current = rest.split(['(', '<']).next().unwrap();
            }
            if line.contains(".lock_instance(") {
                sites.push(current);
            }
        }
        similar_asserts::assert_eq!(
            sites,
            [
                "erts_alcu_check_delayed_dealloc",
                "blockscan_step_sweep",
                "alloc_thr_spec_for",
                "realloc_allocation",
                "free_thr_spec",
                "free_thr_pref",
                "drain_deallocations",
                "flush_deallocations",
                "stop",
                "fix_shrink_at",
                "info",
                "read_instance",
                "fix_cpool_free",
                "lock_instance",
            ]
        );
    }

    #[test]
    fn foreign_realloc_moves_block_to_calling_instance() {
        let _serial = registration();
        let allocators = four_instances();
        let (owned_tx, owned_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let owner_allocators = Arc::clone(&allocators);
        let owner = thread::spawn(move || {
            assert_eq!(register_thread(ThreadKind::Scheduler(1)), Ok(1));
            register_current();
            let handle = owner_allocators.alloc(64).unwrap();
            let pattern: Vec<u8> = (0..64).collect();
            owner_allocators.write(handle, 0, &pattern).unwrap();
            owned_tx.send((handle, pattern)).unwrap();
            done_rx.recv().unwrap();
            assert_eq!(owner_allocators.pending_deallocations(1), 1);
            similar_asserts::assert_eq!(drain_with_progress(&owner_allocators, 1, advance), 1);
            assert_eq!(owner_allocators.pending_deallocations(1), 0);
        });
        let (handle, pattern) = owned_rx.recv().unwrap();
        let worker_allocators = Arc::clone(&allocators);
        let moved = thread::spawn(move || {
            assert_eq!(register_thread(ThreadKind::Scheduler(2)), Ok(2));
            let (moved, ptr) = worker_allocators.realloc_with_ptr(handle, 256).unwrap();
            assert_eq!(ptr, worker_allocators.allocation_ptr(moved).unwrap());
            let mut bytes = vec![0; 64];
            worker_allocators.read(moved, 0, &mut bytes).unwrap();
            assert_eq!(bytes, pattern);
            moved
        })
        .join()
        .unwrap();
        assert_eq!(moved.instance(), 2);
        assert_eq!(allocators.pending_deallocations(1), 1);
        done_tx.send(()).unwrap();
        owner.join().unwrap();
        allocators.free(moved).unwrap();
    }

    #[test]
    fn same_instance_realloc_stays_on_the_owner() {
        let _serial = registration();
        let allocators = four_instances();
        let worker_allocators = Arc::clone(&allocators);
        thread::spawn(move || {
            assert_eq!(register_thread(ThreadKind::Scheduler(1)), Ok(1));
            let handle = worker_allocators.alloc(64).unwrap();
            let grown = worker_allocators.realloc(handle, 256).unwrap();
            assert_eq!(grown.instance(), 1);
            assert_eq!(worker_allocators.pending_deallocations(1), 0);
            worker_allocators.free(grown).unwrap();
        })
        .join()
        .unwrap();
    }

    #[test]
    fn read_write_allocation_ptr_do_not_wait_for_owner_instance() {
        let _serial = registration();
        let allocators = four_instances();
        let handle = allocators.alloc(32).unwrap();
        assert_eq!(handle.instance(), 0);
        let guard = allocators.lock_instance(0);
        let (tx, rx) = std::sync::mpsc::channel();
        let worker_allocators = Arc::clone(&allocators);
        let worker = thread::spawn(move || {
            worker_allocators.write(handle, 8, b"pointer only").unwrap();
            let mut bytes = [0; 12];
            worker_allocators.read(handle, 8, &mut bytes).unwrap();
            let ptr = worker_allocators.allocation_ptr(handle).unwrap();
            tx.send((bytes, ptr as usize)).unwrap();
        });
        let (bytes, ptr) = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("pointer-only access must not wait for the owner instance lock");
        drop(guard);
        worker.join().unwrap();
        assert_eq!(&bytes, b"pointer only");
        assert_eq!(ptr, handle.allocation.payload_address());
        assert!(matches!(
            allocators.write(handle, 30, b"abc"),
            Err(AllocError::OutOfBounds)
        ));
        allocators.free(handle).unwrap();
    }
}
