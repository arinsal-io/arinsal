//! Intrusive per-priority lists and the published migration path block.
//!
//! Port of erts/emulator/beam/erl_process.h (`ErtsRunPrioQueue` { first, last } and
//! `Process.next`, a singly linked list) and erl_process.c (`enqueue_process_internal`, `dequeue_process`,
//! `unqueue_process`, the `ERTS_PSFLG_PROXY` entries made by `active_sys_enqueue`), OTP-29.1.1.
//!
//! Each node is a `Process *`. A proxy is a partially initialized Process
//! allocation that holds a reference to `u.real_proc`. A dirty run queue
//! separately holds the enqueuer's reference until the dirty scheduler runs
//! or discards the process.

use std::cell::UnsafeCell;
use std::mem::{align_of, size_of};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicI32, AtomicPtr, AtomicU8, AtomicU32, AtomicU64, Ordering};

use crate::drv::Port;
use crate::drv::ports::raw::{PortList, PortPtr};
use crate::erl_process::{PROC_QUEUES, Process, psflg, queue_index, try_change_runq_proc};
use crate::proc_ref::ProcPtr;
use crate::run_queue::ErtsRunQueue;
use arinsal_alloc::typed::{
    ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, fix_alloc_payload_at, fix_free_payload_at,
};
use arinsal_term::NativeAbi;

/// A port on its run queue, being migrated, or executing on this scheduler.
pub(crate) fn port_ref(port: &PortPtr) -> Port {
    // SAFETY: The port task's IN_RUNQ/EXEC transition defers release of the table's
    // reference, and its later op cannot run during this scheduler's execution.
    unsafe { *port.as_ref() }
}

// Port of erts/emulator/beam/erl_process.c (erts_aligned_run_queues), OTP-29.1.1.
static ERTS_ALIGNED_RUN_QUEUES: AtomicPtr<ErtsRunQueue> = AtomicPtr::new(std::ptr::null_mut());

/// Allocate the permanent normal queues, then the dirty CPU and dirty I/O queues.
// Port of erts/emulator/beam/erl_process.c (erts_init_scheduling) and erl_alloc.c
// (erts_alloc_permanent_aligned), OTP-29.1.1.
pub(crate) fn init_run_queues(normal: usize, utilization_balancing: bool, supervision: u64) {
    let count = normal + super::ERTS_NUM_DIRTY_RUNQS;
    let alignment = align_of::<ErtsRunQueue>();
    let bytes = size_of::<ErtsRunQueue>() * count + alignment - 1;
    let base = erts_alloc_fnf(ErtsAlcType::RUNQS, bytes)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::RUNQS, bytes))
        .as_ptr();
    let queues = base
        .wrapping_add(base.align_offset(alignment))
        .cast::<ErtsRunQueue>();
    crate::balance::init_run_queue_counts(normal, supervision);
    for ix in 0..count {
        // SAFETY: rounding the base up leaves room for count aligned entries. Each entry is
        // initialized once before the array is published, and the block is permanent.
        unsafe {
            queues
                .add(ix)
                .write(ErtsRunQueue::new(ix, utilization_balancing))
        };
    }
    assert!(
        ERTS_ALIGNED_RUN_QUEUES
            .swap(queues, Ordering::Release)
            .is_null(),
        "run queues are initialized once per OS process"
    );
}

/// The array indexed by `ERTS_RUNQ_IX`.
#[inline]
pub(crate) fn aligned_run_queues() -> &'static [ErtsRunQueue] {
    let queues = ERTS_ALIGNED_RUN_QUEUES.load(Ordering::Relaxed);
    debug_assert!(!queues.is_null(), "run queues initialized");
    let count = crate::balance::no_run_queues() + super::ERTS_NUM_DIRTY_RUNQS;
    // SAFETY: init_run_queues published count permanent, initialized entries before any
    // scheduler or BIF that reads them could run.
    unsafe { std::slice::from_raw_parts(queues, count) }
}

impl ErtsRunQueue {
    /// The normal scheduler or the first dirty scheduler that uses this queue (`rq->scheduler`).
    #[inline(always)]
    pub(crate) fn scheduler(&self) -> &'static crate::ErtsSchedulerData {
        let scheduler = self.scheduler.load(Ordering::Relaxed);
        debug_assert!(!scheduler.is_null());
        // SAFETY: init_scheduler_data links the queue to a permanent ErtsSchedulerData before
        // any thread runs or work is added to the run queue.
        unsafe { &*scheduler }
    }
}

/// `mpaths`: the block size, the free list and the retired list of migration path blocks,
/// guarded by `balance_info.update_mtx`.
// Port of erts/emulator/beam/erl_process.c:4787-4794 (mpaths), OTP-29.1.1.
pub(crate) struct MigrationPaths {
    pool: UnsafeCell<MigrationPathPool>,
}

// Port of erts/emulator/beam/erl_process.c:4785 (erts_migration_paths) and 4787 (mpaths),
// OTP-29.1.1.
static ERTS_MIGRATION_PATHS: AtomicPtr<MigrationPathBlock> = AtomicPtr::new(std::ptr::null_mut());
static MPATHS: MigrationPaths = MigrationPaths {
    pool: UnsafeCell::new(MigrationPathPool {
        size: 0,
        len: 0,
        free: std::ptr::null_mut(),
        retired_first: std::ptr::null_mut(),
        retired_last: std::ptr::null_mut(),
    }),
};

