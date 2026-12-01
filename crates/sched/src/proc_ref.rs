//! Process structures: one fix_alloc block per process holding its reference count, and the
//! release of the process table's reference once thread progress has passed.
//!
//! Port of erts/emulator/beam/erl_process.c (alloc_process takes the struct with
//! `erts_alloc_fnf(ERTS_ALC_T_PROC)`, erts_free_proc gives it back, and
//! erts_continue_exit_process schedules the table's reference for later release) and
//! erl_process_lock.h (erts_proc_inc_refc and erts_proc_dec_refc on `common.refc`), OTP-29.1.1.

use super::{Event, Incoming, Pid, ProcShared, Process, SignalMessage, Task};
use crate::ptab_slot::Progress;
use raw::ProcLockGuard;
use std::any::TypeId;
use std::marker::PhantomData;
use std::mem::{ManuallyDrop, MaybeUninit};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, Ordering, fence};

pub(crate) mod raw;

/// A counted reference to a process (erts `Process *` with a reference taken by
/// erts_proc_inc_refc).
#[repr(transparent)]
pub struct ProcRef<T: Task> {
    process: NonNull<Process<T>>,
}

impl<T: Task> ProcRef<T> {
    // Port of erts/emulator/beam/erl_process_lock.h (erts_proc_dec_refc_free_func) and
    // erl_process.c:9782 (unlock_lock_rq), OTP-29.1.1.
    pub(crate) fn dec_refc_free_func(self, rq: &mut crate::run_queue::RqHold<'_, T>) {
        let mut this = ManuallyDrop::new(self);
        if this.dec_refc() {
            rq.unlock();
            raw::erts_free_proc(&mut this);
            rq.lock();
        }
    }

    fn dec_refc(&self) -> bool {
        if self.refc.fetch_sub(1, Ordering::Release) != 1 {
            return false;
        }
        fence(Ordering::Acquire);
        true
    }

    /// Give up this value and keep its reference in the returned address, for a process table
    /// slot or a later operation.
    pub fn into_raw(self) -> *mut () {
        let raw = self.process.as_ptr().cast();
        std::mem::forget(self);
        raw
    }

    /// Run `f` on the process in `slot` for a caller that is a managed thread: the slot's
    /// reference is released only once every managed thread passed a progress point, and the
    /// caller passes none while `f` runs, so the block outlives the call. `None` for an empty
    /// slot.
    // Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn with_slot_managed<R>(
        base: usize,
        pix: usize,
        id: u64,
        f: impl FnOnce(&Self) -> R,
    ) -> Option<R> {
        raw::with_slot_managed_word::<T, R>(base, pix, id, f)
    }
}

/// `Process *` without a reference of its own: what a normal run queue link and
/// `esdp->current_process` hold. The process is kept alive by the process table's reference
/// until its exit, then by the reference `erts_continue_exit_process` takes for an entry still
/// queued (ERTS_CONTINUE_EXIT_DONE), and the table's reference is released only after thread
/// progress, which the scheduler that holds this pointer does not pass while it uses it.
/// A pointer to a partially initialized proxy must only access the run-queue fields
/// through the raw run-queue methods, until `u.real_proc` has been read.
///
/// Port of erts/emulator/beam/erl_process.c:6846/6886 (schedule_out_process / add2runq take
/// erts_proc_inc_refc only for a dirty run queue) and erl_process.h (`esdp->current_process`),
/// OTP-29.1.1.
#[repr(transparent)]
pub(crate) struct ProcPtr<T: Task> {
    pub(super) process: NonNull<Process<T>>,
}

impl<T: Task> Clone for ProcPtr<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: Task> Copy for ProcPtr<T> {}

impl<T: Task> ProcPtr<T> {
    /// The bare pointer of `process`; no reference is taken.
    #[inline(always)]
    pub(crate) fn of(process: &ProcRef<T>) -> Self {
        Self {
            process: process.process,
        }
    }

    /// `erts_proc_inc_refc`: a counted reference of its own.
    #[inline]
    pub(crate) fn inc_refc(self) -> ProcRef<T> {
        (*self).clone()
    }

    /// The process address, for an intrusive run queue node.
    pub(crate) fn into_raw(self) -> *mut () {
        self.process.as_ptr().cast()
    }

    /// Take over the reference `erts_proc_exit_free` took for the real entry of a process that
    /// was still queued when it finished its exit (ERTS_CONTINUE_EXIT_DONE); the dequeue that
    /// finds the entry free and inactive owns it (erl_process.c:10154 erts_proc_dec_refc).
    /// Only that dequeue calls this, once per such reference: the `IN_RUNQ` bit the exit saw
    /// is cleared by exactly that dequeue.
    pub(crate) fn adopt_exit_refc(self) -> ProcRef<T> {
        ProcRef {
            process: self.process,
        }
    }

