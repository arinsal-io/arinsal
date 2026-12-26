//! Port of erts/emulator/beam/erl_process.c and erl_proc_sig_queue.c, OTP-29.1.1.

use super::*;
use arinsal_alloc::typed::{
    AllocBlock, ErtsAlcType, erts_alloc, erts_alloc_enomem, erts_alloc_fnf, erts_free, erts_realloc,
};
use arinsal_term::Atom;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicPtr, Ordering};

/// Resolve the scheduler data from the live process or the current scheduler thread.
// Port of erts/emulator/beam/erl_process.h (erts_proc_sched_data), OTP-29.1.1.
pub(crate) fn with_proc_sched_data<R>(
    c_p: *const Process,
    f: impl for<'a> FnOnce(&'a crate::process::ErtsSchedulerData) -> R,
) -> R {
    // SAFETY: MAIN covers the live process's scheduler-data field.
    unsafe { &*crate::Process::scheduler_data_at(c_p) }
        .erts_proc_sched_data(f)
        .expect("a process callback runs on a scheduler")
}

/// Write the process's exception value under MAIN.
pub(crate) fn set_process_fvalue(c_p: *mut Process, value: Term) {
    // SAFETY: MAIN covers the exception fields.
    unsafe { (*c_p).heap.abi.exc.fvalue = value };
}

/// Print the live process's stack with its minor locks held.
// Port of erts/emulator/beam/erl_bif_info.c:4116 (process_display), OTP-29.1.1.
pub(crate) fn stack_dump_stderr(c_p: *mut Process) {
    let process = crate::CP::bif_p(c_p.cast()).proc_ptr();
    process.with_minor_locks(|| {
        // `erts_stack_dump(ERTS_PRINT_STDERR, NULL, c_p)`.
        // SAFETY: MAIN covers the process and the callback holds the minor locks.
        crate::natives::proc::erts_stack_dump(&mut std::io::stderr().lock(), unsafe { &*c_p });
    });
}

/// Store the saved-call buffer and charge the BIF or signal handler that changed it.
// Port of erts/emulator/beam/bif.c:1897-2017 (process_flag_aux), OTP-29.1.1.
pub(crate) fn set_saved_calls(c_p: *mut Process, redsp: Option<&mut i32>, len: usize) -> usize {
    // SAFETY: MAIN covers the saved-call slot and the reductions and flag words.
    unsafe {
        let old = crate::trace::set_save_calls(&mut *crate::Process::psd_at(c_p), len);
        if (old != 0) != (len != 0) {
            if let Some(reds) = redsp {
                let state = crate::CP::bif_p(c_p.cast())
                    .proc_ptr()
                    .proc_state()
                    .read_nob();
                if state.intersects(crate::psflg::RUNNING) {
                    if (*c_p)
                        .heap
                        .abi
                        .flags
                        .intersects(arinsal_term::pflags::F_DELAY_GC)
                    {
                        *reds = -1;
                    } else {
                        // Port of erts/emulator/beam/bif.c:1949 (ERTS_VBUMP_ALL_REDS), OTP-29.1.1.
                        crate::natives::raw::erts_vbump_all_reds(c_p);
                    }
                }
            } else {
                // Port of erts/emulator/beam/bif.c:1949 (ERTS_VBUMP_ALL_REDS), OTP-29.1.1.
                crate::natives::raw::erts_vbump_all_reds(c_p);
            }
        }
        old
    }
}

/// Whether `ERTS_PROC_GET_DIST_ENTRY(c_p)` has a value, with MAIN held.
// Port of erts/emulator/beam/dist.c (setup_connection_distctrl), OTP-29.1.1.
pub(crate) fn has_process_dist_entry(c_p: *const Process) -> bool {
    // SAFETY: MAIN covers this read of the distribution PSD slot.
    unsafe {
        erts_psd_get::<crate::node_tables::DistEntry>(
            &*crate::Process::psd_at(c_p),
            ERTS_PSD_DIST_ENTRY,
        )
        .is_some()
    }
}

/// Install the distribution entry and its process flag together under MAIN.
// Port of erts/emulator/beam/dist.c (setup_connection_distctrl), OTP-29.1.1.
pub(crate) fn set_process_dist_entry(
    c_p: *mut Process,
    entry: Option<crate::node_tables::DistEntryRef>,
) {
    // SAFETY: MAIN covers the flags word and this update to the PSD slot.
    unsafe {
        (*c_p)
            .heap
            .set_flag(arinsal_term::pflags::F_DISTRIBUTION, entry.is_some());
        erts_psd_set_dist_entry(
            &mut *crate::Process::psd_at(c_p),
            ERTS_PSD_DIST_ENTRY,
            entry,
        );
    }
}

/// `erts_alloc(ERTS_ALC_T_DB_PROC_CLEANUP, sizeof(CleanupState))`: the table cleanup of an
/// exiting process that yielded.
// Port of erts/emulator/beam/erl_db.c (erts_db_process_exiting), OTP-29.1.1.
pub(crate) struct DbCleanupState(AllocBlock);

impl DbCleanupState {
    pub(crate) fn new(state: DbCleanup) -> Self {
        const { assert!(std::mem::align_of::<DbCleanup>() <= std::mem::align_of::<u64>()) };
        let words = std::mem::size_of::<DbCleanup>().div_ceil(std::mem::size_of::<u64>());
        let mut block = AllocBlock::new(ErtsAlcType::DB_PROC_CLEANUP, words);
        // SAFETY: the new word-aligned block is exclusively owned and sized for the state.
        unsafe { block.as_mut_ptr().cast::<DbCleanup>().write(state) };
        Self(block)
    }

    pub(crate) fn state_mut(&mut self) -> &mut DbCleanup {
        // SAFETY: `new` initialized the state, which is borrowed through its sole owner.
        unsafe { &mut *self.0.as_mut_ptr().cast::<DbCleanup>() }
    }
}

// SAFETY: resumed under the exiting process's MAIN lock; a table being freed stays allocated
// until this cleanup releases it.
unsafe impl Send for DbCleanupState {}

/// The owned continuation saved in `p->u.terminate` when an exit yields.
struct ContinueExitTrap(NonNull<ExitCont>);

impl ContinueExitTrap {
    // Port of erts/emulator/beam/erl_process.c:14804 (erts_continue_exit_process), OTP-29.1.1.
    fn new(state: ExitCont) -> Self {
        const { assert!(std::mem::align_of::<ExitCont>() <= std::mem::align_of::<u64>()) };
        let ty = ErtsAlcType::CONT_EXIT_TRAP;
        let size = std::mem::size_of::<ExitCont>();
        let block = erts_alloc_fnf(ty, size)
            .unwrap_or_else(|_| erts_alloc_enomem(ty, size))
            .cast::<ExitCont>();
        // SAFETY: the short-lived allocator returned a fresh, aligned block for ExitCont.
        unsafe { block.as_ptr().write(state) };
        Self(block)
    }
}

impl ContinueExitTrap {
    /// `erts_free(ERTS_ALC_T_CONT_EXIT_TRAP, trap_state)` of a finished exit: the phases left
    /// nothing in the state, so only its block is freed.
    // Port of erts/emulator/beam/erl_process.c:14779 (erts_continue_exit_process), OTP-29.1.1.
    fn free(self) {
        erts_free(ErtsAlcType::CONT_EXIT_TRAP, self.0.cast());
    }
}

// Port of erts/emulator/beam/erl_process.h:883-908 (`ErtsPSD`, `ERTS_PSD_*`), OTP-29.1.1:
// the struct and its slot lock table live with the process locks in the scheduler.
pub(crate) use crate::erl_process_psd::{
    ERTS_PSD_CALL_MEMORY_BP, ERTS_PSD_CALL_TIME_BP, ERTS_PSD_DELAYED_GC_TASK_QS,
    ERTS_PSD_DIST_ENTRY, ERTS_PSD_ERROR_HANDLER, ERTS_PSD_ETS_FIXED_TABLES,
    ERTS_PSD_ETS_OWNED_TABLES, ERTS_PSD_NFUNC_TRAP_WRAPPER, ERTS_PSD_PRIO_Q_INFO,
    ERTS_PSD_SAVED_CALLS_BUF, ERTS_PSD_SIZE, ERTS_PSD_SYSMON_MSGQ_LEN_LOW, ErtsPSD, erts_psd_get,
    erts_psd_get_mut,
};

/// The raw slot pointer `erts_psd_get` returns, or null when the process has no PSD.
// Port of erts/emulator/beam/erl_process.h:2307-2325, OTP-29.1.1.
pub(crate) fn erts_psd_get_ptr(process_psd: &AtomicPtr<ErtsPSD>, ix: usize) -> *mut c_void {
    debug_assert!(ix < ERTS_PSD_SIZE);
    let psd = process_psd.load(Ordering::Acquire);
    if psd.is_null() {
        return std::ptr::null_mut();
    }
    std::hint::cold_path();
    // SAFETY: the published PSD allocation lives until Process drop; `data[ix]` is the slot
    // erts returns as `void *`.
    unsafe { (*psd).data[ix].load(Ordering::Acquire) }
}

/// `ERTS_PROC_SET_TS_EVENT(c_p, event)`: the thread event a process waiting in
/// `erts_proc_sig_do_wait_dirty_handle_signals__` sleeps on; MAIN covers the slot.
// Port of erts/emulator/beam/erl_process.h (ERTS_PROC_SET_TS_EVENT), OTP-29.1.1.
pub(crate) fn erts_proc_set_ts_event(
    process_psd: &AtomicPtr<ErtsPSD>,
    event: Option<&'static arinsal_thr_progress::ethread::ErtsTse>,
) {
    let data = event.map_or(std::ptr::null_mut(), |event| {
        std::ptr::from_ref(event).cast_mut().cast()
    });
    erts_psd_set_ptr(process_psd, crate::erl_process_psd::ERTS_PSD_TS_EVENT, data);
}

/// `ERTS_PROC_GET_TS_EVENT(c_p)`; MAIN covers the slot.
// Port of erts/emulator/beam/erl_process.h (ERTS_PROC_GET_TS_EVENT), OTP-29.1.1.
pub(crate) fn erts_proc_get_ts_event(
    process_psd: &AtomicPtr<ErtsPSD>,
) -> Option<&arinsal_thr_progress::ethread::ErtsTse> {
    erts_psd_get(process_psd, crate::erl_process_psd::ERTS_PSD_TS_EVENT)
}

#[path = "system_monitor/raw.rs"]
pub(crate) mod msgq_low;

type PendingSuspend = crate::erl_proc_sig_queue::handle::PendingSuspend;
use crate::erl_process_psd::ERTS_PSD_PENDING_SUSPEND;

pub(crate) fn pending_suspend(psd: &mut AtomicPtr<ErtsPSD>) -> Option<&mut PendingSuspend> {
    erts_psd_get_mut(psd, ERTS_PSD_PENDING_SUSPEND)
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_suspend), OTP-29.1.1.
pub(crate) fn init_pending_suspend(psd: &mut AtomicPtr<ErtsPSD>) {
    use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf};
    let size = std::mem::size_of::<PendingSuspend>();
    let ptr = erts_alloc_fnf(ErtsAlcType::SIG_DATA, size)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::SIG_DATA, size));
    // SAFETY: the allocator returned a uniquely owned, aligned pending-suspend block.
    unsafe {
        ptr.cast::<PendingSuspend>()
            .as_ptr()
            .write(PendingSuspend::default())
    };
    let old = erts_psd_set_ptr(psd, ERTS_PSD_PENDING_SUSPEND, ptr.as_ptr().cast());
    debug_assert!(old.is_null());
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_pending_suspend), OTP-29.1.1.
pub(crate) fn free_pending_suspend(psd: &mut AtomicPtr<ErtsPSD>) {
    let ptr = NonNull::new(erts_psd_get_ptr(psd, ERTS_PSD_PENDING_SUSPEND))
        .expect("a pending suspend block");
    // SAFETY: MAIN covers this uniquely owned SIG_DATA allocation and its PSD slot.
    unsafe { ptr.cast::<PendingSuspend>().as_ptr().drop_in_place() };
    arinsal_alloc::typed::erts_free(arinsal_alloc::typed::ErtsAlcType::SIG_DATA, ptr.cast());
    erts_psd_set_ptr(psd, ERTS_PSD_PENDING_SUSPEND, std::ptr::null_mut());
}