/// Port of erts/emulator/beam/erl_process.c:4797 (init_migration_paths), OTP-29.1.1.
pub(crate) fn init_migration_paths() {
    let current = MPATHS.init(crate::balance::no_run_queues());
    ERTS_MIGRATION_PATHS.store(current, Ordering::Release);
}

#[inline]
pub(crate) fn migration_paths() -> &'static MigrationPaths {
    &MPATHS
}

/// The block `publish_with` replaced; [`MigrationPaths::retire_mpaths`] retires it.
#[must_use]
pub(crate) struct OldMpaths(*mut MigrationPathBlock);

/// `erts_get_migration_paths_managed()`: read `erts_migration_paths` on a managed
/// scheduler thread without checking managed status.
// Port of erts/emulator/beam/erl_process.h:2470-2474 (erts_get_migration_paths_managed), OTP-29.1.1.
#[inline(always)]
pub(crate) fn erts_get_migration_paths_managed() -> &'static [crate::balance::MigrationPath] {
    let block = ERTS_MIGRATION_PATHS.load(Ordering::Acquire);
    debug_assert!(!block.is_null(), "migration paths initialized");
    // SAFETY: startup publishes a valid block before managed threads start. Thread progress
    // prevents reclamation until the managed reader's next progress point (retire_mpaths).
    unsafe { std::slice::from_raw_parts(block_paths(block), crate::balance::no_run_queues()) }
}

/// A managed reader reaches the published block directly during its progress interval.
// Port of erts/emulator/beam/erl_process.h:2476-2483 (erts_get_migration_paths), OTP-29.1.1.
#[inline(always)]
pub(crate) fn erts_get_migration_paths() -> Option<&'static [crate::balance::MigrationPath]> {
    if !crate::thr_progress::is_managed_thread() {
        return None;
    }
    Some(erts_get_migration_paths_managed())
}

// The block header is the intrusive free/retired list node and carries the retirement point,
// as `ErtsMigrationPaths.next` and `ErtsMigrationPaths.thr_prgr` do in erl_process.c.
#[repr(C)]
struct MigrationPathBlock {
    backing: *mut u8,
    next: *mut MigrationPathBlock,
    retired_at: u64,
}

struct MigrationPathPool {
    /// `mpaths.size`: the cache-line aligned size of one block.
    size: usize,
    /// `erts_no_schedulers` paths per block.
    len: usize,
    free: *mut MigrationPathBlock,
    retired_first: *mut MigrationPathBlock,
    retired_last: *mut MigrationPathBlock,
}

// SAFETY: callers mutate the pool only while holding Balance.state; readers only access
// `current` under scheduler thread progress, and the active pointer is atomic.
unsafe impl Send for MigrationPathBlock {}
// SAFETY: pool links are only accessed while Balance.state is held.
unsafe impl Send for MigrationPathPool {}
// SAFETY: published blocks are immutable; pool links are serialized by Balance.state.
unsafe impl Sync for MigrationPaths {}

