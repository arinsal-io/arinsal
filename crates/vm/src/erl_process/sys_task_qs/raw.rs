//! The `ErtsProcSysTask` block and its circular queues: the raw-pointer side of
//! [`super::ErtsProcSysTaskQs`].
//!
//! Port of erts/emulator/beam/erl_process.c (`struct ErtsProcSysTask_`,
//! `ERTS_PROC_SYS_TASK_SIZE`, the `q[prio]` circular lists linked by `active_sys_enqueue`,
//! unlinked by `fetch_sys_task`, spliced by `erts_set_gc_state`, and the `dirty_sys_tasks`
//! list of `save_dirty_task`), OTP-29.1.1.

use super::ErtsProcSysTaskQs;
use crate::signals::RemoteOp;
use arinsal_alloc::sspa::SspaPool;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_term::message::HeapFragment;
use arinsal_term::{Term, copy_struct, size_object};
use std::ptr::{NonNull, null_mut};
use std::sync::OnceLock;

/// `ERTS_MAX_PROC_SYS_TASK_ARGS`.
pub const ERTS_MAX_PROC_SYS_TASK_ARGS: usize = 2;

/// `struct ErtsProcSysTask_`: one `ERTS_ALC_T_PROC_SYS_TSK` block. `off_heap` and `heap[]` are
/// the inline `hfrag` (its `off_heap` and trailing words), which holds the copies of `req_id`
/// and `arg[]`.
#[repr(C)]
pub struct ErtsProcSysTask {
    next: *mut ErtsProcSysTask,
    prev: *mut ErtsProcSysTask,
    ty: RemoteOp,
    prio: Term,
    requester: Term,
    reply_tag: Term,
    req_id: Term,
    req_id_sz: usize,
    arg: [Term; ERTS_MAX_PROC_SYS_TASK_ARGS],
    hfrag: HeapFragment,
}

impl ErtsProcSysTask {
    /// `st->type`.
    pub fn ty(&self) -> RemoteOp {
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
        ty: RemoteOp,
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
        let bytes = size_of::<ErtsProcSysTask>() + tot_sz * size_of::<Term>();
        let block = erts_alloc_fnf(ErtsAlcType::PROC_SYS_TSK, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::PROC_SYS_TSK, bytes))
            .cast::<ErtsProcSysTask>();
        let st = block.as_ptr();
        // SAFETY: the new aligned block covers the header and `tot_sz` trailing words; it is
        // unpublished, so it is written in place before anyone reads it.
        unsafe {
            std::ptr::addr_of_mut!((*st).next).write(null_mut());
            std::ptr::addr_of_mut!((*st).prev).write(null_mut());
            std::ptr::addr_of_mut!((*st).ty).write(ty);
            std::ptr::addr_of_mut!((*st).prio).write(prio);
            std::ptr::addr_of_mut!((*st).requester).write(requester);
            std::ptr::addr_of_mut!((*st).reply_tag).write(reply_tag);
            std::ptr::addr_of_mut!((*st).req_id_sz).write(req_id_sz);
            let mut hp = arinsal_term::message::init_inline_message_fragment(
                NonNull::new_unchecked(std::ptr::addr_of_mut!((*st).hfrag)),
                tot_sz,
            );
            let mut copy = |term: Term, words: usize| {
                if words == 0 {
                    term
                } else {
                    copy_struct(term, &mut hp, words).expect("a task heap sized for its terms")
                }
            };
            std::ptr::addr_of_mut!((*st).req_id).write(copy(req_id, req_id_sz));
            let mut copied = [Term::NON_VALUE; ERTS_MAX_PROC_SYS_TASK_ARGS];
            for ix in 0..ERTS_MAX_PROC_SYS_TASK_ARGS {
                copied[ix] = copy(arg[ix], arg_sz[ix]);
            }
            std::ptr::addr_of_mut!((*st).arg).write(copied);
        }
        Self(block)
    }

    /// `schedule_generic_sys_task`'s task: `erts_alloc(ERTS_ALC_T_PROC_SYS_TSK,
    /// ERTS_PROC_SYS_TASK_SIZE(0))` with `NIL` requester, reply tag and request id, and `arg0`,
    /// `arg1` stored as they are (immediates, or a pointer word from [`Self::pointer_arg`]).
    // Port of erts/emulator/beam/erl_process.c:11634 (schedule_generic_sys_task), OTP-29.1.1.
    pub fn new_generic(ty: RemoteOp, arg: [Term; ERTS_MAX_PROC_SYS_TASK_ARGS]) -> Self {
        let bytes = size_of::<ErtsProcSysTask>();
        let block = erts_alloc_fnf(ErtsAlcType::PROC_SYS_TSK, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::PROC_SYS_TSK, bytes))
            .cast::<ErtsProcSysTask>();
        let st = block.as_ptr();
        // SAFETY: the new aligned block covers the header; it is unpublished, so it is written
        // in place before anyone reads it.
        unsafe {
            std::ptr::addr_of_mut!((*st).next).write(null_mut());
            std::ptr::addr_of_mut!((*st).prev).write(null_mut());
            std::ptr::addr_of_mut!((*st).ty).write(ty);
            std::ptr::addr_of_mut!((*st).prio).write(Term::NIL);
            std::ptr::addr_of_mut!((*st).requester).write(Term::NIL);
            std::ptr::addr_of_mut!((*st).reply_tag).write(Term::NIL);
            std::ptr::addr_of_mut!((*st).req_id).write(Term::NIL);
            std::ptr::addr_of_mut!((*st).req_id_sz).write(0);
            std::ptr::addr_of_mut!((*st).arg).write(arg);
            // `ERTS_INIT_OFF_HEAP(&st->off_heap)`.
            arinsal_term::message::init_inline_message_fragment(
                NonNull::new_unchecked(std::ptr::addr_of_mut!((*st).hfrag)),
                0,
            );
        }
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
        // SAFETY: the block and its inline fragment are owned here and freed once.
        unsafe {
            arinsal_term::message::cleanup_inline_message_fragment(NonNull::new_unchecked(
                std::ptr::addr_of_mut!((*self.0.as_ptr()).hfrag),
            ));
        }
        erts_free(ErtsAlcType::PROC_SYS_TSK, self.0.cast());
    }
}