/// Replace an owned PSD value, returning its previous allocation.
// Port of erts/emulator/beam/erl_process.h:2330-2363 and erl_process.c:1552-1571,
// OTP-29.1.1.
pub(crate) fn erts_psd_set<T>(
    process_psd: &mut AtomicPtr<ErtsPSD>,
    ix: usize,
    value: Option<Box<T>>,
) -> Option<Box<T>> {
    let new = value.map_or(std::ptr::null_mut(), |value| Box::into_raw(value).cast());
    let old = erts_psd_set_ptr(process_psd, ix, new);
    if old.is_null() {
        None
    } else {
        // SAFETY: every non-immediate value in these slots was installed as `Box<T>` by this
        // function, and this replacement removes that unique pointer from the PSD.
        Some(unsafe { Box::from_raw(old.cast::<T>()) })
    }
}

/// Replace the queue set stored in `ERTS_PSD_DELAYED_GC_TASK_QS`.
// Port of erts/emulator/beam/erl_process.h (`ERTS_PROC_SET_DELAYED_GC_TASK_QS`), OTP-29.1.1.
pub(crate) fn erts_psd_set_delayed_gc_task_qs(
    process_psd: &mut AtomicPtr<ErtsPSD>,
    value: Option<crate::SysTaskQsRef>,
) -> Option<crate::SysTaskQsRef> {
    let new = value.map_or(std::ptr::null_mut(), |qs| qs.into_raw().cast());
    let old = erts_psd_set_ptr(process_psd, ERTS_PSD_DELAYED_GC_TASK_QS, new);
    // SAFETY: this slot holds only queue sets installed by this function.
    (!old.is_null()).then(|| unsafe { crate::SysTaskQsRef::from_raw(old.cast()) })
}

/// `ERTS_PROC_SET_NFUNC_TRAP_WRAPPER(p, nep)`: the slot holds the `ErtsNativeFunc *` block
/// itself; the previous block is returned to the caller, which frees it.
// Port of erts/emulator/beam/erl_process.h (`ERTS_PROC_SET_NFUNC_TRAP_WRAPPER`), OTP-29.1.1.
pub(crate) fn erts_proc_set_nfunc_trap_wrapper(
    process_psd: &mut AtomicPtr<ErtsPSD>,
    nep: Option<NonNull<crate::erl_nfunc_sched::ErtsNativeFunc>>,
) -> Option<NonNull<crate::erl_nfunc_sched::ErtsNativeFunc>> {
    let new = nep.map_or(std::ptr::null_mut(), |nep| nep.as_ptr().cast());
    NonNull::new(erts_psd_set_ptr(process_psd, ERTS_PSD_NFUNC_TRAP_WRAPPER, new).cast())
}

/// Replace the counted `DistEntry *` stored in `ERTS_PSD_DIST_ENTRY`.
// Port of erts/emulator/beam/erl_process.h (`ERTS_PROC_SET_DIST_ENTRY`), OTP-29.1.1.
pub(crate) fn erts_psd_set_dist_entry(
    process_psd: &mut AtomicPtr<ErtsPSD>,
    ix: usize,
    value: Option<crate::node_tables::DistEntryRef>,
) -> Option<crate::node_tables::DistEntryRef> {
    let new = value.map_or(std::ptr::null_mut(), |dep| {
        crate::node_tables::raw::dist_entry_into_raw(dep).cast()
    });
    let old = erts_psd_set_ptr(process_psd, ix, new);
    (!old.is_null()).then(|| crate::node_tables::raw::dist_entry_from_raw(old.cast()))
}

/// Read an immediate stored in a PSD pointer slot (OTP's tagged-word/pointer convention).
// Port of erts/emulator/beam/erl_process.h (`ERTS_PROC_SCHED_ID`), OTP-29.1.1.
pub(crate) fn erts_psd_get_word(process_psd: &AtomicPtr<ErtsPSD>, ix: usize) -> usize {
    assert!(ix < ERTS_PSD_SIZE);
    let psd = process_psd.load(Ordering::Acquire);
    if psd.is_null() {
        return 0;
    }
    // SAFETY: the PSD allocation is published and remains alive for the process lifetime.
    unsafe { (*psd).data[ix].load(Ordering::Acquire) as usize }
}

/// Store an immediate in a PSD pointer slot and return its previous value.
// Port of erts/emulator/beam/erl_process.h (`ERTS_PROC_SCHED_ID`), OTP-29.1.1.
pub(crate) fn erts_psd_set_word(
    process_psd: &AtomicPtr<ErtsPSD>,
    ix: usize,
    value: usize,
) -> usize {
    erts_psd_set_ptr(process_psd, ix, value as *mut c_void) as usize
}

/// Read an immediate term stored directly in a PSD pointer slot.
// Port of erts/emulator/beam/erl_process.h (`erts_proc_get_error_handler`), OTP-29.1.1.
pub(crate) fn erts_psd_get_term(process_psd: &AtomicPtr<ErtsPSD>, ix: usize) -> Option<Term> {
    let word = erts_psd_get_word(process_psd, ix);
    (word != 0).then(|| {
        // SAFETY: the error-handler slot stores only `process_flag(error_handler, Atom)` values;
        // they are immediate atoms and do not contain pointers into the process heap.
        unsafe { Term::from_raw_bits(word as u64) }
    })
}

/// Store an immediate term directly in a PSD pointer slot and return its previous value.
// Port of erts/emulator/beam/erl_process.h (`erts_proc_set_error_handler`), OTP-29.1.1.
pub(crate) fn erts_psd_set_term(
    process_psd: &mut AtomicPtr<ErtsPSD>,
    ix: usize,
    value: Option<Term>,
) -> Option<Term> {
    let old = erts_psd_set_word(
        process_psd,
        ix,
        value.map_or(0, |term| term.word() as usize),
    );
    (old != 0).then(|| {
        // SAFETY: this slot is the error-handler atom, as in `erts_psd_get_term`.
        unsafe { Term::from_raw_bits(old as u64) }
    })
}

// Port of erts/emulator/beam/erl_process.h:2330-2363 (erts_psd_set) and erl_process.c:1552-1571
// (erts_psd_set_init), OTP-29.1.1.
fn erts_psd_set_ptr(process_psd: &AtomicPtr<ErtsPSD>, ix: usize, data: *mut c_void) -> *mut c_void {
    assert!(ix < ERTS_PSD_SIZE);
    let mut psd = process_psd.load(Ordering::Relaxed);
    if psd.is_null() {
        if data.is_null() {
            return std::ptr::null_mut();
        }
        let new_psd = Box::into_raw(Box::new(ErtsPSD::new()));
        match process_psd.compare_exchange(
            std::ptr::null_mut(),
            new_psd,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => psd = new_psd,
            Err(winner) => {
                // SAFETY: this thread created `new_psd` and the failed compare-exchange
                // confirms no other thread can have observed or taken ownership of it.
                unsafe { drop(Box::from_raw(new_psd)) };
                psd = winner;
            }
        }
    }
    // SAFETY: the PSD pointer is live until process drop. Slot writes are protected by the
    // lock required for this slot in erl_process.h:913-950; process construction has no readers.
    unsafe { (*psd).data[ix].swap(data, Ordering::AcqRel) }
}

// Port of erts/emulator/beam/erl_process.c (`delete_process` PSD cleanup), OTP-29.1.1.
fn destroy_psd(process_psd: &mut AtomicPtr<ErtsPSD>) {
    if pending_suspend(process_psd).is_some() {
        free_pending_suspend(process_psd);
    }
    // `psd = erts_atomic_read_nob(&p->psd)`: the process is being freed, so no other thread
    // reaches the field and no read-modify-write is needed (`&mut` proves it).
    let psd = *process_psd.get_mut();
    if psd.is_null() {
        return;
    }
    // The PSD pointer slots below hold Box allocations created by their typed setters.
    unsafe fn drop_slot<T>(psd: *mut ErtsPSD, ix: usize) {
        // SAFETY: caller owns the unique PSD pointer and each slot is cleared exactly once.
        let data = unsafe { std::mem::replace((*psd).data[ix].get_mut(), std::ptr::null_mut()) };
        if !data.is_null() {
            // SAFETY: this slot's setter installed the allocation as `Box<T>`.
            unsafe { drop(Box::from_raw(data.cast::<T>())) };
        }
    }
    unsafe fn drop_sys_task_qs_slot(psd: *mut ErtsPSD, ix: usize) {
        // SAFETY: caller owns the unique PSD pointer and each slot is cleared exactly once.
        let data = unsafe { std::mem::replace((*psd).data[ix].get_mut(), std::ptr::null_mut()) };
        if !data.is_null() {
            // SAFETY: ERTS_PSD_DELAYED_GC_TASK_QS holds a queue set from its setter.
            drop(unsafe { crate::SysTaskQsRef::from_raw(data.cast()) });
        }
    }
    unsafe fn drop_dist_entry_slot(psd: *mut ErtsPSD, ix: usize) {
        // SAFETY: caller owns the unique PSD pointer and each slot is cleared exactly once.
        let data = unsafe { std::mem::replace((*psd).data[ix].get_mut(), std::ptr::null_mut()) };
        if !data.is_null() {
            // ERTS_PSD_DIST_ENTRY contains one counted pointer installed by its setter.
            drop(crate::node_tables::raw::dist_entry_from_raw(data.cast()));
        }
    }

    // SAFETY: this destructor owns the PSD allocation and the following slot types match their
    // only writers: the process-level PSD accessors for the corresponding erts slots.
    unsafe {
        drop_slot::<crate::trace::SavedCalls>(psd, ERTS_PSD_SAVED_CALLS_BUF);
        drop_slot::<crate::trace_bp::ProcessBreakpointTrace>(psd, ERTS_PSD_CALL_TIME_BP);
        drop_slot::<crate::trace_bp::ProcessBreakpointTrace>(psd, ERTS_PSD_CALL_MEMORY_BP);
        crate::erl_nfunc_sched::erts_destroy_nfunc(process_psd);
        drop_sys_task_qs_slot(psd, ERTS_PSD_DELAYED_GC_TASK_QS);
        drop_dist_entry_slot(psd, ERTS_PSD_DIST_ENTRY);
        drop_slot::<crate::receive::PrioQInfo>(psd, ERTS_PSD_PRIO_Q_INFO);
        // `if (psd->data[ERTS_PSD_SYSMON_MSGQ_LEN_LOW]) erts_clear_all_msgq_low_sessions(p)`.
        msgq_low::clear(process_psd);
        *process_psd.get_mut() = std::ptr::null_mut();
        drop(Box::from_raw(psd));
    }
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_cleanup_queues), OTP-29.1.1.
fn erts_proc_sig_cleanup_queues(qs: &mut arinsal_term::ErtsSignalPrivQueues) {
    process::MessageQueue::new(qs).clear();
    crate::SigCont::<crate::Event>::new(qs).clear();
    crate::receive::raw::recv_marker_free_block(&mut qs.recv_mrk_blk);
}

/// Free what the process owns: from the exit of the process itself, or from `erts_free_proc`
/// of a process whose dirty-scheduler exit delayed it (`F_DELAYED_DEL_PROC`).
///
/// # Safety
/// `p` is the process allocation and the caller has exclusive access to its private fields:
/// it holds MAIN of the exiting process, or released the final reference.
// Port of erts/emulator/beam/erl_process.c:13394-13482 (delete_process), OTP-29.1.1.
pub(crate) unsafe fn delete_process(p: *mut Process) {
    // SAFETY: MAIN or the final ref covers the exiting process's private fields. Each
    // heap free projects only its fields, leaving the process header untouched.
    unsafe {
        let block_rla_ref = (*p).termination_data().addr() as u32;
        debug_assert!((*(*p).heap.abi.dirty_sys_tasks.get()).is_empty());
        erts_proc_sig_cleanup_queues(&mut (*p).heap.abi.sig_qs);
        destroy_psd(&mut *crate::Process::psd_at(p));
        arinsal_term::raw::cleanup_process_off_heap(&raw mut (*p).heap);
        arg_reg_free(
            &mut (*p).heap.abi.max_arg_reg,
            &mut (*p).heap.abi.arg_reg,
            &mut (*p).heap.abi.def_arg_reg,
        );
        arinsal_term::raw::deallocate_process_heap(&raw mut (*p).heap);
        *crate::Process::dictionary_at(p) = None;
        (*p).heap.abi.exc.fvalue = Term::NIL;
        unblock_release_literal_area(block_rla_ref);
    }
}