impl MigrationPaths {
    /// Install the initial zeroed migration path block.
    fn init(&self, len: usize) -> *mut MigrationPathBlock {
        let stride = align_up(
            block_paths_offset() + len * std::mem::size_of::<crate::balance::MigrationPath>(),
            64,
        );
        // erl_process.c (init_migration_paths): all eight fixed blocks share a permanent,
        // cache-line aligned allocation.
        let bytes = stride * 8 + 64;
        let base = erts_alloc_fnf(ErtsAlcType::LL_MPATHS, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::LL_MPATHS, bytes))
            .as_ptr();
        let pool_base = base.wrapping_add(base.align_offset(64));
        let mut free = std::ptr::null_mut();
        let none = crate::balance::MigrationPath::NONE;
        for index in 0..8 {
            // SAFETY: each stride-sized slot belongs to the allocation and is 64-byte aligned.
            let block = unsafe { pool_base.add(index * stride).cast::<MigrationPathBlock>() };
            // SAFETY: the block header and path region are within this initialized pool slot.
            unsafe {
                block.write(MigrationPathBlock {
                    next: free,
                    retired_at: 0,
                    backing: std::ptr::null_mut(),
                });
                std::ptr::write_bytes(
                    block.cast::<u8>().add(block_paths_offset()),
                    0,
                    len * std::mem::size_of::<crate::balance::MigrationPath>(),
                );
                for path in 0..len {
                    block_paths(block).add(path).write(none);
                }
            }
            free = block;
        }
        let current = free;
        // SAFETY: current is the last initialized pool block; remove it from the free list.
        unsafe {
            free = (*current).next;
            (*current).next = std::ptr::null_mut();
        }
        // SAFETY: erts_init_scheduling runs before any scheduler or balance publisher.
        unsafe {
            *self.pool.get() = MigrationPathPool {
                size: stride,
                len,
                free,
                retired_first: std::ptr::null_mut(),
                retired_last: std::ptr::null_mut(),
            };
        }
        current
    }

    /// Copy a block for the serialized balance updater, which excludes other publishers.
    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Vec<crate::balance::MigrationPath> {
        let _delay = crate::thr_progress::erts_thr_progress_unmanaged_delay();
        let block = ERTS_MIGRATION_PATHS.load(Ordering::Acquire);
        // SAFETY: unmanaged delay prevents retirement while the snapshot is copied.
        unsafe { std::slice::from_raw_parts(block_paths(block), (*self.pool.get()).len).to_vec() }
    }

    /// `alloc_mpaths`, fill the new block from the current one, and publish it
    /// (`erts_atomic_set_wb(&erts_migration_paths, new_mpaths)`). The caller holds
    /// `balance_info.update_mtx` and passes the returned old block to `retire_mpaths`.
    // Port of erts/emulator/beam/erl_process.c:4835 (alloc_mpaths) and the publish steps of
    // check_balance (:5355-5410) and change_no_used_runqs (:5484-5521), OTP-29.1.1.
    pub(crate) fn publish_with(
        &self,
        fill: impl FnOnce(&mut [crate::balance::MigrationPath], &[crate::balance::MigrationPath]),
    ) -> OldMpaths {
        // SAFETY: every caller is a balance publisher holding Balance.state, the lock that
        // serializes OTP's alloc_mpaths and retire_mpaths operations.
        let pool = unsafe { &mut *self.pool.get() };
        let new = if pool.free.is_null() {
            self.allocate_dynamic()
        } else {
            let block = pool.free;
            // SAFETY: free list is exclusively held by Balance.state.
            unsafe {
                pool.free = (*block).next;
                (*block).next = std::ptr::null_mut();
            }
            block
        };
        let old = ERTS_MIGRATION_PATHS.load(Ordering::Acquire);
        // SAFETY: new is exclusively owned by this publisher; old remains current because
        // Balance.state serializes every writer until publication below.
        unsafe {
            fill(
                std::slice::from_raw_parts_mut(block_paths(new), pool.len),
                std::slice::from_raw_parts(block_paths(old), pool.len),
            );
        }
        OldMpaths(ERTS_MIGRATION_PATHS.swap(new, Ordering::Release))
    }

    /// Free or recycle the retired blocks every managed thread has passed, then retire `old`
    /// until the next thread progress value. The caller holds `balance_info.update_mtx`.
    // Port of erts/emulator/beam/erl_process.c:4858 (retire_mpaths), OTP-29.1.1.
    pub(crate) fn retire_mpaths(&self, old: OldMpaths) {
        let old = old.0;
        // SAFETY: every caller is a balance publisher holding Balance.state.
        let pool = unsafe { &mut *self.pool.get() };
        self.sweep(pool);
        // The old block itself carries its progress value and intrusive next link.
        // SAFETY: old was the published block and Balance.state serializes its retirement.
        unsafe {
            (*old).retired_at = crate::thr_progress::later_value();
            (*old).next = std::ptr::null_mut();
        }
        if pool.retired_last.is_null() {
            pool.retired_first = old;
        } else {
            // SAFETY: retired_last is a live retired block protected by Balance.state.
            unsafe {
                (*pool.retired_last).next = old;
            }
        }
        pool.retired_last = old;
    }

    fn sweep(&self, pool: &mut MigrationPathPool) {
        let current = crate::thr_progress::current_value();
        while !pool.retired_first.is_null() {
            let block = pool.retired_first;
            // SAFETY: retired list is exclusively held by Balance.state.
            let (next, epoch, backing) =
                unsafe { ((*block).next, (*block).retired_at, (*block).backing) };
            if !crate::thr_progress::erts_thr_progress_has_reached_this(current, epoch) {
                break;
            }
            pool.retired_first = next;
            if let Some(backing) = NonNull::new(backing) {
                arinsal_alloc::typed::erts_free(ErtsAlcType::SL_MPATHS, backing);
            } else {
                // SAFETY: the preallocated block returns to the intrusive freelist.
                unsafe {
                    (*block).next = pool.free;
                }
                pool.free = block;
            }
        }
        if pool.retired_first.is_null() {
            pool.retired_last = std::ptr::null_mut();
        }
    }

    // Port of erts/emulator/beam/erl_process.c (alloc_mpaths), OTP-29.1.1.
    fn allocate_dynamic(&self) -> *mut MigrationPathBlock {
        // SAFETY: the caller holds Balance.state (alloc_mpaths).
        let (size, len) = unsafe { ((*self.pool.get()).size, (*self.pool.get()).len) };
        let bytes = size + 64;
        let backing = erts_alloc_fnf(ErtsAlcType::SL_MPATHS, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::SL_MPATHS, bytes))
            .as_ptr();
        let block = backing
            .wrapping_add(backing.align_offset(64))
            .cast::<MigrationPathBlock>();
        // SAFETY: rounding within backing leaves an aligned block with enough trailing space.
        unsafe {
            block.write(MigrationPathBlock {
                next: std::ptr::null_mut(),
                retired_at: 0,
                backing,
            });
            for path in 0..len {
                block_paths(block)
                    .add(path)
                    .write(crate::balance::MigrationPath::NONE);
            }
        }
        block
    }
}

fn align_up(value: usize, align: usize) -> usize {
    (value + align - 1) & !(align - 1)
}
fn block_paths_offset() -> usize {
    align_up(
        std::mem::size_of::<MigrationPathBlock>(),
        std::mem::align_of::<crate::balance::MigrationPath>(),
    )
}
unsafe fn block_paths(block: *mut MigrationPathBlock) -> *mut crate::balance::MigrationPath {
    // SAFETY: callers ensure `block` is a live block with trailing path storage.
    unsafe { block.cast::<u8>().add(block_paths_offset()).cast() }
}

/// Resolve the queue address stored in `p->run_queue` or `prt->run_queue`.
// Port of erts/emulator/beam/erl_process.h (erts_get_runq_proc) and erl_port.h
// (erts_get_runq_port), OTP-29.1.1.
#[inline(always)]
pub(in crate::erl_process) fn runq_from_ptr(rq: *mut ()) -> &'static ErtsRunQueue {
    // SAFETY: creation, binding, migration and evacuation publish only addresses of the
    // process-wide permanent run queues.
    unsafe { &*rq.cast::<ErtsRunQueue>() }
}