    /// Take over the `erts_proc_inc_refc` the enqueuer took for an entry of a dirty run queue
    /// (erl_process.c:6846/6886): the dirty scheduler that dequeued the entry gives it back,
    /// after the job (`dec_refc` of schedule_out_process, :9782) or at once for a stale entry
    /// (:10164 `if (!is_normal_sched) erts_proc_dec_refc(p)`). Only that dequeue calls this,
    /// once per entry.
    pub(crate) fn adopt_dirty_runq_refc(self) -> ProcRef<T> {
        ProcRef {
            process: self.process,
        }
    }

    /// Take back the reference from `make_proxy_proc` when freeing or reusing its proxy.
    pub(crate) fn adopt_proxy_refc(self) -> ProcRef<T> {
        ProcRef {
            process: self.process,
        }
    }
}

impl<T: Task> Clone for ProcRef<T> {
    /// Port of erts/emulator/beam/erl_process_lock.h (erts_proc_inc_refc), OTP-29.1.1.
    fn clone(&self) -> Self {
        self.refc.fetch_add(1, Ordering::Relaxed);
        Self {
            process: self.process,
        }
    }
}

impl<T: Task> Drop for ProcRef<T> {
    /// Port of erts/emulator/beam/erl_process_lock.h (erts_proc_dec_refc frees the struct with
    /// erts_free_proc when the count reaches zero), OTP-29.1.1.
    fn drop(&mut self) {
        if self.dec_refc() {
            raw::erts_free_proc(self);
        }
    }
}

/// A [`ProcPtr`] whose process type is not named: the `Process *` an unscheduled child's
/// creator holds, with no reference of its own.
pub(crate) struct ErasedProcPtr {
    raw: *mut (),
    type_id: TypeId,
}

// SAFETY: it is a bare `Process<T>` address with `Process<T>: Send + Sync` (see `ProcPtr`);
// it is only turned back into a `ProcPtr<T>` of the same type.
unsafe impl Send for ErasedProcPtr {}
// SAFETY: shared access exposes nothing of the process.
unsafe impl Sync for ErasedProcPtr {}

impl ErasedProcPtr {
    /// Erase the type of `process`; no reference is taken or given.
    pub(crate) fn of<T: Task>(process: ProcPtr<T>) -> Self {
        Self {
            raw: process.into_raw(),
            type_id: TypeId::of::<T>(),
        }
    }

    /// Run `f` on the process if its type is `T`. The creator holds the child's main lock, so
    /// the child has not exited and the process table's reference keeps the block alive.
    pub(crate) fn with_typed<T: Task, R>(&self, f: impl FnOnce(&ProcRef<T>) -> R) -> Option<R> {
        if self.type_id != TypeId::of::<T>() {
            return None;
        }
        // SAFETY: the type matches, and the table's reference outlives the creator's use (the
        // child cannot exit while the creator holds its main lock, or before it schedules it).
        Some(unsafe { ProcRef::with_borrowed(self.raw, f) })
    }
}

/// What a process's own code reaches without a table lookup: its outer signal queue (erts
/// `sig_inq`), its state flags and receive timer, which live in its own process struct, and
/// the runtime's thread progress domain.
///
/// The probe is held only by the process it points into (set when the process is scheduled,
/// cleared in `delete_process` and at scheduler shutdown), so the struct outlives every access,
/// as erts code reaches `c_p->sig_inq` through `c_p` without a reference count. The progress
/// domain is the runtime's, which outlives its processes. Copying it copies those pointers,
/// the same way erts copies a `Process *`.
pub struct SignalProbe<M: SignalMessage> {
    input: NonNull<Incoming<Event<M>>>,
    flags: NonNull<AtomicU32>,
    timer: NonNull<crate::ReceiveTimer>,
    /// The thread progress domain the process's signal buffers are read through.
    progress: NonNull<Progress>,
    /// The process struct itself, for the scheduling fields its own BIFs change
    /// (`process_flag(priority | scheduler | message_queue_data, _)` on `c_p`).
    shared: NonNull<crate::ProcShared<M>>,
    /// `c_p`: the process struct, whose task prefix holds `p->common.id`, and the type of
    /// its task, checked when the struct is named again ([`SignalProbe::process`]).
    process: NonNull<()>,
    type_id: TypeId,
}

impl<M: SignalMessage> Copy for SignalProbe<M> {}
impl<M: SignalMessage> Clone for SignalProbe<M> {
    fn clone(&self) -> Self {
        *self
    }
}

