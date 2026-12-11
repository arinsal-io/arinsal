//! Process structures: one fix_alloc block per process holding its reference count, and the
//! release of the process table's reference once thread progress has passed.
//!
//! Port of erts/emulator/beam/erl_process.c (alloc_process takes the struct with
//! `erts_alloc_fnf(ERTS_ALC_T_PROC)`, erts_free_proc gives it back, and
//! erts_continue_exit_process schedules the table's reference for later release) and
//! erl_process_lock.h (erts_proc_inc_refc and erts_proc_dec_refc on `common.refc`), OTP-29.1.1.

use super::{Pid, Process};
use raw::MainLock;
use std::marker::PhantomData;
use std::mem::ManuallyDrop;
use std::ptr::NonNull;
use std::sync::atomic::{Ordering, fence};

pub(crate) mod raw;
pub use raw::EmptyProcess;

/// A counted reference to a process (erts `Process *` with a reference taken by
/// erts_proc_inc_refc).
#[repr(transparent)]
pub struct ProcRef {
    process: NonNull<Process>,
}

impl ProcRef {
    // Port of erts/emulator/beam/erl_process_lock.h (erts_proc_dec_refc_free_func) and
    // erl_process.c:9782 (unlock_lock_rq), OTP-29.1.1.
    pub(crate) fn dec_refc_free_func(self, rq: &mut crate::run_queue::RqHold<'_>) {
        let mut this = ManuallyDrop::new(self);
        if this.dec_refc() {
            rq.unlock();
            raw::erts_free_proc(&mut this);
            rq.lock();
        }
    }

    /// The allocation pointer of this reference (erts `Process *`), without a reference of
    /// its own.
    #[inline(always)]
    pub(crate) fn ptr(&self) -> ProcPtr {
        ProcPtr {
            process: self.process,
        }
    }

