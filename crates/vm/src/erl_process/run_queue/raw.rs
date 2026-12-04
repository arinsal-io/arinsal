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

use std::alloc::{Layout, alloc, dealloc};
use std::cell::UnsafeCell;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, AtomicU8, AtomicU32, Ordering};

use crate::drv::Port;
use crate::drv::ports::raw::{PortList, PortPtr};
use crate::erl_process::{
    Inner, PROC_QUEUES, Process, Task, psflg, queue_index, try_change_runq_proc,
};
use crate::proc_ref::ProcPtr;
use crate::run_queue::ProcQueues;
use arinsal_alloc::typed::{
    ErtsAlcType, erts_alloc_enomem, fix_alloc_payload_at, fix_free_payload_at,
};
use arinsal_term::NativeAbi;

/// A port on its run queue, being migrated, or executing on this scheduler.
pub(crate) fn port_ref(port: &PortPtr) -> &Port {
    // SAFETY: The port task's IN_RUNQ/EXEC transition defers release of the table's
    // reference, and its later op cannot run during this scheduler's execution.
    unsafe { port.as_ref() }
}

/// `esdp->run_queue`: the run queue of one scheduler, a normal run queue (`ERTS_RUNQ_IX(ix)`)
/// or a dirty pool's, held with the `Inner` it lives in so that the pointer stays valid.
// Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData_.run_queue) and erl_process.c
// (init_scheduler_data: `esdp->run_queue = runq` for every scheduler type), OTP-29.1.1.
pub(crate) struct EsdpRunQueue<T: Task> {
    _inner: Arc<Inner<T>>,
    runq: std::ptr::NonNull<crate::run_queue::ProcQueues<T>>,
}

impl<T: Task> EsdpRunQueue<T> {
    /// Normal run queue `ix` (`ERTS_RUNQ_IX(ix)`).
    pub(crate) fn normal(inner: &Arc<Inner<T>>, ix: usize) -> Self {
        Self {
            runq: std::ptr::NonNull::from(&inner.balance.rqs[ix]),
            _inner: Arc::clone(inner),
        }
    }

    /// The run queue of dirty pool `pool` (`ERTS_DIRTY_CPU_RUNQ`, `ERTS_DIRTY_IO_RUNQ`).
    pub(crate) fn dirty(inner: &Arc<Inner<T>>, pool: usize) -> Self {
        Self {
            runq: std::ptr::NonNull::from(&inner.dirty[pool].procs),
            _inner: Arc::clone(inner),
        }
    }

    /// `esdp->run_queue`.
    #[inline(always)]
    pub(crate) fn get(&self) -> &crate::run_queue::ProcQueues<T> {
        // SAFETY: `runq` points into the `Inner` this value holds (its normal queue slice or a
        // dirty pool), which is never mutated or moved after it is shared.
        unsafe { self.runq.as_ref() }
    }
}

/// The published contiguous migration path block (`erts_migration_paths`).
// Port of erts/emulator/beam/erl_process.c (ErtsMigrationPaths), OTP-29.1.1.
pub(crate) struct MigrationPaths {
    current: AtomicPtr<MigrationPathBlock>,
    len: usize,
    progress: std::sync::Arc<crate::thr_progress::ThrProgress>,
    pool: UnsafeCell<MigrationPathPool>,
    pool_base: *mut u8,
    stride: usize,
}

// The block header is the intrusive free/retired list node and carries the retirement point,
// as `ErtsMigrationPaths.next` and `ErtsMigrationPaths.thr_prgr` do in erl_process.c.
#[repr(C)]
struct MigrationPathBlock {
    next: *mut MigrationPathBlock,
    retired_at: u64,
    backing: *mut u8,
}

struct MigrationPathPool {
    free: *mut MigrationPathBlock,
    retired_first: *mut MigrationPathBlock,
    retired_last: *mut MigrationPathBlock,
}