// Port of erts/emulator/beam/erl_process.c:13373 (erts_cleanup_empty_process: what a process
// that never ran delete_process still owns), OTP-29.1.1.
impl Drop for Process {
    fn drop(&mut self) {
        erts_proc_sig_cleanup_queues(&mut self.heap.abi.sig_qs);
        arg_reg_free(
            &mut self.heap.abi.max_arg_reg,
            &mut self.heap.abi.arg_reg,
            &mut self.heap.abi.def_arg_reg,
        );
        destroy_psd(self.psd_mut());
        drop(take_dirty_tasks(self));
        self.drop_alive_lists();
        *self.dictionary_mut() = None;
        if self.heap.abi.msg_frag.is_some() {
            self.heap.clear_for_exit();
        }
    }
}

/// The block of a process `alloc_process` published with only the early fields set: every
/// process lock is held by its creator, who sets the other fields through it.
// Port of erts/emulator/beam/erl_process.c (alloc_process, erl_create_process), OTP-29.1.1.
pub(crate) struct ProcessBlock(std::ptr::NonNull<Process>);

impl ProcessBlock {
    /// The block of the process `alloc_process` returned.
    pub(crate) fn new(process: std::ptr::NonNull<Process>) -> Self {
        Self(process)
    }
}

/// Set the fields `erl_create_process` writes after `alloc_process`, with the initial heap of
/// `heap_words`, its stack holding the return to `beam_normal_exit`, and the queues anchored at
/// their final address.
// Port of erts/emulator/beam/erl_process.c:erl_create_process, OTP-29.1.1.
pub(crate) fn initialize_spawned(
    block: ProcessBlock,
    x_registers: usize,
    heap_words: usize,
    min_heap: usize,
    min_vheap: u64,
    off_heap_msgq: bool,
) {
    #[cfg(feature = "pf-mem-counters")]
    let started = std::time::Instant::now();

    let process = block.0.as_ptr();
    // SAFETY: `alloc_process` published this block with the creator holding every process lock
    // and only the early fields written. Each remaining field is written exactly once below,
    // and no operation in this write sequence can panic.
    unsafe {
        arinsal_term::raw::process_create::erl_create_process_fields(
            std::ptr::addr_of_mut!((*process).heap.abi),
            arinsal_term::raw::process_create::SpawnedHeap {
                words: heap_words,
                min_heap_size: min_heap,
                min_vheap_size: min_vheap,
                fcalls: crate::process::CONTEXT_REDS,
                arity: x_registers.min(usize::from(u8::MAX)) as u8,
            },
            arinsal_term::make_cp(crate::beam_jit_main::beam_normal_exit()),
        );
        // erl_process.c:12511-12520: `qs_flags` of the spawn options.
        (*process).heap.abi.sig_qs.flags = if off_heap_msgq {
            arinsal_term::ErtsSignalPrivQueues::FS_OFF_HEAP_MSGQ
        } else {
            arinsal_term::ErtsSignalPrivQueues::FS_ON_HEAP_MSGQ
        };
        // `p->sig_inq.last = &p->sig_inq.first` at the final address.
        (*process).heap.abi.sig_inq.get_mut().init();
        // Port of erts/emulator/beam/erl_process.c:12630 (`p->arg_reg = p->def_arg_reg`).
        (*process).heap.abi.arg_reg = (&raw mut (*process).heap.abi.def_arg_reg).cast();

        #[cfg(feature = "pf-mem-counters")]
        if min_heap == 233 {
            PF_SPAWN_CONSTRUCTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            PF_SPAWN_CONSTRUCT_NS.fetch_add(
                started.elapsed().as_nanos() as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
        }

        let process = &mut *process;
        process.set_arity_arg_reg(x_registers);
        process.init_in_place();
    }
}

/// Store the timeout continuation in the first saved argument.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:1229 (beam_jit_wait_timeout),
// OTP-29.1.1.
pub(crate) fn set_receive_timeout_next(p: &mut crate::CP<'_>, next: arinsal_term::ErtsCodePtr) {
    // No X registers are live across a receive wait. Schedule-in reads this word
    // back with `cp_val`, and GC and register copying stop at the saved arity.
    p.heap_mut().abi.def_arg_reg[0] = arinsal_term::make_cp(next);
}

/// Charge the scheduled reductions directly to the MAIN-owned `p->reds` word.
// Port of erts/emulator/beam/erl_process.c:9700,10440 (erts_schedule), OTP-29.1.1.
#[inline]
pub(crate) fn add_reds(c_p: &mut crate::CP<'_>, actual_reds: u64) {
    let reds = &mut c_p.heap_mut().abi.reds;
    *reds = reds.wrapping_add(actual_reds);
}

/// `p->fcalls = reds` before returning the selected process to process_main.
// Port of erts/emulator/beam/erl_process.c:10440-10470 (erts_schedule), OTP-29.1.1.
#[inline(always)]
pub(crate) fn set_fcalls(c_p: &mut crate::process::CP<'_>, reds: i32) {
    c_p.heap_mut().abi.fcalls = reds;
}

/// `reg`: the scheduler register file whose `x_reg_array` native code passes to the BIFs and
/// runtime helpers (`erts_proc_sched_data(c_p)->registers`).
// Port of erts/emulator/beam/bif.h (BIF_ARG_1..3: `reg[0..2]`), OTP-29.1.1.
#[inline(always)]
pub(crate) fn registers_at<'a>(reg: *mut u64) -> &'a mut arinsal_beamasm::SchedulerRegisters {
    // SAFETY: `reg` is the `x_reg_array` of the running scheduler's register file, never null;
    // only this scheduler touches it and it stays in place for the call.
    unsafe { &mut *arinsal_beamasm::SchedulerRegisters::from_reg(reg) }
}

/// Run pre_nif on the heap of the MAIN-locked process before binding its dirty shadow.
// Port of erts/emulator/beam/erl_nif.c:451-460 (erts_call_dirty_nif), OTP-29.1.1.
pub(crate) fn with_process_heap<R>(
    c_p: &mut crate::process::CP<'_>,
    f: impl FnOnce(&mut ProcessHeap) -> R,
) -> R {
    f(c_p.heap_mut())
}

/// Saved arity read by process_main on schedule-in.
// Port of erts/emulator/beam/jit/x86/process_main.cpp:265-312, OTP-29.1.1.
#[inline(always)]
pub(crate) fn saved_arity(c_p: &crate::process::CP<'_>) -> u8 {
    c_p.heap().abi.arity
}

/// Instruction pointer of the selected process while its MAIN lock is held.
// Port of erts/emulator/beam/beam_common.c:227 (erts_dirty_process_main), OTP-29.1.1.
pub(crate) fn code_i(c_p: &crate::process::CP<'_>) -> arinsal_term::ErtsCodePtr {
    c_p.heap().abi.i
}

/// Publish the MFA of the dirty call to process inspection and profiling.
// Port of erts/emulator/beam/beam_common.c:272 (erts_dirty_process_main), OTP-29.1.1.
pub(crate) fn set_current(c_p: &mut crate::process::CP<'_>, mfa: *const arinsal_term::ErtsCodeMfa) {
    c_p.heap_mut().abi.current = mfa;
}

/// `p->flags` while the process's MAIN lock is held.
// Port of erts/emulator/beam/erl_process.c:10352-10372 (erts_schedule), OTP-29.1.1.
#[inline(always)]
pub(crate) fn process_flags(c_p: &crate::process::CP<'_>) -> arinsal_term::PFlags {
    process_flags_word(c_p.as_ptr())
}

/// The live process flags under MAIN.
// Port of erts/emulator/beam/erl_process.c (execute_sys_tasks), OTP-29.1.1.
#[inline(always)]
pub(crate) fn process_flags_word(c_p: *const Process) -> arinsal_term::PFlags {
    // SAFETY: MAIN covers the live process's flags.
    unsafe { (*c_p).heap.abi.flags }
}

/// Update the process's flags under MAIN.
// Port of erts/emulator/beam/erl_process.c (execute_sys_tasks), OTP-29.1.1.
pub(crate) fn set_process_flag(c_p: *mut Process, flag: arinsal_term::PFlags, on: bool) {
    // SAFETY: MAIN covers the flags word.
    unsafe { (*c_p).heap.set_flag(flag, on) };
}

/// The owned list at `p->dirty_sys_tasks`, reached with MAIN held.
// Port of erts/emulator/beam/erl_process.h (struct process), OTP-29.1.1.
unsafe fn dirty_sys_tasks<'a>(c_p: *mut Process) -> &'a mut crate::DirtySysTasks {
    // SAFETY: the caller holds MAIN or owns the process and keeps the borrow exclusive.
    unsafe { &mut *(*c_p).heap.abi.dirty_sys_tasks.get() }
}

/// Push a task onto the MAIN-owned dirty system tasks.
// Port of erts/emulator/beam/erl_process.c (save_dirty_task, erts_execute_dirty_system_task),
// OTP-29.1.1.
pub(crate) fn save_dirty_task(c_p: *mut Process, task: crate::SysTask) {
    // SAFETY: MAIN covers the live process's dirty system tasks.
    unsafe { dirty_sys_tasks(c_p).push(task) };
}

/// Detach the dirty system tasks under MAIN before replying.
pub(crate) fn take_dirty_tasks(c_p: *mut Process) -> crate::DirtySysTasks {
    // SAFETY: MAIN covers the live process's dirty system tasks.
    unsafe { std::mem::take(dirty_sys_tasks(c_p)) }
}

/// Pop a dirty task for exit cleanup, before inspecting the STATUS queues.
pub(crate) fn pop_dirty_task(c_p: *mut Process) -> Option<crate::SysTask> {
    // SAFETY: MAIN covers the live process's dirty system tasks.
    unsafe { dirty_sys_tasks(c_p).pop() }
}

/// Read the reductions for dirty system work under MAIN.
pub(crate) fn process_fcalls(c_p: *const Process) -> i32 {
    // SAFETY: MAIN covers fcalls.
    unsafe { (*c_p).heap.abi.fcalls }
}

/// Saved register count for a system task.
pub(crate) fn process_arity(c_p: *const Process) -> usize {
    // SAFETY: MAIN covers the saved registers and arity.
    unsafe { usize::from((*c_p).heap.abi.arity) }
}

/// Read the delayed-GC queue mask while MAIN is held.
pub(crate) fn delayed_sys_task_mask(c_p: *const Process) -> u32 {
    // SAFETY: MAIN covers the delayed-GC queue slot.
    unsafe { crate::signals::delayed_gc_qmask(&*crate::Process::psd_at(c_p)) }
}

/// Queue a delayed GC task and publish its effect on the process state.
// Port of erts/emulator/beam/erl_process.c:11758 (save_gc_task), OTP-29.1.1.
pub(crate) fn save_gc_task(c_p: *mut Process, task: crate::SysTask, prio: crate::Priority) {
    // SAFETY: MAIN covers writes to the delayed-GC queue slot.
    unsafe {
        crate::signals::save_gc_task_queue(
            &mut *crate::Process::psd_at(c_p),
            task,
            crate::signals::sys_index(prio),
        )
    };
    crate::CP::bif_p(c_p.cast())
        .proc_ptr()
        .save_gc_task_state(prio);
}

/// Execute the fixation cleanup with only the PSD projected.
pub(crate) fn execute_free_fixation(c_p: *const Process, address: usize) -> i32 {
    // SAFETY: MAIN covers the process's fixation list slot.
    unsafe {
        crate::natives::erl_db::erts_db_execute_free_fixation(
            &*crate::Process::psd_at(c_p),
            address,
        )
    }
}

/// Check the process's code roots under MAIN.
// Port of erts/emulator/beam/beam_bif_load.c (erts_check_process_code), OTP-29.1.1.
pub(crate) fn check_process_code(c_p: *mut Process, module: Atom) -> (bool, i32) {
    // SAFETY: MAIN covers the code roots and the native trampoline PSD slot.
    unsafe {
        crate::natives::code::check_process_code(
            &mut (*c_p).heap,
            &*crate::Process::psd_at(c_p),
            &module,
        )
    }
}

/// `ERTS_IS_GC_DESIRED(p)` with the current cursors stored in the process.
// Port of erts/emulator/beam/erl_gc.h:132-138, OTP-29.1.1.
#[inline(always)]
pub(crate) fn is_gc_desired(c_p: &crate::process::CP<'_>) -> bool {
    let p = c_p.as_ptr().cast::<arinsal_term::NativeAbi>();
    // SAFETY: c_p holds MAIN, and the locked process has spilled both cursors.
    unsafe {
        arinsal_term::raw::is_gc_desired_internal(
            p,
            (*p).htop,
            (*p).stop,
            arinsal_term::PFlags::EMPTY,
        )
    }
}

/// Publish or clear the process's GC state while its MAIN lock is held.
// Port of erts/emulator/beam/erl_gc.c:718-748 (set_proc_state_gc), OTP-29.1.1.
pub(crate) fn set_proc_state_gc(c_p: *mut Process, collecting: bool) {
    // SAFETY: MAIN keeps the live process stable for these field reads.
    let (state, xstate) = unsafe { (&(*c_p).heap.abi.state, &(*c_p).heap.abi.xstate) };
    if collecting {
        let handover = xstate.read_bor_nob(crate::pxsflg::GC);
        state.read_bor_nob(crate::psflg::GC);
        crate::code_ix::reject_code_permissions(xstate, handover);
    } else {
        xstate.read_band_nob(!crate::pxsflg::GC);
        state.read_band_nob(!crate::psflg::GC);
    }
}

/// Run the major collection, then move the live literal interval into the old generation.
// Port of erts/emulator/beam/erl_gc.c (erts_garbage_collect_literals), OTP-29.1.1.
pub(crate) fn garbage_collect_literals(c_p: *mut Process, fcalls: i32) -> i32 {
    use arinsal_term::pflags::{
        F_DELAY_GC, F_DIRTY_CLA, F_DIRTY_MAJOR_GC, F_DIRTY_MINOR_GC, F_DISABLE_GC, F_HIBERNATED,
    };

    // SAFETY: this task is executing for the current collector request. The collector
    // waits for its reply before switching the area.
    let Some(area) = (unsafe { arinsal_term::raw::current_copy_literal_area() }) else {
        return 0;
    };
    let hibernated = process_flags_word(c_p).intersects(F_HIBERNATED);
    let literal_words = area.used_words();
    assert!(!process_flags_word(c_p).intersects(F_DISABLE_GC | F_DELAY_GC));
    crate::CP::bif_p(c_p.cast()).heap_mut().request_full_sweep();
    fetch_outer_queue_for_gc(c_p);
    // Port of erts/emulator/beam/erl_gc.c:1164-1190 (erts_garbage_collect_literals), OTP-29.1.1.
    let mut ext_msg_usage = 0;
    let mut ygen_usage = 0;
    if crate::current_scheduler_type().is_dirty() {
        set_process_flag(c_p, F_DIRTY_CLA, false);
    } else {
        let mut process = crate::CP::bif_p(c_p.cast());
        ygen_usage = Process::young_gen_usage(process.heap_mut(), &mut ext_msg_usage);
        let size = if hibernated {
            2 * literal_words + 3 * ygen_usage
        } else {
            literal_words + 2 * ygen_usage
        };
        process.check_for_possibly_long_gc(size);
        // Unlike erts, which looks for F_DIRTY_MAJOR_GC only: a minor collection may wait for a
        // dirty scheduler already, put off because of signals that have been handled since. The
        // major collection below would wait with it, and the literals would get their old heap
        // in place of the one the process has.
        if process_flags_word(c_p).intersects(F_DIRTY_MAJOR_GC | F_DIRTY_MINOR_GC) {
            set_process_flag(c_p, F_DIRTY_CLA, true);
            return 10;
        }
    }
    let live = process_arity(c_p);
    let stats = garbage_collect_arg_reg(c_p, live, ext_msg_usage, fcalls, ygen_usage);
    if crate::CP::bif_p(c_p.cast())
        .proc_ptr()
        .proc_state()
        .read_nob()
        .intersects(crate::psflg::EXITING)
    {
        return 0;
    }
    debug_assert!(!process_flags_word(c_p).intersects(F_DIRTY_MAJOR_GC | F_DIRTY_MINOR_GC));

    let old_words = arinsal_term::erts_next_heap_size(literal_words, 0);
    // SAFETY: MAIN covers the heap fields and the max-heap reporting and exit paths.
    unsafe {
        let heap = &(*c_p).heap;
        let limit = crate::process::MaxHeap::from_word(heap.abi.max_heap_size);
        if limit.size != 0 {
            let new_words = heap.heap_size_words();
            let total_words = new_words + old_words;
            let binary_words = if limit.include_shared_binaries {
                heap.max_heap_off_heap_words()
            } else {
                0
            };
            if total_words as u64 + binary_words > limit.size
                && crate::process::reached_max_heap_size(
                    &mut crate::CP::bif_p(c_p.cast()),
                    limit,
                    arinsal_term::MaxHeapCollectionCheck {
                        total_heap_size: total_words,
                        extra_heap_size: new_words,
                        extra_old_heap_size: old_words,
                    },
                )
            {
                crate::CP::bif_p(c_p.cast())
                    .erts_set_self_exiting(Term::atom(arinsal_term::atoms::KILLED));
                return 0;
            }
        }
    }

    set_proc_state_gc(c_p, true);
    // SAFETY: MAIN covers the disjoint roots, heap and private message queue. The argument
    // range resolves any inline slots through this heap, and all descriptors die here.
    let young_words = unsafe {
        let objv = arg_reg_gc_root(c_p, live);
        let heap = &mut (*c_p).heap;
        heap.garbage_collect_literals(area, old_words, objv);
        heap.used_words()
    };
    set_proc_state_gc(c_p, false);

    let mut reds = i64::from(stats.reductions)
        + i64::from(arinsal_term::gc_cost(
            (young_words + literal_words) as u64,
            0,
        ));
    if hibernated {
        reds += i64::from(garbage_collect_hibernate_arg_reg(c_p, live, false).reductions);
    }
    reds.min(i64::from(i32::MAX)) as i32
}

/// Scan the active literal area for the dirty system task under MAIN.
// Port of erts/emulator/beam/erl_process.c:11144-11170 (erts_execute_dirty_system_task), OTP-29.1.1.
pub(crate) fn check_dirty_literal_area(c_p: *mut Process) -> bool {
    let area = arinsal_term::copy_literal_areas();
    if !area.has_purge_area() {
        return false;
    }
    // SAFETY: MAIN covers the heap and dictionary.
    unsafe {
        crate::natives::beam_bif_load::check_copy_literal_area_gc_need(
            &mut (*c_p).heap,
            (*crate::Process::dictionary_at(c_p)).as_ref(),
            &area,
        )
        .0
    }
}

/// Update the call-time breakpoint state of the process under MAIN.
// Port of erts/emulator/beam/beam_bp.c:2017-2068 (erts_schedule_time_break), OTP-29.1.1.
pub(crate) fn schedule_time_break(c_p: &crate::process::CP<'_>, schedule: u32) {
    let process = c_p.as_ptr();
    // SAFETY: MAIN covers the PSD slot, and the breakpoint state has node lifetime.
    unsafe {
        crate::trace_bp::schedule_time_break(
            &mut *crate::Process::psd_at(process),
            c_p.pid(),
            schedule,
        );
    }
}

/// Read `p->sig_qs.flags` while MAIN is held.
// Port of erts/emulator/beam/erl_process.c:10352-10372 (erts_schedule), OTP-29.1.1.
#[inline(always)]
pub(crate) fn signal_flags(c_p: *const Process) -> u32 {
    // SAFETY: MAIN covers `c_p->sig_qs.flags`.
    unsafe { (*c_p).heap.abi.sig_qs.flags }
}

/// The schedule-out fetch of `c_p`, whose state word was `state`: a process with signals in
/// its outer queue and a message-queue-length monitor or receive trace (`trace_flags`) fetches
/// them when it is inactive, or on every eighth schedule-out while it stays active, so the
/// monitor and the trace see the queue without waiting for a receive.
// Port of erts/emulator/beam/erl_process.c:9696-9713 (erts_schedule, internal_sched_out_proc:
// FS_NON_FETCH_CNT1 and `sched_out_fetch_signals:`), OTP-29.1.1.
#[inline(always)]
pub(crate) fn sched_out_fetch_signals(
    c_p: &mut crate::CP<'_>,
    state: arinsal_term::PsFlg,
    trace_flags: u32,
) {
    use crate::receive::{
        FS_MON_MSGQ_LEN_HIGH, FS_MON_MSGQ_LEN_LOW, FS_NON_FETCH_CNT_MASK, FS_NON_FETCH_CNT1,
        is_flushing_sigs,
    };
    if !state.intersects(crate::psflg::MSG_SIG_IN_Q) {
        return;
    }
    let flags = signal_flags(c_p.as_ptr());
    if (flags & (FS_MON_MSGQ_LEN_HIGH | FS_MON_MSGQ_LEN_LOW) == 0
        && !crate::trace::is_traced_word(trace_flags, crate::trace::RECEIVE))
        || is_flushing_sigs(flags)
    {
        return;
    }
    if state.intersects(crate::psflg::ACTIVE | crate::psflg::ACTIVE_SYS)
        && flags & FS_NON_FETCH_CNT_MASK != FS_NON_FETCH_CNT_MASK
    {
        // SAFETY: MAIN covers `c_p->sig_qs.flags`.
        unsafe { (*c_p.as_ptr()).heap.abi.sig_qs.flags += FS_NON_FETCH_CNT1 };
        return;
    }
    fetch_signals(c_p);
}

/// The fetch of a process the scheduler dequeued but does not run, its outer queue not empty:
/// with a message-queue-length monitor or receive trace the signals are fetched under
/// `MAIN|MSGQ`.
// Port of erts/emulator/beam/erl_process.c:10155-10167 (erts_schedule, execute_process: the
// `!run_process` fetch), OTP-29.1.1.
pub(crate) fn execute_process_fetch_signals(process: &crate::erl_process::proc_ref::ProcRef) {
    use crate::receive::{FS_MON_MSGQ_LEN_HIGH, FS_MON_MSGQ_LEN_LOW, is_flushing_sigs};
    let mut main = process.lock_main();
    let mut msgq = process.erts_proc_lock_msgq();
    let c_p = crate::CP::new(process, &mut main);
    let flags = signal_flags(c_p.as_ptr());
    let trace_flags = process.trace_flags_word();
    if (flags & (FS_MON_MSGQ_LEN_HIGH | FS_MON_MSGQ_LEN_LOW) != 0
        || crate::trace::is_traced_word(trace_flags.load(Ordering::Relaxed), crate::trace::RECEIVE))
        && !is_flushing_sigs(flags)
    {
        // SAFETY: MAIN and MSGQ are held for the whole fetch.
        unsafe {
            crate::erl_proc_sig_queue::handle::raw::erts_proc_sig_fetch(
                c_p.as_ptr(),
                process,
                trace_flags,
                process.sig_inq(&mut msgq),
            );
        }
    }
}

/// Fetch incoming signals unless the caller already did so. Only dispatch a nonempty
/// middle queue, and leave an exiting process's signals for its exit continuation.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:6229-6289 (erts_proc_sig_handle_incoming),
// OTP-29.1.1.
pub(crate) fn handle_incoming(
    c_p: *mut Process,
    state: &mut arinsal_term::PsFlg,
    reds: &mut i32,
    max_reds: i32,
    local_only: bool,
) -> bool {
    use crate::psflg;
    use crate::receive::{FS_HANDLING_SIGS, FS_WAIT_HANDLE_SIGS};

    debug_assert_eq!(
        signal_flags(c_p) & (FS_WAIT_HANDLE_SIGS | FS_HANDLING_SIGS),
        0
    );
    if !local_only
        && !crate::receive::is_flushing_sigs(signal_flags(c_p))
        && (*state).intersects(psflg::SIG_IN_Q)
    {
        fetch_signals(&mut crate::CP::bif_p(c_p.cast()));
    }
    crate::CP::bif_p(c_p.cast()).heap_mut().abi.sig_qs.flags |= FS_HANDLING_SIGS;
    let limit = std::mem::replace(reds, 0);
    // SAFETY: MAIN covers sig_qs. No signal queue reference is kept across dispatch.
    if unsafe { crate::SigContRef::<crate::Event>::new(&(*c_p).heap.abi.sig_qs).is_empty() } {
        crate::CP::bif_p(c_p.cast()).heap_mut().abi.sig_qs.flags &= !FS_HANDLING_SIGS;
        return true;
    }
    if (*state).intersects(psflg::EXITING) {
        crate::CP::bif_p(c_p.cast()).heap_mut().abi.sig_qs.flags &= !FS_HANDLING_SIGS;
        return false;
    }
    // SAFETY: the caller holds MAIN and the prologue retains no borrows of its fields.
    let res = unsafe {
        crate::erl_proc_sig_queue::handle::raw::handle_cont_signals(
            c_p, state, reds, limit, max_reds,
        )
    };
    let p = &mut crate::CP::bif_p(c_p.cast());
    if p.heap().abi.sig_qs.flags & FS_WAIT_HANDLE_SIGS != 0 {
        crate::erl_proc_sig_queue::wake_handle_signals(p);
    } else {
        p.heap_mut().abi.sig_qs.flags &= !FS_HANDLING_SIGS;
    }
    res
}

/// Fetch the outer queue into the running process's private queues; whether there was
/// something to fetch.
///
/// Beyond erts (docs/runtime/process-locks.md), which takes MSGQ for every look: a sender sets
/// its in-queue bit in the state word before it releases MSGQ, so without a bit the queue holds
/// no signal that is sent already, and the lock is not taken. Signal buffers are visited under
/// MSGQ always, since their use decides when they are removed.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1332-1386 (erts_proc_sig_fetch__), OTP-29.1.1.
#[inline(always)]
pub(crate) fn fetch_signals(c_p: &mut crate::CP<'_>) -> bool {
    let input = c_p.process();
    let queued = input
        .proc_state()
        .read_nob()
        .intersects(crate::psflg::SIG_IN_Q)
        || input.has_buffers();
    // SAFETY: the caller holds MAIN for c_p, which keeps the private queues live.
    unsafe {
        use crate::erl_proc_sig_queue::handle::raw;
        raw::erts_proc_sig_fetch_begin(&mut (*c_p.as_ptr()).heap.abi.sig_qs);
        if queued {
            let mut msgq = input.lock_msgq();
            raw::erts_proc_sig_fetch(
                c_p.as_ptr(),
                input,
                input.trace_flags_word(),
                input.sig_inq(&mut msgq),
            );
        }
    }
    queued
}

/// Queue the undecoded distributed spawn argument list followed by `dist_spawn_init` onto the
/// new child's outer queue and fetch them into its private queue, while the creator holds
/// `MAIN` and `MSGQ` with no outer signal buffers installed.
// Port of erts/emulator/beam/erl_process.c:13025-13058 (erl_create_process:
// erts_queue_dist_message, erts_queue_message(am_dist_spawn_init, am_system),
// erts_proc_sig_fetch), OTP-29.1.1.
pub(crate) fn queue_dist_spawn_messages_locked(
    child: &mut crate::CP<'_>,
    dist_msg: crate::MessageNode,
    init_msg: crate::MessageNode,
) {
    let process = child.process();
    debug_assert!(!process.has_buffers());
    #[cfg(debug_assertions)]
    debug_assert!(process.lc_owns(
        crate::process_lock::ERTS_PROC_LOCK_MAIN | crate::process_lock::ERTS_PROC_LOCK_MSGQ
    ));
    // SAFETY: the creator holds MAIN and MSGQ (from `erts_proc_lock_init`) and `sig_inq_buffers`
    // is NULL, so this thread has exclusive access to `sig_inq` and the private `sig_qs` queues.
    unsafe {
        let queue = &mut *process.sig_inq_cell().get();
        queue.push_back_node(dist_msg);
        queue.push_back_node(init_msg);
        crate::erl_proc_sig_queue::handle::raw::erts_proc_sig_fetch(
            child.as_ptr(),
            process,
            process.trace_flags_word(),
            queue,
        );
    }
}

/// Fetch hibernation wakeups with MSGQ and STATUS held together under MAIN.
// Port of erts/emulator/beam/beam_common.c:1588-1601 (erts_hibernate) and
// erl_process.c:11181-11194 (erts_execute_dirty_system_task), OTP-29.1.1.
pub(crate) fn hibernate_mq_empty_after_fetch(c_p: *mut Process, clear_active: bool) -> bool {
    let process = crate::CP::bif_p(c_p.cast()).proc_ptr();
    process.with_msgq_status(|queue| {
        let empty = fetch_hibernate_messages(c_p, queue);
        if empty && clear_active {
            crate::erts_wait_clear_active(process.proc_state());
        }
        empty
    })
}

fn fetch_hibernate_messages(c_p: *mut Process, queue: &mut crate::ErtsSignalInQueue) -> bool {
    let process = crate::CP::bif_p(c_p.cast()).proc_ptr();
    // SAFETY: MAIN covers the private queue. The caller holds MSGQ and STATUS.
    unsafe {
        crate::erl_proc_sig_queue::handle::raw::erts_proc_sig_fetch(
            c_p,
            &process,
            process.trace_flags_word(),
            queue,
        );
        (*c_p).heap.abi.sig_qs.mq_len == 0
    }
}

/// Complete or abort the pending dirty hibernation under MAIN.
// Port of erts/emulator/beam/erl_process.c:11181-11194 (erts_execute_dirty_system_task),
// OTP-29.1.1.
pub(crate) fn execute_dirty_hibernate(c_p: *mut Process) {
    let process = crate::CP::bif_p(c_p.cast()).proc_ptr();
    let collect = process.with_msgq_status(|queue| {
        let empty = fetch_hibernate_messages(c_p, queue);
        if !empty {
            set_process_flag(c_p, arinsal_term::pflags::F_DIRTY_GC_HIBERNATE, false);
        }
        empty
    });
    if collect {
        set_process_fvalue(c_p, Term::NIL);
        erts_garbage_collect_hibernate(c_p);
        process.with_msgq_status(|_| {
            debug_assert_eq!(
                process.proc_state().read_nob() & crate::psflg::EXITING,
                arinsal_term::PsFlg::EMPTY
            );
        });
    }
}

/// Deinstall parallel send buffers and fetch the remaining signals under MSGQ.
// Port of erts/emulator/beam/erl_process.c:14532 (ERTS_CONTINUE_EXIT_CLEAN_SYS_TASKS_AFTER),
// OTP-29.1.1.
#[inline(always)]
pub(crate) fn fetch_exit_signals(c_p: &mut crate::CP<'_>) {
    let process = c_p.process();
    // SAFETY: the exit continuation holds MAIN. The outer and private queues belong to
    // the same process, and the mutable projection is confined to the private fields.
    unsafe {
        let input = process;
        let mut msgq = input.erts_proc_lock_msgq();
        let queue = input.sig_inq(&mut msgq);
        crate::mailbox::erts_proc_sig_queue_flush_and_deinstall_buffers(
            input.sig_inq_buffers(),
            input.sig_inq_contention_counter(),
            queue,
        );
        crate::erl_proc_sig_queue::handle::raw::erts_proc_sig_fetch(
            c_p.as_ptr(),
            input,
            process.trace_flags_word(),
            queue,
        );
    }
}

/// Fetch messages GC may need to scan on the process heap.
// Port of erts/emulator/beam/erl_gc.c:967-976 (erts_garbage_collect_nobump), OTP-29.1.1.
#[inline(always)]
pub(crate) fn fetch_outer_queue_for_gc(c_p: *mut Process) {
    use arinsal_term::ErtsSignalPrivQueues;
    // SAFETY: MAIN covers the private signal queue flags.
    let flags = unsafe { (*c_p).heap.abi.sig_qs.flags };
    if flags & (ErtsSignalPrivQueues::FS_ON_HEAP_MSGQ | ErtsSignalPrivQueues::FS_OFF_HEAP_MSGQ_CHNG)
        != 0
    {
        fetch_signals(&mut crate::CP::bif_p(c_p.cast()));
    }
}

/// Collect from the switched-out process and debit the scheduler's budget.
// Port of erts/emulator/beam/erl_process.c:9558 (scheduler_gc_proc), OTP-29.1.1.
// BEAMASM does not shift `fcalls` by `-CONTEXT_REDS` for `save_calls` (`ERTS_REDS_LEFT` is
// `fcalls`), so `fcalls` stays `reds_left`.
pub(crate) fn scheduler_gc_proc(c_p: *mut Process, reds_left: i32) -> i32 {
    // SAFETY: the caller holds MAIN, and the process's live registers have been saved.
    let live = unsafe { usize::from((*c_p).heap.abi.arity) };
    fetch_outer_queue_for_gc(c_p);
    let reductions = garbage_collect_arg_reg(c_p, live, 0, reds_left, 0).reductions;
    reductions.min(reds_left)
}

/// Fetch private queue roots and collect using a switched-out process's saved registers.
// Port of erts/emulator/beam/erl_gc.c:967 (erts_garbage_collect_nobump with p->arg_reg), OTP-29.1.1.
pub(crate) fn collect_arg_reg(c_p: *mut Process, live: usize) -> arinsal_term::GcStats {
    fetch_outer_queue_for_gc(c_p);
    // SAFETY: MAIN covers the saved reduction budget.
    let fcalls = unsafe { (*c_p).heap.abi.fcalls };
    garbage_collect_arg_reg(c_p, live, 0, fcalls, 0)
}

/// Verify the saved roots of a dirty call or system task under MAIN.
#[cfg(debug_assertions)]
pub(crate) fn verify_dirty_gc_roots(c_p: *const Process, live: usize, when: &str) {
    if !arinsal_term::validate::active() {
        return;
    }
    // SAFETY: the process holds MAIN, and the saved register vector stays live during validation.
    unsafe {
        let heap = &(*c_p).heap;
        let abi = &heap.abi;
        let saved = arg_reg(abi.arity, abi.max_arg_reg, abi.arg_reg, &abi.def_arg_reg);
        let roots = &saved[..live.min(saved.len())];
        arinsal_term::validate::check_roots_if_active(heap, roots, &[], when);
    }
}

/// The saved-root verifier compiles away with heap validation.
#[cfg(not(debug_assertions))]
#[inline(always)]
pub(crate) fn verify_dirty_gc_roots(_c_p: *const Process, _live: usize, _when: &str) {}

// Port of erts/emulator/beam/erl_gc.c (garbage_collect with p->arg_reg), OTP-29.1.1.
unsafe fn arg_reg_gc_root<'a>(c_p: *mut Process, live: usize) -> arinsal_term::GcRootRange<'a> {
    // SAFETY: MAIN keeps the saved register vector and its length stable.
    unsafe {
        let abi = &raw mut (*c_p).heap.abi;
        let max_arg_reg = usize::from((*abi).max_arg_reg);
        assert!(live <= max_arg_reg, "live registers exceed max_arg_reg");
        let start = (*abi).arg_reg.cast::<Term>();
        arinsal_term::GcRootRange::from_arg_reg(NonNull::new_unchecked(start), live)
    }
}

/// Collect the switched-out process's saved argument registers after fetching its queue.
// Port of erts/emulator/beam/erl_gc.c:1189 (garbage_collect with p->arg_reg), OTP-29.1.1.
pub(crate) fn garbage_collect_arg_reg(
    c_p: *mut Process,
    live: usize,
    need: usize,
    fcalls: i32,
    max_young_gen_usage: usize,
) -> arinsal_term::GcStats {
    // SAFETY: MAIN covers the collector and the register vector. Its descriptor is
    // used only in this call, and resolves inline registers through the collector's heap.
    unsafe {
        let objv = arg_reg_gc_root(c_p, live);
        crate::CP::bif_p(c_p.cast()).garbage_collect(
            arinsal_term::raw::INVALID_HFRAG_PTR,
            objv,
            need,
            fcalls,
            max_young_gen_usage,
            arinsal_term::Incoming::default(),
        )
    }
}

/// Collect the switched-out argument registers and shrink to the exact live heap size.
// Port of erts/emulator/beam/erl_gc.c:1004 (garbage_collect_hibernate), OTP-29.1.1.
pub(crate) fn garbage_collect_hibernate_arg_reg(
    c_p: *mut Process,
    live: usize,
    check_long_gc: bool,
) -> arinsal_term::GcStats {
    use arinsal_term::ErtsSignalPrivQueues;
    use arinsal_term::pflags::{F_DIRTY_GC_HIBERNATE, F_HIBERNATED};

    set_process_flag(c_p, F_HIBERNATED, true);
    if signal_flags(c_p) & ErtsSignalPrivQueues::FS_ON_HEAP_MSGQ != 0 {
        fetch_signals(&mut crate::CP::bif_p(c_p.cast()));
    }
    if check_long_gc && !crate::current_scheduler_type().is_dirty() {
        // The possible deferral updates the scheduler-visible state through its atomic flag
        // and keeps the original heap in place.
        let mut process = crate::CP::bif_p(c_p.cast());
        let heap = process.heap_mut();
        let flags = heap.abi.flags;
        heap.request_full_sweep();
        let words = heap.used_words() + heap.mbuf_size() + arinsal_term::s_reserved();
        let deferred = process.check_for_possibly_long_gc(words);
        let heap = process.heap_mut();
        heap.abi.flags = flags;
        if deferred {
            heap.abi.flags |= F_DIRTY_GC_HIBERNATE;
            return arinsal_term::GcStats {
                reductions: 1,
                ..arinsal_term::GcStats::default()
            };
        }
    }
    // SAFETY: MAIN covers the collector and its saved register descriptor, as in
    // garbage_collect_arg_reg.
    unsafe {
        let objv = arg_reg_gc_root(c_p, live);
        crate::CP::bif_p(c_p.cast()).garbage_collect_hibernate(objv)
    }
}

/// Collect for hibernation and charge the resulting reductions to the process.
// Port of erts/emulator/beam/erl_gc.c:1128-1133 (erts_garbage_collect_hibernate), OTP-29.1.1.
pub(crate) fn erts_garbage_collect_hibernate(c_p: *mut Process) {
    let stats = garbage_collect_hibernate_arg_reg(c_p, process_arity(c_p), true);
    crate::CP::bif_p(c_p.cast()).bump_gc_reds(stats.reductions);
}

/// Copy the entry MFA for a process whose MAIN lock the caller holds.
// Port of erts/emulator/beam/erl_bif_info.c (process_info_aux, INITIAL_CALL), OTP-29.1.1.
pub(super) fn initial_mfa(p: &Process) -> arinsal_term::ErtsCodeMfa {
    // SAFETY: the VM accesses the initial call under the real process's MAIN lock.
    unsafe { p.u_initial() }
}

/// Retire the entry MFA as exit processing takes ownership of `p->u`.
// Port of erts/emulator/beam/erl_process.c:14224-14227 (erts_do_exit_process), OTP-29.1.1.
pub(crate) fn clear_termination_data(p: &Process) {
    // SAFETY: process exit holds MAIN and has finished using the entry MFA.
    unsafe { p.set_termination_data(std::ptr::null_mut()) };
}

// Port of erts/emulator/beam/erl_process.c (delete_process), OTP-29.1.1.
fn unblock_release_literal_area(block_rla_ref: u32) {
    if block_rla_ref != 0 {
        crate::natives::code::erts_unblock_release_literal_area(block_rla_ref);
    }
}

/// The links and monitors of `process`, for a caller that blocks thread progress. A `FREE`
/// process keeps them in its exit state (`p->u.terminate`), where the walk in progress has
/// already destroyed some.
// Port of erts/emulator/beam/erl_process.c (erts_debug_proc_monitor_link_foreach), OTP-29.1.1.
pub(crate) fn erts_debug_proc_monitor_link_foreach(
    process: &Process,
    mut monitor_func: impl FnMut(ProcessMonitorRef<'_>),
    mut link_func: impl FnMut(crate::monitor_link::LinkRef<'_>),
) {
    debug_assert!(arinsal_thr_progress::erts_thr_progress_is_blocking());
    let state = process.proc_state().read_nob();
    if !state.intersects(psflg::FREE) {
        process.links().iter().for_each(&mut link_func);
        process.monitors().iter().for_each(&mut monitor_func);
        process.lt_monitors().iter().for_each(&mut monitor_func);
        return;
    }
    // SAFETY: as in erts, a `FREE` process reached by this walk has yielded its exit, whose
    // state is in `p->u.terminate`; no scheduler runs it while thread progress is blocked, so
    // this is the only reference.
    let ce_state = unsafe { &mut *process.termination_data().cast::<ExitCont>() };
    match &mut ce_state.yield_state {
        ExitYieldState::LinkTree(ys) if ce_state.phase == ExitPhase::Links => {
            ys.debug_destroying_foreach(&mut link_func);
        }
        _ => ce_state.links.iter().for_each(&mut link_func),
    }
    match &mut ce_state.yield_state {
        ExitYieldState::MonitorTree(ys) if ce_state.phase == ExitPhase::Monitors => {
            ys.debug_destroying_foreach(&mut monitor_func);
        }
        _ => ce_state.monitors.iter().for_each(&mut monitor_func),
    }
    match &ce_state.yield_state {
        ExitYieldState::MonitorList(ys) if ce_state.phase == ExitPhase::LtMonitors => {
            ce_state
                .lt_monitors
                .debug_destroying_foreach(ys, &mut monitor_func);
        }
        _ => ce_state.lt_monitors.iter().for_each(&mut monitor_func),
    }
}

/// Start process exit on the stack, or resume a yielded exit under MAIN.
// Port of erts/emulator/beam/erl_process.c:14270-14285 (erts_continue_exit_process), OTP-29.1.1.
pub(crate) fn continue_exit_process(c_p: *mut Process, esdp: &crate::process::ErtsSchedulerData) {
    let process = crate::CP::bif_p(c_p.cast()).proc_ptr();
    let saved = NonNull::<ExitCont>::new(process.termination_data().cast());
    // SAFETY: MAIN covers fvalue even on a resumed exit where GC may have moved the reason.
    let reason = unsafe { (*c_p).heap.abi.exc.fvalue };
    // `static_state`: a plain stack value with no destructor; a finished exit leaves nothing in
    // it, and the first yield moves it into `p->u.terminate`.
    let mut static_state = None;
    let state = match saved {
        // SAFETY: the saved state has its own allocation, exclusively owned under MAIN.
        Some(mut saved) => unsafe { saved.as_mut() },
        None => &mut **static_state.insert(std::mem::ManuallyDrop::new(ExitCont {
            reason,
            block_rla_ref: 0,
            yield_state: ExitYieldState::Null,
            phase: ExitPhase::Timers,
            dep: None,
            links: Default::default(),
            monitors: Default::default(),
            lt_monitors: Default::default(),
            pectxt: std::mem::MaybeUninit::uninit(),
        })),
    };
    state.reason = reason;
    // SAFETY: MAIN covers teardown and the exit state is exclusively owned by this invocation.
    if unsafe { continue_exit(c_p, esdp, state) } {
        let block_rla_ref = state.block_rla_ref;
        let release_trap_state = || {
            // `block_rla_ref needed by delete_process()`.
            let block = std::ptr::without_provenance_mut(block_rla_ref as usize);
            // SAFETY: the continuation no longer runs; delete_process consumes the block
            // reference.
            unsafe { process.set_termination_data(block) };
            if let Some(saved) = saved {
                ContinueExitTrap(saved).free();
            }
        };
        // SAFETY: exit is complete and MAIN remains held.
        unsafe { exit_done(c_p, esdp, release_trap_state) };
    } else {
        // `trap_state->pectxt.yield = 0`, assigned before CLEAN_SYS_TASKS_AFTER too.
        // SAFETY: the field is inside the owned MaybeUninit; a raw write of one field needs no
        // initialized context.
        unsafe { (&raw mut (*state.pectxt.as_mut_ptr()).yield_).write(false) };
        let past_free = state.phase >= ExitPhase::Free;
        if let Some(initial) = static_state {
            let saved = ContinueExitTrap::new(std::mem::ManuallyDrop::into_inner(initial));
            // SAFETY: the first yield transfers the initialized continuation to p->u under MAIN.
            unsafe { process.set_termination_data(saved.0.as_ptr().cast()) };
        }
        // erl_process.c:14814-14817 (yield: `if (trap_state->phase >= ERTS_CONTINUE_EXIT_FREE)`).
        if past_free {
            esdp.current_to_free_process(process);
        }
        yield_exit(c_p);
    }
}

// Port of erts/emulator/beam/erl_process.c:14405-14486 (ERTS_CONTINUE_EXIT_FREE), OTP-29.1.1.
fn exit_free(
    c_p: *mut Process,
    esdp: &crate::process::ErtsSchedulerData,
    state: &mut ExitCont,
    reds: &mut i32,
) {
    let process = crate::CP::bif_p(c_p.cast()).proc_ptr();
    if process_flags_word(c_p).intersects(arinsal_term::pflags::F_USING_DDLL) {
        crate::ddll::erts_ddll_proc_dead(process, crate::ERTS_PROC_LOCK_MAIN);
        set_process_flag(c_p, arinsal_term::pflags::F_USING_DDLL, false);
    }
    if process.registered_atom().is_some() {
        crate::register::erts_unregister_name(Some(&process), None, None);
    }
    process.begin_exit(
        esdp,
        || {
            *reds -= process.erts_exit_delete_unalive_trace_refs();
            // SAFETY: every process lock is held and the table deletion comes after this.
            unsafe {
                // The process takes the empty ones of the state.
                std::ptr::swap(&mut state.links, Process::links_at(c_p));
                std::ptr::swap(&mut state.monitors, Process::monitors_at(c_p));
                std::ptr::swap(&mut state.lt_monitors, Process::lt_monitors_at(c_p));
            }
        },
        || {
            if process_flags_word(c_p).intersects(arinsal_term::pflags::F_DISTRIBUTION) {
                // SAFETY: MAIN covers the distribution slot, detached from the exiting process.
                state.dep = unsafe {
                    erts_psd_set_dist_entry(
                        &mut *crate::Process::psd_at(c_p),
                        ERTS_PSD_DIST_ENTRY,
                        None,
                    )
                };
            }
        },
    );
    *reds -= 50;
}

// Port of erts/emulator/beam/erl_process.c (erts_set_gc_state), OTP-29.1.1.
pub(crate) fn erts_set_gc_state_enable(c_p: *mut Process) -> bool {
    // SAFETY: MAIN covers the process's flags and delayed-GC slot.
    let delayed = unsafe {
        (*c_p).heap.set_gc_enabled(true);
        erts_psd_set_delayed_gc_task_qs(&mut *crate::Process::psd_at(c_p), None)
    };
    if let Some(delayed) = delayed {
        crate::CP::bif_p(c_p.cast())
            .proc_ptr()
            .move_delayed_gc_tasks(delayed);
        return true;
    }
    false
}

// Port of erts/emulator/beam/erl_process.c (erts_set_gc_state, delayed-task move), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn erts_move_delayed_gc_tasks_if_any(c_p: *mut Process) {
    // SAFETY: MAIN covers the process's delayed-GC slot; `F_DISABLE_GC` was already updated.
    let delayed =
        unsafe { erts_psd_set_delayed_gc_task_qs(&mut *crate::Process::psd_at(c_p), None) };
    if let Some(delayed) = delayed {
        crate::CP::bif_p(c_p.cast())
            .proc_ptr()
            .move_delayed_gc_tasks(delayed);
    }
}

// Port of erts/emulator/beam/erl_process.c:14398,14487 (exit calls to cleanup_sys_tasks).
// Returns false when `*reds` ran out and the exit yields.
fn exit_cleanup_sys_tasks(
    c_p: *mut Process,
    esdp: &crate::process::ErtsSchedulerData,
    reds: &mut i32,
) -> bool {
    let state = crate::CP::bif_p(c_p.cast())
        .proc_ptr()
        .proc_state()
        .read_acqb();
    if !state.intersects(crate::psflg::SYS_TASKS)
        // SAFETY: MAIN covers the dirty tasks.
        && unsafe { dirty_sys_tasks(c_p).is_empty() }
    {
        return true;
    }
    *reds = crate::signals::cleanup_sys_tasks(c_p, esdp, *reds);
    *reds > 0
}

/// The phases from `state.phase` on, within one reductions budget. Returns false to yield.
/// The phases subtract from the budget only; `p->fcalls` is consumed by what a callee
/// charges to the process itself and by `BUMP_ALL_REDS` at the yield.
// Port of erts/emulator/beam/erl_process.c:14270-14830 (erts_continue_exit_process), OTP-29.1.1.
unsafe fn continue_exit(
    c_p: *mut Process,
    esdp: &crate::process::ErtsSchedulerData,
    state: &mut ExitCont,
) -> bool {
    // SAFETY: MAIN covers FCALLS, PSD and the fields visited by the exit callbacks.
    // EXITING was published under the minor locks before this continuation began.
    // Each phase's process-field references end before calling the next phase.
    unsafe {
        let process = crate::CP::bif_p(c_p.cast()).proc_ptr();
        // `Sint reds = ERTS_BIF_REDS_LEFT(p)`.
        let mut reds = (*c_p).heap.abi.fcalls.max(0);
        // erl_process.c:14300 (ERTS_CONTINUE_EXIT_TIMERS).
        if state.phase == ExitPhase::Timers {
            let mut timer_reds = reds as isize;
            if !state.yield_state.with(|yield_state| {
                process.continue_exit_timers(esdp, &mut timer_reds, yield_state)
            }) {
                return false;
            }
            reds = timer_reds as i32;
            if (*c_p)
                .heap
                .has_flag(arinsal_term::pflags::F_SCHDLR_ONLN_WAITQ)
            {
                crate::abort_sched_onln_chng_waitq(&mut crate::CP::bif_p(c_p.cast()), esdp);
                reds -= 100;
            }
            state.phase = ExitPhase::BlockedMultiScheduling;
            if reds <= 0 {
                return false;
            }
        }
        // erl_process.c:14317 (ERTS_CONTINUE_EXIT_BLCKD_MSHED).
        if state.phase == ExitPhase::BlockedMultiScheduling {
            if crate::release_multi_scheduling_blocks(
                &mut crate::CP::bif_p(c_p.cast()),
                esdp,
                false,
            ) {
                reds -= 100;
            }
            state.phase = ExitPhase::BlockedNormalMultiScheduling;
            if reds <= 0 {
                return false;
            }
        }
        // erl_process.c:14338 (ERTS_CONTINUE_EXIT_BLCKD_NMSHED).
        if state.phase == ExitPhase::BlockedNormalMultiScheduling {
            if crate::release_multi_scheduling_blocks(&mut crate::CP::bif_p(c_p.cast()), esdp, true)
            {
                reds -= 100;
            }
            state.phase = ExitPhase::UsingDb;
            if reds <= 0 {
                return false;
            }
        }
        // erl_process.c:14359 (ERTS_CONTINUE_EXIT_USING_DB): erts_db_process_exiting works
        // on the process's reductions, not on `reds`.
        if state.phase == ExitPhase::UsingDb {
            if (*c_p).heap.has_flag(arinsal_term::pflags::F_USING_DB) {
                if !state.yield_state.with(|yield_state| {
                    Process::exit_ets(
                        &mut crate::CP::bif_p(c_p.cast()),
                        &*crate::Process::psd_at(c_p),
                        esdp,
                        yield_state,
                    )
                }) {
                    return false;
                }
                (*c_p)
                    .heap
                    .set_flag(arinsal_term::pflags::F_USING_DB, false);
            }
            state.phase = ExitPhase::CleanSysTasks;
        }
        if state.phase == ExitPhase::CleanSysTasks {
            // ERTS_CONTINUE_EXIT_CLEAN_SYS_TASKS may reply to the literal collector, and a
            // process still executing dirty may read any literal until it stops.
            let dirty = process.proc_state().read_acqb()
                & (crate::psflg::DIRTY_RUNNING | crate::psflg::DIRTY_RUNNING_SYS);
            if state.block_rla_ref == 0 && (!state.reason.is_immed() || !dirty.is_empty()) {
                state.block_rla_ref = crate::natives::code::erts_block_release_literal_area();
            }
            erts_set_gc_state_enable(c_p);
            if !exit_cleanup_sys_tasks(c_p, esdp, &mut reds) {
                return false;
            }
            state.phase = ExitPhase::Free;
        }
        // erl_process.c:14406 (ERTS_CONTINUE_EXIT_FREE), which never yields.
        if state.phase == ExitPhase::Free {
            exit_free(c_p, esdp, state, &mut reds);
            state.phase = ExitPhase::CleanSysTasksAfter;
        }
        // erl_process.c:14480 (ERTS_CONTINUE_EXIT_CLEAN_SYS_TASKS_AFTER).
        if state.phase == ExitPhase::CleanSysTasksAfter {
            if !exit_cleanup_sys_tasks(c_p, esdp, &mut reds) {
                return false;
            }
            if let Some(dep) = state.dep.take() {
                use arinsal_term::atoms::{KILL, KILLED};
                let reason = if state.reason == Term::atom(KILL) {
                    Term::atom(KILLED)
                } else {
                    state.reason
                };
                crate::dist::erts_do_net_exits(&mut crate::CP::bif_p(c_p.cast()), &dep, reason);
            }
            // GC is disabled so that the reason does not get moved.
            (*c_p).heap.set_gc_enabled(false);
            let pectxt = state.pectxt.write(ErtsProcExitContext {
                c_p,
                reason: state.reason,
                dist_links: Default::default(),
                dist_monitors: Default::default(),
                pend_spawn_monitors: Default::default(),
                wait_pend_spawn_monitor: None,
                dist_state: arinsal_term::Term::NIL,
                yield_: false,
            });
            process.erts_exit_clear_rcount();
            if (*c_p)
                .heap
                .has_flag(arinsal_term::pflags::F_FRAGMENTED_SEND)
            {
                pectxt.dist_state = (*c_p).saved_arg_reg(0);
            }
            fetch_exit_signals(&mut crate::CP::bif_p(c_p.cast()));
            state.phase = ExitPhase::Links;
            if reds <= 0 {
                return false;
            }
        }
        // erl_process.c:14540-14587 (ERTS_CONTINUE_EXIT_LINKS, _MONITORS, _LT_MONITORS).
        if matches!(
            state.phase,
            ExitPhase::Links | ExitPhase::Monitors | ExitPhase::LtMonitors
        ) {
            // The context was written by CLEAN_SYS_TASKS_AFTER, which every phase from Links
            // on follows.
            let pectxt = state.pectxt.assume_init_mut();
            if !Process::exit_links_and_monitors(
                &mut state.phase,
                &mut state.yield_state,
                &mut state.links,
                &mut state.monitors,
                &mut state.lt_monitors,
                pectxt,
                &mut reds,
            ) {
                return false;
            }
            debug_assert!(state.links.is_empty() && state.monitors.is_empty());
            debug_assert!(state.lt_monitors.is_empty());
            state.phase = ExitPhase::HandleProcSig;
        }
        // As above: Links or a later phase.
        let pectxt = state.pectxt.assume_init_mut();
        // erl_process.c:14589 (ERTS_CONTINUE_EXIT_HANDLE_PROC_SIG).
        if state.phase == ExitPhase::HandleProcSig {
            let mut r = reds;
            if !crate::erl_proc_sig_queue::handle::raw::erts_proc_sig_handle_exit(
                c_p, &mut r, pectxt,
            ) {
                return false;
            }
            reds -= r;
            state.phase = ExitPhase::DistSend;
        }
        // erl_process.c:14600-14697 (ERTS_CONTINUE_EXIT_DIST_SEND .. _DIST_PEND_SPAWN_MONITORS).
        crate::CP::bif_p(c_p.cast()).exit_dist_phases(
            &mut state.phase,
            &mut state.yield_state,
            pectxt,
            &mut reds,
        )
    }
}

// Port of erts/emulator/beam/erl_process.c:14747-14793 (ERTS_CONTINUE_EXIT_DONE), OTP-29.1.1.
unsafe fn exit_done(
    c_p: *mut Process,
    esdp: &crate::process::ErtsSchedulerData,
    release_trap_state: impl FnOnce(),
) {
    use arinsal_term::pflags::F_DELAYED_DEL_PROC;

    // `erts_set_gc_state(p, 1)`: GC enabled again, which leaves the process consistent.
    erts_set_gc_state_enable(c_p);
    // SAFETY: MAIN covers flags, the tracee and deletion of process-owned resources.
    unsafe {
        let tracee = crate::CP::bif_p(c_p.cast()).proc_ptr();
        tracee.erts_proc_exit_done(esdp, &mut (*c_p).heap.abi.flags);
        // The end of the phase switch: `p->u.terminate` and the trap state.
        release_trap_state();
        if crate::trace::is_traced_word(tracee.erts_trace_flags(), crate::trace::EXITING) {
            crate::trace::trace_sched(
                tracee,
                crate::trace::EXITING,
                arinsal_term::atoms::OUT_EXITED,
            );
        }
        tracee.erts_flush_trace_messages();
        tracee.erts_exit_delete_all_trace_refs();
        if !(*c_p).heap.abi.flags.intersects(F_DELAYED_DEL_PROC) {
            delete_process(c_p);
        }
    }
}

/// Save the exit continuation before yielding to the scheduler.
// Port of erts/emulator/beam/erl_process.c:14800-14819 (yield), OTP-29.1.1.
fn yield_exit(c_p: *mut Process) {
    // SAFETY: MAIN covers the instruction pointer and FCALLS.
    unsafe {
        (*c_p).heap.abi.i = crate::beam_jit_main::beam_continue_exit();
        // erl_process.c:14822-14825: the yield takes STATUS and releases it with every lock
        // but MAIN.
        drop(crate::CP::bif_p(c_p.cast()).proc_ptr().lock_status());
        // Port of erts/emulator/beam/erl_process.c:14832 (BUMP_ALL_REDS), OTP-29.1.1.
        crate::natives::bif::bump_all_reds(&mut crate::CP::bif_p(c_p.cast()));
    }
}

/// Schedule-in of a process whose receive timer fired: clear it and restore the timeout PC.
// Port of erts/emulator/beam/erl_process.c:10451-10459 (erts_schedule), OTP-29.1.1.
#[inline(always)]
pub(crate) fn receive_timeout_schedule_in(
    c_p: &mut crate::process::CP<'_>,
    state: arinsal_term::PsFlg,
) {
    use arinsal_term::pflags::{F_INSLPQUEUE, F_TIMO};

    let process = c_p.as_ptr();
    // SAFETY: MAIN covers the receive continuation and instruction pointer. The
    // probe's state and timer have their own synchronization.
    unsafe {
        if !state.intersects(crate::psflg::EXITING) {
            let abi = &raw mut (*process).heap.abi;
            if (*abi).common.timer.load(Ordering::Acquire) == crate::erl_process::PTMR_TIMEDOUT {
                (*abi).i = arinsal_term::cp_val((*abi).def_arg_reg[0]);
                (*abi).flags = ((*abi).flags & !F_INSLPQUEUE) | F_TIMO;
                (*abi).common.timer.store(0, Ordering::Relaxed);
            }
        }
    }
}

/// `c_p` of a receive instruction on the running process, for its lock and timer words.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:1188-1201, OTP-29.1.1.
#[inline(always)]
pub(crate) fn receive_probe_from_header(
    c_p: *mut arinsal_beamasm::ProcessHeader,
) -> crate::ProcPtr {
    crate::CP::bif_p(c_p).proc_ptr()
}

/// Park the process at the continuation `cp` after a receive found nothing: a signal queued
/// since then keeps it active, and the receive at `cp` looks again.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:1192-1201 (beam_jit_wait_locked),
// OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn beam_jit_wait_locked(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    cp: arinsal_term::ErtsCodePtr,
) {
    wait_at(c_p, cp, crate::Process::clear_active_unless_queued);
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::BeamJitWaitLockedFn = beam_jit_wait_locked;

/// Park the process at the continuation `cp`, a wait without clauses: no message ends it, so
/// queued ones do not matter.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:1203-1206 (beam_jit_wait_unlocked),
// OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn beam_jit_wait_unlocked(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    cp: arinsal_term::ErtsCodePtr,
) {
    wait_at(c_p, cp, |p| {
        p.proc_state().read_band_mb(!crate::psflg::ACTIVE);
        true
    });
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::BeamJitWaitUnlockedFn =
    beam_jit_wait_unlocked;

/// The body of both waits; `clear_active` returns whether it cleared `ERTS_PSFLG_ACTIVE`.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:1192-1201 (beam_jit_wait_locked)
// and emu/msg_instrs.tab:110 (wait clears F_DELAY_GC), OTP-29.1.1.
#[inline(always)]
fn wait_at(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    cp: arinsal_term::ErtsCodePtr,
    clear_active: impl FnOnce(&crate::Process) -> bool,
) {
    // SAFETY: generated wait runs with MAIN held, so these process fields are the caller's.
    unsafe {
        (*c_p).flags &= !arinsal_term::pflags::F_DELAY_GC;
        (*c_p).arity = 0;
    }
    let p = receive_probe_from_header(c_p);
    // A timeout that fired already has found the process active: it stays active. SeqCst after
    // the clear, against `proc_timeout_common`, which marks the timer and then reads the state.
    if clear_active(&p)
        && p.receive_timer().load(Ordering::SeqCst) == crate::erl_process::PTMR_TIMEDOUT
    {
        p.proc_state().read_bor_nob(crate::psflg::ACTIVE);
    }
    // SAFETY: as above; no borrow of the process is live here.
    unsafe {
        (*c_p).current = std::ptr::null();
        (*c_p).i = cp;
    }
}

/// Run the schedule-in message queue monitor check on the PSD slot and the private queue.
/// Returns whether a session has a queue length limit.
// Port of erts/emulator/beam/erl_process.c:10195-10204 (erts_schedule), OTP-29.1.1.
#[inline(always)]
pub(crate) fn schedule_in_long_msgq(c_p: &mut crate::process::CP<'_>) -> bool {
    let process = c_p.as_ptr();
    // SAFETY: the two disjoint fields are MAIN-owned.
    unsafe {
        crate::natives::erts_debug::schedule_in_long_msgq(
            &mut *crate::Process::psd_at(process),
            &mut (*process).heap.abi.sig_qs.flags,
        )
    }
}

/// Save the live X registers into the process, growing its array when needed.
///
/// # Safety
/// The caller owns the saved-register fields under MAIN. The saved array and `reg`
/// are disjoint, and `reg` holds at least `arity` initialized words.
// Port of erts/emulator/beam/beam_common.c:306 (copy_out_registers), OTP-29.1.1.
#[inline]
pub(crate) unsafe fn copy_out_registers(
    arity: u8,
    max_arg_reg: &mut u8,
    arg_reg: &mut *mut u64,
    def_arg_reg: *mut u64,
    reg: *const u64,
) {
    if arity > *max_arg_reg {
        *arg_reg = alloc_arg_reg(*arg_reg, def_arg_reg, arity);
        *max_arg_reg = arity;
    }
    // SAFETY: growth provides `arity` slots and the scheduler owns the disjoint source.
    unsafe { std::ptr::copy_nonoverlapping(reg, *arg_reg, usize::from(arity)) };
}

/// Save from a slice on a process value that can be used before its final address is bound.
// Port of erts/emulator/beam/beam_common.c:333 (copy_out_registers), OTP-29.1.1.
pub(super) fn save_arg_reg(
    arity: u8,
    max_arg_reg: &mut u8,
    arg_reg: &mut *mut u64,
    def_arg_reg: &mut [Term; DEF_ARG_REG],
    reg: &[Term],
) {
    let inline = def_arg_reg.as_mut_ptr().cast();
    if usize::from(*max_arg_reg) <= DEF_ARG_REG {
        *arg_reg = inline;
    }
    let source = reg[..usize::from(arity)].as_ptr().cast();
    // SAFETY: the caller holds the saved fields exclusively, and the slice supplies the
    // checked number of registers, disjoint from the destination.
    unsafe { copy_out_registers(arity, max_arg_reg, arg_reg, inline, source) };
}

/// `p->arg_reg[0..p->arity]`, the live prefix of the saved register storage.
// Port of erts/emulator/beam/erl_process.h (`Process.arg_reg`, `max_arg_reg`), OTP-29.1.1.
pub(crate) fn arg_reg(
    arity: u8,
    max_arg_reg: u8,
    arg_reg: *const u64,
    def_arg_reg: &[Term; DEF_ARG_REG],
) -> &[Term] {
    &arg_reg_storage(max_arg_reg, arg_reg, def_arg_reg)[..usize::from(arity)]
}

/// Backing array of `p->arg_reg`. Use the inline field directly so a `Process` moved before
/// its block bind still finds its own registers.
// Port of erts/emulator/beam/erl_process.h (`Process.arg_reg`, `max_arg_reg`), OTP-29.1.1.
pub(super) fn arg_reg_storage(
    max_arg_reg: u8,
    arg_reg: *const u64,
    def_arg_reg: &[Term; DEF_ARG_REG],
) -> &[Term] {
    if usize::from(max_arg_reg) <= DEF_ARG_REG {
        def_arg_reg
    } else {
        // SAFETY: register growth initializes all `max_arg_reg` terms in the allocation at
        // `arg_reg`, which remains owned by this process until `arg_reg_free`.
        unsafe { std::slice::from_raw_parts(arg_reg.cast::<Term>(), usize::from(max_arg_reg)) }
    }
}

/// `p->arg_reg[0..p->arity]`, mutably.
pub(crate) fn arg_reg_mut<'a>(
    arity: u8,
    max_arg_reg: u8,
    arg_reg: &'a mut *mut u64,
    def_arg_reg: &'a mut [Term; DEF_ARG_REG],
) -> &'a mut [Term] {
    let len = usize::from(arity);
    if usize::from(max_arg_reg) <= DEF_ARG_REG {
        &mut def_arg_reg[..len]
    } else {
        assert!(
            len <= usize::from(max_arg_reg),
            "c_p->arity exceeds max_arg_reg"
        );
        // SAFETY: as `arg_reg`; the caller holds exclusive access to the saved registers.
        unsafe { std::slice::from_raw_parts_mut(arg_reg.cast::<Term>(), len) }
    }
}

