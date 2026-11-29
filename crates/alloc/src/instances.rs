//! Port of erts/emulator/beam/erl_alloc_util.c (allocator instances and delayed frees).

#[cfg(test)]
use crate::alloc_util::CRR_ALCTR_FLG_IN_POOL;
use crate::alloc_util::{
    AllocError, AllocUtil, AllocUtilOptions, Allocation, AllocatorInfo, BLOCK_HEADER, CarrierPool,
    Strategy, get_used_allctr, get_used_allctr_cpool, homecoming_carrier, is_sbc_blk_hdr,
};
use crate::ddq::{DdHead, DdStatus, DdTail, node_info};
use crate::raw::WordView;
use arinsal_erts_process::aux_work_tmo::erts_set_aux_work_timeout;
use arinsal_erts_process::{ERTS_SSI_AUX_WORK_DD, erts_alloc_notify_delayed_dealloc, ssi};
use std::cell::{Cell, RefCell, UnsafeCell};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

/// Scheduler numbers whose thread currently owns the instance of that number.
static CLAIMED: Mutex<BTreeSet<usize>> = Mutex::new(BTreeSet::new());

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
        if !owners.insert(no) {
            return Err(RegisterError::InstanceTaken(no));
        }
        CLAIM.with(|claim| *claim.borrow_mut() = Some(InstanceClaim(no)));
    }
    let scheduler = if matches!(kind, ThreadKind::Scheduler(_)) {
        NORMAL_SCHEDULER_BIT
    } else {
        0
    };
    ALC_IX.with(|current| current.set(ix | scheduler));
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
    ALC_IX.with(|current| current.set(ix));
}

/// The allocator instance index the calling thread registered, 0 for a thread that did not.
///
/// Port of `erts_get_thr_alloc_ix` in erl_alloc.h, OTP-29.1.1. A scheduler reads this once and
/// hands the value down to the `*_at` allocation calls, the way erts passes `esdp->no` instead of
/// looking the scheduler up on every allocation.
#[inline]
pub fn thread_alloc_ix() -> usize {
    ALC_IX.with(Cell::get) & !NORMAL_SCHEDULER_BIT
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
    (
        word & !NORMAL_SCHEDULER_BIT,
        word & NORMAL_SCHEDULER_BIT != 0,
    )
}

/// Set in a normal scheduler's thread word, above any allocator index.
const NORMAL_SCHEDULER_BIT: usize = 1 << 32;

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
pub const FIX_TYPES: usize = 10;

/// Longest free list of one fixed-size type.
///
/// Port of erts/emulator/beam/erl_alloc_util.c (`ERTS_ALCU_FIX_MAX_LIST_SZ`), OTP-29.1.1.
const FIX_MAX_LIST_SIZE: usize = 1000;

/// Free list of one fixed-size type in one instance.
///
/// Port of erts/emulator/beam/erl_alloc_util.h (`ErtsAlcFixList_t`, the `cpool` variant),
/// OTP-29.1.1. erts threads the list through the first word of each free block; the blocks here
/// are named by their allocation, so the list keeps those.
#[derive(Default)]
struct FixList {
    /// `type_size`: set at allocator startup for MINDIRECTION. The older fixed types
    /// infer their size from the first allocation on this instance.
    type_size: usize,
    /// Intrusive `fix->list` head, linked through the first payload word.
    list: usize,
    list_size: usize,
    min_list_size: usize,
    /// `u.cpool.shrink_list`: blocks still to give back to the carriers.
    shrink_list: usize,
    used: usize,
    allocated: usize,
}

/// A request another thread asks the owner of an instance to run.
type OwnerRequest = Box<dyn FnOnce(&ThreadSpecificAllocators, &mut Instance) + Send>;

/// Delayed frees handled per owner-work pass.
///
/// Port of `ERTS_ALCU_DD_OPS_LIM_HIGH` in erl_alloc_util.c, OTP-29.1.1.
const OWNER_WORK_DD_LIMIT: usize = 20;

/// Delayed frees handled by an allocation or free on the owner (`ERTS_ALCU_HANDLE_DD_IN_OP`).
///
/// Port of `ERTS_ALCU_DD_OPS_LIM_LOW` in erl_alloc_util.c, OTP-29.1.1.
const DD_OPS_LIM_LOW: usize = 2;

/// Bit of a queued block's info word where its size starts; below it is its fixed-size type.
const FIX_TYPE_MASK: usize = (1 << 8) - 1;
const FIX_SHRINK: usize = 1 << 8;
const FIX_INFO_SHIFT: usize = 9;

/// The type field of a queued block that is not of a fixed-size type: it goes back to its
/// carrier, not to a fix list (erts `handle_delayed_dealloc` tells the two apart by the
/// `ERTS_ALC_FIX_TYPE` flag of the block's `type` word).
pub(crate) const NOT_FIX: usize = FIX_TYPE_MASK;

/// How long a requester waits for its owner before it asks the owner again.
const OWNER_WAIT_SLICE: Duration = Duration::from_micros(200);

/// Requests other threads queued for an allocator instance.
struct Shared {
    /// Requests other threads queued for the owner (erts `misc_aux_work` jobs), and their count
    /// so the owner tests for work without taking the lock.
    requests: Mutex<std::collections::VecDeque<OwnerRequest>>,
    request_count: AtomicUsize,
}