/// Allocate a Process proxy or reuse the one selected by this call to `erts_schedule`.
// Port of erts/emulator/beam/erl_process.c:6437 (make_proxy_proc), OTP-29.1.1.
pub(crate) fn make_proxy_proc(previous: Option<ProcPtr>, process: ProcPtr, prio: usize) -> ProcPtr {
    let prio = prio as u32;
    let state = psflg::PROXY
        | psflg::IN_RUNQ
        | (psflg::IN_PRQ_OFFSET_BIT << prio)
        | (prio << psflg::PRQ_PRIO_OFFSET)
        | psflg::initial(prio);
    let run_queue = process.run_queue_word().load(Ordering::Relaxed);
    let id = process.id();
    let proxy = match previous {
        Some(proxy) => {
            drop(proxy.proxy_real_proc().adopt_proxy_refc());
            proxy.state_word().store(state, Ordering::Relaxed);
            proxy.run_queue_word().store(run_queue, Ordering::Relaxed);
            proxy
        }
        None => {
            let size = Process::ALLOCATION_SIZE;
            let payload =
                fix_alloc_payload_at(arinsal_alloc::thread_alloc_ix(), ErtsAlcType::PROC, size)
                    .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::PROC, size));
            let process = NonNull::new(payload.cast::<Process>()).expect("process allocation");
            let abi = ProcPtr { process }.native_abi_ptr();
            // SAFETY: this is a fresh, aligned Process allocation. The proxy uses only
            // the fields explicitly initialized here and below.
            unsafe {
                (&raw mut (*abi).state).write(AtomicU32::new(state));
                (&raw mut (*abi).run_queue).write(AtomicPtr::new(run_queue));
            }
            ProcPtr { process }
        }
    };
    // SAFETY: the proxy is detached and exclusively owned by this call. Both fields
    // are written directly without creating a reference to the partial Process.
    unsafe {
        let abi = proxy.native_abi_ptr();
        (&raw mut (*abi).common.id).cast::<u64>().write(id);
        let u = std::cell::UnsafeCell::raw_get(&raw const (*abi).u);
        (&raw mut (*u).real_proc).write(process.process.as_ptr().cast());
    }
    std::mem::forget(process.inc_refc());
    proxy
}

/// Release a detached proxy and its reference to the real process.
// Port of erts/emulator/beam/erl_process.c:4057 (free_proxy_proc), OTP-29.1.1.
pub(crate) fn free_proxy_proc(proxy: ProcPtr) {
    drop(proxy.proxy_real_proc().adopt_proxy_refc());
    debug_assert_ne!(proxy.runq_state(Ordering::Relaxed) & psflg::PROXY, 0);
    let _ = fix_free_payload_at(ErtsAlcType::PROC, proxy.process.as_ptr().cast());
}

impl ProcPtr {
    /// The fields of `struct process` at fixed offsets, also used by a partial proxy.
    #[inline(always)]
    fn native_abi_ptr(&self) -> *mut NativeAbi {
        self.process
            .as_ptr()
            .wrapping_byte_add(crate::Process::COMMON_ID_OFFSET)
            .cast()
    }

    /// State of a linked or detached process, including a partially initialized proxy.
    #[inline(always)]
    pub(crate) fn runq_state(&self, order: Ordering) -> u32 {
        self.state_word().load(order)
    }

    #[inline(always)]
    fn state_word(&self) -> &AtomicU32 {
        // SAFETY: both a real process and a proxy initialize p->state at this offset
        // before publication. Linking or detaching preserves the allocation's lifetime.
        unsafe { &(*self.native_abi_ptr()).state }
    }

    /// Read `proxy->u.real_proc` after observing ERTS_PSFLG_PROXY in the state word.
    #[inline(always)]
    pub(crate) fn proxy_real_proc(&self) -> Self {
        // SAFETY: a proxy initializes this field before it becomes reachable and
        // retains the referenced process until its detached allocation is freed.
        unsafe {
            let u = std::cell::UnsafeCell::raw_get(&raw const (*self.native_abi_ptr()).u);
            Self {
                process: NonNull::new_unchecked((*u).real_proc.cast()),
            }
        }
    }

    #[inline(always)]
    fn schedule_count(&self) -> &AtomicU8 {
        // SAFETY: the queue first writes this field when it enqueues the process or proxy.
        unsafe { &(*self.native_abi_ptr()).schedule_count }
    }

    #[inline(always)]
    pub(super) fn run_queue_word(&self) -> &AtomicPtr<()> {
        // SAFETY: both kinds of Process allocation initialize p->run_queue before publication.
        unsafe { &(*self.native_abi_ptr()).run_queue }
    }

    /// `erts_try_change_runq_proc` on the process or proxy reached through its intrusive link.
    #[inline]
    pub(crate) fn try_change_runq_proc(&self, rq: &ErtsRunQueue) -> bool {
        try_change_runq_proc(self.run_queue_word(), rq)
    }

    #[inline(always)]
    fn next(&self) -> Option<Self> {
        // SAFETY: linking initializes p->next before this node becomes reachable.
        let next = unsafe { &(*self.native_abi_ptr()).next };
        NonNull::new(next.load(Ordering::Relaxed).cast()).map(|process| Self { process })
    }