/// Reserve initialized slots for a caller that fills `arg_reg` directly.
// Port of erts/emulator/beam/beam_common.c:306-328 (copy_out_registers), OTP-29.1.1.
#[cold]
pub(super) fn arg_reg_grow(
    max_arg_reg: &mut u8,
    arg_reg: &mut *mut u64,
    def_arg_reg: &mut [Term; DEF_ARG_REG],
    arity: u8,
) {
    let max = usize::from(*max_arg_reg);
    let inline = def_arg_reg.as_mut_ptr().cast::<u64>();
    let old = if max <= DEF_ARG_REG { inline } else { *arg_reg };
    let new = alloc_arg_reg(old, inline, arity).cast::<Term>();
    // SAFETY: the new block holds `arity` words. Reallocation preserves its old prefix.
    // An inline prefix still belongs to the process and must be copied for this caller.
    unsafe {
        if old == inline {
            std::ptr::copy_nonoverlapping(def_arg_reg.as_ptr(), new, max);
        }
        for index in max..usize::from(arity) {
            new.add(index).write(Term::NIL);
        }
    }
    *arg_reg = new.cast();
    *max_arg_reg = arity;
}

// Port of erts/emulator/beam/beam_common.c:320-327 (copy_out_registers), OTP-29.1.1.
#[cold]
fn alloc_arg_reg(arg_reg: *mut u64, def_arg_reg: *mut u64, arity: u8) -> *mut u64 {
    let ty = ErtsAlcType::ARG_REG;
    let size = usize::from(arity) * std::mem::size_of::<Term>();
    let block = if arg_reg == def_arg_reg {
        erts_alloc(ty, size)
    } else {
        let block = NonNull::new(arg_reg.cast()).expect("grown arg_reg has an allocation");
        erts_realloc(ty, block, size)
    };
    block.cast().as_ptr()
}

