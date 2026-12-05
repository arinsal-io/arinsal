//! Port of erts/emulator/beam/erl_process.c and erl_proc_sig_queue.c, OTP-29.1.1.

use super::*;
use arinsal_alloc::typed::{
    ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free, erts_realloc, erts_realloc_enomem,
};
use arinsal_term::{Atom, TermBuilder};
use std::ffi::c_void;
use std::mem::MaybeUninit;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicPtr, Ordering};

/// Access the shared fields of the running BIF's process through its original `c_p`.
// Port of erts/emulator/beam/bif.c (process_flag_2, BIF_P), OTP-29.1.1.
pub(crate) fn bif_process_fields(
    c_p: *mut arinsal_term::NativeAbi,
) -> &'static crate::erl_process::Process {
    // SAFETY: the BIF ABI passes the live, MAIN-locked allocation at the address of its native
    // prefix. The scheduler struct places that prefix in its first field's UnsafeCell, so the
    // shared fields can be read while the BIF uses its exclusive borrow of the VM fields.
    unsafe { &*c_p.cast::<crate::erl_process::Process>() }
}

/// Resolve the scheduler data from the live process or the current scheduler thread.
// Port of erts/emulator/beam/erl_process.h (erts_proc_sched_data), OTP-29.1.1.
pub(crate) fn with_proc_sched_data<R>(
    c_p: *const Process,
    f: impl for<'a> FnOnce(&'a crate::process::ErtsSchedulerData) -> R,
) -> R {
    // SAFETY: MAIN covers the live process's scheduler-data field.
    unsafe { &(*c_p).scheduler_data }
        .erts_proc_sched_data(f)
        .expect("a process callback runs on a scheduler")
}

/// Read the immutable runtime of the live process.
pub(crate) fn process_runtime(c_p: *const Process) -> &'static crate::process::Runtime {
    // SAFETY: the live process has an immutable runtime pointer.
    unsafe { (*c_p).runtime }
}

/// Write the process's exception value under MAIN.
pub(crate) fn set_process_fvalue(c_p: *mut Process, value: Term) {
    // SAFETY: MAIN covers the exception fields.
    unsafe { (*c_p).heap.abi.exc.fvalue = crate::native_hooks::raw(value) };
}

/// Print the live process's stack with its minor locks held.
// Port of erts/emulator/beam/erl_bif_info.c:4116 (process_display), OTP-29.1.1.
pub(crate) fn stack_dump_stderr(c_p: *mut Process) {
    use std::io::Write as _;
    let process = bif_process_fields(c_p.cast());
    process.with_minor_locks(|| {
        if process.erts_trace_flags() & crate::trace::F_SENSITIVE != 0 {
            return;
        }
        // SAFETY: MAIN covers the process and the callback holds the minor locks.
        let text = unsafe { crate::natives::proc::backtrace_with(&*c_p) };
        let _ = std::io::stderr().lock().write_all(&text);
    });
}