    #[inline(always)]
    fn set_next(&self, next: Option<Self>) {
        // SAFETY: the detached node or its locked run queue owns the link. AtomicPtr has
        // no destructor, and this also initializes the field on a proxy's first enqueue.
        unsafe {
            (&raw mut (*self.native_abi_ptr()).next).write(AtomicPtr::new(
                next.map_or(std::ptr::null_mut(), Self::into_raw),
            ));
        }
    }
}

pub(crate) type MiscCallback = fn(usize);

pub(crate) struct MiscOp {
    next: Option<Box<MiscOp>>,
    callback: MiscCallback,
    arg: usize,
}

impl MiscOp {
    pub(crate) fn new(callback: MiscCallback, arg: usize) -> Box<Self> {
        Box::new(Self {
            next: None,
            callback,
            arg,
        })
    }
}

/// The first, last and intrusive callback nodes of ErtsMiscOpList.
// Port of erts/emulator/beam/erl_process.h (ErtsMiscOpList) and erl_process.c
// (erts_schedule_misc_op, exec_misc_ops), OTP-29.1.1.
pub(crate) struct MiscOpList {
    first: Option<Box<MiscOp>>,
    last: *mut MiscOp,
}

// SAFETY: the list is only mutated under its owning run-queue mutex; callbacks are Send.
unsafe impl Send for MiscOpList {}

impl Default for MiscOpList {
    fn default() -> Self {
        Self {
            first: None,
            last: std::ptr::null_mut(),
        }
    }
}

impl MiscOpList {
    fn is_empty(&self) -> bool {
        self.first.is_none()
    }

    fn push_back(&mut self, node: Box<MiscOp>) {
        let node_ptr = Box::into_raw(node);
        // SAFETY: node_ptr came from Box::into_raw and moves into the owned single-node list.
        let first = Some(unsafe { Box::from_raw(node_ptr) });
        self.append_list(MiscOpList {
            first,
            last: node_ptr,
        });
    }

    fn take_all(&mut self) -> Option<MiscOpList> {
        let first = self.first.take()?;
        let last = std::mem::replace(&mut self.last, std::ptr::null_mut());
        Some(MiscOpList {
            first: Some(first),
            last,
        })
    }

    fn append_list(&mut self, other: MiscOpList) {
        if other.first.is_none() {
            return;
        }
        if self.last.is_null() {
            *self = other;
        } else {
            // SAFETY: self.last points at the owned tail node in self.first; this list is
            // exclusively accessed while the run-queue mutex is held.
            unsafe {
                (*self.last).next = other.first;
            }
            self.last = other.last;
        }
    }

    fn detach_batch(&mut self, max: usize) -> Option<Box<MiscOp>> {
        let mut first = self.first.take()?;
        let mut tail: *mut MiscOp = &mut *first;
        let mut count = 1;
        while count < max {
            // SAFETY: tail points to a node in the chain owned by first, and this method holds
            // the run-queue mutex for exclusive access.
            let next = unsafe { (*tail).next.as_mut().map(|node| &mut **node as *mut MiscOp) };
            let Some(next) = next else {
                break;
            };
            tail = next;
            count += 1;
        }
        // SAFETY: tail remains the final node in the detached prefix.
        self.first = unsafe { (*tail).next.take() };
        if self.first.is_none() {
            self.last = std::ptr::null_mut();
        }
        Some(first)
    }
}

/// Run a detached prefix after releasing rq->mtx, then free each misc-op node.
// Port of erts/emulator/beam/erl_process.c (exec_misc_ops), OTP-29.1.1.
pub(crate) fn execute_misc_ops(mut ops: Option<Box<MiscOp>>) {
    while let Some(mut op) = ops {
        (op.callback)(op.arg);
        ops = op.next.take();
    }
}

/// Per-priority length and reduction counters (`ErtsRunQueueInfo`).
// Port of erts/emulator/beam/erl_process.h:439-443 (`ErtsRunQueueInfo`), OTP-29.1.1.
#[repr(C)]
pub(crate) struct ErtsRunQueueInfo {
    pub(crate) len: AtomicI32,
    pub(crate) max_len: AtomicI32,
    pub(crate) reds: AtomicI32,
}

impl ErtsRunQueueInfo {
    pub(crate) const fn new() -> Self {
        Self {
            len: AtomicI32::new(0),
            max_len: AtomicI32::new(0),
            reds: AtomicI32::new(0),
        }
    }
}

/// `rq->procs`: per-priority stats, intrusive queues, context switches and reductions.
// Port of erts/emulator/beam/erl_process.h:476-483 (`ErtsRunQueue_.procs`), OTP-29.1.1.
#[repr(C)]
pub(crate) struct ErtsRunQueueProcs {
    pub(crate) prio_info: [ErtsRunQueueInfo; crate::balance::PROC_PRIO_LEVELS],
    prio: UnsafeCell<[RunPrioQueue; PROC_QUEUES]>,
    pub(crate) context_switches: AtomicU64,
    pub(crate) reductions: AtomicU64,
}

// SAFETY: `prio` is only accessed through methods taking `&EthrMutexGuard` (proving `rq->mtx` is held).
unsafe impl Send for ErtsRunQueueProcs {}
// SAFETY: as above; all other fields are atomic.
unsafe impl Sync for ErtsRunQueueProcs {}

