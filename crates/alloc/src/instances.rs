//! Port of erts/emulator/beam/erl_alloc.c and erl_alloc_util.c (allocator instances and delayed frees).

use crate::alloc_util::StatWord;
use crate::alloc_util::{
    AllctrState, AllocError, AllocUtil, AllocUtilOptions, Allocation, AllocatorInfo, BLOCK_HEADER,
    BlockscanCursor, CarrierPool, FreePagesLook, SBC_BLK_SZ_MASK, Strategy, get_used_allctr_cpool,
    homecoming_carrier, is_sbc_blk_hdr, set_alloc_tag,
};
use crate::ddq::{DdStatus, node_info, set_node_info};
use crate::raw::WordView;
use crate::typed::{ErtsAlcType, allocator_abort};
use arinsal_erts_process::aux_work_tmo::erts_set_aux_work_timeout;
pub use arinsal_erts_process::erl_alloc::ErtsThrAllocData;
use arinsal_erts_process::erts_alloc_notify_delayed_dealloc;
use std::cell::Cell;

/// `ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC`: the fix lists still hold blocks to give back.
// Port of erts/emulator/beam/erl_process.h (ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC_IX), OTP-29.1.1.
pub const ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC: u32 = 1 << 3;
/// `ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM`: the periodic pass that resets the shrink limits.
// Port of erts/emulator/beam/erl_process.h (ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM_IX),
// OTP-29.1.1.
pub const ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM: u32 = 1 << 4;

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

/// Register a scheduler thread and publish its populated scheduler-owned allocator data.
// Port of erts/emulator/beam/erl_alloc.c (erts_alloc_register_scheduler), OTP-29.1.1.
pub fn erts_alloc_register_scheduler(kind: ThreadKind, alloc_data: &'static ErtsThrAllocData) {
    assert!(
        crate::raw::erts_get_thr_alloc_data().is_none(),
        "scheduler startup owns one allocator registration",
    );
    let (schedulers, dirty) = crate::typed::configured();
    let (ix, normal_sched) = match kind {
        ThreadKind::Scheduler(no) => {
            assert!((1..=schedulers).contains(&no), "normal scheduler number");
            (no, true)
        }
        ThreadKind::DirtyCpu(_) | ThreadKind::DirtyIo(_) if dirty == 0 => (0, false),
        ThreadKind::DirtyCpu(no) | ThreadKind::DirtyIo(no) => {
            assert!(no > 0, "dirty scheduler number");
            (schedulers + (no - 1) % dirty + 1, false)
        }
    };
    crate::raw::set_thr_alloc_data(alloc_data, ix, normal_sched);
}

/// Populate and publish the auxiliary thread's allocator data (`awdp->alloc_data`).
// Port of erts/emulator/beam/erl_alloc.c (erts_alloc_register_delayed_dealloc_handler_thread),
// OTP-29.1.1.
pub fn erts_alloc_register_delayed_dealloc_handler_thread(
    alloc_data: &'static ErtsThrAllocData,
    ix: usize,
) {
    debug_assert!(
        ix == 0 || {
            let (normal, dirty) = crate::typed::configured();
            normal < ix && ix <= normal + dirty
        }
    );
    crate::raw::set_thr_alloc_data(alloc_data, ix, true);
}

/// Runs a bounded delayed-deallocation pass across every delayed-dealloc allocator registered in
/// `thr_alloc_data` (`awdp->alloc_data`).
///
/// Port of erts/emulator/beam/erl_alloc.c:1976 (`erts_alloc_handle_delayed_dealloc`), OTP-29.1.1:
/// walks `thr_alloc_data->deallctr[]` (only allocators with `tspec->enabled && tspec->dd`) and
/// calls `erts_alcu_check_delayed_dealloc` on each instance directly.
pub fn erts_alloc_handle_delayed_dealloc(thr_alloc_data: &ErtsThrAllocData) -> DdStatus {
    let mut status = DdStatus::default();
    for allctr in thr_alloc_data.deallctr() {
        if allctr != 0 {
            erts_alcu_check_delayed_dealloc(allctr, &mut status);
        }
    }
    status
}

/// The auxiliary work thread ID, from the allocator's delayed deallocation registration.
// Port of erts/emulator/beam/erl_process.c (get_aux_work_tid), OTP-29.1.1.
#[inline]
pub fn get_aux_work_tid() -> Option<usize> {
    let data = crate::raw::erts_get_thr_alloc_data()?;
    data.is_delayed_dealloc_handler().then(|| data.alc_ix())
}

/// The allocator instance index the calling thread registered, 0 for a thread that did not.
///
/// Port of `erts_get_thr_alloc_ix` in erl_alloc.h, OTP-29.1.1. A scheduler reads this once and
/// hands the value down to the `*_at` allocation calls, the way erts passes `esdp->no` instead of
/// looking the scheduler up on every allocation.
#[inline]
pub fn thread_alloc_ix() -> usize {
    crate::raw::erts_get_thr_alloc_data().map_or(0, ErtsThrAllocData::alc_ix)
}

/// Number of fixed-size allocation types (`ERTS_ALC_NO_FIXED_SIZES`) the port knows.
pub const FIX_TYPES: usize = crate::typed::ALC_NO_FIXED_SIZES;

/// Longest free list of one fixed-size type.
///
/// Port of erts/emulator/beam/erl_alloc_util.c (`ERTS_ALCU_FIX_MAX_LIST_SZ`), OTP-29.1.1.
const FIX_MAX_LIST_SIZE: usize = 1000;

/// One fixed-size type's free list and block counts in one instance.
///
/// Port of erts/emulator/beam/erl_alloc_util.h (`ErtsAlcFixList_t`), OTP-29.1.1. It lives in
/// `allctr->fix`: the owner changes every word, and `erts_alcu_current_size` and
/// `erts_alloc_fix_info` read `type_size`, `allocated` and `used` racily on a scheduler
/// instance. Both modes thread the list through the first word of each free block.
#[derive(Debug, Default)]
pub(crate) struct FixList {
    /// `type_size` from `erts_alloc_init`.
    pub(crate) type_size: StatWord,
    list_size: Cell<usize>,
    /// Intrusive `fix->list` head, linked through the first payload word.
    list: Cell<usize>,
    /// `u.cpool.min_list_size` or `u.nocpool.max_used`.
    list_watermark: Cell<usize>,
    /// `u.cpool.shrink_list` or `u.nocpool.limit`.
    list_limit: Cell<usize>,
    /// `u.cpool.allocated` / `u.nocpool.allocated`: blocks still backed by carrier storage,
    /// including cached blocks.
    pub(crate) allocated: StatWord,
    /// `u.cpool.used` / `u.nocpool.used`: blocks held by callers.
    pub(crate) used: StatWord,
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

/// Exclusive use of one instance's `Allctr_t` by the calling thread.
///
/// Port of the `allctr->thread_safe` split of `erts_alcu_alloc_thr_pref` and friends
/// (erl_alloc_util.c, OTP-29.1.1): erts creates scheduler instances with `thread_safe = 0`, so
/// their owner touches them without a lock, and creates instance 0 (and the dirty instances)
/// with `thread_safe = 1`, used under `allctr->mutex`. The words a size query reads on a foreign
/// instance (`erts_alcu_foreign_size`, `erts_alcu_current_size`) are relaxed atomics, read
/// racily as erts reads them.
struct InstanceGuard {
    allctr: AllocUtil,
    _lock: Option<crate::ethread::EthrMutexGuard<'static>>,
}

impl std::ops::Deref for InstanceGuard {
    type Target = AllctrState;

