//! The `ErtsProcSysTask` block and its circular queues: the raw-pointer side of
//! [`super::ErtsProcSysTaskQs`].
//!
//! Port of erts/emulator/beam/erl_process.c (`struct ErtsProcSysTask_`,
//! `ERTS_PROC_SYS_TASK_SIZE`, the `q[prio]` circular lists linked by `active_sys_enqueue`,
//! unlinked by `fetch_sys_task`, spliced by `erts_set_gc_state`, and the `dirty_sys_tasks`
//! list of `save_dirty_task`), OTP-29.1.1.

use super::{ErtsProcSysTaskQs, ErtsProcSysTaskType};
use crate::{ErlOffHeap, Term, copy_struct, raw::BlockHeap, size_object};
use arinsal_alloc::sspa::SspaPool;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_thr_progress::InitOnceStatic;
use std::mem::MaybeUninit;
use std::ptr::{NonNull, null_mut};

/// `ERTS_MAX_PROC_SYS_TASK_ARGS`.
pub const ERTS_MAX_PROC_SYS_TASK_ARGS: usize = 2;

/// `struct ErtsProcSysTask_`: one `ERTS_ALC_T_PROC_SYS_TSK` block with its off-heap list
/// and trailing words for the copies of `req_id` and `arg[]`.
#[repr(C)]
pub struct ErtsProcSysTask {
    next: *mut ErtsProcSysTask,
    prev: *mut ErtsProcSysTask,
    ty: ErtsProcSysTaskType,
    prio: Term,
    requester: Term,
    reply_tag: Term,
    req_id: Term,
    req_id_sz: usize,
    arg: [Term; ERTS_MAX_PROC_SYS_TASK_ARGS],
    off_heap: ErlOffHeap,
    heap: [MaybeUninit<u64>; 0],
}

impl ErtsProcSysTask {
    /// `st->type`.
    pub fn ty(&self) -> ErtsProcSysTaskType {
        self.ty
    }
    /// `st->prio`: the priority atom of a `request_system_task` task, `NIL` otherwise.
    pub fn prio(&self) -> Term {
        self.prio
    }
    /// `st->requester`: a pid, or `NIL` for a task without reply.
    pub fn requester(&self) -> Term {
        self.requester
    }
    /// `st->reply_tag`.
    pub fn reply_tag(&self) -> Term {
        self.reply_tag
    }
    /// `st->req_id`, in the task's heap unless immediate.
    pub fn req_id(&self) -> Term {
        self.req_id
    }
    /// `st->req_id_sz`.
    pub fn req_id_sz(&self) -> usize {
        self.req_id_sz
    }
    /// `st->arg[ix]`, `THE_NON_VALUE` when not given.
    pub fn arg(&self, ix: usize) -> Term {
        self.arg[ix]
    }
}

/// An owned `ErtsProcSysTask *` that is in no queue.
pub struct SysTask(NonNull<ErtsProcSysTask>);

// SAFETY: the block is owned exclusively; its terms live in its own heap or are immediates.
unsafe impl Send for SysTask {}

impl std::ops::Deref for SysTask {
    type Target = ErtsProcSysTask;
    fn deref(&self) -> &ErtsProcSysTask {
        // SAFETY: the owner keeps the initialized block live.
        unsafe { self.0.as_ref() }
    }
}