/// `rq->full_reds_history_sum` and `rq->full_reds_history[]`, guarded by `rq->mtx`.
// Port of erts/emulator/beam/erl_process.h:498-499, OTP-29.1.1.
#[repr(C)]
pub(crate) struct FullRedsHistory {
    sum: UnsafeCell<i32>,
    history: UnsafeCell<[i32; crate::balance::FULL_REDS_HISTORY_SIZE]>,
}

// SAFETY: accessed only while holding `rq->mtx` (`&EthrMutexGuard`).
unsafe impl Send for FullRedsHistory {}
// SAFETY: as above.
unsafe impl Sync for FullRedsHistory {}

impl FullRedsHistory {
    pub(crate) fn new() -> Self {
        // Port of erts/emulator/beam/erl_process.c:6160-6164 (erts_init_scheduling), OTP-29.1.1.
        Self {
            sum: UnsafeCell::new(
                crate::balance::CHECK_BALANCE_REDS_PER_SCHED
                    * crate::balance::FULL_REDS_HISTORY_SIZE as i32,
            ),
            history: UnsafeCell::new(
                [crate::balance::CHECK_BALANCE_REDS_PER_SCHED;
                    crate::balance::FULL_REDS_HISTORY_SIZE],
            ),
        }
    }

    pub(crate) fn sample(&self, _guard: &EthrMutexGuard<'_>, index: usize) -> (i32, i32) {
        // SAFETY: `_guard` holds `rq->mtx`.
        unsafe { (*self.sum.get(), (*self.history.get())[index]) }
    }

    pub(crate) fn set_sample(
        &self,
        _guard: &EthrMutexGuard<'_>,
        index: usize,
        sum: i32,
        change: i32,
    ) {
        // SAFETY: `_guard` holds `rq->mtx`.
        unsafe {
            *self.sum.get() = sum;
            (*self.history.get())[index] = change;
        }
    }
}

/// `rq->misc`: intrusive misc-op list, guarded by `rq->mtx`.
// Port of erts/emulator/beam/erl_process.h:504-508 (`ErtsRunQueue_.misc`), OTP-29.1.1.
#[repr(C)]
pub(crate) struct ErtsRunQueueMisc {
    list: UnsafeCell<MiscOpList>,
}

// SAFETY: accessed only while holding `rq->mtx` (`&EthrMutexGuard`).
unsafe impl Send for ErtsRunQueueMisc {}
// SAFETY: as above.
unsafe impl Sync for ErtsRunQueueMisc {}

impl ErtsRunQueueMisc {
    pub(crate) fn new() -> Self {
        Self {
            list: UnsafeCell::new(MiscOpList::default()),
        }
    }

    fn with_list<R>(&self, _guard: &EthrMutexGuard<'_>, f: impl FnOnce(&mut MiscOpList) -> R) -> R {
        // SAFETY: `_guard` holds `rq->mtx`, granting exclusive access to `rq->misc`.
        f(unsafe { &mut *self.list.get() })
    }

    pub(crate) fn enqueue(&self, guard: &EthrMutexGuard<'_>, op: Box<MiscOp>) {
        self.with_list(guard, |list| list.push_back(op));
    }

    pub(crate) fn is_empty(&self, guard: &EthrMutexGuard<'_>) -> bool {
        self.with_list(guard, |list| list.is_empty())
    }

    pub(crate) fn detach_batch(
        &self,
        guard: &EthrMutexGuard<'_>,
        max: usize,
    ) -> Option<Box<MiscOp>> {
        self.with_list(guard, |list| list.detach_batch(max))
    }

    pub(crate) fn take_all(&self, guard: &EthrMutexGuard<'_>) -> Option<MiscOpList> {
        self.with_list(guard, |list| list.take_all())
    }

    pub(crate) fn append_list(&self, guard: &EthrMutexGuard<'_>, ops: MiscOpList) {
        self.with_list(guard, |list| list.append_list(ops));
    }
}

/// `rq->ports`: port priority info and intrusive port list, guarded by `rq->mtx`.
// Port of erts/emulator/beam/erl_process.h:510-514 (`ErtsRunQueue_.ports`), OTP-29.1.1.
#[repr(C)]
pub(crate) struct ErtsRunQueuePorts {
    pub(crate) info: ErtsRunQueueInfo,
    list: UnsafeCell<PortList>,
}

// SAFETY: `list` is accessed only while holding `rq->mtx` (`&EthrMutexGuard`); `info` is atomic.
unsafe impl Send for ErtsRunQueuePorts {}
// SAFETY: as above.
unsafe impl Sync for ErtsRunQueuePorts {}

impl ErtsRunQueuePorts {
    pub(crate) fn new() -> Self {
        Self {
            info: ErtsRunQueueInfo::new(),
            list: UnsafeCell::new(PortList::default()),
        }
    }

    pub(crate) fn enqueue(&self, _guard: &EthrMutexGuard<'_>, port: PortPtr) {
        // SAFETY: `_guard` holds `rq->mtx` and the port's IN_RUNQ state was claimed.
        unsafe { (*self.list.get()).push_back(port) };
    }

    pub(crate) fn pop(&self, _guard: &EthrMutexGuard<'_>) -> Option<PortPtr> {
        // SAFETY: `_guard` holds `rq->mtx`.
        unsafe { (*self.list.get()).pop_front() }
    }
}

/// `ErtsRunPrioQueue` and `ErtsStuckBoundProcesses` both hold intrusive process pointers.
// Port of erts/emulator/beam/erl_process.h (ErtsRunPrioQueue) and erl_process.c:4253
// (ErtsStuckBoundProcesses), OTP-29.1.1.
#[derive(Default)]
pub(crate) struct RunPrioQueue {
    first: Option<ProcPtr>,
    last: Option<ProcPtr>,
}