// SAFETY: callers mutate the pool only while holding Balance.state; readers only access
// `current` under scheduler thread progress, and the active pointer is atomic.
unsafe impl Send for MigrationPathBlock {}
// SAFETY: pool links are only accessed while Balance.state is held.
unsafe impl Send for MigrationPathPool {}
// SAFETY: MigrationPaths moves with its scheduler-owned Balance and never exposes pool pointers.
unsafe impl Send for MigrationPaths {}
// SAFETY: published blocks are immutable; pool links are serialized by Balance.state.
unsafe impl Sync for MigrationPaths {}

#[cfg(test)]
struct MigrationReadDelay<'a> {
    progress: &'a crate::thr_progress::ThrProgress,
    handle: Option<crate::thr_progress::DelayHandle>,
}

#[cfg(test)]
impl Drop for MigrationReadDelay<'_> {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            crate::thr_progress::unmanaged_continue(self.progress, handle);
        }
    }
}

impl MigrationPaths {
    /// Install the initial zeroed migration path block.
    pub(crate) fn new(
        len: usize,
        progress: std::sync::Arc<crate::thr_progress::ThrProgress>,
    ) -> Self {
        let stride = align_up(
            block_paths_offset() + len * std::mem::size_of::<crate::balance::MigrationPath>(),
            64,
        );
        let layout = Layout::from_size_align(stride * 8, 64).unwrap();
        // SAFETY: the layout is non-zero and valid; allocation is initialized below.
        let pool_base = unsafe { alloc(layout) };
        assert!(
            !pool_base.is_null(),
            "migration path pool allocation failed"
        );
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
        Self {
            current: AtomicPtr::new(current),
            len,
            progress,
            pool: UnsafeCell::new(MigrationPathPool {
                free,
                retired_first: std::ptr::null_mut(),
                retired_last: std::ptr::null_mut(),
            }),
            pool_base,
            stride,
        }
    }