impl SysTask {
    /// `st = erts_alloc(ERTS_ALC_T_PROC_SYS_TSK, ERTS_PROC_SYS_TASK_SIZE(tot_sz))`, then
    /// `copy_struct` of `req_id` and of every boxed `arg[i]` into `st->heap` with
    /// `st->off_heap`.
    // Port of erts/emulator/beam/erl_process.c (request_system_task, erts_schedule_cla_gc,
    // schedule_generic_sys_task), OTP-29.1.1.
    pub fn new(
        ty: ErtsProcSysTaskType,
        prio: Term,
        requester: Term,
        reply_tag: Term,
        req_id: Term,
        arg: [Term; ERTS_MAX_PROC_SYS_TASK_ARGS],
    ) -> Self {
        let sz = |term: Term| {
            if term.is_immed() || term.is_non_value() {
                0
            } else {
                size_object(term)
            }
        };
        let req_id_sz = sz(req_id);
        let arg_sz = arg.map(sz);
        let tot_sz = req_id_sz + arg_sz.iter().sum::<usize>();
        let task = Self::alloc(
            ErtsProcSysTask {
                next: null_mut(),
                prev: null_mut(),
                ty,
                prio,
                requester,
                reply_tag,
                req_id,
                req_id_sz,
                arg,
                off_heap: ErlOffHeap::default(),
                heap: [],
            },
            tot_sz,
        );
        let st = task.0.as_ptr();
        // SAFETY: the new aligned block covers the header, including the heap's starting address.
        let words = unsafe { &raw mut (*st).heap }.cast::<MaybeUninit<u64>>();
        // SAFETY: the unpublished block owns tot_sz trailing words, possibly uninitialized.
        let memory = unsafe { std::slice::from_raw_parts_mut(words, tot_sz) };
        let mut hp = BlockHeap::over_uninit(memory);
        let mut copy = |term: Term, words: usize| {
            if words == 0 {
                term
            } else {
                copy_struct(term, &mut hp, words)
            }
        };
        // SAFETY: the task exclusively owns its initialized header.
        unsafe { (*st).req_id = copy(req_id, req_id_sz) };
        for ix in 0..ERTS_MAX_PROC_SYS_TASK_ARGS {
            // SAFETY: ix selects an argument in the task's exclusively owned header.
            unsafe { (*st).arg[ix] = copy(arg[ix], arg_sz[ix]) };
        }
        // SAFETY: the task owns its header and takes ownership of the copied terms' off-heap list.
        unsafe { (*st).off_heap = hp.into_off_heap_header() };
        task
    }

    /// `schedule_generic_sys_task`'s task: `erts_alloc(ERTS_ALC_T_PROC_SYS_TSK,
    /// ERTS_PROC_SYS_TASK_SIZE(0))` with `NIL` requester, reply tag and request id, and `arg0`,
    /// `arg1` stored as they are (immediates, or a pointer word from [`Self::pointer_arg`]).
    // Port of erts/emulator/beam/erl_process.c:11634 (schedule_generic_sys_task), OTP-29.1.1.
    pub fn new_generic(ty: ErtsProcSysTaskType, arg: [Term; ERTS_MAX_PROC_SYS_TASK_ARGS]) -> Self {
        Self::alloc(
            ErtsProcSysTask {
                next: null_mut(),
                prev: null_mut(),
                ty,
                prio: Term::NIL,
                requester: Term::NIL,
                reply_tag: Term::NIL,
                req_id: Term::NIL,
                req_id_sz: 0,
                arg,
                off_heap: ErlOffHeap::default(),
                heap: [],
            },
            0,
        )
    }

    // Port of erts/emulator/beam/erl_process.c (ERTS_PROC_SYS_TASK_SIZE), OTP-29.1.1.
    fn alloc(task: ErtsProcSysTask, words: usize) -> Self {
        const { assert!(align_of::<ErtsProcSysTask>() <= align_of::<u64>()) };
        let bytes = size_of::<ErtsProcSysTask>() + words * size_of::<u64>();
        let block = erts_alloc_fnf(ErtsAlcType::PROC_SYS_TSK, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::PROC_SYS_TSK, bytes))
            .cast::<ErtsProcSysTask>();
        // SAFETY: the aligned and unpublished block covers the entire header.
        unsafe { block.as_ptr().write(task) };
        Self(block)
    }

    /// `(Eterm) ptr`: a pointer stored in `st->arg[]` as its word, read back only by the task
    /// type that stored it (`(DbFixation*)st->arg[0]`).
    pub fn pointer_arg(ptr: usize) -> Term {
        // SAFETY: the word is never read as a term: the task's heap holds no copy of it, GC
        // does not scan task arguments, and only `ERTS_PSTT_ETS_FREE_FIXATION` reads it back.
        unsafe { Term::from_raw_bits(ptr as u64) }
    }

    /// `st->arg[ix] = value` for an immediate (`ERTS_PSTT_PRIO_SIG` marks its fetch).
    pub fn set_arg(&mut self, ix: usize, value: Term) {
        debug_assert!(value.is_immed());
        // SAFETY: the owner has exclusive use of the block.
        unsafe { self.0.as_mut().arg[ix] = value };
    }

    fn into_raw(self) -> *mut ErtsProcSysTask {
        let st = self.0.as_ptr();
        std::mem::forget(self);
        st
    }

    /// # Safety
    /// `st` is an initialized block unlinked from every list, owned by the caller.
    unsafe fn from_raw(st: *mut ErtsProcSysTask) -> Self {
        // SAFETY: the caller hands over a live block.
        Self(unsafe { NonNull::new_unchecked(st) })
    }
}

