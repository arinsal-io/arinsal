//! Intrusive per-priority lists and the published migration path block.
//!
//! Port of erts/emulator/beam/erl_process.h (`ErtsRunPrioQueue` { first, last } and
//! `Process.next`, a singly linked list) and erl_process.c (`enqueue_process_internal`, `dequeue_process`,
//! `unqueue_process`, the `ERTS_PSFLG_PROXY` entries made by `active_sys_enqueue`), OTP-29.1.1.
//!
//! A node is either a process (links in `Process.rq_link`; `IN_RUNQ` lives in the process state word) or a
//! proxy (a small heap node that stands for a process already queued at a lower priority).
//! A proxy owns one counted reference to its process (make_proxy_proc); a process node is a
//! bare `Process *` (the `erts_proc_inc_refc` of a dirty run queue, erl_process.c:6846/6886,
//! is the enqueuer's and the dirty scheduler's, not the node's). The links are only touched
//! by the thread that holds the run queue lock, which is the argument of every SAFETY comment
//! below.

use std::alloc::{Layout, alloc, dealloc};
use std::cell::UnsafeCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, AtomicU8, AtomicUsize, Ordering};

use crate::proc_ref::{ProcPtr, ProcRef};
use crate::{PROC_QUEUES, Task};
use arinsal_drv::ports::raw::PortList;

/// `esdp->run_queue`: the run queue of one scheduler, a normal run queue (`run_queues[ix]`)
/// or a dirty pool's, held with the `Inner` it lives in so that the pointer stays valid.
// Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData_.run_queue) and erl_process.c
// (init_scheduler_data: `esdp->run_queue = runq` for every scheduler type), OTP-29.1.1.
pub(crate) struct EsdpRunQueue<T: Task> {
    _inner: Arc<crate::Inner<T>>,
    runq: std::ptr::NonNull<crate::run_queue::ProcQueues<T>>,
}

impl<T: Task> EsdpRunQueue<T> {
    /// Normal run queue `ix` (`ERTS_RUNQ_IX(ix)`).
    pub(crate) fn normal(inner: &Arc<crate::Inner<T>>, ix: usize) -> Self {
        Self {
            runq: std::ptr::NonNull::from(&inner.run_queues[ix]),
            _inner: Arc::clone(inner),
        }
    }

    /// The run queue of dirty pool `pool` (`ERTS_DIRTY_CPU_RUNQ`, `ERTS_DIRTY_IO_RUNQ`).
    pub(crate) fn dirty(inner: &Arc<crate::Inner<T>>, pool: usize) -> Self {
        Self {
            runq: std::ptr::NonNull::from(&inner.dirty[pool].procs),
            _inner: Arc::clone(inner),
        }
    }