// SAFETY: the probe only gives shared access to the queue, flags and timer of its own process
// and to the runtime's progress domain; all are shared between threads already (`Incoming` is
// the cross-thread signal queue).
unsafe impl<M: SignalMessage> Send for SignalProbe<M> {}
// SAFETY: as for `Send`: every access is through `&`.
unsafe impl<M: SignalMessage> Sync for SignalProbe<M> {}

impl<M: SignalMessage> SignalProbe<M> {
    /// The probe of `process`, whose runtime's progress domain is `progress`.
    pub(crate) fn of<T: Task<Message = M>>(process: &ProcRef<T>, progress: &Progress) -> Self {
        Self {
            input: NonNull::from(&process.input),
            flags: NonNull::from(&process.exit_flags),
            timer: NonNull::from(&process.rtimer),
            progress: NonNull::from(progress),
            shared: NonNull::from(&process.shared),
            process: process.process.cast(),
            type_id: TypeId::of::<T>(),
        }
    }

    /// The process struct (`c_p`) this probe points into; its task type is `T`.
    pub(crate) fn process<T: Task<Message = M>>(&self) -> &Process<T> {
        self.field(self.process_ptr::<T>().process)
    }

    /// The immutable `p->u.initial` of the real process.
    pub fn initial_mfa<T: Task<Message = M>>(&self) -> &arinsal_term::ErtsCodeMfa {
        self.process::<T>().initial_mfa()
    }

    /// The process named by this probe, borrowed without taking a reference.
    #[inline(always)]
    pub(crate) fn process_ptr<T: Task<Message = M>>(&self) -> ProcPtr<T> {
        assert_eq!(self.type_id, TypeId::of::<T>());
        ProcPtr {
            process: self.process.cast(),
        }
    }

    /// Sets the user priority for the next enqueue and returns the previous priority.
    // Port of erts/emulator/beam/erl_process.c (erts_set_process_priority on `c_p`),
    // OTP-29.1.1.
    ///
    /// `delayed_qmask` is the `qmask` of the process's `ERTS_PSD_DELAYED_GC_TASK_QS`, which `c_p`
    /// reads under its main lock, as `erts_set_process_priority` does.
    pub fn set_user_priority(
        &self,
        priority: crate::Priority,
        delayed_qmask: u8,
    ) -> crate::Priority {
        self.field(self.shared)
            .set_user_priority(priority, delayed_qmask)
    }

    /// Binds the process to the one-based scheduler `scheduler_id` (zero unbinds) and returns
    /// the previous binding, and whether the process runs on another scheduler than the new
    /// binding (the BIF then yields so the process moves).
    // Port of erts/emulator/beam/bif.c (process_flag_2: am_scheduler, erts_bind_runq_proc /
    // erts_set_runq_proc, `erts_proc_sched_data(BIF_P)->run_queue`), OTP-29.1.1.
    pub fn bind_scheduler(&self, scheduler_id: usize) -> (usize, bool) {
        let shared = self.field(self.shared);
        // `curr = erts_proc_sched_data(BIF_P)->run_queue`: the running process is on its own
        // run queue (`p->run_queue`) until erts_set_runq_proc moves it.
        let curr = shared.get_runq_proc().0;
        shared.bind_scheduler(scheduler_id, Some(curr))
    }

    /// Remove sender buffers and publish the private on-heap mode with MSGQ held.
    // Port of erts/emulator/beam/erl_message.c (erts_change_message_queue_management),
    // OTP-29.1.1.
    pub fn set_on_heap_msgq<S: Task>(&self, scheduler: &crate::Scheduler<S>, flags: &mut u32) {
        use arinsal_term::ErtsSignalPrivQueues as SigQs;
        let input = self.input();
        let mut queue = input.erts_proc_lock_msgq();
        if let Some(args) = input.uninstall_buffers_locked(&mut queue) {
            scheduler.schedule_later_op_args(args);
        }
        *flags = (*flags & !SigQs::FS_OFF_HEAP_MSGQ) | SigQs::FS_ON_HEAP_MSGQ;
    }

    fn field<U>(&self, field: NonNull<U>) -> &U {
        // SAFETY: every pointer of the probe is to a field of the process that holds the probe,
        // which is alive while the probe is reachable through it, or to the progress domain of
        // the runtime, which outlives that process (see the type's documentation).
        unsafe { field.as_ref() }
    }

    /// The process's outer signal queue.
    pub(crate) fn input(&self) -> &Incoming<Event<M>> {
        self.field(self.input)
    }

    /// The shared process struct this probe points into (`c_p` without the task cell).
    pub(crate) fn shared(&self) -> &crate::ProcShared<M> {
        self.field(self.shared)
    }

    /// The thread progress domain of the runtime the process lives in.
    pub(crate) fn progress(&self) -> &Progress {
        self.field(self.progress)
    }