impl RunPrioQueue {
    // Port of erts/emulator/beam/erl_process.c:3942 (enqueue_process_internal), OTP-29.1.1.
    #[inline]
    pub(crate) fn push_back(&mut self, p: ProcPtr) {
        p.set_next(None);
        if let Some(last) = self.last {
            last.set_next(Some(p));
        } else {
            self.first = Some(p);
        }
        self.last = Some(p);
    }

    // Port of erts/emulator/beam/erl_process.c:3975 (unqueue_process_no_update_lengths).
    #[inline]
    fn unlink(&mut self, prev: Option<ProcPtr>, p: ProcPtr) {
        let next = p.next();
        if let Some(prev) = prev {
            prev.set_next(next);
        } else {
            self.first = next;
        }
        if next.is_none() {
            self.last = prev;
        }
    }

    /// Remove the first process from the detached bound or stolen list.
    pub(crate) fn pop_first(&mut self) -> Option<ProcPtr> {
        let p = self.first?;
        self.unlink(None, p);
        Some(p)
    }
}

/// Detached process nodes stolen from one `ErtsRunPrioQueue`.
// Port of erts/emulator/beam/erl_process.c (try_steal_task_from_victim), OTP-29.1.1.
pub(crate) struct ProcessChain {
    procs: RunPrioQueue,
    first_prio: usize,
    queue: usize,
    counts: [usize; crate::balance::PRIO_LEVELS],
}

impl Default for ProcessChain {
    fn default() -> Self {
        Self {
            procs: RunPrioQueue::default(),
            first_prio: 0,
            queue: 0,
            counts: [0; crate::balance::PRIO_LEVELS],
        }
    }
}

impl ProcessChain {
    pub(crate) fn is_empty(&self) -> bool {
        self.procs.first.is_none()
    }

    pub(crate) fn counts(&self) -> &[usize; crate::balance::PRIO_LEVELS] {
        &self.counts
    }

    /// Return the first stolen process and keep the rest linked for the thief.
    // Port of erts/emulator/beam/erl_process.c (try_steal_task_from_victim), OTP-29.1.1.
    pub(crate) fn pop_first(&mut self) -> Option<ProcPtr> {
        self.procs.last?.set_next(None);
        let p = self.procs.pop_first()?;
        self.counts[self.first_prio] -= 1;
        Some(p)
    }
}

impl ErtsRunQueueProcs {
    pub(crate) fn new() -> Self {
        Self {
            prio_info: std::array::from_fn(|_| ErtsRunQueueInfo::new()),
            prio: UnsafeCell::new(std::array::from_fn(|_| RunPrioQueue::default())),
            context_switches: AtomicU64::new(0),
            reductions: AtomicU64::new(0),
        }
    }

    /// Each entry of `rq->procs.prio[j]`, every queue `j` from first to last, read without
    /// `rq->mtx`: the crash dump and the blocked `system_info(procs)` walk the run queues
    /// while the threads that change them are blocked.
    // Port of erts/emulator/beam/break.c (process_info: the FREE processes of the run
    // queues), OTP-29.1.1.
    pub(crate) fn foreach_blocked(&self, mut f: impl FnMut(ProcPtr)) {
        debug_assert!(
            crate::erl_crash_dump::erts_is_crash_dumping()
                || arinsal_thr_progress::erts_thr_progress_is_blocking()
        );
        for queue in 0..PROC_QUEUES {
            // SAFETY: every managed thread is blocked, so no scheduler links or unlinks
            // entries of this queue meanwhile; erts reads `first`/`next` the same way.
            let mut p = unsafe { (*self.prio.get())[queue].first };
            while let Some(entry) = p {
                f(entry);
                p = entry.next();
            }
        }
    }

    /// `enqueue_process(runq, prio, p)` without the length update: link `p` (a process or a
    /// proxy) at the tail of the queue of `prio` with `p->schedule_count` set from `prio`.
    // Port of erts/emulator/beam/erl_process.c:3957 (enqueue_process) and :3940
    // (enqueue_process_internal), OTP-29.1.1.
    #[inline]
    pub(crate) fn enqueue_process(&self, _guard: &EthrMutexGuard<'_>, prio: usize, p: ProcPtr) {
        let schedule_count = if prio == crate::balance::PRIORITY_LOW {
            crate::balance::RESCHEDULE_LOW
        } else {
            1
        };
        // SAFETY: `_guard` holds `rq->mtx` and owns this detached entry.
        unsafe {
            (&raw mut (*p.native_abi_ptr()).schedule_count).write(AtomicU8::new(schedule_count));
            (*self.prio.get())[queue_index(prio)].push_back(p);
        }
    }

    /// Read the head's state and unlink it. The caller accounts for the state word's priority.
    // Port of erts/emulator/beam/erl_process.c:4004 (dequeue_process), OTP-29.1.1.
    #[inline]
    pub(crate) fn dequeue_process(
        &self,
        _guard: &EthrMutexGuard<'_>,
        queue: usize,
        state: &mut u32,
    ) -> Option<ProcPtr> {
        // SAFETY: `_guard` holds `rq->mtx`.
        let rpq = unsafe { &mut (*self.prio.get())[queue] };
        let p = rpq.first?;
        *state = p.runq_state(Ordering::Relaxed);
        debug_assert_ne!(*state & psflg::IN_RUNQ, 0);
        rpq.unlink(None, p);
        Some(p)
    }