    #[cfg(test)]
    fn delay_read(&self) -> MigrationReadDelay<'_> {
        let handle = crate::thr_progress::unmanaged_delay(&self.progress);
        MigrationReadDelay {
            progress: &self.progress,
            handle: match handle {
                crate::thr_progress::DelayHandle::Managed => None,
                unmanaged => Some(unmanaged),
            },
        }
    }

    /// `erts_get_migration_paths()`: the published paths, one per run queue, or `None` on a
    /// thread that is not a managed thread of this runtime. The block stays valid until the
    /// calling managed thread next passes thread progress (it is retired with
    /// `erts_thr_progress_later`); callers read it within one step, never across a progress
    /// point.
    // Port of erts/emulator/beam/erl_process.h:2470-2483 (erts_get_migration_paths_managed:
    // erts_atomic_read_ddrb(&erts_migration_paths); erts_get_migration_paths), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn erts_get_migration_paths(&self) -> Option<&[crate::balance::MigrationPath]> {
        if !crate::thr_progress::is_managed_thread_of(&self.progress) {
            return None;
        }
        let block = self.current.load(Ordering::Acquire);
        // SAFETY: `current` always holds a live published block with `len` trailing paths, and a
        // managed thread keeps it live until its next thread progress (retire_mpaths).
        Some(unsafe { std::slice::from_raw_parts(block_paths(block), self.len) })
    }

    /// Copy a block for the serialized balance updater, which excludes other publishers.
    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Vec<crate::balance::MigrationPath> {
        let _delay = self.delay_read();
        let block = self.current.load(Ordering::Acquire);
        // SAFETY: unmanaged delay prevents retirement while the snapshot is copied.
        unsafe { std::slice::from_raw_parts(block_paths(block), self.len).to_vec() }
    }

    /// Fill and publish a replacement while the previous block remains readable.
    pub(crate) fn publish_with(
        &self,
        fill: impl FnOnce(&mut [crate::balance::MigrationPath], &[crate::balance::MigrationPath]),
    ) {
        // SAFETY: every caller is a balance publisher holding Balance.state, the lock that
        // serializes OTP's alloc_mpaths and retire_mpaths operations.
        let pool = unsafe { &mut *self.pool.get() };
        self.sweep(pool);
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
        let old = self.current.load(Ordering::Acquire);
        // SAFETY: new is exclusively owned by this publisher; old remains current because
        // Balance.state serializes every writer until publication below.
        unsafe {
            fill(
                std::slice::from_raw_parts_mut(block_paths(new), self.len),
                std::slice::from_raw_parts(block_paths(old), self.len),
            );
        }
        let old = self.current.swap(new, Ordering::AcqRel);
        // Port of erl_process.c (retire_mpaths): the old block itself carries its progress value
        // and intrusive next link; no closure or per-publication owner is allocated.
        // SAFETY: old was the published block and Balance.state serializes its retirement.
        unsafe {
            (*old).retired_at = self.progress.later_value();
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
        while !pool.retired_first.is_null() {
            let block = pool.retired_first;
            // SAFETY: retired list is exclusively held by Balance.state.
            let (next, epoch, backing) =
                unsafe { ((*block).next, (*block).retired_at, (*block).backing) };
            if !self.progress.reached(epoch) {
                break;
            }
            pool.retired_first = next;
            if backing.is_null() {
                // SAFETY: the preallocated block returns to the intrusive freelist.
                unsafe {
                    (*block).next = pool.free;
                }
                pool.free = block;
            } else {
                // SAFETY: dynamically allocated block was allocated with this layout.
                unsafe {
                    dealloc(backing, self.block_layout());
                }
            }
        }
        if pool.retired_first.is_null() {
            pool.retired_last = std::ptr::null_mut();
        }
    }

    fn block_layout(&self) -> Layout {
        Layout::from_size_align(self.stride, 64).unwrap()
    }

    fn allocate_dynamic(&self) -> *mut MigrationPathBlock {
        // SAFETY: layout is valid; allocation is initialized before publication.
        let backing = unsafe { alloc(self.block_layout()) };
        assert!(!backing.is_null(), "migration path block allocation failed");
        let block = backing.cast::<MigrationPathBlock>();
        // SAFETY: backing is one aligned block allocation with enough trailing path space.
        unsafe {
            block.write(MigrationPathBlock {
                next: std::ptr::null_mut(),
                retired_at: 0,
                backing,
            });
            for path in 0..self.len {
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

impl Drop for MigrationPaths {
    fn drop(&mut self) {
        let current = self.current.load(Ordering::Relaxed);
        let dynamic_layout = Layout::from_size_align(self.stride, 64).unwrap();
        let pool_layout = Layout::from_size_align(self.stride * 8, 64).unwrap();
        let pool = self.pool.get_mut();
        // SAFETY: Drop runs after scheduler threads stop; all dynamic blocks are on current or
        // one of the intrusive lists, and the fixed pool is released as one allocation.
        unsafe {
            let mut block = pool.free;
            while !block.is_null() {
                let next = (*block).next;
                if !(*block).backing.is_null() {
                    dealloc((*block).backing, dynamic_layout);
                }
                block = next;
            }
            block = pool.retired_first;
            while !block.is_null() {
                let next = (*block).next;
                if !(*block).backing.is_null() {
                    dealloc((*block).backing, dynamic_layout);
                }
                block = next;
            }
            if !current.is_null() && !(*current).backing.is_null() {
                dealloc((*current).backing, dynamic_layout);
            }
            dealloc(self.pool_base, pool_layout);
        }
    }
}

impl<T: Task> Inner<T> {
    /// Resolve the normal run queue pointer in `p->run_queue` for one of this runtime's processes.
    // Port of erts/emulator/beam/erl_process.h (erts_get_runq_proc), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn process_runq(&self, rq: *mut ()) -> &ProcQueues<T> {
        // SAFETY: binding, spawn, migration and evacuation assign only pointers into this
        // runtime's stable run queue array. Borrowing Inner keeps that array alive.
        unsafe { &*rq.cast::<ProcQueues<T>>() }
    }
}

/// Allocate a Process proxy or reuse the one selected by this call to `erts_schedule`.
// Port of erts/emulator/beam/erl_process.c:6437 (make_proxy_proc), OTP-29.1.1.
pub(crate) fn make_proxy_proc<T: Task>(
    previous: Option<ProcPtr<T>>,
    process: ProcPtr<T>,
    prio: usize,
) -> ProcPtr<T> {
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
            let size = Process::<T>::ALLOCATION_SIZE;
            let payload =
                fix_alloc_payload_at(arinsal_alloc::thread_alloc_ix(), ErtsAlcType::PROC, size)
                    .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::PROC, size));
            let process = NonNull::new(payload.cast::<Process<T>>()).expect("process allocation");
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
        (&raw mut (*abi).self_pid).write(id);
        let u = std::cell::UnsafeCell::raw_get(&raw const (*abi).u);
        (&raw mut (*u).real_proc).write(process.process.as_ptr().cast());
    }
    std::mem::forget(process.inc_refc());
    proxy
}