/// Store the saved-call buffer and charge the BIF or signal handler that changed it.
// Port of erts/emulator/beam/bif.c:1897-2017 (process_flag_aux), OTP-29.1.1.
pub(crate) fn set_saved_calls(c_p: *mut Process, redsp: Option<&mut i32>, len: usize) -> usize {
    // SAFETY: MAIN covers the saved-call slot and the reductions and flag words.
    unsafe {
        let old = crate::trace::set_save_calls(&mut (*c_p).psd, len);
        if (old != 0) != (len != 0) {
            if let Some(reds) = redsp {
                let state = bif_process_fields(c_p.cast())
                    .proc_state()
                    .load(Ordering::Relaxed);
                if state & crate::psflg::RUNNING != 0 {
                    if (*c_p).heap.abi.flags & arinsal_term::pflags::F_DELAY_GC != 0 {
                        *reds = -1;
                    } else {
                        (*c_p).heap.abi.fcalls = 0;
                    }
                }
            } else {
                (*c_p).heap.abi.fcalls = 0;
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
        erts_psd_get::<crate::node_tables::DistEntry>(&(*c_p).psd, ERTS_PSD_DIST_ENTRY).is_some()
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
        erts_psd_set_dist_entry(&mut (*c_p).psd, ERTS_PSD_DIST_ENTRY, entry);
    }
}

/// Create the direct distribution-controller reply on the caller's heap.
// Port of erts/emulator/beam/dist.c (setup_connection_distctrl, erts_make_dhandle), OTP-29.1.1.
pub(crate) fn make_dhandle_term(c_p: *mut Process, conn_id: u32, entry_ref: u64) -> Term {
    // SAFETY: MAIN covers the caller's heap and the allocation has no external callbacks.
    let mut heap = arinsal_term::ProcessHeapHandle(unsafe { &mut (*c_p).heap });
    let reference = Term::local_ref(&mut heap, crate::unique::ordinary_ref_words(entry_ref));
    TermBuilder::new(&mut heap).tuple2(Term::small(i64::from(conn_id)).unwrap(), reference)
}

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

impl Drop for ContinueExitTrap {
    // Port of erts/emulator/beam/erl_process.c:14779 (erts_continue_exit_process), OTP-29.1.1.
    fn drop(&mut self) {
        // SAFETY: the trap owns one initialized ExitCont and frees it exactly once.
        unsafe { self.0.as_ptr().drop_in_place() };
        erts_free(ErtsAlcType::CONT_EXIT_TRAP, self.0.cast());
    }
}

// Port of erts/emulator/beam/erl_process.h:883-908 (`ErtsPSD`, `ERTS_PSD_*`), OTP-29.1.1:
// the struct and its slot lock table live with the process locks in the scheduler.
pub(crate) use crate::erl_process_psd::{
    ERTS_PSD_CALL_MEMORY_BP, ERTS_PSD_CALL_TIME_BP, ERTS_PSD_DELAYED_GC_TASK_QS,
    ERTS_PSD_DIST_ENTRY, ERTS_PSD_ERROR_HANDLER, ERTS_PSD_ETS_FIXED_TABLES,
    ERTS_PSD_ETS_OWNED_TABLES, ERTS_PSD_NFUNC_TRAP_WRAPPER, ERTS_PSD_PRIO_Q_INFO,
    ERTS_PSD_SAVED_CALLS_BUF, ERTS_PSD_SIZE, ERTS_PSD_SYSMON_MSGQ_LEN_LOW, ErtsPSD,
};

/// The raw slot pointer `erts_psd_get` returns, or null when the process has no PSD.
// Port of erts/emulator/beam/erl_process.h:2307-2325, OTP-29.1.1.
pub(crate) fn erts_psd_get_ptr(process_psd: &AtomicPtr<ErtsPSD>, ix: usize) -> *mut c_void {
    debug_assert!(ix < ERTS_PSD_SIZE);
    let psd = process_psd.load(Ordering::Acquire);
    if psd.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: the published PSD allocation lives until Process drop; `data[ix]` is the slot
    // erts returns as `void *`.
    unsafe { (*psd).data[ix].load(Ordering::Acquire) }
}

#[path = "system_monitor/raw.rs"]
pub(crate) mod msgq_low;

type PendingSuspend = crate::process::sig_queue::PendingSuspend;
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

/// Read one process-specific pointer (`erts_psd_get`).
// Port of erts/emulator/beam/erl_process.h:2307-2325, OTP-29.1.1.
pub(crate) fn erts_psd_get<T>(process_psd: &AtomicPtr<ErtsPSD>, ix: usize) -> Option<&T> {
    assert!(ix < ERTS_PSD_SIZE);
    let psd = process_psd.load(Ordering::Acquire);
    if psd.is_null() {
        return None;
    }
    // SAFETY: the published PSD allocation lives until Process drop; the slot is only changed
    // under its owning process lock, and the shared borrow prevents a local writer.
    unsafe { (*psd).data[ix].load(Ordering::Acquire).cast::<T>().as_ref() }
}

/// Mutably read one process-specific pointer (`erts_psd_get`).
// Port of erts/emulator/beam/erl_process.h:2307-2325, OTP-29.1.1.
pub(crate) fn erts_psd_get_mut<T>(
    process_psd: &mut AtomicPtr<ErtsPSD>,
    ix: usize,
) -> Option<&mut T> {
    assert!(ix < ERTS_PSD_SIZE);
    let psd = process_psd.load(Ordering::Acquire);
    if psd.is_null() {
        return None;
    }
    // SAFETY: the published PSD allocation lives until Process drop; `&mut Process` excludes
    // other Rust access to this process and the returned reference is tied to that borrow.
    unsafe { (*psd).data[ix].load(Ordering::Acquire).cast::<T>().as_mut() }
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
        drop_slot::<Vec<crate::trace_bp::ProcBpTrace>>(psd, ERTS_PSD_CALL_TIME_BP);
        drop_slot::<Vec<crate::trace_bp::ProcBpTrace>>(psd, ERTS_PSD_CALL_MEMORY_BP);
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
unsafe fn erts_proc_sig_cleanup_queues(
    queues: *mut arinsal_term::ErtsSignalPrivQueues,
    inbox: &mut process::MessageQueue,
) {
    inbox.entries.clear();
    // SAFETY: the caller owns the private queues. The middle queue is now the only
    // list in use, and both lists are empty before freeing their marker block.
    unsafe {
        crate::SigCont::<crate::Event>::from_raw(queues, &mut inbox.cont_token).clear();
        crate::receive::raw::recv_marker_free_block(&mut (*queues).recv_mrk_blk);
    }
}

/// Delete resources from `erts_free_proc` after the last reference released the process.
// Port of erts/emulator/beam/erl_process.c:12142-12150 (erts_free_proc), OTP-29.1.1.
pub(crate) fn free_delayed_process(p: &mut Process) {
    // SAFETY: the scheduler holds exclusive access after the final reference dropped.
    unsafe { delete_process(p) };
}

// Port of erts/emulator/beam/erl_process.c:13394-13482 (delete_process), OTP-29.1.1.
unsafe fn delete_process(p: *mut Process) {
    // SAFETY: MAIN or the final ref covers the exiting process's private fields. Each
    // heap free projects only its fields, leaving the process header untouched.
    unsafe {
        let block_rla_ref = signal_probe(p).process().termination_data().addr() as u32;
        erts_proc_sig_cleanup_queues(&raw mut (*p).heap.abi.sig_qs, &mut (*p).inbox);
        destroy_psd(&mut (*p).psd);
        arinsal_term::raw::cleanup_process_off_heap(&raw mut (*p).heap);
        arg_reg_free(
            &mut (*p).heap.abi.max_arg_reg,
            &mut (*p).heap.abi.arg_reg,
            &mut (*p).heap.abi.def_arg_reg,
        );
        arinsal_term::raw::deallocate_process_heap(&raw mut (*p).heap);
        (*p).signal_probe = None;
        (*p).dictionary = None;
        (*p).heap.abi.exc.fvalue = Term::NIL.tagged_word();
        (*p).heap.abi.seq_trace_token = Term::NIL;
        drop(take_dirty_tasks(p));
        (*p).timer_pause = None;
        unblock_release_literal_area((*p).runtime, block_rla_ref);
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        discard_exit_continuation(self);
        // SAFETY: drop owns the process and its private queues.
        unsafe { erts_proc_sig_cleanup_queues(&raw mut self.heap.abi.sig_qs, &mut self.inbox) };
        arg_reg_free(
            &mut self.heap.abi.max_arg_reg,
            &mut self.heap.abi.arg_reg,
            &mut self.heap.abi.def_arg_reg,
        );
        destroy_psd(&mut self.psd);
        drop(take_dirty_tasks(self));
        if self.heap.abi.msg_frag.is_some() {
            self.heap.clear_for_exit();
        }
    }
}

/// Initialize a spawned process in the process block allocated by the scheduler.
// Port of erts/emulator/beam/erl_process.c:erl_create_process, OTP-29.1.1.
pub(crate) fn initialize_spawned<'a>(
    slot: &'a mut MaybeUninit<Process>,
    runtime: &'static crate::process::Runtime,
    x_registers: usize,
    heap_words: usize,
    min_heap: usize,
    min_vheap: u64,
) -> &'a mut Process {
    #[cfg(feature = "pf-mem-counters")]
    let started = std::time::Instant::now();

    // Construct every owning or fallible value before the first field write. If any of these
    // operations panics, the allocated slot is still wholly uninitialized.
    let stats = ProcessStats::default();
    let inbox = process::MessageQueue::default();
    let links = LinkTree::default();
    let monitors = MonitorTree::default();
    let lt_monitors = TargetMonitorList::default();

    let process = slot.as_mut_ptr();
    // SAFETY: the scheduler allocated this slot for exactly one Process and has not made it
    // reachable. Every field is written exactly once below, and no operation in this write
    // sequence can panic. Any panic while preparing values above leaves the slot unused.
    unsafe {
        // The heap is built in its place in the block (erl_create_process sets p->heap,
        // p->htop, p->stop ... on the allocated Process), the last value that can fail and
        // the first field written.
        std::ptr::addr_of_mut!((*process).heap).write(ProcessHeap::spawned_at(
            heap_words,
            min_heap,
            min_vheap,
            crate::process::CONTEXT_REDS,
            x_registers.min(usize::from(u8::MAX)) as u8,
        ));
        (*process).heap.abi.sig_qs.flags = arinsal_term::ErtsSignalPrivQueues::FS_ON_HEAP_MSGQ;
        // Port of erts/emulator/beam/erl_process.c:12630 (`p->arg_reg = p->def_arg_reg`).
        (*process).heap.abi.arg_reg = (&raw mut (*process).heap.abi.def_arg_reg).cast();
        std::ptr::addr_of_mut!((*process).psd).write(AtomicPtr::new(std::ptr::null_mut()));
        std::ptr::addr_of_mut!((*process).dictionary).write(None);
        std::ptr::addr_of_mut!((*process).stats).write(stats);
        std::ptr::addr_of_mut!((*process).runtime).write(runtime);
        std::ptr::addr_of_mut!((*process).scheduler_data).write(crate::ProcSchedData::default());
        std::ptr::addr_of_mut!((*process).signal_probe).write(None);
        std::ptr::addr_of_mut!((*process).inbox).write(inbox);
        std::ptr::addr_of_mut!((*process).links).write(links);
        std::ptr::addr_of_mut!((*process).monitors).write(monitors);
        std::ptr::addr_of_mut!((*process).lt_monitors).write(lt_monitors);
        std::ptr::addr_of_mut!((*process).timer_pause).write(None);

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
        process
    }
}

#[allow(dead_code)]
fn process_fields_are_initialized(process: Process) {
    drop(process);
}

/// The word `REDS_IN` leaves in `def_arg_reg[5]`, typed as the slot's `Term`.
// Port of erts/emulator/beam/jit/x86/process_main.cpp (`def_arg_reg[5] = REDS_IN`), OTP-29.1.1:
// erts stores the raw reduction count in the register slot.
pub(super) fn reds_in_word(reds: i32) -> Term {
    // SAFETY: the slot holds REDS_IN only while the process runs or past the saved arity; no
    // reader takes a term from it then (`arg_reg` and GC roots see `arity` registers), and
    // `copy_out_registers` overwrites it before it becomes a register again.
    unsafe { Term::from_raw_bits(u64::from(reds as u32)) }
}

/// Store the timeout continuation in the first saved argument.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:1229 (beam_jit_wait_timeout),
// OTP-29.1.1.
pub(crate) fn set_receive_timeout_next(process: &mut Process, next: usize) {
    // SAFETY: no X registers are live across a receive wait. Schedule-in reads this
    // word as a code pointer, and GC and register copying stop at the saved arity.
    process.heap.abi.def_arg_reg[0] = unsafe { Term::from_raw_bits(next as u64) };
}

/// Charge the scheduled reductions directly to the MAIN-owned `p->reds` word.
// Port of erts/emulator/beam/erl_process.c:9700,10440 (erts_schedule), OTP-29.1.1.
#[inline]
pub(crate) fn add_reds(c_p: &mut crate::CP<'_>, actual_reds: u64) {
    // SAFETY: c_p retains the live allocation and MAIN. Only the reduction counter is borrowed.
    let reds = unsafe { &mut (*c_p.as_ptr()).heap.abi.reds };
    *reds = reds.wrapping_add(actual_reds);
}

/// `p->fcalls = reds` before returning the selected process to process_main.
// Port of erts/emulator/beam/erl_process.c:10440-10470 (erts_schedule), OTP-29.1.1.
#[inline(always)]
pub(crate) fn set_fcalls(c_p: &mut crate::process::CP<'_>, reds: i32) {
    // SAFETY: c_p holds MAIN and can write the slice reduction budget.
    unsafe { (*c_p.as_ptr()).heap.abi.fcalls = reds };
}

/// `p->scheduler_data` installed and cleared by the normal scheduler under MAIN.
// Port of erts/emulator/beam/erl_process.c:9756,10232 (erts_schedule), OTP-29.1.1.
#[inline(always)]
pub(crate) fn scheduler_data(c_p: &crate::erl_process::Process) -> &crate::ProcSchedData {
    // SAFETY: the VM process starts at offset zero of the scheduler's process allocation.
    // Every caller holds MAIN for the duration of this scheduler-data field borrow.
    unsafe { &(*std::ptr::from_ref(c_p).cast::<Process>()).scheduler_data }
}

/// `BIF_P`: the process at `c_p`, the native prefix BeamAsm passes to every BIF and runtime
/// helper it calls.
// Port of erts/emulator/beam/bif.h:35 (BIF_P) and jit/arm/beam_asm.hpp (emit_enter_runtime),
// OTP-29.1.1.
#[inline(always)]
pub(crate) fn process_from_header<'a>(c_p: *mut arinsal_beamasm::ProcessHeader) -> &'a mut Process {
    // SAFETY: native code passes the live, MAIN-locked process of the running scheduler as
    // `c_p`, never null, and keeps it in place for the call. `ProcessHeader` is the first
    // `repr(C)` field of `Process`, so the two share the address.
    unsafe { &mut *c_p.cast::<Process>() }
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
    // SAFETY: MAIN covers the heap. This preparation borrow ends before the dirty callback.
    f(unsafe { &mut (*c_p.as_ptr()).heap })
}

/// Saved arity read by process_main on schedule-in.
// Port of erts/emulator/beam/jit/x86/process_main.cpp:265-312, OTP-29.1.1.
#[inline(always)]
pub(crate) fn saved_arity(c_p: &crate::process::CP<'_>) -> u8 {
    // SAFETY: MAIN covers the saved registers and arity.
    unsafe { (*c_p.as_ptr()).heap.abi.arity }
}

/// Instruction pointer of the selected process while its MAIN lock is held.
// Port of erts/emulator/beam/beam_common.c:227 (erts_dirty_process_main), OTP-29.1.1.
pub(crate) fn code_i(c_p: &crate::process::CP<'_>) -> *const c_void {
    // SAFETY: MAIN covers updates to the instruction pointer.
    unsafe { (*c_p.as_ptr()).heap.abi.i }
}

/// Publish the MFA of the dirty call to process inspection and profiling.
// Port of erts/emulator/beam/beam_common.c:272 (erts_dirty_process_main), OTP-29.1.1.
pub(crate) fn set_current(c_p: &mut crate::process::CP<'_>, mfa: *const arinsal_term::ErtsCodeMfa) {
    // SAFETY: MAIN covers writes; the profiler reads the aligned pointer as one word.
    unsafe { (*c_p.as_ptr()).heap.abi.current = mfa.cast() };
}

/// `p->flags` while the process's MAIN lock is held.
// Port of erts/emulator/beam/erl_process.c:10352-10372 (erts_schedule), OTP-29.1.1.
#[inline(always)]
pub(crate) fn process_flags(c_p: &crate::process::CP<'_>) -> u32 {
    process_flags_word(c_p.as_ptr())
}

/// The live process flags under MAIN.
// Port of erts/emulator/beam/erl_process.c (execute_sys_tasks), OTP-29.1.1.
#[inline(always)]
pub(crate) fn process_flags_word(c_p: *const Process) -> u32 {
    // SAFETY: MAIN covers the live process's flags.
    unsafe { (*c_p).heap.abi.flags }
}

/// Update the process's flags under MAIN.
// Port of erts/emulator/beam/erl_process.c (execute_sys_tasks), OTP-29.1.1.
pub(crate) fn set_process_flag(c_p: *mut Process, flag: u32, on: bool) {
    // SAFETY: MAIN covers the flags word.
    unsafe { (*c_p).heap.set_flag(flag, on) };
}

/// The owned list at `p->dirty_sys_tasks`, reached with MAIN held.
// Port of erts/emulator/beam/erl_process.h (struct process), OTP-29.1.1.
unsafe fn dirty_sys_tasks<'a>(c_p: *mut Process) -> &'a mut crate::DirtySysTasks {
    // SAFETY: the live slot holds the nullable pointer represented by DirtySysTasks.
    // The caller holds MAIN or owns the process and keeps the borrow exclusive.
    unsafe { &mut *(&raw mut (*c_p).heap.abi.dirty_sys_tasks).cast() }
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

/// Whether the process's PSD has a saved calls buffer.
pub(crate) fn process_saves_calls(c_p: *const Process) -> bool {
    // SAFETY: MAIN covers the saved calls slot.
    unsafe { crate::trace::saves_calls(&(*c_p).psd) }
}

/// Read the delayed-GC queue mask while MAIN is held.
pub(crate) fn delayed_sys_task_mask(c_p: *const Process) -> u32 {
    // SAFETY: MAIN covers the delayed-GC queue slot.
    unsafe { crate::signals::delayed_gc_qmask(&(*c_p).psd) }
}

/// Queue a delayed GC task and publish its effect on the process state.
// Port of erts/emulator/beam/erl_process.c:11758 (save_gc_task), OTP-29.1.1.
pub(crate) fn save_gc_task(c_p: *mut Process, task: crate::SysTask, prio: crate::Priority) {
    // SAFETY: MAIN covers writes to the delayed-GC queue slot.
    unsafe {
        crate::signals::save_gc_task_queue(&mut (*c_p).psd, task, crate::signals::sys_index(prio))
    };
    bif_process_fields(c_p.cast()).save_gc_task_state(prio);
}

/// Execute the fixation cleanup with only the PSD projected.
pub(crate) fn execute_free_fixation(c_p: *const Process, address: usize) -> i32 {
    // SAFETY: MAIN covers the process's fixation list slot.
    unsafe { crate::natives::ets::erts_db_execute_free_fixation(&(*c_p).psd, address) }
}

/// Check the process's code roots under MAIN.
// Port of erts/emulator/beam/beam_bif_load.c (erts_check_process_code), OTP-29.1.1.
pub(crate) fn check_process_code(c_p: *mut Process, module: Atom) -> (bool, i32) {
    // SAFETY: MAIN covers the code roots and the native trampoline PSD slot.
    unsafe { crate::natives::code::check_process_code(&mut (*c_p).heap, &(*c_p).psd, &module) }
}

/// `ERTS_IS_GC_DESIRED(p)` with the current cursors stored in the process.
// Port of erts/emulator/beam/erl_gc.h:132-138, OTP-29.1.1.
#[inline(always)]
pub(crate) fn is_gc_desired(c_p: &crate::process::CP<'_>) -> bool {
    let p = c_p.as_ptr().cast::<arinsal_term::NativeAbi>();
    // SAFETY: c_p holds MAIN, and the locked process has spilled both cursors.
    unsafe { arinsal_term::raw::is_gc_desired_internal(p, (*p).htop, (*p).stop, 0) }
}

/// `p->psd` for the process whose MAIN lock process_main holds.
// Port of erts/emulator/beam/erl_process.h (erts_psd_get), OTP-29.1.1.
#[inline(always)]
pub(crate) fn psd<'a>(c_p: &'a crate::process::CP<'_>) -> &'a AtomicPtr<ErtsPSD> {
    // SAFETY: c_p keeps the process alive for the lifetime of the slot reference.
    unsafe { &(*c_p.as_ptr()).psd }
}

/// Prepare the MAIN-owned heap for a literal collection.
// Port of erts/emulator/beam/erl_gc.c (erts_garbage_collect_literals), OTP-29.1.1.
fn prepare_literal_gc(c_p: *mut Process, literal_words: usize, hibernated: bool) -> bool {
    use arinsal_term::pflags::{F_DELAY_GC, F_DIRTY_CLA, F_DIRTY_MAJOR_GC, F_DISABLE_GC};

    assert_eq!(process_flags_word(c_p) & (F_DISABLE_GC | F_DELAY_GC), 0);
    // SAFETY: MAIN covers the flag; end the heap access before taking MSGQ.
    unsafe { (*c_p).heap.request_full_sweep() };
    fetch_outer_queue_for_gc(c_p);
    if crate::current_scheduler_type().is_dirty() {
        set_process_flag(c_p, F_DIRTY_CLA, false);
        return false;
    }

    let process = bif_process_fields(c_p.cast());
    // SAFETY: MAIN covers the heap and private queues used to size the collection.
    unsafe {
        let heap = &mut (*c_p).heap;
        let young_words = Process::young_gen_usage(heap, &mut (*c_p).inbox, (*c_p).runtime);
        let size = if hibernated {
            2 * literal_words + 3 * young_words
        } else {
            literal_words + 2 * young_words
        };
        Process::check_for_possibly_long_gc(process, heap, size, true);
    };
    let deferred = process_flags_word(c_p) & F_DIRTY_MAJOR_GC != 0;
    if deferred {
        set_process_flag(c_p, F_DIRTY_CLA, true);
    }
    deferred
}

/// Publish or clear the process's GC state while its MAIN lock is held.
// Port of erts/emulator/beam/erl_gc.c:718-748 (set_proc_state_gc), OTP-29.1.1.
pub(crate) fn set_proc_state_gc(c_p: *mut Process, collecting: bool) {
    // SAFETY: MAIN keeps the live process and its signal probe stable for these field reads.
    let (state, xstate) = unsafe { (&(*c_p).heap.abi.state, &(*c_p).heap.abi.xstate) };
    if collecting {
        let handover = xstate.fetch_or(crate::pxsflg::GC, Ordering::Relaxed);
        state.fetch_or(crate::psflg::GC, Ordering::Relaxed);
        crate::code_ix::reject_code_permissions(xstate, handover);
    } else {
        xstate.fetch_and(!crate::pxsflg::GC, Ordering::Relaxed);
        state.fetch_and(!crate::psflg::GC, Ordering::Relaxed);
    }
}

/// Run the major collection, then move the live literal interval into the old generation.
// Port of erts/emulator/beam/erl_gc.c (erts_garbage_collect_literals), OTP-29.1.1.
pub(crate) fn garbage_collect_literals(c_p: *mut Process, fcalls: i32) -> i32 {
    use arinsal_term::pflags::{F_DIRTY_MAJOR_GC, F_DIRTY_MINOR_GC, F_HIBERNATED};

    // SAFETY: this task is executing for the current collector request. The collector
    // waits for its reply before switching the area.
    let Some(area) = (unsafe { arinsal_term::raw::current_copy_literal_area() }) else {
        return 0;
    };
    let hibernated = process_flags_word(c_p) & F_HIBERNATED != 0;
    let literal_words = area.used_words();
    if prepare_literal_gc(c_p, literal_words, hibernated) {
        return 10;
    }
    let live = process_arity(c_p);
    let stats = garbage_collect_arg_reg(c_p, live, &mut [], 0, fcalls);
    if bif_process_fields(c_p.cast())
        .proc_state()
        .load(Ordering::Relaxed)
        & crate::psflg::EXITING
        != 0
    {
        return 0;
    }
    debug_assert_eq!(
        process_flags_word(c_p) & (F_DIRTY_MAJOR_GC | F_DIRTY_MINOR_GC),
        0
    );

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
                    &mut *c_p,
                    limit,
                    arinsal_term::MaxHeapCollectionCheck {
                        total_heap_size: total_words,
                        extra_heap_size: new_words,
                        extra_old_heap_size: old_words,
                    },
                )
            {
                (*c_p).erts_set_self_exiting(Term::atom(arinsal_term::atoms::KILLED));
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
        let mut fvalue = crate::native_hooks::from_raw(heap.abi.exc.fvalue);
        let mut ftrace = crate::native_hooks::from_raw(heap.abi.ftrace);
        let mut group_leader = heap.abi.group_leader;
        let mut parent = heap.abi.parent;
        let mut seq_trace_token = heap.abi.seq_trace_token;
        let mut roots = arinsal_term::GcRootSet::new();
        if let Some(dictionary) = &mut (*c_p).dictionary {
            roots.push(dictionary.buckets_mut());
        }
        roots.push_range(objv);
        if seq_trace_token.is_pointer() {
            roots.push_term(&mut seq_trace_token);
        }
        roots.push_term(&mut group_leader);
        if !parent.is_immed() {
            roots.push_term(&mut parent);
        }
        roots.push_term(&mut fvalue);
        roots.push_term(&mut ftrace);
        crate::receive::raw::put_recv_marker_refs(heap.abi.sig_qs.recv_mrk_blk, &mut roots);
        if let Some(argv) = crate::erl_nfunc_sched::erts_setup_nfunc_rootset(erts_psd_get_mut(
            &mut (*c_p).psd,
            ERTS_PSD_NFUNC_TRAP_WRAPPER,
        )) {
            roots.push(argv);
        }
        heap.garbage_collect_literals(area, old_words, &mut roots);
        drop(roots);
        heap.abi.exc.fvalue = fvalue.word();
        heap.abi.ftrace = ftrace.word();
        heap.abi.group_leader = group_leader;
        heap.abi.parent = parent;
        heap.abi.seq_trace_token = seq_trace_token;
        heap.used_words()
    };
    set_proc_state_gc(c_p, false);

    let mut reds = i64::from(stats.reductions)
        + i64::from(arinsal_term::gc_cost(young_words + literal_words, 0));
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
        crate::natives::sys::check_copy_literal_area_gc_need(
            &mut (*c_p).heap,
            (*c_p).dictionary.as_ref(),
            &area,
        )
        .0
    }
}