    /// `esdp->run_queue`.
    #[inline(always)]
    pub(crate) fn get(&self) -> &crate::run_queue::ProcQueues<T> {
        // SAFETY: `runq` points into the `Inner` this value holds (its `run_queues` slice or a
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

    /// Read one published path while the calling managed thread holds the block live.
    #[inline]
    pub(crate) fn flags(&self, ix: usize) -> u32 {
        self.erts_get_migration_paths()
            .map_or(0, |mps| mps[ix].flags)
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

/// Tag bit of a node address that names a [`Proxy`].
const PROXY: usize = 1;

/// The `next` link (`Process.next`, erl_process.h:1104) and queue state in a process (or
/// proxy). Relaxed atomics: all accesses are under the run queue lock, which orders them.
#[derive(Default)]
pub(crate) struct RqLink {
    next: AtomicUsize,
    /// `Process.schedule_count`.
    schedule_count: AtomicU8,
    /// `ERTS_PSFLGS_GET_PRQ_PRIO` of the entry: the priority its run queue length counts.
    prio: AtomicU8,
}

/// `ERTS_PSFLG_PROXY` entry: a second queue entry of a process.
struct Proxy<T: Task> {
    link: RqLink,
    process: ProcRef<T>,
}

/// `Process *` as a run queue links it: the process itself, or a proxy of it
/// (`ERTS_PSFLG_PROXY`, `proxy->u.real_proc`). `enqueue_process` links one,
/// `dequeue_process` / `unqueue_process` hand it back. A proxy owns its box and the counted
/// reference `make_proxy_proc` took; dropping the handle of a proxy is `free_proxy_proc`.
/// A process entry owns nothing: a dirty run queue's `erts_proc_inc_refc` is taken by the
/// caller of `enqueue_process` and given back by the dirty scheduler
/// ([`ProcPtr::adopt_dirty_runq_refc`]), as in erts.
// Port of erts/emulator/beam/erl_process.c:3957-4064 (enqueue_process, dequeue_process,
// unqueue_process, free_proxy_proc) and :6437 (make_proxy_proc), OTP-29.1.1.
pub(crate) struct RunqProc<T: Task> {
    node: usize,
    _marker: std::marker::PhantomData<ProcRef<T>>,
}

impl<T: Task> RunqProc<T> {
    /// The entry `add2runq` / `schedule_out_process` enqueue for `process`: the process itself
    /// or, with `proxy` (`enqueue < 0`), `make_proxy_proc(NULL, proc, prio)`.
    // Port of erts/emulator/beam/erl_process.c:6437 (make_proxy_proc: erts_proc_inc_refc),
    // :6836 and :6879, OTP-29.1.1.
    #[inline]
    pub(crate) fn make(process: &ProcRef<T>, proxy: bool) -> Self {
        let node = if proxy {
            let boxed = Box::new(Proxy {
                link: RqLink::default(),
                process: ProcPtr::of(process).inc_refc(),
            });
            Box::into_raw(boxed) as usize | PROXY
        } else {
            ProcPtr::of(process).into_raw() as usize
        };
        Self {
            node,
            _marker: std::marker::PhantomData,
        }
    }

    /// `state & ERTS_PSFLG_PROXY`.
    #[inline(always)]
    pub(crate) fn is_proxy(&self) -> bool {
        self.node & PROXY != 0
    }

    /// `p` of a process entry, `proxy->u.real_proc` of a proxy.
    #[inline(always)]
    pub(crate) fn real_proc(&self) -> ProcPtr<T> {
        // SAFETY: the handle names a live process: a proxy's box (owned by the handle) holds a
        // counted reference, and a process entry is alive while it is queued or dequeued and
        // not yet run (see [`ProcPtr`]).
        unsafe { with_node::<T, _>(self.node, |_, process| ProcPtr::of(process)) }
    }

    fn into_node(self) -> usize {
        let node = self.node;
        std::mem::forget(self);
        node
    }

    /// The handle of `node`, which its list just unlinked.
    fn from_node(node: usize) -> Self {
        Self {
            node,
            _marker: std::marker::PhantomData,
        }
    }
}

impl<T: Task> Drop for RunqProc<T> {
    /// `free_proxy_proc` for a proxy; a process entry holds nothing.
    // Port of erts/emulator/beam/erl_process.c:4057 (free_proxy_proc), OTP-29.1.1.
    #[inline]
    fn drop(&mut self) {
        if self.node & PROXY != 0 {
            // SAFETY: the proxy box was allocated by `make` and is owned by this handle.
            drop(unsafe { Box::from_raw((self.node & !PROXY) as *mut Proxy<T>) });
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
    first: [usize; PROC_QUEUES],
    last: [usize; PROC_QUEUES],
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
    _marker: std::marker::PhantomData<ProcRef<T>>,
}

/// Detached process nodes stolen from one `ErtsRunPrioQueue`.
// Port of erts/emulator/beam/erl_process.c (try_steal_task_from_victim), OTP-29.1.1.
pub(crate) struct ProcessChain<T: Task> {
    first: usize,
    last: usize,
    queue: usize,
    counts: [usize; crate::balance::PRIO_LEVELS],
    _marker: std::marker::PhantomData<ProcRef<T>>,
}

impl<T: Task> Default for ProcessChain<T> {
    fn default() -> Self {
        Self {
            first: 0,
            last: 0,
            queue: 0,
            counts: [0; crate::balance::PRIO_LEVELS],
            _marker: std::marker::PhantomData,
        }
    }
}

impl<T: Task> ProcessChain<T> {
    pub(crate) fn is_empty(&self) -> bool {
        self.first == 0
    }

    pub(crate) fn len(&self) -> usize {
        self.counts.iter().sum()
    }

    pub(crate) fn counts(&self) -> &[usize; crate::balance::PRIO_LEVELS] {
        &self.counts
    }

    // Port of erts/emulator/beam/erl_process.c (try_steal_task_from_victim), OTP-29.1.1.
    pub(crate) fn visit_all(&self, mut visit: impl FnMut(&ProcRef<T>)) {
        let mut node = self.first;
        while node != 0 {
            // SAFETY: node is linked in this exclusively owned detached chain.
            let next = unsafe {
                with_node::<T, _>(node, |link, process| {
                    visit(process);
                    link.next.load(Ordering::Relaxed)
                })
            };
            node = next;
        }
    }

    /// Return the first runnable node and keep the rest linked for the thief.
    // Port of erts/emulator/beam/erl_process.c (try_steal_task_from_victim), OTP-29.1.1.
    pub(crate) fn pop_first(&mut self) -> Option<(RunqProc<T>, usize)> {
        let node = self.first;
        if node == 0 {
            return None;
        }
        // SAFETY: node is owned by this detached chain.
        let (next, prio) = unsafe {
            with_node::<T, _>(node, |link, _| {
                (
                    link.next.load(Ordering::Relaxed),
                    link.prio.load(Ordering::Relaxed),
                )
            })
        };
        self.first = next;
        if next == 0 {
            self.last = 0;
        }
        self.counts[usize::from(prio)] -= 1;
        Some((RunqProc::from_node(node), usize::from(prio)))
    }
}

impl<T: Task> Drop for ProcessChain<T> {
    fn drop(&mut self) {
        while let Some((p, _)) = self.pop_first() {
            drop(p);
        }
    }
}

// SAFETY: the lists hold bare pointers to `Process<T>`, which is `Send + Sync` (the bound
// `ProcRef<T>: Send` of proc_ref.rs), and proxies that own a reference; the raw addresses are
// never shared outside the lock.
unsafe impl<T: Task> Send for Lists<T> where ProcRef<T>: Send {}

/// Run `f` on the link and process of `node`.
///
/// # Safety
///
/// `node` is linked in a list the caller holds the lock of, or owned by a [`RunqProc`] (so its
/// process is alive, see [`ProcPtr`], and, if tagged, its `Proxy` box is alive).
#[inline(always)]
unsafe fn with_node<T: Task, R>(node: usize, f: impl FnOnce(&RqLink, &ProcRef<T>) -> R) -> R {
    if node & PROXY == 0 {
        // SAFETY: per the contract the process block `node` names is alive.
        unsafe { ProcRef::<T>::with_borrowed(node as *mut (), |p| f(&p.rq_link, p)) }
    } else {
        // SAFETY: per the contract the box made by `RunqProc::make` is alive.
        let proxy = unsafe { &*((node & !PROXY) as *const Proxy<T>) };
        f(&proxy.link, &proxy.process)
    }
}

impl<T: Task> Lists<T> {
    /// `counted`: a dirty run queue, whose entries stand for a reference.
    pub(crate) fn new(counted: bool) -> Self {
        Self {
            first: [0; PROC_QUEUES],
            last: [0; PROC_QUEUES],
            ports: PortList::default(),
            misc: MiscOpList::default(),
            // Port of erts/emulator/beam/erl_process.c:6160-6164 (erts_init_scheduling), OTP-29.1.1.
            full_reds_history_sum: crate::balance::CHECK_BALANCE_REDS_PER_SCHED
                * crate::balance::FULL_REDS_HISTORY_SIZE as i64,
            full_reds_history: [crate::balance::CHECK_BALANCE_REDS_PER_SCHED;
                crate::balance::FULL_REDS_HISTORY_SIZE],
            counted,
            _marker: std::marker::PhantomData,
        }
    }

    pub(crate) fn enqueue_port(&mut self, port: Arc<dyn crate::RunPort>) {
        // SAFETY: The owning run queue is locked and the port's IN_RUNQ state was claimed.
        unsafe { self.ports.push_back(port) };
    }

    pub(crate) fn pop_port(&mut self) -> Option<Arc<dyn crate::RunPort>> {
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
    pub(crate) fn enqueue_process(&mut self, prio: usize, p: RunqProc<T>) {
        let schedule_count = if prio == crate::balance::PRIORITY_LOW {
            crate::balance::RESCHEDULE_LOW
        } else {
            1
        };
        self.link_tail(
            crate::queue_index(prio),
            p.into_node(),
            schedule_count,
            prio as u8,
        );
    }

    /// Link `node` at the tail of `queue`.
    #[inline(always)]
    fn link_tail(&mut self, queue: usize, node: usize, schedule_count: u8, prio: u8) {
        let prev = self.last[queue];
        // SAFETY: `node` was just handed to the list, `prev` is the list's last node, and the
        // caller holds the lock.
        unsafe {
            with_node::<T, _>(node, |link, _| {
                link.next.store(0, Ordering::Relaxed);
                link.schedule_count.store(schedule_count, Ordering::Relaxed);
                link.prio.store(prio, Ordering::Relaxed);
            });
            if prev == 0 {
                self.first[queue] = node;
            } else {
                with_node::<T, _>(prev, |link, _| link.next.store(node, Ordering::Relaxed));
            }
        }
        self.last[queue] = node;
    }

    /// `unqueue_process_no_update_lengths`: unlink `node` (whose predecessor is `prev`, 0 for
    /// the head) from `queue`; returns `node` and the priority it was counted at.
    // Port of erts/emulator/beam/erl_process.c:3975 (unqueue_process_no_update_lengths),
    // OTP-29.1.1.
    #[inline(always)]
    fn unqueue_process(&mut self, queue: usize, node: usize, prev: usize) -> (RunqProc<T>, usize) {
        // SAFETY: `node` is in `queue` and `prev` precedes it; the caller holds the lock.
        let (next, prio) = unsafe {
            with_node::<T, _>(node, |link, _| {
                (
                    link.next.load(Ordering::Relaxed),
                    link.prio.load(Ordering::Relaxed),
                )
            })
        };
        // SAFETY: as above for `prev` and `next`.
        unsafe {
            if prev == 0 {
                self.first[queue] = next;
            } else {
                with_node::<T, _>(prev, |link, _| link.next.store(next, Ordering::Relaxed));
            }
        }
        if next == 0 {
            self.last[queue] = prev;
        }
        (RunqProc::from_node(node), usize::from(prio))
    }

    /// `dequeue_process` without the length update: unlink the head of `queue`; returns it and
    /// the priority it was counted at (`ERTS_PSFLGS_GET_PRQ_PRIO(state)`).
    // Port of erts/emulator/beam/erl_process.c:4004 (dequeue_process), OTP-29.1.1.
    #[inline]
    pub(crate) fn dequeue_process(&mut self, queue: usize) -> Option<(RunqProc<T>, usize)> {
        let node = self.first[queue];
        if node == 0 {
            return None;
        }
        Some(self.unqueue_process(queue, node, 0))
    }

    /// `check_requeue_process`: count a head visit of the first entry; move it to the tail while
    /// it still has to wait and is not alone. Returns whether it moved.
    // Port of erts/emulator/beam/erl_process.c:4041 (check_requeue_process), OTP-29.1.1.
    #[inline]
    pub(crate) fn check_requeue_process(&mut self, queue: usize) -> bool {
        let node = self.first[queue];
        if node == 0 {
            return false;
        }
        // SAFETY: `node` is the head; the caller holds the lock.
        let (count, next) = unsafe {
            with_node::<T, _>(node, |link, _| {
                let count = link
                    .schedule_count
                    .load(Ordering::Relaxed)
                    .saturating_sub(1);
                link.schedule_count.store(count, Ordering::Relaxed);
                (count, link.next.load(Ordering::Relaxed))
            })
        };
        if count == 0 || next == 0 {
            return false;
        }
        let last = self.last[queue];
        // SAFETY: `node` and `last` are nodes of this list; the caller holds the lock.
        unsafe {
            with_node::<T, _>(last, |link, _| link.next.store(node, Ordering::Relaxed));
            with_node::<T, _>(node, |link, _| link.next.store(0, Ordering::Relaxed));
        }
        self.first[queue] = next;
        self.last[queue] = node;
        true
    }

    /// Unlink up to `max` entries, front to back, whose process `accept`s.
    pub(crate) fn take(
        &mut self,
        queue: usize,
        max: usize,
        mut accept: impl FnMut(&ProcRef<T>) -> bool,
    ) -> Vec<(RunqProc<T>, usize)> {
        let mut taken = Vec::new();
        let mut prev = 0;
        let mut node = self.first[queue];
        while node != 0 && taken.len() < max {
            // SAFETY: `node` is in `queue`; the caller holds the lock.
            let (next, ok) = unsafe {
                with_node::<T, _>(node, |link, process| {
                    (link.next.load(Ordering::Relaxed), accept(process))
                })
            };
            if ok {
                taken.push(self.unqueue_process(queue, node, prev));
            } else {
                prev = node;
            }
            node = next;
        }
        taken
    }

    /// Detach accepted process nodes into the chain used by `try_steal_task_from_victim`.
    // Port of erts/emulator/beam/erl_process.c (try_steal_task_from_victim), OTP-29.1.1.
    pub(crate) fn take_chain(
        &mut self,
        queue: usize,
        max: usize,
        mut accept: impl FnMut(&ProcRef<T>) -> bool,
    ) -> ProcessChain<T> {
        let mut chain = ProcessChain {
            queue,
            ..ProcessChain::default()
        };
        let mut prev = 0;
        let mut node = self.first[queue];
        while node != 0 && chain.len() < max {
            // SAFETY: node is in queue; the caller holds the run-queue mutex.
            let (next, prio, ok) = unsafe {
                with_node::<T, _>(node, |link, process| {
                    (
                        link.next.load(Ordering::Relaxed),
                        link.prio.load(Ordering::Relaxed),
                        accept(process),
                    )
                })
            };
            if ok {
                // SAFETY: prev and next are adjacent nodes in the victim list. The victim's
                // run-queue mutex is held, and chain owns the detached nodes after this update.
                unsafe {
                    if prev == 0 {
                        self.first[queue] = next;
                    } else {
                        with_node::<T, _>(prev, |link, _| link.next.store(next, Ordering::Relaxed));
                    }
                    if next == 0 {
                        self.last[queue] = prev;
                    }
                    with_node::<T, _>(node, |link, _| link.next.store(0, Ordering::Relaxed));
                    if chain.last == 0 {
                        chain.first = node;
                    } else {
                        with_node::<T, _>(chain.last, |link, _| {
                            link.next.store(node, Ordering::Relaxed)
                        });
                    }
                }
                chain.last = node;
                chain.counts[usize::from(prio)] += 1;
            } else {
                prev = node;
            }
            node = next;
        }
        chain
    }

    /// Splice a detached chain at the tail of its priority queue.
    // Port of erts/emulator/beam/erl_process.c (try_steal_task_from_victim), OTP-29.1.1.
    pub(crate) fn append_chain(&mut self, chain: &mut ProcessChain<T>) {
        if chain.is_empty() {
            return;
        }
        let queue = chain.queue;
        let first = chain.first;
        let last = chain.last;
        let prev = self.last[queue];
        // SAFETY: chain exclusively owns its detached nodes, this list is protected by the
        // thief's run-queue mutex, and neither chain nor list has another writer.
        unsafe {
            if prev == 0 {
                self.first[queue] = first;
            } else {
                with_node::<T, _>(prev, |link, _| link.next.store(first, Ordering::Relaxed));
            }
        }
        self.last[queue] = last;
        chain.first = 0;
        chain.last = 0;
        chain.counts = [0; crate::balance::PRIO_LEVELS];
    }

    /// Unlink every entry of every queue.
    pub(crate) fn drain(&mut self) -> Vec<(RunqProc<T>, usize)> {
        let mut all = Vec::new();
        for queue in 0..PROC_QUEUES {
            while let Some(entry) = self.dequeue_process(queue) {
                all.push(entry);
            }
        }
        all
    }
}

impl<T: Task> Drop for Lists<T> {
    fn drop(&mut self) {
        for (p, _) in self.drain() {
            if self.counted {
                drop(p.real_proc().adopt_dirty_runq_refc());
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