/// Release a detached proxy and its reference to the real process.
// Port of erts/emulator/beam/erl_process.c:4057 (free_proxy_proc), OTP-29.1.1.
pub(crate) fn free_proxy_proc<T: Task>(proxy: ProcPtr<T>) {
    drop(proxy.proxy_real_proc().adopt_proxy_refc());
    debug_assert_ne!(proxy.runq_state(Ordering::Relaxed) & psflg::PROXY, 0);
    let _ = fix_free_payload_at(ErtsAlcType::PROC, proxy.process.as_ptr().cast());
}

impl<T: Task> ProcPtr<T> {
    /// The fields of `struct process` at fixed offsets, also used by a partial proxy.
    #[inline(always)]
    fn native_abi_ptr(&self) -> *mut NativeAbi {
        self.process
            .as_ptr()
            .wrapping_byte_add(T::COMMON_ID_OFFSET)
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
    pub(crate) fn try_change_runq_proc(&self, rq: &ProcQueues<T>) -> bool {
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
        if self.last.is_null() {
            // SAFETY: this pointer came from Box::into_raw and the list now owns that node.
            self.first = Some(unsafe { Box::from_raw(node_ptr) });
        } else {
            // SAFETY: last points at the owned tail node in first; this list is exclusively
            // accessed while the run-queue mutex is held.
            // SAFETY: node_ptr came from Box::into_raw and is moved into the owned next link.
            unsafe {
                (*self.last).next = Some(Box::from_raw(node_ptr));
            }
        }
        self.last = node_ptr;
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

/// The lists of one run queue.
pub(crate) struct Lists<T: Task> {
    prio: [RunPrioQueue<T>; PROC_QUEUES],
    ports: PortList,
    misc: MiscOpList,
    /// `rq->full_reds_history_sum`, guarded by `rq->mtx`.
    // Port of erts/emulator/beam/erl_process.h:498, OTP-29.1.1.
    pub(crate) full_reds_history_sum: i64,
    /// `rq->full_reds_history`, guarded by `rq->mtx`.
    // Port of erts/emulator/beam/erl_process.h:499, OTP-29.1.1.
    pub(crate) full_reds_history: [i64; crate::balance::FULL_REDS_HISTORY_SIZE],
    /// A dirty run queue: each entry stands for an `erts_proc_inc_refc` its enqueuer took,
    /// which dropping the queue gives back.
    counted: bool,
}

/// `ErtsRunPrioQueue` and `ErtsStuckBoundProcesses` both hold intrusive process pointers.
// Port of erts/emulator/beam/erl_process.h (ErtsRunPrioQueue) and erl_process.c:4253
// (ErtsStuckBoundProcesses), OTP-29.1.1.
pub(crate) struct RunPrioQueue<T: Task> {
    first: Option<ProcPtr<T>>,
    last: Option<ProcPtr<T>>,
}

impl<T: Task> Default for RunPrioQueue<T> {
    fn default() -> Self {
        Self {
            first: None,
            last: None,
        }
    }
}

impl<T: Task> RunPrioQueue<T> {
    // Port of erts/emulator/beam/erl_process.c:3942 (enqueue_process_internal), OTP-29.1.1.
    #[inline]
    pub(crate) fn push_back(&mut self, p: ProcPtr<T>) {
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
    fn unlink(&mut self, prev: Option<ProcPtr<T>>, p: ProcPtr<T>) {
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
    pub(crate) fn pop_first(&mut self) -> Option<ProcPtr<T>> {
        let p = self.first?;
        self.unlink(None, p);
        Some(p)
    }
}

/// Detached process nodes stolen from one `ErtsRunPrioQueue`.
// Port of erts/emulator/beam/erl_process.c (try_steal_task_from_victim), OTP-29.1.1.
pub(crate) struct ProcessChain<T: Task> {
    procs: RunPrioQueue<T>,
    first_prio: usize,
    queue: usize,
    counts: [usize; crate::balance::PRIO_LEVELS],
}

impl<T: Task> Default for ProcessChain<T> {
    fn default() -> Self {
        Self {
            procs: RunPrioQueue::default(),
            first_prio: 0,
            queue: 0,
            counts: [0; crate::balance::PRIO_LEVELS],
        }
    }
}

impl<T: Task> ProcessChain<T> {
    pub(crate) fn is_empty(&self) -> bool {
        self.procs.first.is_none()
    }

    pub(crate) fn counts(&self) -> &[usize; crate::balance::PRIO_LEVELS] {
        &self.counts
    }

    /// Return the first stolen process and keep the rest linked for the thief.
    // Port of erts/emulator/beam/erl_process.c (try_steal_task_from_victim), OTP-29.1.1.
    pub(crate) fn pop_first(&mut self) -> Option<ProcPtr<T>> {
        self.procs.last?.set_next(None);
        let p = self.procs.pop_first()?;
        self.counts[self.first_prio] -= 1;
        Some(p)
    }
}

impl<T: Task> Lists<T> {
    /// `counted`: a dirty run queue, whose entries stand for a reference.
    pub(crate) fn new(counted: bool) -> Self {
        Self {
            prio: std::array::from_fn(|_| RunPrioQueue::default()),
            ports: PortList::default(),
            misc: MiscOpList::default(),
            // Port of erts/emulator/beam/erl_process.c:6160-6164 (erts_init_scheduling), OTP-29.1.1.
            full_reds_history_sum: crate::balance::CHECK_BALANCE_REDS_PER_SCHED
                * crate::balance::FULL_REDS_HISTORY_SIZE as i64,
            full_reds_history: [crate::balance::CHECK_BALANCE_REDS_PER_SCHED;
                crate::balance::FULL_REDS_HISTORY_SIZE],
            counted,
        }
    }

    pub(crate) fn enqueue_port(&mut self, port: PortPtr) {
        // SAFETY: The owning run queue is locked and the port's IN_RUNQ state was claimed.
        unsafe { self.ports.push_back(port) };
    }

    pub(crate) fn pop_port(&mut self) -> Option<PortPtr> {
        // SAFETY: The owning run queue is locked.
        unsafe { self.ports.pop_front() }
    }

    pub(crate) fn enqueue_misc_op(&mut self, op: Box<MiscOp>) {
        self.misc.push_back(op);
    }

    pub(crate) fn misc_ops_is_empty(&self) -> bool {
        self.misc.is_empty()
    }

    pub(crate) fn detach_misc_ops(&mut self, max: usize) -> Option<Box<MiscOp>> {
        self.misc.detach_batch(max)
    }

    /// `enqueue_process(runq, prio, p)` without the length update: link `p` (a process or a
    /// proxy) at the tail of the queue of `prio` with `p->schedule_count` set from `prio`.
    // Port of erts/emulator/beam/erl_process.c:3957 (enqueue_process) and :3940
    // (enqueue_process_internal), OTP-29.1.1.
    #[inline]
    pub(crate) fn enqueue_process(&mut self, prio: usize, p: ProcPtr<T>) {
        let schedule_count = if prio == crate::balance::PRIORITY_LOW {
            crate::balance::RESCHEDULE_LOW
        } else {
            1
        };
        // SAFETY: the caller holds the run queue lock and owns this detached entry.
        unsafe {
            (&raw mut (*p.native_abi_ptr()).schedule_count).write(AtomicU8::new(schedule_count));
        }
        self.prio[queue_index(prio)].push_back(p);
    }

    /// Read the head's state and unlink it. The caller accounts for the state word's priority.
    // Port of erts/emulator/beam/erl_process.c:4004 (dequeue_process), OTP-29.1.1.
    #[inline]
    pub(crate) fn dequeue_process(&mut self, queue: usize, state: &mut u32) -> Option<ProcPtr<T>> {
        let rpq = &mut self.prio[queue];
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
    pub(crate) fn check_requeue_process(&mut self, queue: usize) -> bool {
        let rpq = &mut self.prio[queue];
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
    pub(crate) fn immigrate(&mut self, prio: usize, to: &ProcQueues<T>) -> Option<ProcPtr<T>> {
        let rpq = &mut self.prio[queue_index(prio)];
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
        &mut self,
        queue: usize,
        mut max: usize,
        to: &ProcQueues<T>,
    ) -> ProcessChain<T> {
        let mut chain = ProcessChain {
            queue,
            ..ProcessChain::default()
        };
        let rpq = &mut self.prio[queue];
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
    pub(crate) fn append_chain(&mut self, chain: ProcessChain<T>) {
        if chain.is_empty() {
            return;
        }
        let rpq = &mut self.prio[chain.queue];
        if let Some(last) = rpq.last {
            last.set_next(chain.procs.first);
        } else {
            rpq.first = chain.procs.first;
        }
        rpq.last = chain.procs.last;
    }
}

impl<T: Task> Drop for Lists<T> {
    fn drop(&mut self) {
        for queue in 0..PROC_QUEUES {
            let mut state = 0;
            while let Some(p) = self.dequeue_process(queue, &mut state) {
                let real = if state & psflg::PROXY != 0 {
                    let real = p.proxy_real_proc();
                    free_proxy_proc(p);
                    real
                } else {
                    p
                };
                if self.counted {
                    drop(real.adopt_dirty_runq_refc());
                }
            }
        }
    }
}

/// `rq->mtx`: an `erts_mtx_t` (`ethr_mutex`) using the platform pthread mutex implementation.
// Port of erts/lib_src/common/ethr_mutex.c (`ethr_mutex_init`, `ethr_mutex_destroy`) and
// erts/include/internal/ethr_mutex.h (`ethr_mutex_lock`, `ethr_mutex_trylock`, `ethr_mutex_unlock`),
// OTP-29.1.1.
// The lock is the first field of the run queue's own cache line, as `erts_mtx_t mtx` is the first
// field of `ErtsRunQueue` (erl_process.h) inside the cache-line aligned `ErtsAlignedRunQueue`.
#[repr(C)]
pub(crate) struct RqMutex<T> {
    #[cfg(unix)]
    raw: std::cell::UnsafeCell<libc::pthread_mutex_t>,
    #[cfg(not(unix))]
    raw: parking_lot::Mutex<()>,
    data: std::cell::UnsafeCell<T>,
}

// SAFETY: access to `data` is only through a guard, which holds the lock.
unsafe impl<T: Send> Send for RqMutex<T> {}
// SAFETY: as above.
unsafe impl<T: Send> Sync for RqMutex<T> {}

/// The lock held; dropping it is `erts_mtx_unlock`.
pub(crate) struct RqGuard<'a, T> {
    mutex: &'a RqMutex<T>,
}

// Port of erts/emulator/beam/erl_process.c:534 (ERTS_ATOMIC_FOREACH_RUNQ_X), OTP-29.1.1.
// The locks are taken, sampled and later released in run-queue index order.
pub(crate) fn atomic_foreach_runq<'a, T: super::Task, A, R>(
    queues: impl Iterator<Item = &'a super::ProcQueues<T>> + Clone,
    mut acc: A,
    mut visit: impl FnMut(A, &super::ProcQueues<T>) -> A,
    finish: impl FnOnce(A) -> R,
) -> R {
    struct Unlock<'a, T: super::Task, I: Iterator<Item = &'a super::ProcQueues<T>>> {
        remaining: I,
        locked: usize,
    }

    impl<'a, T: super::Task, I: Iterator<Item = &'a super::ProcQueues<T>>> Drop for Unlock<'a, T, I> {
        fn drop(&mut self) {
            for rq in self.remaining.by_ref().take(self.locked) {
                drop(RqGuard { mutex: &rq.lists });
            }
        }
    }

    let mut unlock = Unlock {
        remaining: queues.clone(),
        locked: 0,
    };
    for rq in queues {
        std::mem::forget(rq.lists.lock());
        unlock.locked += 1;
        acc = visit(acc, rq);
    }
    finish(acc)
}

impl<T> RqMutex<T> {
    pub(crate) fn new(data: T) -> Self {
        // PTHREAD_MUTEX_INITIALIZER is POSIX-defined as `pthread_mutex_init(.., NULL)`, the call
        // `ethr_mutex_init` makes. It is position independent until first locked, so the run
        // queue can be moved into its final place; erts initialises in place in
        // `erts_init_scheduling`.
        #[cfg(unix)]
        let raw = std::cell::UnsafeCell::new(libc::PTHREAD_MUTEX_INITIALIZER);
        #[cfg(not(unix))]
        let raw = parking_lot::Mutex::new(());
        Self {
            raw,
            data: std::cell::UnsafeCell::new(data),
        }
    }

    /// Initialize the protected fields before publishing the lock.
    pub(crate) fn get_mut(&mut self) -> &mut T {
        self.data.get_mut()
    }

    /// `erts_mtx_lock`.
    #[inline]
    pub(crate) fn lock(&self) -> RqGuard<'_, T> {
        #[cfg(unix)]
        {
            // SAFETY: `raw` was initialised in `new` and lives as long as `self`.
            let rc = unsafe { libc::pthread_mutex_lock(self.raw.get()) };
            assert_eq!(rc, 0, "pthread_mutex_lock");
        }
        #[cfg(not(unix))]
        std::mem::forget(self.raw.lock());
        RqGuard { mutex: self }
    }

    /// `erts_mtx_trylock`: `None` is EBUSY.
    #[inline]
    pub(crate) fn try_lock(&self) -> Option<RqGuard<'_, T>> {
        #[cfg(unix)]
        {
            // SAFETY: `raw` was initialised in `new` and lives as long as `self`.
            let rc = unsafe { libc::pthread_mutex_trylock(self.raw.get()) };
            match rc {
                0 => {}
                libc::EBUSY => return None,
                _ => panic!("pthread_mutex_trylock: {rc}"),
            }
        }
        #[cfg(not(unix))]
        std::mem::forget(self.raw.try_lock()?);
        Some(RqGuard { mutex: self })
    }
}

#[cfg(unix)]
impl<T> Drop for RqMutex<T> {
    fn drop(&mut self) {
        // SAFETY: no guard exists (they borrow the mutex) and it was initialised in `new`.
        let rc = unsafe { libc::pthread_mutex_destroy(self.raw.get()) };
        assert_eq!(rc, 0, "pthread_mutex_destroy");
    }
}

impl<T> std::ops::Deref for RqGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the guard holds the lock.
        unsafe { &*self.mutex.data.get() }
    }
}

impl<T> std::ops::DerefMut for RqGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the guard holds the lock, exclusively.
        unsafe { &mut *self.mutex.data.get() }
    }
}