/// The probe of the running process, for access to its `common.tracee` list.
///
/// # Safety
/// The caller holds MAIN for the live process at `c_p`.
// Port of erts/emulator/beam/erl_trace.c (trace_proc), OTP-29.1.1.
#[inline(always)]
pub(crate) unsafe fn signal_probe(c_p: *const Process) -> crate::SignalProbe {
    // SAFETY: schedule-in has bound the probe, which stays live while the caller owns MAIN.
    unsafe { (*c_p).signal_probe }.expect("the running process has a signal probe")
}

/// Update the call-time breakpoint state of the process under MAIN.
// Port of erts/emulator/beam/beam_bp.c:2017-2068 (erts_schedule_time_break), OTP-29.1.1.
pub(crate) fn schedule_time_break(c_p: &crate::process::CP<'_>, out: bool) {
    let process = c_p.as_ptr();
    // SAFETY: MAIN covers the PSD slot, and the breakpoint state has node lifetime.
    unsafe {
        crate::trace_bp::schedule_time_break(&mut (*process).psd, c_p.pid(), out);
    }
}

/// Read `p->sig_qs.flags` while MAIN is held.
// Port of erts/emulator/beam/erl_process.c:10352-10372 (erts_schedule), OTP-29.1.1.
#[inline(always)]
pub(crate) fn signal_flags(c_p: *const Process) -> u32 {
    // SAFETY: MAIN covers the inner signal queue flags, which the bound inbox reaches.
    unsafe { (*c_p).inbox.flags() }
}