/// `if (p->arg_reg != p->def_arg_reg) erts_free(ERTS_ALC_T_ARG_REG, p->arg_reg)`.
// Port of erts/emulator/beam/erl_process.c:13455-13457 (delete_process), OTP-29.1.1.
pub(super) fn arg_reg_free(
    max_arg_reg: &mut u8,
    arg_reg: &mut *mut u64,
    def_arg_reg: &mut [Term; DEF_ARG_REG],
) {
    if usize::from(*max_arg_reg) > DEF_ARG_REG {
        let block = NonNull::new(arg_reg.cast()).expect("grown arg_reg has an allocation");
        erts_free(ErtsAlcType::ARG_REG, block);
        *arg_reg = def_arg_reg.as_mut_ptr().cast();
        *max_arg_reg = DEF_ARG_REG as u8;
    }
}

#[cfg(test)]
mod psd_tests {
    use super::*;
    use crate::erl_process_psd::ERTS_PSD_SCHED_ID;
    use crate::erl_process_psd::ERTS_PSD_TS_EVENT;
    use similar_asserts::assert_eq;

    #[test]
    fn array_is_lazy_and_set_returns_the_previous_slot() {
        let mut process = crate::boot::test_empty_process();
        assert!(process.psd().load(Ordering::Acquire).is_null());
        assert!(erts_psd_get::<u32>(process.psd(), ERTS_PSD_TS_EVENT).is_none());
        assert_eq!(
            erts_psd_set::<u32>(process.psd_mut(), ERTS_PSD_TS_EVENT, None),
            None
        );
        assert!(process.psd().load(Ordering::Acquire).is_null());

        assert!(
            erts_psd_set(process.psd_mut(), ERTS_PSD_TS_EVENT, Some(Box::new(17_u32)),).is_none()
        );
        assert_eq!(erts_psd_get(process.psd(), ERTS_PSD_TS_EVENT), Some(&17));
        assert_eq!(
            erts_psd_set(process.psd_mut(), ERTS_PSD_TS_EVENT, Some(Box::new(23))),
            Some(Box::new(17)),
        );
        assert_eq!(
            erts_psd_set::<u32>(process.psd_mut(), ERTS_PSD_TS_EVENT, None),
            Some(Box::new(23)),
        );
        assert!(erts_psd_get::<u32>(process.psd(), ERTS_PSD_TS_EVENT).is_none());
        assert!(!process.psd().load(Ordering::Acquire).is_null());
    }

