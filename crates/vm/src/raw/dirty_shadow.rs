// Port of erts/emulator/beam/erl_nfunc_sched.h and erl_nif.c, OTP-29.1.1.

use crate::Process;
use crate::process::CP;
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
    pub(crate) fn from_shadow(p: &Process) -> Option<Self> {
        (p.heap.abi.static_flags & arinsal_term::ERTS_STC_FLG_SHADOW_PROC != 0).then(|| {
            let next = p.heap.abi.next.load(Ordering::Relaxed).cast();
            Self(NonNull::new(next).expect("the active shadow links to its process"))
        })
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
        let word = unsafe { (*self.as_ptr()).heap.abi.self_pid };
        arinsal_sched::Pid::from_term(crate::native_hooks::from_raw(word))
    }
}

/// Follow `env->proc->next` when the callback uses a dirty shadow.
// Port of erts/emulator/beam/erl_nif.c:180-203 (execution_state), OTP-29.1.1.
pub(crate) fn shadow_process_link(proc: *mut Process) -> Option<ProcessLink> {
    if proc.is_null() {
        return None;
    }
    // SAFETY: the live NIF context retains its real or scheduler-owned shadow process.
    // The shadow flag is fixed throughout the call and only a shadow has a process link.
    unsafe { ProcessLink::from_shadow(&*proc) }
}

/// Bind the prepared dirty environment to the scheduler's shadow Process.
// Port of erts/emulator/beam/erl_nif.c:453-458 (erts_call_dirty_nif), OTP-29.1.1.
pub(crate) fn bind_dirty_nif(
    shadow: *mut Process,
    env: &mut arinsal_nif::ErlNifEnv,
    i: *const core::ffi::c_void,
) {
    // SAFETY: the dirty scheduler owns its shadow, whose address remains live until completion.
    unsafe {
        let heap = &raw mut (*shadow).heap;
        env.bind_dirty_shadow(shadow.cast());
        (*heap).abi.exc.freason = 0;
        (*heap).abi.exc.fvalue = crate::native_hooks::raw(arinsal_term::Term::NIL);
        (*heap).abi.ftrace = crate::native_hooks::raw(arinsal_term::Term::NIL);
        (*heap).abi.i = i;
    }
}

/// Recover the scheduler's shadow after the dirty environment has flushed its heap cursors.
// Port of erts/emulator/beam/erl_nif.c:551 (full_flush_env), OTP-29.1.1.
pub(crate) fn reclaim_dirty_nif_shadow(shadow: *mut Process) -> Box<Process> {
    // SAFETY: the scheduler transferred ownership with Box::into_raw for this call and no
    // callback or environment accesses the shadow heap after the transfer back.
    unsafe { Box::from_raw(shadow) }
}

/// Transfer the dirty shadow allocations while the real MAIN lock is held for NIF re-entry.
// Port of erts/emulator/beam/erl_nif.c:546-554 (full_flush_env), OTP-29.1.1.
pub(crate) fn flush_shadow_heap(c_p: *mut Process, shadow: *mut Process) {
    // SAFETY: MAIN covers the real heap and the dirty scheduler alone owns the distinct shadow.
    unsafe { (*c_p).heap.flush_dirty_shadow(&mut (*shadow).heap) };
}

/// Refresh the dirty shadow's heap cursors under MAIN after re-entry.
// Port of erts/emulator/beam/erl_nif.c:556-569 (full_cache_env), OTP-29.1.1.
pub(crate) fn cache_shadow_heap(c_p: *mut Process, shadow: *mut Process) {
    // SAFETY: as for flush_shadow_heap, the real and shadow heaps are distinct and live.
    unsafe { (*shadow).heap.cache_dirty_shadow(&(*c_p).heap) };
}

/// Copy the identity and then the heap cursors to the dirty shadow under MAIN.
// Port of erts/emulator/beam/erl_nfunc_sched.h (erts_make_dirty_shadow_proc,
// erts_cache_dirty_shadow_proc), OTP-29.1.1.
pub(crate) fn erts_cache_dirty_shadow_proc(sproc: &mut Process, c_p: &CP<'_>) {
    // SAFETY: the live owner holds MAIN and the scheduler owns the unpublished shadow.
    unsafe {
        let process = &*c_p.as_ptr();
        sproc.runtime = process.runtime;
        sproc.heap.abi.self_pid = process.heap.abi.self_pid;
        sproc.heap.cache_dirty_shadow(&process.heap);
    }
}

/// Copy the exception state from the real process to the dirty BIF shadow.
// Port of erts/emulator/beam/bif.c:5792-5797 (erts_call_dirty_bif), OTP-29.1.1.
pub(crate) fn dirty_bif_call_state(sproc: &mut Process, c_p: &CP<'_>) {
    // SAFETY: MAIN covers the real process's i and exception fields.
    unsafe {
        let p = c_p.as_ptr();
        sproc.heap.abi.i = (*p).heap.abi.i;
        sproc.heap.abi.exc.freason = (*p).heap.abi.exc.freason;
        sproc.heap.abi.exc.fvalue = (*p).heap.abi.exc.fvalue;
        sproc.heap.abi.ftrace = (*p).heap.abi.ftrace;
    }
}

/// Copy the dirty BIF's exception fields back into the real process after reacquiring MAIN.
// Port of erts/emulator/beam/bif.c:5838-5844 (erts_call_dirty_bif), OTP-29.1.1.
pub(crate) fn dirty_bif_exception(c_p: &mut CP<'_>, freason: u64, fvalue: u64, ftrace: u64) {
    // SAFETY: MAIN covers the real process's exception fields.
    unsafe {
        let p = c_p.as_ptr();
        (*p).heap.abi.exc.freason = freason;
        (*p).heap.abi.exc.fvalue = fvalue;
        (*p).heap.abi.ftrace = ftrace;
    }
}

/// Store the dirty native call's continuation and live argument count with MAIN held.
// Port of erts/emulator/beam/erl_nif.c:543-549 and bif.c:5842-5844, OTP-29.1.1.
pub(crate) fn dirty_continuation(c_p: &mut CP<'_>, i: *const core::ffi::c_void, arity: u8) {
    // SAFETY: MAIN covers both writes and the profiler reads the aligned i word.
    unsafe {
        let p = c_p.as_ptr();
        (*p).heap.abi.i = i;
        (*p).heap.abi.arity = arity;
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
pub(crate) fn with_main_lock<R>(link: ProcessLink, f: impl FnOnce(*mut Process) -> R) -> R {
    // SAFETY: `ProcessLink` is created while the linked process is locked; the dirty scheduler
    // retains its process reference across the unlocked job, and this caller does not hold its
    // main lock. The scheduler acquires the same embedded process lock that normal scheduling
    // uses.
    unsafe { crate::erl_process::raw::with_task_main_lock(link.as_ptr(), f) }
}