/// Fetch incoming signals unless the caller already did so. Only dispatch a nonempty
/// middle queue, and leave an exiting process's signals for its exit continuation.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:6229-6289 (erts_proc_sig_handle_incoming),
// OTP-29.1.1.
pub(crate) fn handle_incoming(
    c_p: *mut Process,
    state: &mut u32,
    reds: &mut i32,
    max_reds: i32,
    local_only: bool,
) -> bool {
    use crate::psflg;

    if !local_only
        && signal_flags(c_p) & crate::receive::FS_FLUSHING_SIGS == 0
        && *state & psflg::SIG_IN_Q != 0
    {
        fetch_signals(c_p);
    }
    let limit = std::mem::replace(reds, 0);
    // SAFETY: MAIN covers sig_qs. No signal queue reference is kept across dispatch.
    if unsafe { crate::SigContRef::<crate::Event>::new(&(*c_p).heap.abi.sig_qs).is_empty() } {
        return true;
    }
    if *state & psflg::EXITING != 0 {
        return false;
    }
    // SAFETY: the caller holds MAIN and the prologue retains no borrows of its fields.
    unsafe {
        crate::process::sig_queue::raw::handle_cont_signals(c_p, state, reds, limit, max_reds)
    }
}

/// Fetch the outer queue into the running process's private queues.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1332-1386 (erts_proc_sig_fetch__), OTP-29.1.1.
#[inline(always)]
pub(crate) fn fetch_signals(c_p: *mut Process) {
    // SAFETY: the caller holds MAIN for c_p, which keeps the probe and private queues live.
    unsafe {
        if let Some(probe) = (*c_p).signal_probe {
            let input = probe.input();
            let mut queue = input.lock_msgq();
            crate::process::sig_queue::raw::erts_proc_sig_fetch(
                c_p,
                input,
                probe.trace_flags_word(),
                &mut queue,
            );
        }
    }
}