/// `ErtsProcSysTaskQs.q[]`: the first task of each priority's circular list, `NULL` when empty.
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
        // SAFETY: `st` is an owned unlinked block; `first` and its `prev` are linked blocks of
        // this list, owned by it.
        unsafe {
            if first.is_null() {
                (*st).next = st;
                (*st).prev = st;
                self.0[prio] = st;
            } else {
                (*st).next = first;
                (*st).prev = (*first).prev;
                (*(*st).next).prev = st;
                (*(*st).prev).next = st;
            }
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
        // SAFETY: `st` is the first block of this list; its neighbours are blocks of it.
        unsafe {
            if (*st).next == st {
                self.0[prio] = null_mut();
            } else {
                (*(*st).next).prev = (*st).prev;
                (*(*st).prev).next = (*st).next;
                self.0[prio] = (*st).next;
            }
            (*st).next = null_mut();
            (*st).prev = null_mut();
            Some(SysTask::from_raw(st))
        }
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
            // SAFETY: both lists are well-formed circular lists owned by `self` and `front`.
            unsafe {
                let last1 = (*first1).prev;
                let last2 = (*first2).prev;
                (*last1).next = first2;
                (*first2).prev = last1;
                (*last2).next = first1;
                (*first1).prev = last2;
            }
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
pub struct DirtySysTasks(*mut ErtsProcSysTask);

// SAFETY: the list owns its blocks; see [`SysTask`].
unsafe impl Send for DirtySysTasks {}

impl Default for DirtySysTasks {
    fn default() -> Self {
        Self(null_mut())
    }
}

impl DirtySysTasks {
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
        unsafe {
            self.0 = (*st).next;
            (*st).next = null_mut();
            Some(SysTask::from_raw(st))
        }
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
static PROC_SYS_TASK_QUEUES_PRE: OnceLock<SspaPool> = OnceLock::new();

/// `ERTS_PRE_ALLOC_SIZE(50)`.
// Port of erts/emulator/beam/erl_alloc.h (ERTS_PRE_ALLOC_SIZE), OTP-29.1.1.
const PROC_SYS_TASK_QUEUES_PREALC_SZ: usize = if cfg!(debug_assertions) {
    50 / 10 + 10
} else {
    50
};

/// `init_proc_sys_task_queues_alloc()`, run by `erts_init_scheduling` after thread progress is
/// set up.
// Port of erts/emulator/beam/erl_process.c:6102 (erts_init_scheduling), OTP-29.1.1.
pub(crate) fn init_proc_sys_task_queues_alloc(schedulers: usize) {
    let pool = SspaPool::new(
        size_of::<ErtsProcSysTaskQs>(),
        PROC_SYS_TASK_QUEUES_PREALC_SZ,
        schedulers,
    )
    .expect("erts_init_scheduling runs after erts_thr_progress_init");
    assert!(
        PROC_SYS_TASK_QUEUES_PRE.set(pool).is_ok(),
        "erts_init_scheduling runs once"
    );
}

/// An `ErtsProcSysTaskQs *` from `proc_sys_task_queues_alloc`: `p->sys_task_qs` or the
/// `ERTS_PSD_DELAYED_GC_TASK_QS` value. Dropping it is `proc_sys_task_queues_free`.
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
        let (ix, scheduler) = arinsal_alloc::instances::thread_alloc_ix_and_scheduler();
        let pre = PROC_SYS_TASK_QUEUES_PRE
            .get()
            .filter(|_| scheduler && ix != 0)
            .and_then(|pool| pool.alloc(ix - 1));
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
    pub(crate) fn into_raw(self) -> *mut ErtsProcSysTaskQs {
        let qs = self.0.as_ptr();
        std::mem::forget(self);
        qs
    }

    /// # Safety
    /// `qs` came from [`Self::into_raw`] and is handed over to the caller.
    pub(crate) unsafe fn from_raw(qs: *mut ErtsProcSysTaskQs) -> Self {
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
        let (ix, scheduler) = arinsal_alloc::instances::thread_alloc_ix_and_scheduler();
        let cix = if scheduler { ix as isize - 1 } else { -1 };
        if !PROC_SYS_TASK_QUEUES_PRE
            .get()
            .is_some_and(|pool| pool.free(cix, block))
        {
            erts_free(ErtsAlcType::PROC_SYS_TSK_QS, block);
        }
    }
}