    /// The process's state flags.
    pub(crate) fn flags(&self) -> &AtomicU32 {
        self.field(self.flags)
    }

    /// The process's receive timer.
    pub(crate) fn timer(&self) -> &crate::ReceiveTimer {
        self.field(self.timer)
    }
}

/// `Process *c_p`: the one pointer to the running process struct, which the scheduler derives
/// from the reference it holds while it holds the main lock. It reaches the task (the first
/// member, guarded by the lock) and the shared part of the same struct, so code given the
/// running process reaches every field of it, as erts code reaches any field from `c_p`. It
/// has no state of its own.
// Port of erts/emulator/beam/erl_process.c:9607 (erts_schedule returns the `Process *` that
// process_main runs, with ERTS_PROC_LOCK_MAIN held), OTP-29.1.1.
pub struct CP<'a, T: Task> {
    p: &'a ProcRef<T>,
    /// The slice holds the main lock: the task is reached only through this handle for `'a`.
    _locked: PhantomData<&'a mut TaskCell<T>>,
}

impl<'a, T: Task> CP<'a, T> {
    /// `c_p` of `process`, whose main lock the caller holds in `locked` for `'a`.
    pub(crate) fn new(
        process: &'a ProcRef<T>,
        locked: &'a mut ProcLockGuard<'_, TaskCell<T>>,
    ) -> Self {
        debug_assert!(std::ptr::eq(
            &**locked,
            process.cell.data_ptr().cast_const()
        ));
        Self {
            p: process,
            _locked: PhantomData,
        }
    }

    /// The scheduler-side part of the process (`p->state`, signal queues, flags).
    #[inline(always)]
    pub(crate) fn shared(&self) -> &'a ProcShared<T::Message> {
        &self.p.shared
    }

    /// The complete process allocation (`esdp->current_process` at schedule-in).
    // Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData_.current_process), OTP-29.1.1.
    #[inline(always)]
    pub fn process(&self) -> &'a Process<T> {
        self.p
    }

    #[inline(always)]
    pub(crate) fn process_ref(&self) -> &'a ProcRef<T> {
        self.p
    }

    /// `c_p->common.id`.
    #[inline(always)]
    pub fn pid(&self) -> Pid {
        self.p.pid()
    }

    /// `c_p->state` ([`crate::psflg`]).
    #[inline(always)]
    pub fn state(&self) -> &'a AtomicU32 {
        self.shared().input.state()
    }

    /// A wait outside a receive: clear `ERTS_PSFLG_ACTIVE` under the msgq lock unless signals
    /// are queued (erts_hibernate). Returns whether it was cleared.
    // Port of erts/emulator/beam/beam_common.c:1584-1596 (erts_hibernate), OTP-29.1.1.
    pub fn clear_active_unless_queued(&self) -> bool {
        self.shared().input.clear_active_unless_queued()
    }
}

/// The task of a process, written in place into the process struct after the struct is
/// allocated (erts alloc_process takes the struct, then the fields are set in place).
#[repr(C)]
pub(crate) struct TaskCell<T: Task> {
    /// First, so the task is at the start of the process struct (`c_p`).
    task: MaybeUninit<T>,
    initialized: bool,
}

impl<T: Task> TaskCell<T> {
    /// Offset of the task within the cell (zero: the task is first).
    pub(crate) const TASK_OFFSET: usize = std::mem::offset_of!(TaskCell<T>, task);

    /// A cell whose task [`TaskCell::init_with`] writes next.
    pub(crate) fn uninit() -> Self {
        Self {
            task: MaybeUninit::uninit(),
            initialized: false,
        }
    }

    /// Build the task after slot allocation and write it into its final storage once.
    #[inline(always)]
    pub(crate) fn init_with<E>(
        &mut self,
        pid: crate::Pid,
        init: impl FnOnce() -> Result<T, E>,
    ) -> Result<(), E> {
        assert!(!self.initialized, "a task is written once");
        let task = self.task.write(init()?);
        raw::set_common_id(task, pid);
        task.init_in_place(pid);
        self.initialized = true;
        Ok(())
    }

    pub(crate) fn task(&self) -> &T {
        assert!(
            self.initialized,
            "a task is written before its process is reachable"
        );
        // SAFETY: `initialized` is set only after `init_with` saw the task written into this
        // slot.
        unsafe { self.task.assume_init_ref() }
    }

    pub(crate) fn task_mut(&mut self) -> &mut T {
        assert!(
            self.initialized,
            "a task is written before its process is reachable"
        );
        // SAFETY: as for `task`.
        unsafe { self.task.assume_init_mut() }
    }
}

impl<T: Task> Drop for TaskCell<T> {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: the task was written (see `init_with`) and is dropped once, here.
            unsafe { self.task.assume_init_drop() };
        }
    }
}