impl Drop for SysTask {
    /// `erts_cleanup_offheap(&st->off_heap)`, `erts_free(ERTS_ALC_T_PROC_SYS_TSK, st)`.
    fn drop(&mut self) {
        // SAFETY: this owner holds the live task through its destructor.
        let off_heap = unsafe { self.0.as_ref() }.off_heap.first;
        // SAFETY: this owner releases the task's off-heap list exactly once.
        unsafe { arinsal_term::raw::cleanup_off_heap(off_heap) };
        erts_free(ErtsAlcType::PROC_SYS_TSK, self.0.cast());
    }
}

/// `ErtsProcSysTaskQs.q[]`: the first task of each priority's circular list, `NULL` when empty.
#[repr(transparent)]
pub struct TaskLists([*mut ErtsProcSysTask; 4]);

// SAFETY: the lists own their blocks; see [`SysTask`].
unsafe impl Send for TaskLists {}

impl Default for TaskLists {
    fn default() -> Self {
        Self([null_mut(); 4])
    }
}

impl TaskLists {
    /// Whether list `prio` is empty.
    pub fn is_empty(&self, prio: usize) -> bool {
        self.0[prio].is_null()
    }

    /// Link `st` last in list `prio`.
    // Port of erts/emulator/beam/erl_process.c (active_sys_enqueue, save_gc_task: the `q[prio]`
    // insertion), OTP-29.1.1.
    pub fn link_last(&mut self, prio: usize, st: SysTask) {
        let st = st.into_raw();
        let first = self.0[prio];
        if first.is_null() {
            // SAFETY: this list has taken ownership of the unlinked block.
            unsafe { (*st).next = st };
            // SAFETY: the list owns the only block of the new circular list.
            unsafe { (*st).prev = st };
            self.0[prio] = st;
        } else {
            // SAFETY: the list has taken ownership of the unlinked block.
            unsafe { (*st).next = first };
            // SAFETY: first is a live block of the owned circular list.
            let last = unsafe { (*first).prev };
            // SAFETY: the list owns the new last block.
            unsafe { (*st).prev = last };
            // SAFETY: the list exclusively owns its first block's links.
            unsafe { (*first).prev = st };
            // SAFETY: the list exclusively owns its previous last block's links.
            unsafe { (*last).next = st };
        }
    }

    /// Unlink the first task of list `prio`.
    // Port of erts/emulator/beam/erl_process.c (fetch_sys_task: the unlink of `qs->q[qbit]`),
    // OTP-29.1.1.
    pub fn unlink_first(&mut self, prio: usize) -> Option<SysTask> {
        let st = self.0[prio];
        if st.is_null() {
            return None;
        }
        // SAFETY: st is the first live block of the circular list.
        let next = unsafe { (*st).next };
        if next == st {
            self.0[prio] = null_mut();
        } else {
            // SAFETY: st is a live list member and prev is its predecessor.
            let prev = unsafe { (*st).prev };
            // SAFETY: the list exclusively owns the successor's back link.
            unsafe { (*next).prev = prev };
            // SAFETY: the list exclusively owns the predecessor's forward link.
            unsafe { (*prev).next = next };
            self.0[prio] = next;
        }
        // SAFETY: the list still owns the unlinked block.
        unsafe { (*st).next = null_mut() };
        // SAFETY: the list still owns the unlinked block.
        unsafe { (*st).prev = null_mut() };
        // SAFETY: the block is live and no list reaches it now.
        Some(unsafe { SysTask::from_raw(st) })
    }

    /// Splice list `prio` of `front` in front of this one's.
    // Port of erts/emulator/beam/erl_process.c:11843-11925 (erts_set_gc_state), OTP-29.1.1.
    pub fn splice_front(&mut self, prio: usize, front: &mut Self) {
        let first1 = std::mem::replace(&mut front.0[prio], null_mut());
        if first1.is_null() {
            return;
        }
        let first2 = self.0[prio];
        if !first2.is_null() {
            // SAFETY: first1 heads the live circular list transferred from front.
            let last1 = unsafe { (*first1).prev };
            // SAFETY: first2 heads this list's live circular list.
            let last2 = unsafe { (*first2).prev };
            // SAFETY: last1 belongs to the transferred list and is exclusively owned.
            unsafe { (*last1).next = first2 };
            // SAFETY: first2 belongs to this list and is exclusively owned.
            unsafe { (*first2).prev = last1 };
            // SAFETY: last2 belongs to this list and is exclusively owned.
            unsafe { (*last2).next = first1 };
            // SAFETY: first1 belongs to the transferred list and is exclusively owned.
            unsafe { (*first1).prev = last2 };
        }
        self.0[prio] = first1;
    }