    #[inline(always)]
    fn deref(&self) -> &AllctrState {
        &self.allctr
    }
}

impl std::ops::DerefMut for InstanceGuard {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut AllctrState {
        self.allctr.state_mut()
    }
}

/// Every owner of a scheduler instance is blocked: thread progress is blocked, as
/// erl_alloc.c erts_allocator_info requires (`ERTS_LC_ASSERT(erts_thr_progress_is_blocking())`),
/// or the crash dump blocked it (erts_thr_progress_fatal_error_block).
fn owner_blocked() -> bool {
    arinsal_thr_progress::erts_thr_progress_is_blocking()
        || arinsal_thr_progress::erl_init::erts_is_crash_dumping()
}

/// Takes the `Allctr_t` at `owner` for the calling thread, locking `allctr->mutex` iff
/// `allctr->thread_safe`; a scheduler instance is only taken by its owner, or by any thread
/// while its owner is blocked ([`owner_blocked`]).
// Port of the `allctr->thread_safe` guard of erl_alloc_util.c (erts_alcu_alloc_thr_pref,
// erts_alcu_check_delayed_dealloc), OTP-29.1.1.
#[inline(always)]
fn lock_allctr(owner: usize) -> InstanceGuard {
    let lock = if crate::raw::allctr_thread_safe(owner) {
        Some(crate::raw::allctr_mutex(owner).lock())
    } else {
        debug_assert!(
            owns_instance(crate::raw::allctr(owner).ix) || owner_blocked(),
            "scheduler instance {} touched by a thread that does not own it",
            crate::raw::allctr(owner).ix
        );
        None
    };
    InstanceGuard {
        allctr: AllocUtil::from_raw(owner),
        _lock: lock,
    }
}

/// Whether the instance has queued frees to look at: blocks of the plain queue, or the
/// delayed-dealloc queue is not idle (`ddq_check_incoming` has a use).
#[inline(always)]
fn has_delayed(allctr: &AllctrState) -> bool {
    allctr.dd_tail().pending(&allctr.ddq_head)
}

/// Port of `ERTS_ALCU_HANDLE_DD_IN_OP` in erl_alloc_util.c:2318, OTP-29.1.1.
#[inline(always)]
fn drain_delayed(allctr: &mut AllctrState) -> bool {
    handle_delayed_dealloc::<true>(allctr, DD_OPS_LIM_LOW, None)
}

/// Port of `erts_alcu_check_delayed_dealloc` in erl_alloc_util.c:2303, OTP-29.1.1.
#[inline(never)]
fn erts_alcu_check_delayed_dealloc(owner: usize, status: &mut DdStatus) {
    let mut allctr = lock_allctr(owner);
    handle_delayed_dealloc::<true>(&mut allctr, OWNER_WORK_DD_LIMIT, Some(status));
}

/// True when the calling thread registered as normal scheduler `instance`, the owner of that
/// scheduler instance.
fn owns_instance(instance: usize) -> bool {
    get_aux_work_tid() == Some(instance)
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

/// `ErtsAllocatorThrSpec_t`: selects the allocator instance preferred by each thread.
// Port of erts/emulator/beam/erl_alloc.h (ErtsAllocatorThrSpec_t), OTP-29.1.1.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct ThreadSpecificAllocators {
    enabled: i32,
    dd: i32,
    aix: i32,
    size: i32,
    /// Address of the `Allctr_t *` array allocated by `start_au_allocator`.
    allctr: usize,
}

impl ThreadSpecificAllocators {
    pub(crate) const EMPTY: Self = Self::descriptor(0, 0, false);

    // Port of erts/emulator/beam/erl_alloc.c (set_au_allocator), OTP-29.1.1.
    pub(crate) const fn descriptor(aix: usize, size: usize, dd: bool) -> Self {
        Self {
            enabled: (size != 0) as i32,
            dd: dd as i32,
            aix: aix as i32,
            size: size as i32,
            allctr: 0,
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled != 0
    }

    pub(crate) fn allctrs(&self) -> &'static [usize] {
        crate::raw::allctr_indices(self.allctr, self.instance_count())
    }

    /// Creates `instance_count` scheduler-local instances.
    /// Call after emulator allocator startup.
    pub fn new(instance_count: usize, strategy: Strategy, options: AllocUtilOptions) -> Self {
        Self::new_for_type(instance_count, strategy, options, "eheap_alloc")
    }

    /// Creates instances tagged with the selected ERTS allocator name.
    /// Call after emulator allocator startup.
    pub fn new_for_type(
        instance_count: usize,
        strategy: Strategy,
        options: AllocUtilOptions,
        allocation_type: &'static str,
    ) -> Self {
        Self::new_with_pool(
            instance_count,
            strategy,
            options,
            allocation_type,
            CarrierPool::of(crate::alloc_util::ERTS_ALC_TEST_CPOOL_IX),
        )
    }

    /// Like [`ThreadSpecificAllocators::new_for_type`], with the carrier pool `cpool`
    /// (`init->cp`: the pool sentinel the scheduler instances share with the other allocators
    /// started on it).
    pub fn new_with_pool(
        instance_count: usize,
        strategy: Strategy,
        options: AllocUtilOptions,
        allocation_type: &'static str,
        cpool: &'static CarrierPool,
    ) -> Self {
        let alloc_no = crate::typed::ALLOCATOR_NAMES
            .iter()
            .position(|&name| name == allocation_type)
            .expect("allocator name")
            + crate::allocator::ERTS_ALC_A_TEMPORARY;
        let mut tspec = Self::descriptor(
            alloc_no,
            instance_count.max(1),
            alloc_no != crate::allocator::ERTS_ALC_A_TEMPORARY,
        );
        let state = crate::raw::allctr_states_alloc(1, allocation_type);
        tspec.start_au_allocator(strategy, options, allocation_type, cpool, state);
        tspec
    }

    // Port of erts/emulator/beam/erl_alloc.c (start_au_allocator), OTP-29.1.1.
    pub(crate) fn start_au_allocator(
        &mut self,
        mut strategy: Strategy,
        options: AllocUtilOptions,
        allocation_type: &'static str,
        cpool: &'static CarrierPool,
        state: usize,
    ) {
        let (count, states) = if self.enabled() {
            let count = self.instance_count();
            let (table, states) = crate::raw::allctr_thr_spec_storage(count, allocation_type);
            self.allctr = table;
            (count, states)
        } else {
            (1, 0)
        };
        if self.enabled() {
            crate::raw::write_allctr_index(self.allctr, 0, state);
            for ix in 1..count {
                crate::raw::write_allctr_index(
                    self.allctr,
                    ix,
                    states + (ix - 1) * crate::raw::ALLCTR_STATE_SIZE,
                );
            }
        }
        let schedulers = self.scheduler_instance_count();
        for ix in 0..count {
            let thread_safe = ix == 0 || ix > schedulers;
            let mut goodfit = Strategy::GoodFit;
            // `init->init.aoff` is shared across instances. Positive thr_spec allocators
            // cannot use afit on the shared instances.
            let astrat = if self.enabled()
                && !self.has_delayed_dealloc()
                && thread_safe
                && strategy == Strategy::Afit
            {
                &mut goodfit
            } else {
                &mut strategy
            };
            let owner = if self.enabled() {
                self.allctr(ix)
            } else {
                state
            };
            let mut allocator = AllocUtil::new_for_instance(
                astrat,
                options,
                allocation_type,
                ix,
                thread_safe,
                (!thread_safe && self.has_delayed_dealloc()).then_some(cpool),
                owner,
            );
            allocator.set_tspec(self.instance_count());
            // Port of erl_alloc_util.c (erts_alcu_start, ix != 0 || init->mmbc0).
            if ix != 0 || allocation_type != "ets_alloc" {
                allocator.initialize_main_carrier();
            }
            if !thread_safe {
                allocator.enable_block_cache();
            }
        }
    }