/// Fetch hibernation wakeups with MSGQ and STATUS held together under MAIN.
// Port of erts/emulator/beam/beam_common.c:1588-1601 (erts_hibernate) and
// erl_process.c:11181-11194 (erts_execute_dirty_system_task), OTP-29.1.1.
pub(crate) fn hibernate_mq_empty_after_fetch(c_p: *mut Process, clear_active: bool) -> bool {
    let process = bif_process_fields(c_p.cast());
    process.with_msgq_status(|queue| {
        let empty = fetch_hibernate_messages(c_p, queue);
        if empty && clear_active {
            crate::erts_wait_clear_active(process.proc_state());
        }
        empty
    })
}

fn fetch_hibernate_messages(
    c_p: *mut Process,
    queue: &mut crate::ProcLockGuard<'_, crate::SignalQueue<crate::Event>>,
) -> bool {
    // SAFETY: MAIN covers the probe and private queue. The caller holds MSGQ and STATUS.
    unsafe {
        let probe = signal_probe(c_p);
        crate::process::sig_queue::raw::erts_proc_sig_fetch(
            c_p,
            probe.input(),
            probe.trace_flags_word(),
            queue,
        );
        (*c_p).heap.abi.sig_qs.mq_len == 0
    }
}

/// Complete or abort the pending dirty hibernation under MAIN.
// Port of erts/emulator/beam/erl_process.c:11181-11194 (erts_execute_dirty_system_task),
// OTP-29.1.1.
pub(crate) fn execute_dirty_hibernate(c_p: *mut Process) {
    let process = bif_process_fields(c_p.cast());
    let collect = process.with_msgq_status(|queue| {
        let empty = fetch_hibernate_messages(c_p, queue);
        if !empty {
            set_process_flag(c_p, arinsal_term::pflags::F_DIRTY_GC_HIBERNATE, false);
        }
        empty
    });
    if collect {
        set_process_fvalue(c_p, Term::NIL);
        garbage_collect_hibernate_arg_reg(c_p, process_arity(c_p), true);
        process.with_msgq_status(|_| {
            debug_assert_eq!(
                process.proc_state().load(Ordering::Relaxed) & crate::psflg::EXITING,
                0
            );
        });
    }
}