impl<T> Drop for RqGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        #[cfg(unix)]
        // SAFETY: this guard owns the lock it releases.
        unsafe {
            let rc = libc::pthread_mutex_unlock(self.mutex.raw.get());
            assert_eq!(rc, 0, "pthread_mutex_unlock");
        }
        #[cfg(not(unix))]
        // SAFETY: this guard owns the lock whose guard `lock` forgot.
        unsafe {
            self.mutex.raw.force_unlock();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;

    use similar_asserts::assert_eq;

    use super::RqMutex;

    #[test]
    fn lock_try_lock_and_unlock() {
        let mutex = RqMutex::new(0);
        let mut guard = mutex.lock();
        assert!(mutex.try_lock().is_none());
        *guard = 1;
        drop(guard);

        let guard = mutex.try_lock().expect("unlocked mutex");
        assert_eq!(*guard, 1);
    }

    #[test]
    fn lock_serializes_contended_updates() {
        let mutex = Arc::new(RqMutex::new(0));
        thread::scope(|scope| {
            for _ in 0..4 {
                let mutex = Arc::clone(&mutex);
                scope.spawn(move || {
                    for _ in 0..1_000 {
                        *mutex.lock() += 1;
                    }
                });
            }
        });

        assert_eq!(*mutex.lock(), 4_000);
    }
}