    /// `check_requeue_process`: count a head visit of the first entry; move it to the tail while
    /// it still has to wait and is not alone. Returns whether it moved.
    // Port of erts/emulator/beam/erl_process.c:4041 (check_requeue_process), OTP-29.1.1.
    #[inline]
    pub(crate) fn check_requeue_process(&self, _guard: &EthrMutexGuard<'_>, queue: usize) -> bool {
        // SAFETY: `_guard` holds `rq->mtx`.
        let rpq = unsafe { &mut (*self.prio.get())[queue] };
        let p = rpq.first.expect("occupied run queue");
        let count = p.schedule_count();
        let left = count.load(Ordering::Relaxed) - 1;
        count.store(left, Ordering::Relaxed);
        if left == 0 {
            return false;
        }
        let last = rpq.last.expect("occupied run queue");
        if p.process == last.process {
            return false;
        }
        rpq.first = p.next();
        last.set_next(Some(p));
        rpq.last = Some(p);
        p.set_next(None);
        true
    }

    /// Unlink the first process at the requested priority that can change run queues.
    // Port of erts/emulator/beam/erl_process.c:4180 (immigrate), OTP-29.1.1.
    pub(crate) fn immigrate(
        &self,
        _guard: &EthrMutexGuard<'_>,
        prio: usize,
        to: &ErtsRunQueue,
    ) -> Option<ProcPtr> {
        // SAFETY: `_guard` holds `rq->mtx`.
        let rpq = unsafe { &mut (*self.prio.get())[queue_index(prio)] };
        let mut prev = None;
        let mut next = rpq.first;
        while let Some(p) = next {
            let state = p.runq_state(Ordering::Acquire);
            if psflg::prq_prio(state) as usize == prio && p.try_change_runq_proc(to) {
                rpq.unlink(prev, p);
                return Some(p);
            }
            prev = Some(p);
            next = p.next();
        }
        None
    }

    /// Detach accepted process nodes into the chain used by `try_steal_task_from_victim`.
    // Port of erts/emulator/beam/erl_process.c (try_steal_task_from_victim), OTP-29.1.1.
    pub(crate) fn take_chain(
        &self,
        _guard: &EthrMutexGuard<'_>,
        queue: usize,
        mut max: usize,
        to: &ErtsRunQueue,
    ) -> ProcessChain {
        let mut chain = ProcessChain {
            queue,
            ..ProcessChain::default()
        };
        // SAFETY: `_guard` holds `rq->mtx`.
        let rpq = unsafe { &mut (*self.prio.get())[queue] };
        let mut prev = None;
        let mut next = rpq.first;
        while let Some(p) = next.filter(|_| max > 0) {
            if p.try_change_runq_proc(to) {
                let state = p.runq_state(Ordering::Acquire);
                let prio = psflg::prq_prio(state) as usize;
                rpq.unlink(prev, p);
                if let Some(last) = chain.procs.last {
                    last.set_next(Some(p));
                } else {
                    chain.procs.first = Some(p);
                    chain.first_prio = prio;
                }
                chain.procs.last = Some(p);
                chain.counts[prio] += 1;
                max -= 1;
            } else {
                prev = Some(p);
            }
            next = p.next();
        }
        chain
    }

    /// Splice a detached chain at the tail of its priority queue.
    // Port of erts/emulator/beam/erl_process.c (try_steal_task_from_victim), OTP-29.1.1.
    pub(crate) fn append_chain(&self, _guard: &EthrMutexGuard<'_>, chain: ProcessChain) {
        if chain.is_empty() {
            return;
        }
        // SAFETY: `_guard` holds `rq->mtx`.
        let rpq = unsafe { &mut (*self.prio.get())[chain.queue] };
        if let Some(last) = rpq.last {
            last.set_next(chain.procs.first);
        } else {
            rpq.first = chain.procs.first;
        }
        rpq.last = chain.procs.last;
    }
}

use arinsal_thr_progress::ethread::{EthrMutexGuard, erts_mtx_lock, erts_mtx_unlock};
use std::pin::Pin;

// Port of erts/emulator/beam/erl_process.c:534 (ERTS_ATOMIC_FOREACH_RUNQ_X), OTP-29.1.1.
// The locks are taken, sampled and later released in run-queue index order.
pub(crate) fn atomic_foreach_runq<A, R>(
    queues: impl Iterator<Item = &'static super::ErtsRunQueue> + Clone,
    mut acc: A,
    mut visit: impl FnMut(A, &super::ErtsRunQueue) -> A,
    finish: impl FnOnce(A) -> R,
) -> R {
    struct Unlock<I: Iterator<Item = &'static super::ErtsRunQueue>> {
        remaining: I,
        locked: usize,
    }

    impl<I: Iterator<Item = &'static super::ErtsRunQueue>> Drop for Unlock<I> {
        fn drop(&mut self) {
            for rq in self.remaining.by_ref().take(self.locked) {
                // SAFETY: the loop below locked this run queue and forgot its guard.
                unsafe { erts_mtx_unlock(Pin::static_ref(&rq.mtx)) };
            }
        }
    }

    let mut unlock = Unlock {
        remaining: queues.clone(),
        locked: 0,
    };
    for rq in queues {
        erts_mtx_lock(Pin::static_ref(&rq.mtx));
        unlock.locked += 1;
        acc = visit(acc, rq);
    }
    finish(acc)
}