/// Deinstall parallel send buffers and fetch the remaining signals under MSGQ.
// Port of erts/emulator/beam/erl_process.c:14532 (ERTS_CONTINUE_EXIT_CLEAN_SYS_TASKS_AFTER),
// OTP-29.1.1.
#[inline(always)]
pub(crate) fn fetch_exit_signals(c_p: *mut Process, process: &crate::erl_process::Process) {
    // SAFETY: the exit continuation holds MAIN. The outer and private queues belong to
    // the same process, and the mutable projection is confined to the private fields.
    unsafe {
        let input = process.sig_inq();
        let mut queue = input.erts_proc_lock_msgq();
        if let Some(args) = input.uninstall_buffers_locked(&mut queue) {
            (*c_p)
                .runtime
                .scheduler()
                .expect("a running process has a scheduler")
                .schedule_later_op_args(args);
        }
        crate::process::sig_queue::raw::erts_proc_sig_fetch(
            c_p,
            input,
            process.trace_flags_word(),
            &mut queue,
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
        fetch_signals(c_p);
    }
}

/// Collect from the switched-out process and debit the scheduler's budget.
// Port of erts/emulator/beam/erl_process.c:9558 (scheduler_gc_proc), OTP-29.1.1.
pub(crate) fn scheduler_gc_proc(c_p: *mut Process, reds_left: i32) -> i32 {
    // SAFETY: the caller holds MAIN, and the process's live registers have been saved.
    let (save_calls, live) = unsafe {
        (
            crate::trace::saves_calls(&(*c_p).psd),
            usize::from((*c_p).heap.abi.arity),
        )
    };
    let fcalls = if save_calls {
        reds_left - crate::process::CONTEXT_REDS
    } else {
        reds_left
    };
    fetch_outer_queue_for_gc(c_p);
    let reductions = garbage_collect_arg_reg(c_p, live, &mut [], 0, fcalls).reductions;
    (reductions as i32).min(fcalls)
}

/// Fetch private queue roots and collect using a switched-out process's saved registers.
// Port of erts/emulator/beam/erl_gc.c:967 (erts_garbage_collect_nobump with p->arg_reg), OTP-29.1.1.
pub(crate) fn collect_arg_reg(c_p: *mut Process, live: usize) -> arinsal_term::GcStats {
    fetch_outer_queue_for_gc(c_p);
    // SAFETY: MAIN covers the saved reduction budget.
    let fcalls = unsafe { (*c_p).heap.abi.fcalls };
    garbage_collect_arg_reg(c_p, live, &mut [], 0, fcalls)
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
    extra: &mut [Term],
    need: usize,
    fcalls: i32,
) -> arinsal_term::GcStats {
    // SAFETY: MAIN covers the collector and the register vector. Its descriptor is
    // used only in this call, and resolves inline registers through the collector's heap.
    unsafe {
        let objv = arg_reg_gc_root(c_p, live);
        (*c_p).garbage_collect(
            arinsal_term::raw::INVALID_HFRAG_PTR,
            objv,
            extra,
            need,
            fcalls,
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
        fetch_signals(c_p);
    }
    if check_long_gc && !crate::current_scheduler_type().is_dirty() {
        let process = bif_process_fields(c_p.cast());
        // SAFETY: MAIN covers the heap. The possible deferral updates the scheduler-visible
        // state through its atomic flag and keeps the original heap in place.
        unsafe {
            let heap = &mut (*c_p).heap;
            let flags = heap.abi.flags;
            heap.request_full_sweep();
            let words = heap.used_words() + heap.mbuf_size() + arinsal_term::S_RESERVED;
            let deferred = Process::check_for_possibly_long_gc(process, heap, words, true);
            heap.abi.flags = flags;
            if deferred {
                heap.abi.flags |= F_DIRTY_GC_HIBERNATE;
                return arinsal_term::GcStats {
                    reductions: 1,
                    ..arinsal_term::GcStats::default()
                };
            }
        }
    }
    // SAFETY: MAIN covers the collector and its saved register descriptor, as in
    // garbage_collect_arg_reg.
    unsafe {
        let objv = arg_reg_gc_root(c_p, live);
        let fcalls = (*c_p).heap.abi.fcalls;
        (*c_p).collect_roots(
            arinsal_term::raw::INVALID_HFRAG_PTR,
            objv,
            &mut [],
            0,
            true,
            fcalls,
        )
    }
}

/// Copy the entry MFA for a process whose MAIN lock the caller holds.
// Port of erts/emulator/beam/erl_bif_info.c (process_info_aux, INITIAL_CALL), OTP-29.1.1.
pub(super) fn initial_mfa(probe: &crate::SignalProbe) -> arinsal_term::ErtsCodeMfa {
    // SAFETY: the VM accesses the initial call under the real process's MAIN lock.
    unsafe { probe.initial_mfa() }
}

/// Retire the entry MFA as exit processing takes ownership of `p->u`.
// Port of erts/emulator/beam/erl_process.c:14224-14227 (erts_do_exit_process), OTP-29.1.1.
pub(crate) fn clear_termination_data(p: &Process) {
    let process = p.signal_probe().expect("process exit holds MAIN").process();
    // SAFETY: process exit holds MAIN and has finished using the entry MFA.
    unsafe { process.set_termination_data(std::ptr::null_mut()) };
}

// Port of erts/emulator/beam/erl_process.c (delete_process), OTP-29.1.1.
fn unblock_release_literal_area(runtime: &'static process::Runtime, block_rla_ref: u32) {
    if block_rla_ref != 0 && arinsal_pterm::global_store().unblock_release(block_rla_ref) {
        crate::natives::code::unblock_release_literal_area(runtime);
    }
}

/// Release a suspended exit's allocation when the runtime destroys its process table.
pub(crate) fn discard_exit_continuation(p: &Process) {
    let Some(probe) = p.signal_probe() else {
        return;
    };
    let process = probe.process();
    if p.native_pc() == Some(crate::beam_jit_main::beam_continue_exit())
        && process.proc_state().load(Ordering::Relaxed) & crate::psflg::FREE == 0
    {
        // SAFETY: shutdown holds MAIN or owns the allocation after its final reference. A
        // suspended exit with this entry owns the initialized continuation in `p->u`.
        unsafe {
            let saved = ContinueExitTrap(NonNull::new_unchecked(process.termination_data().cast()));
            let block_rla_ref = saved.0.as_ref().block_rla_ref;
            process.set_termination_data(std::ptr::null_mut());
            drop(saved);
            unblock_release_literal_area(p.runtime, block_rla_ref);
        }
    }
}

/// Start process exit on the stack, or resume a yielded exit under MAIN.
// Port of erts/emulator/beam/erl_process.c:14270-14285 (erts_continue_exit_process), OTP-29.1.1.
pub(crate) fn continue_exit_process(c_p: *mut Process, esdp: &crate::process::ErtsSchedulerData) {
    let process = bif_process_fields(c_p.cast());
    let saved = NonNull::<ExitCont>::new(process.termination_data().cast());
    // SAFETY: MAIN covers fvalue even on a resumed exit where GC may have moved the reason.
    let reason = unsafe { crate::native_hooks::from_raw((*c_p).heap.abi.exc.fvalue) };
    let mut initial = None;
    let state = match saved {
        // SAFETY: the saved state has its own allocation, exclusively owned under MAIN.
        Some(mut saved) => unsafe { saved.as_mut() },
        None => initial.insert(ExitCont {
            reason,
            block_rla_ref: 0,
            timer_yield_state: None,
            free_table: None,
            phase: ExitPhase::Timers,
            dep: None,
            links: LinkTree::default().drain(),
            monitors: MonitorTree::default().drain(),
            lt_monitors: TargetMonitorList::default().drain(),
            pend_spawn_monitors: Default::default(),
            dist_links: Default::default(),
            dist_monitors: Default::default(),
            dist_links_walk: None,
            dist_monitors_walk: None,
            dist_state: arinsal_term::Term::NIL,
            dist_yield: false,
        }),
    };
    state.reason = reason;
    // SAFETY: MAIN covers teardown and the exit state is exclusively owned by this invocation.
    if unsafe { continue_exit(c_p, esdp, state) } {
        let block = std::ptr::without_provenance_mut(state.block_rla_ref as usize);
        // SAFETY: the continuation no longer runs; delete_process consumes the block reference.
        unsafe { process.set_termination_data(block) };
        drop(saved.map(ContinueExitTrap));
        // SAFETY: exit is complete and MAIN remains held.
        unsafe { exit_done(c_p, esdp) };
    } else {
        if let Some(initial) = initial {
            let saved = std::mem::ManuallyDrop::new(ContinueExitTrap::new(initial));
            // SAFETY: the first yield transfers the initialized continuation to p->u under MAIN.
            unsafe { process.set_termination_data(saved.0.as_ptr().cast()) };
        }
        yield_exit(c_p);
    }
}

// Port of erts/emulator/beam/erl_process.c:14405-14486 (ERTS_CONTINUE_EXIT_FREE), OTP-29.1.1.
fn exit_free(c_p: *mut Process, esdp: &crate::process::ErtsSchedulerData, state: &mut ExitCont) {
    let runtime = process_runtime(c_p);
    let process = bif_process_fields(c_p.cast());
    if process_flags_word(c_p) & arinsal_term::pflags::F_USING_DDLL != 0 {
        let scheduler = runtime
            .scheduler_arc()
            .expect("process scheduler is running");
        crate::ddll::proc_dead(&scheduler, process);
        set_process_flag(c_p, arinsal_term::pflags::F_USING_DDLL, false);
    }
    if process.registered_atom().is_some() {
        crate::register::erts_unregister_name(Some(process), None, None);
    }
    // SAFETY: MAIN covers detaching these collections before process table deletion.
    unsafe {
        state.links = (*c_p).links.drain();
        state.monitors = (*c_p).monitors.drain();
        state.lt_monitors = (*c_p).lt_monitors.drain();
    }
    process.begin_exit(esdp, || {
        if process.erts_trace_flags() != 0 {
            process
                .change_tracee_locked(crate::trace::F_SENSITIVE, crate::trace::delete_unalive_refs);
        }
    });
    if process_flags_word(c_p) & arinsal_term::pflags::F_DISTRIBUTION != 0 {
        // SAFETY: MAIN covers the distribution slot, now detached from the exiting process.
        state.dep = unsafe { erts_psd_set_dist_entry(&mut (*c_p).psd, ERTS_PSD_DIST_ENTRY, None) };
    }
}

/// Copy the exit signal's sequential trace token before releasing the process fields.
// Port of erts/emulator/beam/erl_process.c (erts_proc_exit_handle_link), OTP-29.1.1.
pub(crate) fn exit_seq_trace(c_p: *mut Process, to: crate::Pid, reason: Term) -> Term {
    // SAFETY: MAIN covers the token. Its trace output completes before the link signal is sent.
    unsafe {
        if crate::seq_trace::has_token(&*c_p) {
            crate::seq_trace::on_exit_signal(&mut *c_p, to, reason)
        } else {
            Term::NIL
        }
    }
}

// Port of erts/emulator/beam/erl_process.c (erts_set_gc_state), OTP-29.1.1.
pub(crate) fn erts_set_gc_state_enable(c_p: *mut Process) -> bool {
    // SAFETY: MAIN covers the process's flags and delayed-GC slot.
    let delayed = unsafe {
        (*c_p).heap.set_gc_enabled(true);
        erts_psd_set_delayed_gc_task_qs(&mut (*c_p).psd, None)
    };
    if let Some(delayed) = delayed {
        bif_process_fields(c_p.cast()).move_delayed_gc_tasks(delayed);
        return true;
    }
    false
}

// Port of erts/emulator/beam/erl_process.c (erts_set_gc_state, delayed-task move), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn erts_move_delayed_gc_tasks_if_any(c_p: *mut Process) {
    // SAFETY: MAIN covers the process's delayed-GC slot; `F_DISABLE_GC` was already updated.
    let delayed = unsafe { erts_psd_set_delayed_gc_task_qs(&mut (*c_p).psd, None) };
    if let Some(delayed) = delayed {
        bif_process_fields(c_p.cast()).move_delayed_gc_tasks(delayed);
    }
}

// Port of erts/emulator/beam/erl_process.c:14398,14487 (exit calls to cleanup_sys_tasks).
fn exit_cleanup_sys_tasks(c_p: *mut Process, esdp: &crate::process::ErtsSchedulerData) -> bool {
    let state = bif_process_fields(c_p.cast())
        .proc_state()
        .load(Ordering::Acquire);
    // SAFETY: MAIN covers the dirty tasks and fcalls; no reference spans task execution.
    unsafe {
        if state & crate::psflg::SYS_TASKS == 0 && (*c_p).heap.abi.dirty_sys_tasks.is_null() {
            return true;
        }
        let in_reds = (*c_p).heap.abi.fcalls.max(0);
        let reds = crate::signals::cleanup_sys_tasks(c_p, esdp, in_reds);
        crate::process::bump_fcalls(&mut (*c_p).heap.abi.fcalls, in_reds - reds);
        reds > 0
    }
}

// Port of erts/emulator/beam/erl_process.c:14270-14830 (erts_continue_exit_process), OTP-29.1.1.
unsafe fn continue_exit(
    c_p: *mut Process,
    esdp: &crate::process::ErtsSchedulerData,
    state: &mut ExitCont,
) -> bool {
    use crate::process::bump_fcalls;

    // SAFETY: MAIN covers FCALLS, PSD and the fields visited by the exit callbacks.
    // EXITING was published under the minor locks before this continuation began.
    // Each phase's process-field references end before calling the next phase.
    unsafe {
        let runtime = (*c_p).runtime;
        let process = bif_process_fields(c_p.cast());
        if matches!(
            state.phase,
            ExitPhase::Timers
                | ExitPhase::BlockedMultiScheduling
                | ExitPhase::BlockedNormalMultiScheduling
                | ExitPhase::UsingDb
        ) {
            let initial = (*c_p).heap.abi.fcalls.max(0) as isize;
            let mut reds = initial;
            // erl_process.c:14300 (ERTS_CONTINUE_EXIT_TIMERS).
            if state.phase == ExitPhase::Timers {
                if !process.continue_exit_timers(esdp, &mut reds, &mut state.timer_yield_state) {
                    bump_fcalls(
                        &mut (*c_p).heap.abi.fcalls,
                        (initial - reds).clamp(i32::MIN as isize, i32::MAX as isize) as i32,
                    );
                    return false;
                }
                if (*c_p)
                    .heap
                    .has_flag(arinsal_term::pflags::F_SCHDLR_ONLN_WAITQ)
                {
                    crate::abort_sched_onln_chng_waitq(&mut *c_p, process, esdp);
                    reds -= 100;
                }
                state.phase = ExitPhase::BlockedMultiScheduling;
            }
            if reds > 0 && state.phase == ExitPhase::BlockedMultiScheduling {
                if crate::natives::sys::release_multi_scheduling_blocks(&mut *c_p, esdp, false) {
                    reds -= 100;
                }
                state.phase = ExitPhase::BlockedNormalMultiScheduling;
            }
            if reds > 0 && state.phase == ExitPhase::BlockedNormalMultiScheduling {
                if crate::natives::sys::release_multi_scheduling_blocks(&mut *c_p, esdp, true) {
                    reds -= 100;
                }
                state.phase = ExitPhase::UsingDb;
            }
            if reds <= 0 {
                bump_fcalls(&mut (*c_p).heap.abi.fcalls, (initial - reds) as i32);
                return false;
            }
            // erl_process.c:14359 (ERTS_CONTINUE_EXIT_USING_DB).
            let done = if (*c_p).heap.has_flag(arinsal_term::pflags::F_USING_DB) {
                let done =
                    Process::exit_ets(&(*c_p).psd, process, esdp, &mut reds, &mut state.free_table);
                if done {
                    (*c_p)
                        .heap
                        .set_flag(arinsal_term::pflags::F_USING_DB, false);
                }
                done
            } else {
                true
            };
            bump_fcalls(
                &mut (*c_p).heap.abi.fcalls,
                (initial - reds).clamp(i32::MIN as isize, i32::MAX as isize) as i32,
            );
            if !done {
                return false;
            }
            state.phase = ExitPhase::CleanSysTasks;
        }
        if state.phase == ExitPhase::CleanSysTasks {
            // ERTS_CONTINUE_EXIT_CLEAN_SYS_TASKS may reply to the literal collector.
            if state.block_rla_ref == 0 && (!state.reason.is_immed() || process.dirty_running()) {
                let sched_ix = crate::erts_get_scheduler_id() - 1;
                state.block_rla_ref = arinsal_pterm::global_store().block_release(sched_ix);
            }
            erts_set_gc_state_enable(c_p);
            if !exit_cleanup_sys_tasks(c_p, esdp) {
                return false;
            }
            exit_free(c_p, esdp, state);
            state.phase = ExitPhase::CleanSysTasksAfter;
        }
        // erl_process.c:14480 (ERTS_CONTINUE_EXIT_CLEAN_SYS_TASKS_AFTER).
        if state.phase == ExitPhase::CleanSysTasksAfter {
            if !exit_cleanup_sys_tasks(c_p, esdp) {
                return false;
            }
            if let Some(dep) = state.dep.take() {
                use arinsal_term::atoms::{KILL, KILLED};
                let reason = if state.reason == Term::atom(KILL) {
                    Term::atom(KILLED)
                } else {
                    state.reason
                };
                let _ =
                    crate::dist::erts_do_net_exits(&mut *c_p, runtime, &dep, process.pid(), reason);
            }
            (*c_p).heap.set_gc_enabled(false);
            if (*c_p)
                .heap
                .has_flag(arinsal_term::pflags::F_FRAGMENTED_SEND)
            {
                state.dist_state = (*c_p).saved_arg_reg(0);
            }
            fetch_exit_signals(c_p, process);
            state.phase = ExitPhase::Links;
            if (*c_p).heap.abi.fcalls <= 0 {
                return false;
            }
        }
        // erl_process.c:14540-14587 (ERTS_CONTINUE_EXIT_LINKS, _MONITORS, _LT_MONITORS): each
        // tree or list is deleted a reductions budget at a time, its drain kept as the
        // yield state.
        if matches!(
            state.phase,
            ExitPhase::Links | ExitPhase::Monitors | ExitPhase::LtMonitors
        ) {
            let mut reds = (*c_p).heap.abi.fcalls.max(0);
            let initial = reds;
            let done = Process::exit_links_and_monitors(c_p, runtime, state, &mut reds);
            bump_fcalls(&mut (*c_p).heap.abi.fcalls, initial - reds);
            if !done {
                return false;
            }
            state.phase = ExitPhase::HandleProcSig;
        }
        // erl_process.c:14589 (ERTS_CONTINUE_EXIT_HANDLE_PROC_SIG).
        if state.phase == ExitPhase::HandleProcSig {
            let mut reds = (*c_p).heap.abi.fcalls.max(0);
            if !crate::process::sig_queue::raw::erts_proc_sig_handle_exit(
                c_p, esdp, &mut reds, state,
            ) {
                return false;
            }
            bump_fcalls(&mut (*c_p).heap.abi.fcalls, reds);
            state.phase = ExitPhase::DistSend;
        }
        // erl_process.c:14600-14672 (ERTS_CONTINUE_EXIT_DIST_SEND, _DIST_LINKS,
        // _DIST_MONITORS).
        if matches!(
            state.phase,
            ExitPhase::DistSend | ExitPhase::DistLinks | ExitPhase::DistMonitors
        ) && !(*c_p).exit_dist_phases(state)
        {
            return false;
        }
        // erl_process.c:14674-14697 (ERTS_CONTINUE_EXIT_DIST_PEND_SPAWN_MONITORS).
        if !state.pend_spawn_monitors.is_empty()
            && matches!(
                crate::dist::pend_spawn_exit(
                    runtime,
                    process.pid(),
                    state.reason,
                    Some(&mut || {
                        process.erts_suspend();
                        crate::SuspendedProcess::retain(process, esdp)
                    }),
                    &mut state.pend_spawn_monitors,
                ),
                crate::dist::PendSpawnExit::Wait
            )
        {
            return false;
        }
        true
    }
}

// Port of erts/emulator/beam/erl_process.c:14747-14793 (ERTS_CONTINUE_EXIT_DONE), OTP-29.1.1.
unsafe fn exit_done(c_p: *mut Process, esdp: &crate::process::ErtsSchedulerData) {
    use arinsal_term::pflags::F_DELAYED_DEL_PROC;

    // SAFETY: MAIN covers flags, the tracee and deletion of process-owned resources.
    unsafe {
        let tracee = bif_process_fields(c_p.cast());
        tracee.erts_proc_exit_free(esdp, &mut (*c_p).heap.abi.flags);
        if crate::trace::is_traced_word(tracee.erts_trace_flags(), crate::trace::EXITING) {
            crate::trace::trace_sched(tracee, crate::trace::EXITING, "out_exited");
        }
        tracee.flush_trace_messages(esdp);
        if tracee.erts_trace_flags() != 0 {
            crate::trace::clear(tracee);
        }
        if (*c_p).heap.abi.flags & F_DELAYED_DEL_PROC == 0 {
            delete_process(c_p);
        }
    }
}

/// Save the exit continuation before yielding to the scheduler.
// Port of erts/emulator/beam/erl_process.c:14800-14819 (yield), OTP-29.1.1.
fn yield_exit(c_p: *mut Process) {
    // SAFETY: MAIN covers the instruction pointer and FCALLS.
    unsafe {
        (*c_p).heap.abi.i = crate::beam_jit_main::beam_continue_exit() as *const _;
        (*c_p).heap.abi.fcalls = 0;
    }
}

/// Schedule-in of a process whose receive timer fired: clear it and restore the timeout PC.
// Port of erts/emulator/beam/erl_process.c:10451-10459 (erts_schedule), OTP-29.1.1.
#[inline(always)]
pub(crate) fn receive_timeout_schedule_in(c_p: &mut crate::process::CP<'_>, state: u32) {
    use arinsal_term::pflags::{F_INSLPQUEUE, F_TIMO};

    let process = c_p.as_ptr();
    // SAFETY: MAIN covers the receive continuation, probe and instruction pointer. The
    // probe's state and timer have their own synchronization.
    unsafe {
        if state & crate::psflg::EXITING == 0 {
            let abi = &raw mut (*process).heap.abi;
            if (*abi).timer.load(Ordering::Acquire) == crate::erl_process::PTMR_TIMEDOUT {
                (*abi).i = (*abi).def_arg_reg[0].tagged_word() as *const _;
                (*abi).flags = ((*abi).flags & !F_INSLPQUEUE) | F_TIMO;
                (*abi).timer.store(0, Ordering::Relaxed);
            }
        }
    }
}

/// The lock and timer handles for a receive instruction on the running process.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:1188-1201, OTP-29.1.1.
#[inline(always)]
pub(crate) fn receive_probe_from_header<'a>(
    c_p: *mut arinsal_beamasm::ProcessHeader,
) -> &'a crate::SignalProbe {
    assert!(!c_p.is_null(), "the receive instruction has a live process");
    // SAFETY: the JIT passed its process address with MAIN held; the signal probe was
    // initialized before the process was published and is borrowed only for this call.
    unsafe { (*c_p.cast::<Process>()).signal_probe.as_ref() }
        .expect("erl_create_process set the process's signal probe")
}