    /// The tasks of list `prio`, first to last.
    pub fn iter(&self, prio: usize) -> impl Iterator<Item = &ErtsProcSysTask> {
        let first = self.0[prio];
        let mut st = first;
        std::iter::from_fn(move || {
            if st.is_null() {
                return None;
            }
            // SAFETY: `st` is a block of the borrowed list.
            let task = unsafe { &*st };
            st = if task.next == first {
                null_mut()
            } else {
                task.next
            };
            Some(task)
        })
    }
}

impl Drop for TaskLists {
    fn drop(&mut self) {
        for prio in 0..self.0.len() {
            while self.unlink_first(prio).is_some() {}
        }
    }
}

/// `p->dirty_sys_tasks`: tasks waiting for dirty execution, linked through `next`, last saved
/// first.
// Port of erts/emulator/beam/erl_process.c (save_dirty_task, erts_execute_dirty_system_task,
// cleanup_sys_tasks), OTP-29.1.1.
#[repr(transparent)]
pub struct DirtySysTasks(*mut ErtsProcSysTask);

// SAFETY: the list owns its blocks; see [`SysTask`].
unsafe impl Send for DirtySysTasks {}

impl Default for DirtySysTasks {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl DirtySysTasks {
    /// No task waits (`p->dirty_sys_tasks = NULL`).
    pub const EMPTY: Self = Self(null_mut());

    /// Whether no task waits.
    pub fn is_empty(&self) -> bool {
        self.0.is_null()
    }

    /// `st->next = p->dirty_sys_tasks; p->dirty_sys_tasks = st;`.
    pub fn push(&mut self, st: SysTask) {
        let st = st.into_raw();
        // SAFETY: `st` is an owned unlinked block.
        unsafe { (*st).next = self.0 };
        self.0 = st;
    }

    /// `st = p->dirty_sys_tasks; p->dirty_sys_tasks = st->next;`.
    pub fn pop(&mut self) -> Option<SysTask> {
        let st = self.0;
        if st.is_null() {
            return None;
        }
        // SAFETY: `st` is the first block of this owned list.
        self.0 = unsafe { (*st).next };
        // SAFETY: the list still owns the now unlinked block.
        unsafe { (*st).next = null_mut() };
        // SAFETY: the block is live and no list reaches it now.
        Some(unsafe { SysTask::from_raw(st) })
    }