    /// beam_common.c erts_hibernate: an `arg_reg` grown past `def_arg_reg` is freed when the
    /// hibernate arity fits `def_arg_reg`, and kept when it does not.
    #[test]
    fn hibernate_returns_a_grown_arg_reg_to_def_arg_reg() {
        let mut process = crate::boot::test_empty_process();
        process.set_arity_arg_reg(8);
        assert_eq!(usize::from(process.heap.abi.max_arg_reg), 8);
        assert_eq!(process.arg_reg_bytes(), 8 * 8);
        process.c_p().hibernate_shrink_arg_reg(7);
        assert_eq!(usize::from(process.heap.abi.max_arg_reg), 8);
        process.c_p().hibernate_shrink_arg_reg(3);
        assert_eq!(usize::from(process.heap.abi.max_arg_reg), DEF_ARG_REG);
        assert_eq!(
            process.heap.abi.arg_reg.cast_const(),
            process.heap.abi.def_arg_reg.as_ptr().cast::<u64>()
        );
        let registers = [Term::NIL, Term::small(1).unwrap(), Term::small(2).unwrap()];
        process.heap.abi.arity = 3;
        process.c_p().copy_out_registers(&registers);
        assert_eq!(process.arg_reg(), registers.as_slice());
        assert_eq!(process.arg_reg_bytes(), 0);
    }