/// Park the process at the receive continuation, releasing the receive lock.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:1192-1201 (beam_jit_wait_locked)
// and emu/msg_instrs.tab:110 (wait clears F_DELAY_GC), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn beam_jit_wait_locked(c_p: *mut arinsal_beamasm::ProcessHeader, cp: usize) {
    let probe = receive_probe_from_header(c_p);
    // SAFETY: generated wait runs with MAIN held. The fields written here are separate
    // from the signal probe, and the receive lock is held until the ACTIVE check is done.
    unsafe {
        (*c_p).flags &= !arinsal_term::pflags::F_DELAY_GC;
        (*c_p).arity = 0;
        if probe.receive_timer().load(Ordering::Acquire) != crate::erl_process::PTMR_TIMEDOUT {
            crate::erts_wait_clear_active(probe.proc_state());
        }
        probe.release_receive_lock();
        (*c_p).current = std::ptr::null();
        (*c_p).i = cp as *const c_void;
    }
}

/// Run the schedule-in message queue monitor check on the PSD slot and the private queue.
// Port of erts/emulator/beam/erl_process.c:10195-10204 (erts_schedule), OTP-29.1.1.
#[inline(always)]
pub(crate) fn schedule_in_long_msgq(c_p: &mut crate::process::CP<'_>) {
    let process = c_p.as_ptr();
    // SAFETY: the two disjoint fields are MAIN-owned. The runtime has node lifetime.
    unsafe {
        crate::natives::erts_debug::schedule_in_long_msgq(
            &mut (*process).psd,
            (*process).inbox.flags_mut(),
        );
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
        *arg_reg = alloc_arg_reg(*arg_reg, def_arg_reg, *max_arg_reg, arity);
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
    let new = alloc_arg_reg(old, inline, *max_arg_reg, arity).cast::<Term>();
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
fn alloc_arg_reg(arg_reg: *mut u64, def_arg_reg: *mut u64, old: u8, arity: u8) -> *mut u64 {
    let ty = ErtsAlcType::ARG_REG;
    let size = usize::from(arity) * std::mem::size_of::<Term>();
    let block = if arg_reg == def_arg_reg {
        erts_alloc_fnf(ty, size).unwrap_or_else(|_| erts_alloc_enomem(ty, size))
    } else {
        let old_size = usize::from(old) * std::mem::size_of::<Term>();
        let block = NonNull::new(arg_reg.cast()).expect("grown arg_reg has an allocation");
        erts_realloc(ty, block, old_size, size).unwrap_or_else(|_| erts_realloc_enomem(ty, size))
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
        let mut process = Process::new(crate::boot::test_runtime());
        assert!(process.psd.load(Ordering::Acquire).is_null());
        assert!(erts_psd_get::<u32>(&process.psd, ERTS_PSD_TS_EVENT).is_none());
        assert_eq!(
            erts_psd_set::<u32>(&mut process.psd, ERTS_PSD_TS_EVENT, None),
            None
        );
        assert!(process.psd.load(Ordering::Acquire).is_null());

        assert!(
            erts_psd_set(&mut process.psd, ERTS_PSD_TS_EVENT, Some(Box::new(17_u32)),).is_none()
        );
        assert_eq!(erts_psd_get(&process.psd, ERTS_PSD_TS_EVENT), Some(&17));
        assert_eq!(
            erts_psd_set(&mut process.psd, ERTS_PSD_TS_EVENT, Some(Box::new(23))),
            Some(Box::new(17)),
        );
        assert_eq!(
            erts_psd_set::<u32>(&mut process.psd, ERTS_PSD_TS_EVENT, None),
            Some(Box::new(23)),
        );
        assert!(erts_psd_get::<u32>(&process.psd, ERTS_PSD_TS_EVENT).is_none());
        assert!(!process.psd.load(Ordering::Acquire).is_null());
    }

    /// beam_common.c erts_hibernate: an `arg_reg` grown past `def_arg_reg` is freed when the
    /// hibernate arity fits `def_arg_reg`, and kept when it does not.
    #[test]
    fn hibernate_returns_a_grown_arg_reg_to_def_arg_reg() {
        let mut process = Process::new(crate::boot::test_runtime());
        process.set_arity_arg_reg(8);
        assert_eq!(usize::from(process.heap.abi.max_arg_reg), 8);
        assert_eq!(process.arg_reg_bytes(), 8 * 8);
        process.hibernate_shrink_arg_reg(7);
        assert_eq!(usize::from(process.heap.abi.max_arg_reg), 8);
        process.hibernate_shrink_arg_reg(3);
        assert_eq!(usize::from(process.heap.abi.max_arg_reg), DEF_ARG_REG);
        assert_eq!(
            process.heap.abi.arg_reg.cast_const(),
            process.heap.abi.def_arg_reg.as_ptr().cast::<u64>()
        );
        let registers = [Term::NIL, Term::small(1).unwrap(), Term::small(2).unwrap()];
        process.heap.abi.arity = 3;
        process.copy_out_registers(&registers);
        assert_eq!(process.arg_reg(), registers.as_slice());
        assert_eq!(process.arg_reg_bytes(), 0);
    }

    #[test]
    fn immediate_slots_store_and_return_the_previous_word() {
        let process = Process::new(crate::boot::test_runtime());
        assert_eq!(erts_psd_get_word(&process.psd, ERTS_PSD_SCHED_ID), 0);
        assert_eq!(erts_psd_set_word(&process.psd, ERTS_PSD_SCHED_ID, 3), 0);
        assert_eq!(erts_psd_get_word(&process.psd, ERTS_PSD_SCHED_ID), 3);
        assert_eq!(erts_psd_set_word(&process.psd, ERTS_PSD_SCHED_ID, 7), 3);
        assert_eq!(erts_psd_get_word(&process.psd, ERTS_PSD_SCHED_ID), 7);
    }

    #[test]
    fn get_ptr_is_null_until_the_slot_is_set() {
        let mut process = Process::new(crate::boot::test_runtime());
        assert!(erts_psd_get_ptr(&process.psd, ERTS_PSD_SAVED_CALLS_BUF).is_null());
        let _ = erts_psd_set(
            &mut process.psd,
            ERTS_PSD_SAVED_CALLS_BUF,
            Some(Box::new(11_u32)),
        );
        let ptr = erts_psd_get_ptr(&process.psd, ERTS_PSD_SAVED_CALLS_BUF);
        assert!(!ptr.is_null());
        similar_asserts::assert_eq!(
            erts_psd_get(&process.psd, ERTS_PSD_SAVED_CALLS_BUF),
            Some(&11)
        );
        let _ = erts_psd_set::<u32>(&mut process.psd, ERTS_PSD_SAVED_CALLS_BUF, None);
        assert!(erts_psd_get_ptr(&process.psd, ERTS_PSD_SAVED_CALLS_BUF).is_null());
    }
}