    /// Instances `1..=n` owned by scheduler threads.
    pub fn scheduler_instance_count(&self) -> usize {
        crate::typed::configured()
            .0
            .min(self.instance_count().saturating_sub(1))
    }

    /// Number of instances, including the shared global instance at index zero.
    pub fn instance_count(&self) -> usize {
        self.size as usize
    }

    /// `tspec->allctr[ix]`: the `Allctr_t` address of instance `ix`, which carrier owner words
    /// (`Carrier_t.allctr`) name.
    // Port of erts/emulator/beam/erl_alloc.h:162-169 (ErtsAllocatorThrSpec_t.allctr),
    // OTP-29.1.1.
    pub fn allctr(&self, ix: usize) -> usize {
        self.allctrs()[ix]
    }

    /// `allctr->cpool.sentinel`: the carrier pool the scheduler instances abandon carriers to
    /// and fetch them from, shared with every allocator started on it.
    // Port of erts/emulator/beam/erl_alloc_util.h (Allctr_t.cpool.sentinel), OTP-29.1.1.
    pub fn cpool(&self) -> &'static CarrierPool {
        crate::raw::allctr(self.allctr(1))
            .cpool
            .expect("allctr->cpool.sentinel")
    }

    /// `allctr->thread_safe` of instance `ix`: false for a scheduler instance, which its owner
    /// uses without taking `allctr->mutex`.
    // Port of erts/emulator/beam/erl_alloc_util.h (Allctr_t.thread_safe), OTP-29.1.1.
    pub fn thread_safe(&self, ix: usize) -> bool {
        crate::raw::allctr_thread_safe(self.allctr(ix))
    }

