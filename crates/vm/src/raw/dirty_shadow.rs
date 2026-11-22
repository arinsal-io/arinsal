use crate::Process;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, Ordering};

/// The `next` pointer from a dirty shadow process to its real process.
// Port of erts/emulator/beam/erl_nif.c (execution_state: `env->proc->next`), OTP-29.1.1.
#[repr(transparent)]
#[derive(Clone, Copy)]
pub(crate) struct ProcessLink(NonNull<Process>);

// SAFETY: the linked process block is stable and retained by the dirty scheduler's current
// process reference until the shadow job and its completion path return.
unsafe impl Send for ProcessLink {}

impl ProcessLink {
    /// The process pointer stored in a shadow process's `next` field.
    pub(crate) fn from_mut(process: &mut Process) -> Self {
        Self(NonNull::from(process))
    }

    /// The `Process *` value of the shadow's `next` field.
    pub(crate) fn as_ptr(self) -> *mut Process {
        self.0.as_ptr()
    }

    /// Whether the real process linked from a dirty shadow has `ERTS_PSFLG_EXITING` set.
    // Port of erts/emulator/beam/erl_nif.c (enif_is_current_process_alive), OTP-29.1.1.
    pub(crate) fn is_exiting(self) -> bool {
        process_is_exiting(self.as_ptr())
    }

    /// The immutable `common.id` value of the linked process.
    pub(crate) fn pid(self) -> Option<arinsal_sched::Pid> {
        // SAFETY: the scheduler retains the process block across the dirty shadow job, and the
        // process identifier is written before publication and never changes.
        unsafe { self.0.as_ref().self_pid() }
    }
}

/// Read `c_p->state` without taking its main lock, as dirty NIFs do in erts.
// Port of erts/emulator/beam/erl_nif.c (enif_is_current_process_alive), OTP-29.1.1.
pub(crate) fn process_is_exiting(process: *const Process) -> bool {
    let state = process
        .cast::<u8>()
        .wrapping_add(crate::process::PROCESS_STATE_OFFSET)
        .cast::<AtomicU32>();
    // SAFETY: the scheduler's `ProcessBlock` stores the process state at the asserted ABI
    // offset from its task pointer. The live process block owns this aligned AtomicU32 until
    // the dirty job completes, and AtomicU32 permits the concurrent state read without a lock.
    unsafe { &*state }.load(Ordering::Acquire) & arinsal_sched::psflg::EXITING != 0
}

/// Run under the main lock of the process linked by a dirty shadow.
// Port of erts/emulator/beam/erl_nif.c (erts_schedule_bif and schedule), OTP-29.1.1.
pub(crate) fn with_main_lock<R>(link: ProcessLink, f: impl FnOnce(&mut Process) -> R) -> R {
    // SAFETY: `ProcessLink` is created while the linked process is locked; the dirty scheduler
    // retains its process reference across the unlocked job, and this caller does not hold its
    // main lock. The scheduler acquires the same embedded process lock that normal scheduling
    // uses.
    unsafe { arinsal_sched::raw::with_task_main_lock(link.as_ptr(), f) }
}