    #[test]
    fn immediate_slots_store_and_return_the_previous_word() {
        let process = crate::boot::test_empty_process();
        assert_eq!(erts_psd_get_word(process.psd(), ERTS_PSD_SCHED_ID), 0);
        assert_eq!(erts_psd_set_word(process.psd(), ERTS_PSD_SCHED_ID, 3), 0);
        assert_eq!(erts_psd_get_word(process.psd(), ERTS_PSD_SCHED_ID), 3);
        assert_eq!(erts_psd_set_word(process.psd(), ERTS_PSD_SCHED_ID, 7), 3);
        assert_eq!(erts_psd_get_word(process.psd(), ERTS_PSD_SCHED_ID), 7);
    }

    #[test]
    fn get_ptr_is_null_until_the_slot_is_set() {
        let mut process = crate::boot::test_empty_process();
        assert!(erts_psd_get_ptr(process.psd(), ERTS_PSD_SAVED_CALLS_BUF).is_null());
        let _ = erts_psd_set(
            process.psd_mut(),
            ERTS_PSD_SAVED_CALLS_BUF,
            Some(Box::new(11_u32)),
        );
        let ptr = erts_psd_get_ptr(process.psd(), ERTS_PSD_SAVED_CALLS_BUF);
        assert!(!ptr.is_null());
        similar_asserts::assert_eq!(
            erts_psd_get(process.psd(), ERTS_PSD_SAVED_CALLS_BUF),
            Some(&11)
        );
        let _ = erts_psd_set::<u32>(process.psd_mut(), ERTS_PSD_SAVED_CALLS_BUF, None);
        assert!(erts_psd_get_ptr(process.psd(), ERTS_PSD_SAVED_CALLS_BUF).is_null());
    }
}