    /// `allctr->mutex` of instance `ix`, taken by every user of a thread-safe instance.
    // Port of erts/emulator/beam/erl_alloc_util.h (Allctr_t.mutex), OTP-29.1.1.
    pub fn mutex(&self, ix: usize) -> std::pin::Pin<&'static crate::ethread::ErtsMtx> {
        crate::raw::allctr_mutex(self.allctr(ix))
    }

    /// Initialize a yielding blockscan cursor for `instance` without acquiring `instance`'s lock
    /// (immutable `allctr` owner address and `cpool_enabled` flag, matching `blockscan_dispatch`).
    // Port of erts/emulator/beam/erl_alloc_util.c:7453-7465 (`blockscan_dispatch`), OTP-29.1.1.
    pub(crate) fn init_blockscan(owner: usize) -> BlockscanCursor {
        BlockscanCursor::new(owner, crate::raw::allctr_cpool_enabled(owner))
    }

    /// Execute one yielding blockscan sweep tick on `instance`, locking iff `slot.thread_safe`
    /// (`blockscan_lock_helper` / `blockscan_unlock_helper`).
    // Port of erts/emulator/beam/erl_alloc_util.c:7298-7378
    // (`blockscan_lock_helper`, `blockscan_sweep_{cpool,mbcs,sbcs}`), OTP-29.1.1.
    pub(crate) fn blockscan_step_sweep(
        owner: usize,
        f: impl FnOnce(&mut AllocUtil, bool) -> bool,
    ) -> bool {
        let mut guard = lock_allctr(owner);
        f(&mut guard.allctr, crate::raw::allctr_thread_safe(owner))
    }

    /// Whether this allocator uses delayed deallocations (`tspec->enabled && tspec->dd` in
    /// erl_alloc.c:916,1936,1966, OTP-29.1.1): thread-preferred allocators do; `temp_alloc`
    /// (`thr_spec > 0`) and non-thread-specific allocators (`thr_spec == 0`) do not.
    #[inline(always)]
    pub(crate) fn has_delayed_dealloc(&self) -> bool {
        self.dd != 0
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
        let ptr = self.alloc_with_type_at(allocation_type, NOT_FIX, ix, size)?;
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
        self.alloc_with_type_at(ErtsAlcType::UNDEF, fix_ix, ix, size)
    }

    #[inline]
    fn alloc_with_type_at(
        &self,
        allocation_type: ErtsAlcType,
        fix_ix: usize,
        ix: usize,
        size: usize,
    ) -> Result<*mut u64, AllocError> {
        let instance = self.instance_for(ix);
        debug_assert_eq!(instance, self.current_instance());
        let owner = self.allctr(instance);
        if self.has_delayed_dealloc() {
            Self::alcu_alloc::<true>(owner, allocation_type, fix_ix, size)
        } else {
            Self::alcu_alloc::<false>(owner, allocation_type, fix_ix, size)
        }
    }

    // Port of erl_alloc_util.c (erts_alcu_alloc_ts, erts_alcu_alloc_thr_spec,
    // erts_alcu_alloc_thr_pref and do_erts_alcu_alloc), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn alcu_alloc<const THR_PREF: bool>(
        owner: usize,
        allocation_type: ErtsAlcType,
        fix_ix: usize,
        size: usize,
    ) -> Result<*mut u64, AllocError> {
        let mut allctr = lock_allctr(owner);
        if THR_PREF {
            drain_delayed(&mut allctr);
        }
        let mut result = do_erts_alcu_alloc(&mut allctr, allocation_type, fix_ix, size);
        if THR_PREF
            && matches!(result, Err(AllocError::NoSpace | AllocError::Overflow))
            && drain_delayed(&mut allctr)
        {
            std::hint::cold_path();
            result = do_erts_alcu_alloc(&mut allctr, allocation_type, fix_ix, size);
        }
        let ptr = result?;
        let atags = allctr.allctr.atags();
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
        let current = self.current_instance();
        let pref = self.allctr(current);
        if self.has_delayed_dealloc() {
            Self::realloc_allocation::<true>(pref, allocation_type, handle.allocation, size, None)
        } else {
            Self::realloc_allocation::<false>(pref, allocation_type, handle.allocation, size, None)
        }
    }

    /// `erts_realloc(type, ptr, size)`: resizes the block at `payload`, whose owning instance
    /// comes from its carrier, so the caller keeps no handle. Returns the new payload address.
    pub(crate) fn realloc_payload<const THR_PREF: bool, const MOVE: bool>(
        pref: usize,
        allocation_type: ErtsAlcType,
        payload: *mut u64,
        size: usize,
    ) -> Result<*mut u64, AllocError> {
        let allocation = Allocation::from_payload(payload, 0);
        Self::realloc_allocation::<THR_PREF>(pref, allocation_type, allocation, size, Some(MOVE))
            .map(|(_, ptr)| ptr)
    }

    // Port of erl_alloc_util.c (erts_alcu_realloc_ts, erts_alcu_realloc_thr_spec and
    // realloc_thr_pref), OTP-29.1.1.
    fn realloc_allocation<const THR_PREF: bool>(
        pref: usize,
        allocation_type: ErtsAlcType,
        allocation: Allocation,
        size: usize,
        move_block: Option<bool>,
    ) -> Result<(InstanceAllocation, *mut u64), AllocError> {
        let mut state = lock_allctr(pref);
        let current = state.instance_index();
        if THR_PREF {
            drain_delayed(&mut state);
        }
        // `force_move`: `allctr->ramv` selects `erts_alcu_realloc_mv_*` (erl_alloc.c,
        // set_au_allocator), which always moves the block.
        let force_move = move_block.unwrap_or_else(|| state.allctr.ramv());
        // erts_alcu_realloc_mv_ts and erts_alcu_realloc_mv_thr_spec (the `set_au_allocator`
        // choice for a thread-safe or thread-specific allocator) resize in place when the new
        // block cannot be allocated; realloc_thr_pref with `force_move` fails instead.
        let mut retried = false;
        let resized = loop {
            // Delayed frees can abandon the carrier. Resolve it after each pass.
            let mut busy = None;
            let (used, old_size) = if THR_PREF {
                get_used_allctr_cpool(pref, allocation.payload_address(), &mut busy)
            } else {
                (pref, 0)
            };
            if force_move || used != pref {
                match state.alloc(size) {
                    Ok(resized) => {
                        let atags = state.allctr.atags();
                        if atags != 0 {
                            set_alloc_tag(
                                atags,
                                resized.payload_address() as *mut u64,
                                allocation_type,
                            );
                        }
                        let old_size = if THR_PREF {
                            old_size
                        } else {
                            state.allctr.allocation_payload_size(allocation)
                        };
                        let copy = size.min(old_size);
                        if used == pref {
                            crate::raw::copy_payload(
                                allocation.payload_address(),
                                resized.payload_address(),
                                copy,
                            );
                            do_erts_alcu_free(&mut state, allocation_type, allocation, &mut busy);
                            state.clear_busy_pool_carrier(busy);
                        } else {
                            drop(state);
                            crate::raw::copy_payload(
                                allocation.payload_address(),
                                resized.payload_address(),
                                copy,
                            );
                            Self::enqueue_dealloc(used, current, allocation_type, 0, allocation);
                        }
                        break resized;
                    }
                    Err(error) if THR_PREF => return Err(error),
                    Err(_) => {}
                }
            }
            let result = state.allctr.realloc_busy(allocation, size, &mut busy);
            state.clear_busy_pool_carrier(busy);
            if THR_PREF
                && matches!(result, Err(AllocError::NoSpace | AllocError::Overflow))
                && !retried
                && drain_delayed(&mut state)
            {
                retried = true;
                continue;
            }
            let resized = result?;
            let atags = state.allctr.atags();
            if atags != 0 {
                set_alloc_tag(
                    atags,
                    resized.payload_address() as *mut u64,
                    allocation_type,
                );
            }
            break resized;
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
    pub fn free(&self, handle: InstanceAllocation) {
        self.free_at(thread_alloc_ix(), handle);
    }

    /// `erts_free(type, ptr)`: frees the block at `payload`, so the caller keeps no handle.
    /// Temporary allocations must be freed by the allocating thread.
    ///
    /// The block must be a live allocation of this allocator that the caller owns.
    // Port of erts/emulator/beam/erl_alloc.c (set_au_allocator), OTP-29.1.1.
    #[inline(never)]
    pub(crate) fn free_payload_at<const THR_PREF: bool>(
        pref: usize,
        allocation_type: ErtsAlcType,
        payload: *mut u64,
    ) {
        let allocation = Allocation::from_payload(payload, 0);
        if THR_PREF {
            Self::free_thr_pref(pref, allocation_type, allocation);
        } else {
            Self::free_thr_spec(pref, allocation_type, allocation);
        }
    }

    /// [`ThreadSpecificAllocators::free`] for a caller that already knows its thread's allocator
    /// index (see [`thread_alloc_ix`]).
    ///
    /// `ix` must be the index of the calling thread; a debug build rejects any other value.
    #[inline]
    pub fn free_at(&self, ix: usize, handle: InstanceAllocation) {
        self.free_at_for(ix, ErtsAlcType::UNDEF, handle);
    }

    #[inline]
    pub(crate) fn free_at_for(
        &self,
        ix: usize,
        allocation_type: ErtsAlcType,
        handle: InstanceAllocation,
    ) {
        let instance = self.instance_for(ix);
        let pref = self.allctr(instance);
        if !self.has_delayed_dealloc() {
            if instance != handle.instance {
                allocator_abort("Invalid temporary allocation owner");
            }
            Self::free_thr_spec(pref, allocation_type, handle.allocation);
        } else {
            Self::free_thr_pref(pref, allocation_type, handle.allocation);
        }
    }

    // Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_free_ts, erts_alcu_free_thr_spec),
    // OTP-29.1.1. Both already know the instance that owns the block.
    #[inline]
    fn free_thr_spec(owner: usize, allocation_type: ErtsAlcType, allocation: Allocation) {
        let mut state = lock_allctr(owner);
        do_erts_alcu_free(&mut state, allocation_type, allocation, &mut None);
    }

    /// Frees `allocation` from the thread with allocator index `ix`: the owner frees it at once
    /// (fixed-size blocks go through their type's free list), any other thread queues it
    /// for the owner without taking the owner's lock.
    ///
    /// Port of erl_alloc_util.c:6216 (erts_alcu_free_thr_pref) with `get_used_allctr` and, for
    /// a fixed-size type, `fix_cpool_free`, OTP-29.1.1.
    #[inline(always)]
    fn free_thr_pref(pref: usize, allocation_type: ErtsAlcType, allocation: Allocation) {
        let mut busy = None;
        let (used, _) = get_used_allctr_cpool(pref, allocation.payload_address(), &mut busy);
        if used != pref {
            let current = crate::raw::allctr(pref).ix;
            Self::enqueue_dealloc(used, current, allocation_type, 0, allocation);
            return;
        }
        // ERTS_ALC_TS_PREF_LOCK_IF_USED: only the preferred allocator can need a mutex.
        // Carrier pooling is enabled only on the scheduler-owned, unlocked instances.
        let mut state = lock_allctr(pref);
        do_erts_alcu_free(&mut state, allocation_type, allocation, &mut busy);
        state.clear_busy_pool_carrier(busy);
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
    pub fn allocation_ptr(&self, handle: InstanceAllocation) -> *mut u64 {
        handle.allocation.payload_address() as *mut u64
    }

    /// Applies a dynamic `sbct` to every instance; true if any instance accepted it.
    ///
    /// Port of `erts_alloc_set_dyn_param` in erl_alloc.c and `erts_alcu_try_set_dyn_param` in
    /// erl_alloc_util.c, OTP-29.1.1: update each instance's threshold directly.
    pub fn try_set_dyn_sbct(&self, value: usize) -> bool {
        let mut ok = false;
        for &allctr in self.allctrs() {
            ok |= crate::raw::allctr_try_set_dyn_sbct(allctr, value);
        }
        ok
    }

    /// Processes the delayed-free queue for one instance, on its owner.
    ///
    /// Port of `erts_alcu_check_delayed_dealloc` run by the owning scheduler, OTP-29.1.1.
    pub fn drain_deallocations(&self, instance: usize) {
        assert!(!self.lock_free(instance) || owns_instance(instance));
        let mut state = self.lock_instance(instance);
        let tail = state.dd_tail();
        loop {
            let mut status = DdStatus::default();
            handle_delayed_dealloc::<false>(&mut state, 0, Some(&mut status));
            if !tail.pending(&state.ddq_head) || !state.ddq_head.can_advance(tail) {
                break;
            }
        }
    }

    /// Runs one unbounded delayed-deallocation pass and reports the follow-up work it needs.
    ///
    /// Port of `erts_alcu_check_delayed_dealloc` and `handle_delayed_dealloc` in
    /// erl_alloc_util.c, OTP-29.1.1. The caller must re-arm owner work after thread progress when
    /// `need_thr_progress` is set, using the reported pending epoch when available.
    pub fn flush_deallocations(&self, instance: usize) -> DdStatus {
        assert!(!self.lock_free(instance) || owns_instance(instance));
        let mut state = self.lock_instance(instance);
        let mut status = DdStatus::default();
        handle_delayed_dealloc::<false>(&mut state, 0, Some(&mut status));
        status
    }

    /// Runs up to [`OWNER_WORK_DD_LIMIT`] delayed frees for `instance`. The result tells whether frees remain behind the
    /// limit and whether queued blocks wait for thread progress.
    ///
    /// Port of `erts_alcu_check_delayed_dealloc` (erl_alloc_util.c:2303), OTP-29.1.1: the owner
    /// calls this from its aux work and keeps the flag set while queued frees remain. A thread
    /// that does not own a scheduler instance does nothing.
    pub fn handle_owner_work(&self, instance: usize, status: &mut DdStatus) {
        if self.lock_free(instance) && thread_alloc_ix() != instance {
            return;
        }
        erts_alcu_check_delayed_dealloc(self.allctr(instance), status);
    }

    /// [`crate::alloc_util::AllctrState::validate`] of `instance`, on its owner.
    pub fn validate(&self, instance: usize) {
        self.lock_instance(instance).validate();
    }

    /// Stops a standalone instance after the owner has drained delayed deallocations.
    // Port of erl_alloc.c (erts_alc_test, 0xf04), OTP-29.1.1.
    pub fn stop(&self, instance: usize) {
        assert!(!self.lock_free(instance) || owns_instance(instance));
        let mut state = self.lock_instance(instance);
        assert!(!has_delayed(&state));
        if state.fix_shrink_scheduled {
            sched_fix_shrink(&mut state, false);
        }
        state.allctr.stop();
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
        let ptr = self.alloc_with_type_at(allocation_type, fix_ix, ix, size)?;
        let handle = InstanceAllocation::from_payload(self.instance_for(ix), ptr, size);
        Ok((handle, ptr))
    }

    /// Frees a block of fixed-size type `fix_ix` from the thread with allocator index `ix`: the
    /// owning instance puts it on its free list, another thread queues it for the owner.
    ///
    /// Port of erts/emulator/beam/erl_alloc_util.c (fix_cpool_free through
    /// erts_alcu_free_thr_pref and handle_delayed_dealloc), OTP-29.1.1.
    pub fn fix_free_at(&self, ix: usize, fix_ix: usize, handle: InstanceAllocation) {
        Self::free_thr_pref(
            self.allctr(self.instance_for(ix)),
            ErtsAlcType::from_fix_type_ix(fix_ix),
            handle.allocation,
        );
    }

    /// One shrink pass over the free lists of the calling thread's instance (allocator index
    /// `ix`), run from the owner's aux work with its fix alloc aux work flags `flgs` (0 flushes
    /// the lists); returns the aux work flags that can continue at once.
    // Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_fix_alloc_shrink), OTP-29.1.1.
    pub fn fix_shrink_at(&self, ix: usize, flgs: u32) -> u32 {
        Self::fix_shrink(self.allctr(self.instance_for(ix)), flgs)
    }

    pub(crate) fn fix_shrink(owner: usize, flgs: u32) -> u32 {
        let mut state = lock_allctr(owner);
        erts_alcu_fix_alloc_shrink(&mut state, flgs)
    }

    /// Starts a look at the free blocks of the calling thread's instance (allocator index `ix`)
    /// if one is due.
    // Beyond erts (docs/runtime/resident-memory.md).
    pub fn begin_free_pages_look_at(&self, ix: usize) {
        Self::begin_free_pages_look(self.allctr(self.instance_for(ix)));
    }

    /// Goes on with the look of the calling thread's instance (allocator index `ix`) until its
    /// end or until `left`, the work of the step, is used up.
    // Beyond erts (docs/runtime/resident-memory.md).
    pub fn give_back_free_pages_at(&self, ix: usize, left: &mut isize) -> FreePagesLook {
        Self::give_back_free_pages(self.allctr(self.instance_for(ix)), left)
    }

    /// [`AllctrState::begin_free_pages_look`] of the instance at `owner`, on the thread it
    /// belongs to.
    pub(crate) fn begin_free_pages_look(owner: usize) {
        if !crate::raw::allctr_thread_safe(owner) {
            lock_allctr(owner).begin_free_pages_look();
        }
    }

    /// [`AllctrState::give_back_free_pages`] of the instance at `owner`, on the thread it
    /// belongs to.
    pub(crate) fn give_back_free_pages(owner: usize, left: &mut isize) -> FreePagesLook {
        if crate::raw::allctr_thread_safe(owner) {
            return FreePagesLook::Done;
        }
        lock_allctr(owner).give_back_free_pages(left)
    }

    /// Blocks of fixed-size type `fix_ix` in use and allocated (in use or on the free list) on
    /// `instance` (`erts_alloc_fix_info` `used` and `allocated`), read racily on a scheduler
    /// instance as erts reads it.
    pub fn fix_info(&self, instance: usize, fix_ix: usize) -> (usize, usize) {
        Self::read_fix(self.allctr(instance), fix_ix, |fix| {
            (fix.used.get(), fix.allocated.get())
        })
    }

    /// Bytes of fixed-size type `fix_ix` allocated and in use on `instance`: the block counts of
    /// [`ThreadSpecificAllocators::fix_info`] times the type size, as `sz_info_fix` reports them.
    // Port of erts/emulator/beam/erl_alloc_util.c:4897 (sz_info_fix), OTP-29.1.1.
    pub fn fix_bytes(&self, instance: usize, fix_ix: usize) -> (usize, usize) {
        Self::fix_type_bytes(self.allctr(instance), fix_ix)
    }

    pub(crate) fn fix_type_bytes(owner: usize, fix_ix: usize) -> (usize, usize) {
        Self::read_fix(owner, fix_ix, |fix| {
            let type_size = fix.type_size.get();
            (
                type_size.wrapping_mul(fix.allocated.get()),
                type_size.wrapping_mul(fix.used.get()),
            )
        })
    }

    /// Reads `allctr->fix[fix_ix]` of `instance` under `allctr->mutex` when the instance is
    /// thread safe, as `erts_alcu_current_size` does.
    // Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_current_size), OTP-29.1.1.
    pub(crate) fn read_fix(
        owner: usize,
        fix_ix: usize,
        read: impl FnOnce(&FixList) -> (usize, usize),
    ) -> (usize, usize) {
        let _lock =
            crate::raw::allctr_thread_safe(owner).then(|| crate::raw::allctr_mutex(owner).lock());
        crate::raw::allctr_fix(owner)
            .get(fix_ix)
            .map_or((0, 0), read)
    }

    /// Returns the allocator instance of the calling thread: the one it registered, else 0.
    ///
    /// Port of `erts_get_thr_alloc_ix` in erl_alloc.h, OTP-29.1.1. A registered number beyond this
    /// allocator's instance count also maps to 0.
    #[inline]
    pub fn current_instance(&self) -> usize {
        self.instance_for(thread_alloc_ix())
    }

    /// The instance a thread with allocator index `ix` allocates on.
    #[inline(always)]
    pub(crate) fn instance_for(&self, ix: usize) -> usize {
        if ix < self.instance_count() { ix } else { 0 }
    }

    /// Bytes of blocks of allocator number `alloc_no` in this allocator's instances, from the
    /// last instance down as `alcu_size` visits `tspec->allctr[i]`: `erts_alcu_current_size` on
    /// the allocator's own instances, `erts_alcu_foreign_size` on another's. Thread-safe
    /// instances are read under their mutex, scheduler-local ones on their owner or while it
    /// is stopped.
    // Port of erts/emulator/beam/erl_alloc.c (alcu_size) and erl_alloc_util.c
    // (erts_alcu_foreign_size, erts_alcu_current_size), OTP-29.1.1.
    pub(crate) fn alcu_blocks_size(&self, alloc_no: usize) -> usize {
        self.allctrs()
            .iter()
            .rev()
            .map(|&allctr| crate::alloc_util::erts_alcu_foreign_size(allctr, alloc_no).blocks)
            .sum()
    }

    /// `allctr[ix]->largest_mbc_size`, fixed at start.
    pub(crate) fn largest_mbc_size(&self, ix: usize) -> usize {
        crate::raw::allctr(self.allctr(ix)).largest_mbc_size
    }

    /// Returns allocator information with the shared `{mbcs_pool, ...}` section.
    ///
    /// Gathered on the owner of `instance` (see
    /// [`ThreadSpecificAllocators::drain_deallocations`]), or on any thread while thread
    /// progress is blocked, as erl_alloc.c erts_allocator_info reads every instance for the
    /// crash dump and `system_info(info)`: the owner is then blocked and does not touch it.
    // Port of erts/emulator/beam/erl_alloc.c (erts_allocator_info:
    // ERTS_LC_ASSERT(erts_thr_progress_is_blocking())), OTP-29.1.1.
    pub fn info(&self, instance: usize, begin_max_period: bool) -> AllocatorInfo {
        Self::alcu_info(self.allctr(instance), begin_max_period)
    }

    pub(crate) fn alcu_info(owner: usize, begin_max_period: bool) -> AllocatorInfo {
        let allctr = crate::raw::allctr(owner);
        assert!(allctr.thread_safe || owns_instance(allctr.ix) || owner_blocked());
        lock_allctr(owner).info(begin_max_period)
    }

    /// `erts_alcu_info_options` of instance `instance`, under its mutex when thread safe.
    // Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_info_options), OTP-29.1.1.
    pub fn info_options(&self, instance: usize) -> crate::alloc_util::AlcuInfoOptions {
        Self::alcu_info_options(self.allctr(instance))
    }

    pub(crate) fn alcu_info_options(owner: usize) -> crate::alloc_util::AlcuInfoOptions {
        let allctr = crate::raw::allctr(owner);
        assert!(allctr.thread_safe || owns_instance(allctr.ix));
        lock_allctr(owner).info_options()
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

/// Handles up to `ops_limit` queue entries (when `USE_LIMIT`) of `allctr`, reports whether it
/// handled any entries, and updates `status` with follow-up aux work.
///
/// Port of `handle_delayed_dealloc` (erl_alloc_util.c:2074, OTP-29.1.1): a block is freed here, or
/// redirected to the instance that owns its carrier now; a homecoming marker takes the carrier
/// back. Fixed-size frees, ordinary frees and homecoming markers are taken from the same queue.
#[inline(always)]
fn handle_delayed_dealloc<const USE_LIMIT: bool>(
    allctr: &mut AllctrState,
    ops_limit: usize,
    mut status: Option<&mut DdStatus>,
) -> bool {
    let tail = allctr.dd_tail();
    let mut handled = false;
    let mut need_thr_prgr = false;
    let mut need_mr_wrk = false;
    let mut have_checked_incoming = false;
    let mut ops = 0usize;
    'outer: loop {
        if USE_LIMIT {
            ops += 1;
            if ops > ops_limit {
                if allctr.ddq_head.has_dequeueable() {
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
            if let Some(node) = allctr.ddq_head.dequeue(tail) {
                break node;
            }
            if have_checked_incoming {
                break 'outer;
            }
            need_thr_prgr = allctr.ddq_head.check_incoming(tail);
            if need_thr_prgr && let Some(status) = status.as_deref_mut() {
                allctr.ddq_head.store_earliest_thr_prgr(status);
            }
            have_checked_incoming = true;
        };
        handled = true;
        if let Some(carrier) = homecoming_carrier(node) {
            // A multiblock carrier that previously has been migrated away from us, sent
            // back because it became empty or was inserted into the pool.
            allctr.handle_homecoming(carrier);
            continue;
        }
        let (allocation_type, flags) = node_info(node);
        let flags = flags | DEALLOC_FLG_REDIRECTED;
        let allocation = Allocation::from_payload(node as *mut u64, 0);
        allctr.inc_free_calls();
        if allocation_type.fix_type_ix() == NOT_FIX {
            allctr.dealloc_block(allocation, allocation_type, flags, None);
        } else {
            handle_delayed_fix_dealloc(allctr, allocation_type, flags, allocation);
        }
    }
    if let Some(status) = status.as_deref_mut()
        && !(need_thr_prgr || need_mr_wrk)
    {
        need_thr_prgr = allctr.ddq_head.check_incoming(tail);
        if need_thr_prgr {
            allctr.ddq_head.store_earliest_thr_prgr(status);
        }
    }
    if allctr.cpool_enabled() {
        allctr.check_pending_dealloc_carrier(status);
    }
    handled
}

// Port of erts/emulator/beam/erl_alloc_util.c (do_erts_alcu_alloc), OTP-29.1.1.
#[inline(always)]
fn do_erts_alcu_alloc(
    allctr: &mut AllctrState,
    allocation_type: ErtsAlcType,
    fix_ix: usize,
    size: usize,
) -> Result<*mut u64, AllocError> {
    if size > SBC_BLK_SZ_MASK {
        std::hint::cold_path();
        return Err(AllocError::Overflow);
    }
    allctr.inc_alloc_calls();
    let fix = crate::raw::allctr_fix(allctr.owner_address());
    if fix.is_empty() {
        return allctr
            .alloc_block(size)
            .map(|blk| (blk + BLOCK_HEADER) as *mut u64);
    }
    let fix_ix = if fix_ix == NOT_FIX {
        allocation_type.fix_type_ix()
    } else {
        fix_ix
    };
    let fix = allctr_fix(allctr.owner_address(), fix_ix);
    debug_assert_eq!(fix.type_size.get(), size, "{allocation_type:?} block size");
    if allctr.cpool_enabled() {
        fix_cpool_alloc(allctr, fix_ix, fix, size)
    } else {
        fix_nocpool_alloc(allctr, fix, size)
    }
}

// Port of erl_alloc_util.c (handle_delayed_fix_dealloc), OTP-29.1.1.
fn handle_delayed_fix_dealloc(
    allctr: &mut AllctrState,
    allocation_type: ErtsAlcType,
    flags: u32,
    allocation: Allocation,
) {
    let fix_ix = allocation_type.fix_type_ix();
    if !allctr.cpool_enabled() {
        fix_nocpool_free(allctr, fix_ix, allocation);
        return;
    }
    let mut busy = None;
    let header = WordView::new(allocation.id() as *mut u64, 1)
        .atomic_load(0, std::sync::atomic::Ordering::Relaxed)
        .expect("live block header") as usize;
    if !is_sbc_blk_hdr(header) {
        let pref = allctr.owner_address();
        let (used, _) = get_used_allctr_cpool(pref, allocation.payload_address(), &mut busy);
        if used != pref {
            debug_assert!(busy.is_none());
            allctr.dec_free_calls();
            ThreadSpecificAllocators::enqueue_dealloc(
                used,
                allctr.instance_index(),
                allocation_type,
                flags,
                allocation,
            );
            return;
        }
    }
    fix_cpool_free(allctr, fix_ix, flags, allocation, &mut busy);
    allctr.clear_busy_pool_carrier(busy);
}

/// `allctr->fix` of a `fix_alloc` instance, with the `type_size` of `erts_alloc_init`; no fix
/// lists (erts' null) on any other allocator.
// Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_start) and erl_alloc.c
// (start_au_allocator, set_default_fix_alloc_opts, erts_alloc_init), OTP-29.1.1.
pub(crate) fn fix_lists(allocator: &str) -> Box<[FixList]> {
    if allocator != "fix_alloc" {
        return Box::default();
    }
    crate::typed::FIX_TYPE_SIZES
        .iter()
        .map(|&type_size| {
            let fix = FixList::default();
            fix.type_size.set(type_size);
            fix
        })
        .collect()
}

/// `allctr->fix[fix_ix]` of the instance `allctr`.
#[inline(always)]
fn allctr_fix(owner: usize, fix_ix: usize) -> &'static FixList {
    crate::raw::allctr_fix(owner)
        .get(fix_ix)
        .unwrap_or_else(|| allocator_abort("Invalid fixed-size allocation type"))
}

// Port of erts/emulator/beam/erl_alloc_util.c (do_erts_alcu_free), OTP-29.1.1.
#[inline(always)]
fn do_erts_alcu_free(
    allctr: &mut AllctrState,
    allocation_type: ErtsAlcType,
    allocation: Allocation,
    busy: &mut Option<crate::raw::CarrierRef>,
) {
    let fix_ix = allocation_type.fix_type_ix();
    allctr.inc_free_calls();
    if fix_ix == NOT_FIX {
        allctr.free_block_for_type(allocation, allocation_type, busy);
    } else if allctr.cpool_enabled() {
        fix_cpool_free(allctr, fix_ix, 0, allocation, busy);
    } else {
        fix_nocpool_free(allctr, fix_ix, allocation);
    }
}

// Port of erts/emulator/beam/erl_alloc_util.c (fix_cpool_alloc), OTP-29.1.1.
#[inline(always)]
fn fix_cpool_alloc(
    allctr: &mut AllctrState,
    fix_ix: usize,
    fix: &FixList,
    size: usize,
) -> Result<*mut u64, AllocError> {
    if let Some(payload) = fix_list_pop_payload(fix) {
        fix.list_watermark
            .set(fix.list_watermark.get().min(fix.list_size.get()));
        fix.used.add(1);
        fix_cpool_check_shrink(allctr, fix_ix, fix, None);
        return Ok(payload as *mut u64);
    }
    let blk = allctr.alloc_block(size)?;
    fix.used.add(1);
    fix.allocated.add(1);
    Ok((blk + BLOCK_HEADER) as *mut u64)
}

// Port of erts/emulator/beam/erl_alloc_util.c (fix_nocpool_alloc), OTP-29.1.1.
#[inline]
fn fix_nocpool_alloc(
    allctr: &mut AllctrState,
    fix: &FixList,
    size: usize,
) -> Result<*mut u64, AllocError> {
    fix.used.add(1);
    if let Some(payload) = fix_list_pop_payload(fix) {
        if fix.allocated.get() > fix.list_limit.get()
            && let Some(block) = fix_list_pop(fix)
        {
            allctr.free_block(block, &mut None);
            fix.allocated.sub(1);
        }
        return Ok(payload as *mut u64);
    }
    fix.list_limit.set(fix.list_limit.get().max(fix.used.get()));
    fix.list_watermark
        .set(fix.list_watermark.get().max(fix.used.get()));
    fix.allocated.add(1);
    match allctr.alloc_block(size) {
        Ok(blk) => Ok((blk + BLOCK_HEADER) as *mut u64),
        Err(error) => {
            fix.allocated.sub(1);
            fix.used.sub(1);
            Err(error)
        }
    }
}

// Port of erts/emulator/beam/erl_alloc_util.c (fix_cpool_free), OTP-29.1.1.
#[inline]
fn fix_cpool_free(
    allctr: &mut AllctrState,
    fix_ix: usize,
    flags: u32,
    allocation: Allocation,
    busy: &mut Option<crate::raw::CarrierRef>,
) {
    // If this isn't a fix allocator, update the fix list of the neighboring fix_alloc instance
    // to keep the statistics consistent.
    let owner = allctr.owner_address();
    let local = !crate::raw::allctr_fix(owner).is_empty();
    let fix_owner = if local {
        owner
    } else {
        let tspec = crate::raw::allctr_thr_spec(crate::allocator::ERTS_ALC_A_FIXED_SIZE);
        let fix_allctr = tspec.allctr(thread_alloc_ix());
        debug_assert!(!crate::raw::allctr_thread_safe(fix_allctr));
        debug_assert!(crate::raw::allctr_cpool_enabled(fix_allctr));
        fix_allctr
    };
    let fix = allctr_fix(fix_owner, fix_ix);
    if flags & FIX_SHRINK == 0 {
        fix.used.sub(1);
    }
    if local
        && busy.is_none()
        && fix.list_limit.get() == 0
        && fix.list_size.get() < FIX_MAX_LIST_SIZE
    {
        fix_list_push(fix, allocation);
        sched_fix_shrink(allctr, true);
        return;
    }
    allctr.free_block_for_type(allocation, ErtsAlcType::from_fix_type_ix(fix_ix), busy);
    fix.allocated.sub(1);
    fix_cpool_check_shrink(allctr, fix_ix, fix, Some(busy));
}

// Port of erts/emulator/beam/erl_alloc_util.c (fix_nocpool_free), OTP-29.1.1.
#[inline]
fn fix_nocpool_free(allctr: &mut AllctrState, fix_ix: usize, mut allocation: Allocation) {
    let fix = allctr_fix(allctr.owner_address(), fix_ix);
    fix.used.sub(1);
    if fix.allocated.get() < fix.list_limit.get() && fix.list_size.get() < FIX_MAX_LIST_SIZE {
        fix_list_push(fix, allocation);
        sched_fix_shrink(allctr, true);
        return;
    }
    fix.allocated.sub(1);
    if fix.list.get() != 0 && fix.allocated.get() > fix.list_limit.get() {
        allctr.free_block(allocation, &mut None);
        allocation = fix_list_pop(fix).expect("nonempty fix list");
        fix.allocated.sub(1);
    }
    allctr.free_block(allocation, &mut None);
}

/// Give one listed block back to its carrier while a shrink is pending.
///
/// Port of erts/emulator/beam/erl_alloc_util.c (fix_cpool_check_shrink), OTP-29.1.1.
#[inline(always)]
fn fix_cpool_check_shrink(
    allctr: &mut AllctrState,
    fix_ix: usize,
    fix: &FixList,
    busy: Option<&mut Option<crate::raw::CarrierRef>>,
) {
    if fix.list_limit.get() == 0 {
        return;
    }
    if fix.list_size.get() == 0 {
        fix.list_limit.set(0);
        return;
    }
    if let Some(busy) = busy {
        allctr.clear_busy_pool_carrier(busy.take());
    }
    fix.list_limit.set(fix.list_limit.get() - 1);
    let allocation = fix_list_pop(fix).expect("nonempty fix list");
    fix.list_watermark
        .set(fix.list_watermark.get().min(fix.list_size.get()));
    allctr.dealloc_block(
        allocation,
        ErtsAlcType::from_fix_type_ix(fix_ix),
        FIX_SHRINK,
        Some(fix),
    );
}

/// Links a fixed-size block through the first payload word, as `fix_cpool_free` does.
#[inline(always)]
fn fix_list_push(fix: &FixList, allocation: Allocation) {
    let payload = allocation.payload_address();
    WordView::new(payload as *mut u64, 1).write_word(0, fix.list.get() as u64);
    fix.list.set(payload);
    fix.list_size.set(fix.list_size.get() + 1);
}

/// Pops the intrusive head and rebuilds allocator identity from its block header.
#[inline(always)]
fn fix_list_pop(fix: &FixList) -> Option<Allocation> {
    let payload = fix_list_pop_payload(fix)?;
    Some(Allocation::from_payload(payload as *mut u64, 0))
}

#[inline(always)]
fn fix_list_pop_payload(fix: &FixList) -> Option<usize> {
    let payload = fix.list.get();
    if payload == 0 {
        return None;
    }
    fix.list.set(
        WordView::new(payload as *mut u64, 1)
            .read_word(0)
            .expect("fix list link") as usize,
    );
    fix.list_size.set(fix.list_size.get() - 1);
    Some(payload)
}

/// Most blocks one shrink pass gives back per list.
///
/// Port of erts/emulator/beam/erl_alloc_util.c (`ERTS_ALC_FIX_MAX_SHRINK_OPS`), OTP-29.1.1.
const FIX_MAX_SHRINK_OPS: usize = 30;

/// Turns the aux work timeout of this instance's fix shrink on or off.
///
/// Port of erts/emulator/beam/erl_alloc_util.c (sched_fix_shrink), OTP-29.1.1.
fn sched_fix_shrink(allctr: &mut AllctrState, on: bool) {
    if on == allctr.fix_shrink_scheduled {
        return;
    }
    allctr.fix_shrink_scheduled = on;
    erts_set_aux_work_timeout(
        allctr.instance_index(),
        ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM | ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC,
        on,
    );
}

// Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_fix_alloc_shrink), OTP-29.1.1.
fn erts_alcu_fix_alloc_shrink(allctr: &mut AllctrState, flgs: u32) -> u32 {
    if allctr.cpool_enabled() {
        fix_cpool_alloc_shrink(allctr, flgs)
    } else {
        fix_nocpool_alloc_shrink(allctr, flgs)
    }
}

// Port of erts/emulator/beam/erl_alloc_util.c (fix_cpool_alloc_shrink), OTP-29.1.1.
fn fix_cpool_alloc_shrink(allctr: &mut AllctrState, flgs: u32) -> u32 {
    let mut all_empty = true;
    let mut res = 0;
    let flush = flgs == 0;
    for (fix_ix, fix) in crate::raw::allctr_fix(allctr.owner_address())
        .iter()
        .enumerate()
    {
        if flush {
            fix.list_limit.set(fix.list_size.get());
        } else if flgs & ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM != 0 {
            fix.list_limit.set(fix.list_watermark.get());
            fix.list_watermark.set(fix.list_size.get());
        }
        let mut ops = 0;
        while ops < FIX_MAX_SHRINK_OPS || flush {
            ops += 1;
            if fix.list_limit.get() == 0 {
                break;
            }
            let Some(allocation) = fix_list_pop(fix) else {
                fix.list_limit.set(0);
                break;
            };
            fix.list_limit.set(fix.list_limit.get() - 1);
            allctr.dealloc_block(
                allocation,
                ErtsAlcType::from_fix_type_ix(fix_ix),
                FIX_SHRINK,
                Some(fix),
            );
        }
        fix.list_watermark
            .set(fix.list_watermark.get().min(fix.list_size.get()));
        if fix.list_size.get() != 0 {
            if fix.list_limit.get() > 0 {
                res |= ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC;
            }
            all_empty = false;
        }
    }
    if all_empty {
        sched_fix_shrink(allctr, false);
    }
    res
}

// Port of erts/emulator/beam/erl_alloc_util.c (fix_nocpool_alloc_shrink), OTP-29.1.1.
fn fix_nocpool_alloc_shrink(allctr: &mut AllctrState, flgs: u32) -> u32 {
    let mut all_empty = true;
    let mut res = 0;
    let flush = flgs == 0;
    for (fix_ix, fix) in crate::raw::allctr_fix(allctr.owner_address())
        .iter()
        .enumerate()
    {
        if flgs & ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM != 0 {
            fix.list_limit
                .set(fix.list_watermark.get().max(fix.used.get()));
            fix.list_watermark.set(fix.used.get());
        }
        if flush {
            fix.list_limit.set(0);
            fix.list_watermark.set(fix.used.get());
        }
        let mut ops = 0;
        while ops < FIX_MAX_SHRINK_OPS || flush {
            ops += 1;
            if !flush && fix.list_limit.get() >= fix.allocated.get() {
                break;
            }
            let Some(allocation) = fix_list_pop(fix) else {
                break;
            };
            allctr.dealloc_block(allocation, ErtsAlcType::from_fix_type_ix(fix_ix), 0, None);
            fix.allocated.sub(1);
        }
        if fix.list_size.get() != 0 {
            if fix.list_limit.get() < fix.allocated.get() {
                res |= ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC;
            }
            all_empty = false;
        }
    }
    if all_empty {
        sched_fix_shrink(allctr, false);
    }
    res
}

impl ThreadSpecificAllocators {
    /// Whether `instance` is a scheduler instance, which its owner uses without a lock.
    #[inline(always)]
    fn lock_free(&self, instance: usize) -> bool {
        !self.thread_safe(instance)
    }

    /// Takes the instance for the calling thread, which must be its owner when it is a scheduler
    /// instance and takes the instance lock otherwise.
    ///
    /// Port of the `thread_safe` branch of `erts_alcu_alloc_thr_pref` (erl_alloc_util.c,
    /// OTP-29.1.1): `ERTS_ALCU_FLG_THREAD_SAFE` allocators lock, scheduler instances do not.
    #[inline(always)]
    fn lock_instance(&self, instance: usize) -> InstanceGuard {
        lock_allctr(self.allctr(instance))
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