/// The allocator state of one instance, reachable through a shared reference.
///
/// Port of the `thread_safe` split of `erts_alcu_alloc_thr_pref` and friends (erl_alloc_util.c,
/// OTP-29.1.1): erts creates scheduler instances with `thread_safe = 0`, so their owner touches
/// them without a lock, and creates instance 0 (and the dirty instances) with `thread_safe = 1`.
/// Access follows the same split:
///
/// * instance 0, the dirty instances and every instance of a non thread specific allocator: under
///   [`Slot::lock`];
/// * a scheduler instance: by its owner thread alone, with no lock. The size query can also
///   read a quiescent instance while it holds the [`CLAIMED`] set and the number is absent.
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
    state: OwnerCell,
    allctr: usize,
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
    instances: Vec<Slot>,
    /// Instances `1..=scheduler_instances` belong to scheduler threads and take no lock.
    scheduler_instances: usize,
    shared: Vec<Shared>,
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

    /// Like [`ThreadSpecificAllocators::new_for_type`], with a separate strategy for the shared
    /// instance 0 (`temp_alloc` uses afit on scheduler instances and goodfit on instance 0).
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
                let mut allocator = AllocUtil::new_for_instance(
                    if thread_specific && instance == 0 {
                        global_strategy
                    } else {
                        strategy
                    },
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
        let shared = (0..count)
            .map(|_| Shared {
                requests: Mutex::new(std::collections::VecDeque::new()),
                request_count: AtomicUsize::new(0),
            })
            .collect();
        Self {
            scheduler_instances,
            instances: allocators
                .into_iter()
                .enumerate()
                .map(|(instance, allocator)| {
                    let allctr = allocator.owner_address();
                    let ddq = DdHead::new(allocator.dd_tail());
                    Slot {
                        lock: parking_lot::Mutex::new(()),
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
                .collect(),
            shared,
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

    /// Number of instances, including the shared instance 0.
    pub fn instance_count(&self) -> usize {
        self.instances.len()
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
        let ptr = self.alloc_thr_spec(NOT_FIX, ix, size)?;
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
        let instance = self.instance_for(ix);
        debug_assert_eq!(instance, self.current_instance());
        let mut state = self.lock_instance(instance);
        if self.has_delayed(instance, &state) {
            self.drain_delayed(instance, &mut state)?;
        }
        if !state.fix.is_empty() {
            return fix_cpool_alloc(&mut state, fix_ix, size);
        }
        let blk = state.allocator.alloc_blk(size)?;
        Ok((blk + BLOCK_HEADER) as *mut u64)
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
        self.realloc_allocation(handle.allocation, size)
    }

    /// `erts_realloc(type, ptr, size)`: resizes the block at `payload`, whose owning instance
    /// comes from its carrier, so the caller keeps no handle. `old_size` is the size it was
    /// asked for. The block moves when `size` does not fit in place, so the new address is
    /// returned.
    pub fn realloc_payload(
        &self,
        payload: *mut u64,
        old_size: usize,
        size: usize,
    ) -> Result<*mut u64, AllocError> {
        let allocation = Allocation::from_payload(payload, old_size);
        self.realloc_allocation(allocation, size)
            .map(|(_, ptr)| ptr)
    }

    fn realloc_allocation(
        &self,
        allocation: Allocation,
        size: usize,
    ) -> Result<(InstanceAllocation, *mut u64), AllocError> {
        let (current, pref) = self.get_pref_allctr(thread_alloc_ix());
        let mut state = self.lock_instance(current);
        if self.has_delayed(current, &state) {
            self.drain_delayed(current, &mut state)?;
        }
        // erl_alloc_util.c (realloc_thr_pref): delayed frees can abandon the carrier.
        // Read its owner and claim BUSY only after processing those frees.
        let mut busy = None;
        let used = get_used_allctr_cpool(pref.allctr, allocation.payload_address(), &mut busy);
        let resized = if used == pref.allctr {
            let result = state.allocator.realloc_busy(allocation, size, &mut busy);
            state.allocator.clear_busy_pool_carrier(busy);
            result?
        } else {
            let resized = state.allocator.alloc(size)?;
            drop(state);
            let copy = size.min(allocation.size());
            let source = WordView::new(allocation.payload_address() as *mut u64, copy.div_ceil(8));
            let mut target = WordView::new(resized.payload_address() as *mut u64, copy.div_ceil(8));
            target.bytes_mut()[..copy].copy_from_slice(&source.bytes()[..copy]);
            Self::enqueue_dealloc(
                used,
                current,
                dd_info(NOT_FIX, allocation.size()),
                allocation,
            );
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
    /// Temporary allocations must be freed by the allocating thread. `fix_ix` is the type's
    /// index among the fixed-size types, or the not-fixed value of other types; it alone
    /// selects the fix list, so every block of a fixed-size type freed here must have been
    /// allocated with the type's size.
    ///
    /// The block must be a live allocation of this allocator that the caller owns.
    // Port of erts/emulator/beam/erl_alloc.c (set_au_allocator), OTP-29.1.1.
    #[inline]
    pub(crate) fn free_payload(&self, fix_ix: usize, payload: *mut u64) -> Result<(), AllocError> {
        let allocation = Allocation::from_payload(payload, 0);
        let ix = thread_alloc_ix();
        if self.thread_specific_free {
            self.free_thr_spec(self.instance_for(ix), allocation)
        } else {
            self.free_thr_pref(ix, fix_ix, allocation)
        }
    }

    /// [`ThreadSpecificAllocators::free`] for a caller that already knows its thread's allocator
    /// index (see [`thread_alloc_ix`]).
    ///
    /// `ix` must be the index of the calling thread; a debug build rejects any other value.
    #[inline]
    pub fn free_at(&self, ix: usize, handle: InstanceAllocation) -> Result<(), AllocError> {
        if self.thread_specific_free {
            let instance = self.instance_for(ix);
            assert_eq!(instance, handle.instance, "temporary allocation owner");
            self.free_thr_spec(instance, handle.allocation)
        } else {
            self.free_thr_pref(ix, NOT_FIX, handle.allocation)
        }
    }

    // Port of erts/emulator/beam/erl_alloc_util.c:6194 (erts_alcu_free_thr_spec), OTP-29.1.1.
    #[inline]
    fn free_thr_spec(&self, instance: usize, allocation: Allocation) -> Result<(), AllocError> {
        self.lock_instance(instance).allocator.free(allocation)
    }

    /// Frees `allocation` from the thread with allocator index `ix`: the owner frees it at once
    /// (fixed-size blocks of type `fix_ix` go through its free list), any other thread queues it
    /// for the owner without taking the owner's lock.
    ///
    /// Port of erl_alloc_util.c:6216 (erts_alcu_free_thr_pref) with `get_used_allctr` and, for
    /// a fixed-size type, `fix_cpool_free`, OTP-29.1.1.
    #[inline(always)]
    fn free_thr_pref(
        &self,
        ix: usize,
        fix_ix: usize,
        allocation: Allocation,
    ) -> Result<(), AllocError> {
        let (current, pref) = self.get_pref_allctr(ix);
        debug_assert_eq!(current, self.current_instance());
        let mut busy = None;
        let used = get_used_allctr_cpool(pref.allctr, allocation.payload_address(), &mut busy);
        if used != pref.allctr {
            Self::enqueue_dealloc(
                used,
                current,
                dd_info(fix_ix, allocation.size()),
                allocation,
            );
            return Ok(());
        }
        // ERTS_ALC_TS_PREF_LOCK_IF_USED: only the preferred allocator can need a mutex.
        // Carrier pooling is enabled only on the scheduler-owned, unlocked instances.
        let mut state = self.lock_instance(current);
        if fix_ix == NOT_FIX {
            state.allocator.free_busy(allocation, &mut busy)?;
        } else {
            fix_free_owned(&mut state, fix_ix, 0, allocation, &mut busy)?;
        }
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
    /// erl_alloc_util.c, OTP-29.1.1: update each instance's threshold under its lock or owner.
    pub fn try_set_dyn_sbct(&self, value: usize) -> bool {
        let mut ok = false;
        for instance in 0..self.instances.len() {
            ok |= self.on_owner(instance, move |_, state| {
                state.allocator.try_set_dyn_sbct(value)
            });
        }
        ok
    }

    /// Processes delayed frees of the instances no scheduler owns (instance 0 and the dirty
    /// instances) on the calling thread.
    ///
    /// Port of the aux and dirty threads' `erts_alloc_handle_delayed_dealloc` pass in erl_alloc.c,
    /// OTP-29.1.1. Scheduler instances drain on their owners: see
    /// [`ThreadSpecificAllocators::drain_deallocations`] and
    /// [`ThreadSpecificAllocators::handle_owner_work`].
    pub fn drain_shared_deallocations(&self) -> Result<usize, AllocError> {
        let mut total = 0;
        for instance in 0..self.instances.len() {
            if !self.lock_free(instance) {
                total += self.drain_deallocations(instance)?;
            }
        }
        Ok(total)
    }

    /// Processes the delayed-free queue for one instance, on its owner.
    ///
    /// Port of `erts_alcu_check_delayed_dealloc` run by the owning scheduler, OTP-29.1.1.
    pub fn drain_deallocations(&self, instance: usize) -> Result<usize, AllocError> {
        self.on_owner(instance, move |this, state| {
            let mut count = 0;
            let tail = this.dd_tail(instance);
            loop {
                let mut status = DdStatus::default();
                count += this.drain_limited(instance, state, usize::MAX, Some(&mut status))?;
                if !tail.pending(&state.ddq) || !state.ddq.can_advance(tail) {
                    break;
                }
            }
            Ok(count)
        })
    }

    /// Runs one unbounded delayed-deallocation pass and reports the follow-up work it needs.
    ///
    /// Port of `erts_alcu_check_delayed_dealloc` and `handle_delayed_dealloc` in
    /// erl_alloc_util.c, OTP-29.1.1. The caller must re-arm owner work after thread progress when
    /// `need_thr_progress` is set, using the reported pending epoch when available.
    pub fn flush_deallocations(&self, instance: usize) -> Result<DdStatus, AllocError> {
        self.on_owner(instance, move |this, state| {
            let mut status = DdStatus::default();
            this.drain_limited(instance, state, usize::MAX, Some(&mut status))?;
            Ok(status)
        })
    }

    /// Runs the requests other threads queued for `instance` and up to
    /// [`OWNER_WORK_DD_LIMIT`] delayed frees; the result tells whether frees remain behind the
    /// limit and whether queued blocks wait for thread progress.
    ///
    /// Port of the `ERTS_SSI_AUX_WORK_DD` handler (`erts_alloc_handle_delayed_dealloc`,
    /// erl_alloc.c) and of `erts_alloc_notify_delayed_dealloc`, OTP-29.1.1: the owner calls this
    /// from its aux work and keeps the flag set while queued frees remain. A thread that does
    /// not own a scheduler instance does nothing.
    pub fn handle_owner_work(
        &self,
        instance: usize,
        status: &mut DdStatus,
    ) -> Result<(), AllocError> {
        if self.lock_free(instance) && thread_alloc_ix() != instance {
            return Ok(());
        }
        let mut state = self.lock_instance(instance);
        self.run_requests_on(instance, &mut state);
        self.drain_limited(instance, &mut state, OWNER_WORK_DD_LIMIT, Some(status))?;
        Ok(())
    }

    /// Runs the requests other threads queued for `instance`, without handling delayed frees.
    ///
    /// Does nothing for a scheduler instance the calling thread does not own.
    pub fn run_owner_requests(&self, instance: usize) {
        if self.shared[instance].request_count.load(Ordering::Acquire) == 0
            || (self.lock_free(instance) && thread_alloc_ix() != instance)
        {
            return;
        }
        let mut state = self.lock_instance(instance);
        self.run_requests_on(instance, &mut state);
    }

    fn run_requests_on(&self, instance: usize, state: &mut Instance) {
        let shared = &self.shared[instance];
        while shared.request_count.load(Ordering::Acquire) != 0 {
            let request = shared
                .requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop_front();
            let Some(request) = request else { break };
            shared.request_count.fetch_sub(1, Ordering::AcqRel);
            request(self, state);
        }
    }

    /// Runs a request on the live owner or takes the mutex of a shared instance.
    ///
    /// Port of `request_alloc_info` / `erts_alloc_info` scheduling in erl_alloc.c, OTP-29.1.1.
    fn on_owner<R, F>(&self, instance: usize, work: F) -> R
    where
        F: FnOnce(&Self, &mut Instance) -> R + Send + 'static,
        R: Send + 'static,
    {
        if !self.lock_free(instance) || thread_alloc_ix() == instance {
            let mut state = self.lock_instance(instance);
            return work(self, &mut state);
        }
        let (reply, answer) = mpsc::channel();
        {
            let claims = CLAIMED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                claims.contains(&instance),
                "scheduler allocator owner is not registered"
            );
            let shared = &self.shared[instance];
            shared
                .requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push_back(Box::new(move |this, state| {
                    let _ = reply.send(work(this, state));
                }));
            shared.request_count.fetch_add(1, Ordering::AcqRel);
        }
        let ssi = &ssi::aligned_sched_sleep_info()[instance];
        ssi::set_aux_work_flags_wakeup_nob(ssi, ERTS_SSI_AUX_WORK_DD);
        let own = thread_alloc_ix();
        loop {
            match answer.recv_timeout(OWNER_WAIT_SLICE) {
                Ok(result) => return result,
                Err(RecvTimeoutError::Disconnected) => {
                    panic!("allocator owner request dropped without a result")
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            if own != 0 {
                crate::typed::run_owner_requests(own);
            }
        }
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
        let ptr = self.alloc_thr_spec(fix_ix, ix, size)?;
        let handle = InstanceAllocation::from_payload(self.instance_for(ix), ptr, size);
        Ok((handle, ptr))
    }

    /// Frees a fixed-size payload of type `fix_ix` (`size` bytes, the type size) from the calling
    /// thread: the instance named by the block's carrier puts it on its free list, any other
    /// thread queues it for that instance.
    ///
    /// Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_free_thr_pref, get_used_allctr and
    /// fix_cpool_free), OTP-29.1.1.
    #[inline(always)]
    #[allow(unsafe_code)]
    pub(crate) fn fix_free_payload_at(
        &self,
        fix_ix: usize,
        payload: *mut u64,
        size: usize,
    ) -> Result<(), AllocError> {
        let current = self.instance_for(thread_alloc_ix());
        debug_assert_eq!(current, self.current_instance());
        let used = get_used_allctr(payload as usize);
        if used.owner() != self.instances[current].allctr || used.flags() != 0 {
            return self.free_thr_pref(
                thread_alloc_ix(),
                fix_ix,
                Allocation::from_payload(payload, size),
            );
        }
        let mut state = self.lock_instance(current);
        let fix = state
            .fix
            .get_mut(fix_ix)
            .ok_or(AllocError::InvalidAllocation)?;
        if fix.type_size == 0 {
            return Err(AllocError::InvalidAllocation);
        }
        if fix.type_size != size {
            state
                .allocator
                .free(Allocation::from_payload(payload, size))?;
            return Ok(());
        }
        fix.used = fix.used.wrapping_sub(1);
        if fix.shrink_list == 0 && fix.list_size < FIX_MAX_LIST_SIZE {
            // SAFETY: this owner holds the live, word-aligned fixed-size payload exclusively.
            unsafe { payload.write(fix.list as u64) };
            fix.list = payload as usize;
            fix.list_size += 1;
            sched_fix_shrink(&mut state, true);
            return Ok(());
        }
        let allocation = Allocation::from_payload(payload, size);
        fix.allocated = fix.allocated.wrapping_sub(1);
        state.allocator.free(allocation)?;
        fix_check_shrink(&mut state, fix_ix, &mut None)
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
        self.free_thr_pref(ix, fix_ix, handle.allocation)
    }

    /// One shrink pass over the free lists of the calling thread's instance (allocator index
    /// `ix`), run from the owner's aux work with its fix alloc aux work flags `flgs` (0 flushes
    /// the lists); returns the aux work flags that can continue at once.
    // Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_fix_alloc_shrink), OTP-29.1.1.
    pub fn fix_shrink_at(&self, ix: usize, flgs: u32) -> Result<u32, AllocError> {
        let instance = self.instance_for(ix);
        let mut state = self.lock_instance(instance);
        fix_shrink_owned(&mut state, flgs)
    }

    /// Blocks of fixed-size type `fix_ix` in use and allocated (in use or on the free list) on
    /// `instance` (`erts_alloc_fix_info` `used` and `allocated`).
    pub fn fix_info(&self, instance: usize, fix_ix: usize) -> (usize, usize) {
        self.on_owner(instance, move |_, state| {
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
        self.on_owner(instance, move |_, state| {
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
            .map(|(instance, slot)| {
                if self.lock_free(instance) && thread_alloc_ix() != instance {
                    let claims = CLAIMED
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if !claims.contains(&instance) {
                        return raw::unclaimed_blocks_size(slot, instance, &claims);
                    }
                }
                self.on_owner(instance, |_, state| state.allocator.blocks_size())
            })
            .sum()
    }

    /// Returns allocator information with the shared `{mbcs_pool, ...}` section.
    ///
    /// Gathered on the owner of `instance`; see [`ThreadSpecificAllocators::drain_deallocations`].
    pub fn info(&self, instance: usize) -> AllocatorInfo {
        self.on_owner(instance, |_, state| state.allocator.info())
    }

    #[inline(always)]
    fn drain_delayed(&self, instance: usize, state: &mut Instance) -> Result<(), AllocError> {
        self.drain_limited(instance, state, DD_OPS_LIM_LOW, None)?;
        Ok(())
    }

    /// Whether `instance` has queued frees to look at: blocks of the plain queue, or the
    /// delayed-dealloc queue of fixed-size blocks is not idle (`ddq_check_incoming` has a use).
    #[inline(always)]
    fn has_delayed(&self, instance: usize, state: &Instance) -> bool {
        self.dd_tail(instance).pending(&state.ddq)
    }

    #[inline(always)]
    fn dd_tail(&self, instance: usize) -> &DdTail {
        crate::raw::allctr_delayed(self.instances[instance].allctr).1
    }

    /// Queues a freed block on the instance that owns it, using the block as the queue node, and
    /// wakes the owner when the block went to the end of the queue. `fix_ix` is the block's
    /// fixed-size type, or [`NOT_FIX`].
    ///
    /// Port of `enqueue_dealloc_other_instance` and `erts_alcu_free_thr_pref`
    /// (erl_alloc_util.c, OTP-29.1.1): `cinit` is the difference of the two instance numbers
    /// (`used_allctr->dd.ix - pref_allctr->dd.ix`) that spreads racing enqueuers.
    #[inline(always)]
    fn enqueue_dealloc(owner: usize, current: usize, info: usize, allocation: Allocation) {
        // The block becomes the queue node, its payload holding the `next` and `info` words: a
        // block is never smaller than `min_block_size`, which holds a free-tree node.
        let (instance, tail) = crate::raw::allctr_delayed(owner);
        if tail.enqueue(
            allocation.payload_address(),
            Some(info),
            instance.wrapping_sub(current),
        ) {
            erts_alloc_notify_delayed_dealloc(instance);
        }
    }

    /// Handles up to `limit` queue entries of `instance`; returns the number and the handles of
    /// the blocks freed and what the owner's aux work has left to do.
    ///
    /// Port of `handle_delayed_dealloc` (erl_alloc_util.c, OTP-29.1.1): a block is freed here, or
    /// redirected to the instance that owns its carrier now; a homecoming marker takes the
    /// carrier back. A block of a pooled or homecoming carrier takes the carrier back first.
    /// `status` carries the optional output parameters. Blocks of fixed-size types come from the
    /// instance's `ddq` (`ddq_dequeue`, then `ddq_check_incoming` once the queue runs dry); the
    /// others and the homecoming markers from the plain queue.
    fn drain_limited(
        &self,
        instance: usize,
        state: &mut Instance,
        limit: usize,
        mut status: Option<&mut DdStatus>,
    ) -> Result<usize, AllocError> {
        let mut freed = 0;
        let mut need_thr_progress = false;
        let mut more_work = false;
        let tail = self.dd_tail(instance);
        let mut ops = 0usize;
        let mut have_checked_incoming = false;
        loop {
            ops = ops.saturating_add(1);
            if ops > limit {
                more_work = state.ddq.has_dequeueable();
                if more_work && let Some(status) = status.as_deref_mut() {
                    status.more_work = true;
                }
                break;
            }
            let Some(node) = state.ddq.dequeue(tail) else {
                if have_checked_incoming {
                    break;
                }
                need_thr_progress = state.ddq.check_incoming(tail);
                if need_thr_progress && let Some(status) = status.as_deref_mut() {
                    state.ddq.store_earliest_thr_prgr(status);
                }
                have_checked_incoming = true;
                // `goto dequeue`: the check does not count as an operation.
                ops -= 1;
                continue;
            };
            if let Some(carrier) = homecoming_carrier(node) {
                // A multiblock carrier that previously has been migrated away from us, sent
                // back because it became empty or was inserted into the pool.
                state.allocator.handle_homecoming(carrier);
                continue;
            }
            let info = node_info(node);
            let fix_ix = info & FIX_TYPE_MASK;
            let size = info >> FIX_INFO_SHIFT;
            let allocation = Allocation::from_payload(node as *mut u64, size);
            // erl_alloc_util.c (dealloc_block / handle_delayed_fix_dealloc): an SBC or
            // a block on an instance without carrier migration is already at its owner.
            let mut busy = None;
            if state.allocator.cpool_enabled()
                && !is_sbc_blk_hdr(
                    WordView::new(allocation.id() as *mut u64, 1).as_slice()[0] as usize,
                )
            {
                let pref = state.allocator.owner_address();
                let used = get_used_allctr_cpool(pref, node, &mut busy);
                if used != pref {
                    Self::enqueue_dealloc(used, instance, info, allocation);
                    continue;
                }
            }
            let released = if fix_ix == NOT_FIX {
                state.allocator.free_busy(allocation, &mut busy)
            } else {
                fix_free_owned(state, fix_ix, info & FIX_SHRINK, allocation, &mut busy)
            };
            state.allocator.clear_busy_pool_carrier(busy);
            released?;
            freed += 1;
        }
        if let Some(status) = status.as_deref_mut()
            && !need_thr_progress
            && !more_work
            && state.ddq.check_incoming(tail)
        {
            state.ddq.store_earliest_thr_prgr(status);
        }
        if state.allocator.cpool_enabled() {
            state.allocator.check_pending_dealloc_carrier(status);
        }
        Ok(freed)
    }
}

// Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_start) and erl_alloc.c
// (set_default_fix_alloc_opts, erts_alloc_init), OTP-29.1.1.
fn fix_lists(allocator: &str) -> Vec<FixList> {
    if allocator != "fix_alloc" {
        return Vec::new();
    }
    let mut fix: Vec<_> = (0..FIX_TYPES).map(|_| FixList::default()).collect();
    fix[crate::typed::ErtsAlcType::MINDIRECTION.fix_type_ix()].type_size =
        crate::typed::MAGIC_INDIRECTION_SIZE;
    fix
}

/// A block of fixed-size type `fix_ix` (`size` bytes) for the owner of `state`, taken from the
/// type's free list when the list has one.
///
/// Port of erts/emulator/beam/erl_alloc_util.c (fix_cpool_alloc), OTP-29.1.1.
#[inline(always)]
fn fix_cpool_alloc(
    state: &mut Instance,
    fix_ix: usize,
    size: usize,
) -> Result<*mut u64, AllocError> {
    let fix = state
        .fix
        .get_mut(fix_ix)
        .ok_or(AllocError::InvalidAllocation)?;
    if fix.type_size == 0 {
        fix.type_size = size;
    }
    // erts fixes the size of each type at boot. A process that hosts schedulers of several
    // task types allocates the other sizes outside the list.
    let listed = fix.type_size == size;
    if listed && let Some(payload) = fix_list_pop_payload(fix) {
        fix.min_list_size = fix.min_list_size.min(fix.list_size);
        fix.used = fix.used.wrapping_add(1);
        fix_check_shrink(state, fix_ix, &mut None)?;
        return Ok(payload as *mut u64);
    }
    let allocation = state.allocator.alloc(size)?;
    let payload = state.allocator.payload_address(allocation);
    if listed {
        let fix = &mut state.fix[fix_ix];
        fix.used = fix.used.wrapping_add(1);
        fix.allocated = fix.allocated.wrapping_add(1);
    }
    Ok(payload)
}

/// The owner's half of fix_cpool_free: the block goes on the free list unless the list is full.
///
/// Port of erts/emulator/beam/erl_alloc_util.c (fix_cpool_free), OTP-29.1.1: a block put on a
/// list schedules the aux work timeout that trims the lists (`sched_fix_shrink(allctr, 1)`).
fn fix_free_owned(
    state: &mut Instance,
    fix_ix: usize,
    flags: usize,
    allocation: Allocation,
    busy: &mut Option<crate::raw::CarrierRef>,
) -> Result<(), AllocError> {
    let type_size = state
        .fix
        .get(fix_ix)
        .ok_or(AllocError::InvalidAllocation)?
        .type_size;
    // The size read back from the block header is the payload capacity of its block, which
    // exceeds the type size for a type smaller than the minimum block (erts compares nothing:
    // the free list is selected by the type). Zero is a free that states no size
    // (`erts_free`): there the type alone selects the list, as in erts.
    if allocation.size() != 0 && allocation.size() != state.allocator.payload_capacity(type_size) {
        return state.allocator.free_busy(allocation, busy);
    }
    let fix = &mut state.fix[fix_ix];
    if flags & FIX_SHRINK == 0 {
        fix.used = fix.used.wrapping_sub(1);
    }
    if busy.is_none() && fix.shrink_list == 0 && fix.list_size < FIX_MAX_LIST_SIZE {
        fix_list_push(fix, allocation);
        sched_fix_shrink(state, true);
        return Ok(());
    }
    state.allocator.free_busy(allocation, busy)?;
    fix.allocated = fix.allocated.wrapping_sub(1);
    fix_check_shrink(state, fix_ix, busy)
}

/// Give one listed block back to its carrier while a shrink is pending.
///
/// Port of erts/emulator/beam/erl_alloc_util.c (fix_cpool_check_shrink), OTP-29.1.1.
fn fix_check_shrink(
    state: &mut Instance,
    fix_ix: usize,
    busy: &mut Option<crate::raw::CarrierRef>,
) -> Result<(), AllocError> {
    let fix = &mut state.fix[fix_ix];
    if fix.shrink_list == 0 {
        return Ok(());
    }
    if fix.list_size == 0 {
        fix.shrink_list = 0;
        return Ok(());
    }
    state.allocator.clear_busy_pool_carrier(busy.take());
    let fix = &mut state.fix[fix_ix];
    let allocation = fix_list_pop(fix).expect("nonempty fix list");
    fix.shrink_list -= 1;
    fix.min_list_size = fix.min_list_size.min(fix.list_size);
    if state
        .allocator
        .dealloc_block(allocation, dd_info(fix_ix, allocation.size()) | FIX_SHRINK)?
    {
        fix.allocated = fix.allocated.wrapping_sub(1);
    }
    Ok(())
}

/// The queue info word of a block of fixed-size type `fix_ix` (or [`NOT_FIX`]) and payload
/// `size`, standing for the `type` and `flags` of `ErtsAllctrDDBlock_t`.
#[inline(always)]
fn dd_info(fix_ix: usize, size: usize) -> usize {
    fix_ix | (size << FIX_INFO_SHIFT)
}

/// Links a fixed-size block through the first payload word, as `fix_cpool_free` does.
#[inline(always)]
#[allow(unsafe_code)]
fn fix_list_push(fix: &mut FixList, allocation: Allocation) {
    let payload = allocation.payload_address();
    // SAFETY: the live fixed-size payload is word aligned and has room for the link word.
    unsafe { (payload as *mut u64).write(fix.list as u64) };
    fix.list = payload;
    fix.list_size += 1;
}

/// Pops the intrusive head and rebuilds allocator identity from its block header.
#[inline(always)]
fn fix_list_pop(fix: &mut FixList) -> Option<Allocation> {
    let payload = fix_list_pop_payload(fix)?;
    Some(Allocation::from_payload(payload as *mut u64, fix.type_size))
}

#[inline(always)]
#[allow(unsafe_code)]
fn fix_list_pop_payload(fix: &mut FixList) -> Option<usize> {
    let payload = fix.list;
    if payload == 0 {
        return None;
    }
    // SAFETY: the list head names a live, word-aligned payload whose first word is its next link.
    fix.list = unsafe { (payload as *const u64).read() as usize };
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

/// One shrink pass over the free lists of an instance. `ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM`
/// in `flgs` is the periodic pass that sets the blocks to give back to the fewest the list held
/// since the last pass; `flgs == 0` flushes every list. Returns
/// `ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC` while blocks are still to be given back.
///
/// Port of erts/emulator/beam/erl_alloc_util.c (fix_cpool_alloc_shrink), OTP-29.1.1.
fn fix_shrink_owned(state: &mut Instance, flgs: u32) -> Result<u32, AllocError> {
    let mut all_empty = true;
    let mut res = 0;
    let flush = flgs == 0;
    for fix_ix in 0..state.fix.len() {
        {
            let fix = &mut state.fix[fix_ix];
            if flush {
                fix.shrink_list = fix.list_size;
            } else if flgs & ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM != 0 {
                fix.shrink_list = fix.min_list_size;
                fix.min_list_size = fix.list_size;
            }
        }
        let mut ops = 0;
        while ops < FIX_MAX_SHRINK_OPS || flush {
            ops += 1;
            let fix = &mut state.fix[fix_ix];
            if fix.shrink_list == 0 {
                break;
            }
            let Some(allocation) = fix_list_pop(fix) else {
                fix.shrink_list = 0;
                break;
            };
            fix.shrink_list -= 1;
            if state
                .allocator
                .dealloc_block(allocation, dd_info(fix_ix, allocation.size()) | FIX_SHRINK)?
            {
                fix.allocated = fix.allocated.wrapping_sub(1);
            }
        }
        let fix = &mut state.fix[fix_ix];
        fix.min_list_size = fix.min_list_size.min(fix.list_size);
        if fix.list_size != 0 {
            if fix.shrink_list > 0 {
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
        let slot = &self.instances[instance];
        if self.lock_free(instance) {
            debug_assert!(
                owns_instance(instance),
                "scheduler instance {instance} touched by a thread that does not own it"
            );
            // SAFETY: `instance` is a scheduler instance and the caller is its registered owner
            // (checked above in debug builds; every caller reaches here through the thread's own
            // allocator index or through the owner's aux work). Registration gives an instance
            // one owner at a time, so no other reference to the state exists.
            let state = unsafe { &mut *slot.state.0.get() };
            InstanceGuard { state, _lock: None }
        } else {
            let lock = slot.lock.lock();
            // SAFETY: the instance lock is held, and every other access to a locked instance
            // takes it first.
            let state = unsafe { &mut *slot.state.0.get() };
            InstanceGuard {
                state,
                _lock: Some(lock),
            }
        }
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
    use std::sync::{Arc, Barrier};
    use std::thread;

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

    fn with_live_owners(allocators: &Arc<ThreadSpecificAllocators>, work: impl FnOnce()) {
        let schedulers = Schedulers::new(3);
        let owners: Vec<_> = (1..=3)
            .map(|ix| {
                let (started, registered) = mpsc::channel();
                let (stop, stopping) = mpsc::channel();
                let allocators = Arc::clone(allocators);
                let stopped = schedulers.dispatch(ix - 1, move || {
                    started.send(()).unwrap();
                    loop {
                        allocators
                            .handle_owner_work(ix, &mut DdStatus::default())
                            .unwrap();
                        if !matches!(
                            arinsal_thr_progress::thread_progress_wait(
                                || stopping.recv_timeout(OWNER_WAIT_SLICE)
                            ),
                            Err(RecvTimeoutError::Timeout)
                        ) {
                            break;
                        }
                    }
                    allocators.stop(ix);
                });
                registered.recv().unwrap();
                (stop, stopped)
            })
            .collect();
        work();
        for (stop, stopped) in owners {
            stop.send(()).unwrap();
            stopped.recv().unwrap();
        }
        allocators.stop(0);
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
                allocators.fix_free_payload_at(0, payload, 80).unwrap();
            }
            let cycles = 10_000_000usize;
            let started = std::time::Instant::now();
            for index in 0..cycles {
                let payload = allocators.alloc_thr_spec(0, 1, 80).unwrap();
                std::hint::black_box(payload);
                allocators.fix_free_payload_at(0, payload, 80).unwrap();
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
                        .fix_free_payload_at(0, payload as *mut u64, 80)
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
                allocators.fix_bytes(1, 0)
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
        assert_eq!(used, 0);
        // The free list keeps at most FIX_MAX_LIST_SIZE blocks; the others went back to the carrier.
        assert_eq!(allocated, 80 * FIX_MAX_LIST_SIZE);
        assert_eq!(allocators.pending_deallocations(1), 0);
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
    fn block_stats_and_dyn_sbct_follow_instance_ownership() {
        let _serial = registration();
        let allocators = four_instances();
        with_live_owners(&allocators, || {
            let live = allocators.alloc(1000).unwrap();
            let held = allocators.lock_instance(0);
            let worker_allocators = Arc::clone(&allocators);
            let (started_tx, started_rx) = mpsc::channel();
            let (result_tx, result_rx) = mpsc::channel();
            let worker = thread::spawn(move || {
                started_tx.send(()).unwrap();
                let size = worker_allocators.current_blocks_size();
                let accepted = worker_allocators.try_set_dyn_sbct(8192);
                result_tx.send((size, accepted)).unwrap();
            });
            started_rx.recv().unwrap();
            assert!(result_rx.recv_timeout(Duration::from_millis(20)).is_err());
            drop(held);
            let (size, accepted) = result_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("instance owner did not finish the stats and threshold operations");
            worker.join().unwrap();
            assert!(size >= 1000, "blocks size {size}");
            assert!(accepted);
            allocators.free(live).unwrap();
            similar_asserts::assert_eq!(allocators.current_blocks_size(), 0);
        });
    }

    #[test]
    fn dyn_sbct_applies_to_the_next_allocation_of_every_instance() {
        let _serial = registration();
        let allocators = four_instances();
        with_live_owners(&allocators, || {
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
                similar_asserts::assert_eq!(allocators.info(ix).options.sbct, 8192);
            }
        });
    }

    #[test]
    fn info_and_drain_for_scheduler_instance_run_on_the_owner() {
        let _serial = registration();
        let allocators = four_instances();
        let (ready_sender, ready) = mpsc::channel();
        let (go_sender, go) = mpsc::channel::<()>();
        let (stop_sender, stop) = mpsc::channel::<()>();
        let owner = {
            let allocators = Arc::clone(&allocators);
            thread::spawn(move || {
                assert_eq!(register_thread(ThreadKind::Scheduler(1)), Ok(1));
                register_current();
                let handles: Vec<_> = (0..3).map(|_| allocators.alloc(24).unwrap()).collect();
                ready_sender.send(handles).unwrap();
                go.recv().unwrap();
                while stop.try_recv().is_err() {
                    allocators
                        .handle_owner_work(1, &mut DdStatus::default())
                        .unwrap();
                    arinsal_thr_progress::erts_thr_progress_update();
                    thread::sleep(Duration::from_micros(100));
                }
                allocators.stop(1);
            })
        };
        let handles = ready.recv().unwrap();
        let worker_allocators = Arc::clone(&allocators);
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let info = worker_allocators.info(1);
            sender
                .send((info.instance, info.calls.alloc_calls))
                .unwrap();
        });
        assert!(
            receiver.recv_timeout(Duration::from_millis(300)).is_err(),
            "info answered before the owner ran its work"
        );
        go_sender.send(()).unwrap();
        assert_eq!(receiver.recv_timeout(Duration::from_secs(5)), Ok((1, 3)));

        allocators.free(handles[0]).unwrap();
        allocators.free(handles[1]).unwrap();
        assert!(drain_with_progress(&allocators, 1, || {}) <= 2);
        similar_asserts::assert_eq!(allocators.pending_deallocations(1), 0);
        similar_asserts::assert_eq!(allocators.info(1).mbcs.blocks, 1);
        allocators.free(handles[2]).unwrap();
        drain_with_progress(&allocators, 1, || {});
        stop_sender.send(()).unwrap();
        owner.join().unwrap();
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

    /// Scheduler instance 1 owns `live` in a non-main carrier, then drains 100 free operations so
    /// `check_abandon_carrier` can run after the `alloc_block` counter reset.
    fn pooled_carrier(
        allocators: &Arc<ThreadSpecificAllocators>,
        schedulers: &Schedulers,
    ) -> (InstanceAllocation, InstanceAllocation) {
        let allocators = Arc::clone(allocators);
        schedulers.run(0, move || {
            let first = allocators.alloc(15_500_000).unwrap();
            let live = allocators.alloc(14_000_000).unwrap();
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
                "alloc_thr_spec",
                "realloc_allocation",
                "free_thr_spec",
                "free_thr_pref",
                "handle_owner_work",
                "run_owner_requests",
                "on_owner",
                "stop",
                "fix_free_payload_at",
                "fix_shrink_at",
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