    /// The waiting tasks, last saved first.
    pub fn iter(&self) -> impl Iterator<Item = &ErtsProcSysTask> {
        let mut st = self.0;
        std::iter::from_fn(move || {
            // SAFETY: `st` is null or a block of the borrowed list.
            let task = unsafe { st.as_ref() }?;
            st = task.next;
            Some(task)
        })
    }
}

impl Drop for DirtySysTasks {
    fn drop(&mut self) {
        while self.pop().is_some() {}
    }
}

/// `proc_sys_task_queues_pre_alloc`: the scheduler-preferred pool of queue sets.
// Port of erts/emulator/beam/erl_process.c (ERTS_SCHED_PREF_QUICK_ALLOC_IMPL(proc_sys_task_queues,
// ErtsProcSysTaskQs, 50, ERTS_ALC_T_PROC_SYS_TSK_QS)), OTP-29.1.1.
static PROC_SYS_TASK_QUEUES_PRE: InitOnceStatic<SspaPool> = InitOnceStatic::new();

/// `ERTS_PRE_ALLOC_SIZE(50)`.
// Port of erts/emulator/beam/erl_alloc.h (ERTS_PRE_ALLOC_SIZE), OTP-29.1.1.
const PROC_SYS_TASK_QUEUES_PREALC_SZ: usize = 50;

/// `init_proc_sys_task_queues_alloc()`, run by `erts_init_scheduling` after thread progress is
/// set up.
// Port of erts/emulator/beam/erl_process.c:6102 (erts_init_scheduling), OTP-29.1.1.
pub fn init_proc_sys_task_queues_alloc(schedulers: usize) {
    let pool = SspaPool::new(
        size_of::<ErtsProcSysTaskQs>(),
        PROC_SYS_TASK_QUEUES_PREALC_SZ,
        schedulers,
    )
    .expect("erts_init_scheduling runs after erts_thr_progress_init");
    PROC_SYS_TASK_QUEUES_PRE.init(pool);
}

/// An `ErtsProcSysTaskQs *` from `proc_sys_task_queues_alloc`: `p->sys_task_qs` or the
/// `ERTS_PSD_DELAYED_GC_TASK_QS` value. Dropping it is `proc_sys_task_queues_free`.
#[repr(transparent)]
pub struct SysTaskQsRef(NonNull<ErtsProcSysTaskQs>);

// SAFETY: the block is owned exclusively, as its task lists; see [`SysTask`].
unsafe impl Send for SysTaskQsRef {}

impl std::ops::Deref for SysTaskQsRef {
    type Target = ErtsProcSysTaskQs;
    fn deref(&self) -> &ErtsProcSysTaskQs {
        // SAFETY: the owner keeps the initialized block live.
        unsafe { self.0.as_ref() }
    }
}

impl std::ops::DerefMut for SysTaskQsRef {
    fn deref_mut(&mut self) -> &mut ErtsProcSysTaskQs {
        // SAFETY: the owner has exclusive use of the block.
        unsafe { self.0.as_mut() }
    }
}

impl SysTaskQsRef {
    /// `qs = proc_sys_task_queues_alloc()` initialized to hold only `st` in queue `prio`
    /// (`qmask = 1 << prio`, `ncount = 0`).
    // Port of erts/emulator/beam/erl_process.c (ERTS_SCHED_PREF_QUICK_ALLOC_IMPL: NAME##_alloc;
    // active_sys_enqueue and save_gc_task allocating the queue set with the first task),
    // OTP-29.1.1.
    pub fn alloc(prio: usize, st: SysTask) -> Self {
        let no = arinsal_erts_process::erts_get_scheduler_id();
        let pre = (no != 0)
            .then(|| PROC_SYS_TASK_QUEUES_PRE.get().alloc(no - 1))
            .flatten();
        let bytes = size_of::<ErtsProcSysTaskQs>();
        let block = pre
            .unwrap_or_else(|| {
                erts_alloc_fnf(ErtsAlcType::PROC_SYS_TSK_QS, bytes)
                    .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::PROC_SYS_TSK_QS, bytes))
            })
            .cast::<ErtsProcSysTaskQs>();
        let mut qs = ErtsProcSysTaskQs::empty();
        qs.enqueue(prio, st);
        // SAFETY: the new aligned block has the queue set's size and is unpublished.
        unsafe { block.as_ptr().write(qs) };
        Self(block)
    }

    /// The pointer stored in `ERTS_PSD_DELAYED_GC_TASK_QS`.
    pub fn into_raw(self) -> *mut ErtsProcSysTaskQs {
        let qs = self.0.as_ptr();
        std::mem::forget(self);
        qs
    }

    /// # Safety
    /// `qs` came from [`Self::into_raw`] and is handed over to the caller.
    pub unsafe fn from_raw(qs: *mut ErtsProcSysTaskQs) -> Self {
        // SAFETY: the caller hands over a live block.
        Self(unsafe { NonNull::new_unchecked(qs) })
    }
}

impl Drop for SysTaskQsRef {
    /// `proc_sys_task_queues_free(qs)`: back to the scheduler pool, else
    /// `erts_free(ERTS_ALC_T_PROC_SYS_TSK_QS, qs)`.
    // Port of erts/emulator/beam/erl_process.c (ERTS_SCHED_PREF_QUICK_ALLOC_IMPL: NAME##_free),
    // OTP-29.1.1.
    fn drop(&mut self) {
        // SAFETY: the block is owned here and dropped once; its lists free any task left.
        unsafe { std::ptr::drop_in_place(self.0.as_ptr()) };
        let block = self.0.cast::<u8>();
        let cix = arinsal_erts_process::erts_get_scheduler_id() as isize - 1;
        if !PROC_SYS_TASK_QUEUES_PRE.get().free(cix, block) {
            erts_free(ErtsAlcType::PROC_SYS_TSK_QS, block);
        }
    }
}