    fn dec_refc(&self) -> bool {
        if self.refc().fetch_sub(1, Ordering::Release) != 1 {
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
        raw::with_slot_managed_word::<R>(base, pix, id, f)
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
#[derive(PartialEq, Eq)]
pub(crate) struct ProcPtr {
    pub(super) process: NonNull<Process>,
}

impl Clone for ProcPtr {
    fn clone(&self) -> Self {
        *self
    }
}

impl Copy for ProcPtr {}

impl ProcPtr {
    /// `&erts_invalid_process`, compared by address before accessing a lookup result.
    // Port of erts/emulator/beam/erl_process_lock.h (ERTS_PROC_LOCK_BUSY), OTP-29.1.1.
    pub(crate) const LOCK_BUSY: Self = Self {
        process: NonNull::from_ref(&raw::ERTS_INVALID_PROCESS).cast(),
    };

    /// `Option<ProcPtr>` as the `Process *` of `esdp->current_process` (`NULL` for `None`).
    #[inline(always)]
    pub(crate) fn into_ptr(ptr: Option<Self>) -> *mut Process {
        ptr.map_or(std::ptr::null_mut(), |p| p.process.as_ptr())
    }

    /// `Option<ProcPtr>` from the `Process *` of `esdp->current_process`.
    #[inline(always)]
    pub(crate) fn from_ptr(ptr: *mut Process) -> Option<Self> {
        NonNull::new(ptr).map(|process| Self { process })
    }

    /// The process struct this pointer names.
    #[inline(always)]
    pub(crate) fn process(&self) -> &Process {
        self
    }

    /// `erts_proc_inc_refc`: a counted reference of its own.
    #[inline]
    pub(crate) fn inc_refc(self) -> ProcRef {
        (*self).clone()
    }

    /// The allocation pointer itself.
    #[inline(always)]
    pub(crate) fn as_non_null(self) -> NonNull<Process> {
        self.process
    }

    /// The process address as an untyped owner or wait key.
    pub(crate) fn into_raw(self) -> *mut () {
        self.process.as_ptr().cast()
    }

    /// Take over the reference `erts_proc_exit_free` took for the real entry of a process that
    /// was still queued when it finished its exit (ERTS_CONTINUE_EXIT_DONE); the dequeue that
    /// finds the entry free and inactive owns it (erl_process.c:10154 erts_proc_dec_refc).
    /// Only that dequeue calls this, once per such reference: the `IN_RUNQ` bit the exit saw
    /// is cleared by exactly that dequeue.
    pub(crate) fn adopt_exit_refc(self) -> ProcRef {
        ProcRef {
            process: self.process,
        }
    }

    /// Take over the `erts_proc_inc_refc` the enqueuer took for an entry of a dirty run queue
    /// (erl_process.c:6846/6886): the dirty scheduler that dequeued the entry gives it back,
    /// after the job (`dec_refc` of schedule_out_process, :9782) or at once for a stale entry
    /// (:10164 `if (!is_normal_sched) erts_proc_dec_refc(p)`). Only that dequeue calls this,
    /// once per entry.
    pub(crate) fn adopt_dirty_runq_refc(self) -> ProcRef {
        ProcRef {
            process: self.process,
        }
    }

    /// Take back the reference from `make_proxy_proc` when freeing or reusing its proxy.
    pub(crate) fn adopt_proxy_refc(self) -> ProcRef {
        ProcRef {
            process: self.process,
        }
    }

    /// Take the reference returned with `ERTS_P2P_FLG_INC_REFC`.
    pub(crate) fn adopt_pid2proc_refc(self) -> ProcRef {
        ProcRef {
            process: self.process,
        }
    }
}

impl Clone for ProcRef {
    /// Port of erts/emulator/beam/erl_process_lock.h (erts_proc_inc_refc), OTP-29.1.1.
    fn clone(&self) -> Self {
        self.refc().fetch_add(1, Ordering::Relaxed);
        Self {
            process: self.process,
        }
    }
}

impl Drop for ProcRef {
    /// Port of erts/emulator/beam/erl_process_lock.h (erts_proc_dec_refc frees the struct with
    /// erts_free_proc when the count reaches zero), OTP-29.1.1.
    fn drop(&mut self) {
        if self.dec_refc() {
            raw::erts_free_proc(self);
        }
    }
}

/// `Process *c_p`: the one pointer to the running process struct, which the scheduler derives
/// from the reference it holds while it holds the main lock. It reaches the task (the first
/// member, guarded by the lock) and the shared part of the same struct, so code given the
/// running process reaches every field of it, as erts code reaches any field from `c_p`. It
/// has no state of its own.
// Port of erts/emulator/beam/erl_process.c:9607 (erts_schedule returns the `Process *` that
// process_main runs, with ERTS_PROC_LOCK_MAIN held), OTP-29.1.1.
pub struct CP<'a> {
    p: ProcPtr,
    /// The slice holds the main lock: the fields it protects are reached only through this
    /// handle for `'a`.
    _locked: PhantomData<&'a mut Process>,
}

impl<'a> CP<'a> {
    /// `c_p` of `process`, whose main lock the caller holds in `locked` for `'a`.
    pub(crate) fn new(process: &'a ProcRef, locked: &'a mut MainLock<'_>) -> Self {
        locked.check_owner(process);
        Self {
            p: process.ptr(),
            _locked: PhantomData,
        }
    }

    /// `c_p->common.id`.
    #[inline(always)]
    pub fn pid(&self) -> Pid {
        self.process().pid()
    }

    /// `c_p->state` ([`crate::psflg`]).
    #[inline(always)]
    pub fn state(&self) -> &'a arinsal_term::ErtsPsState {
        self.process().proc_state()
    }

    /// A wait outside a receive: clear `ERTS_PSFLG_ACTIVE` under the msgq lock unless signals
    /// are queued (erts_hibernate). Returns whether it was cleared.
    // Port of erts/emulator/beam/beam_common.c:1584-1596 (erts_hibernate), OTP-29.1.1.
    pub fn clear_active_unless_queued(&self) -> bool {
        self.process().clear_active_unless_queued()
    }
}
