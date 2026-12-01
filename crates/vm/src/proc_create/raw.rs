//! Port of erts/emulator/beam/erl_process.c and erl_proc_sig_queue.c, OTP-29.1.1.

use super::*;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use std::ffi::c_void;
use std::mem::MaybeUninit;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicPtr, Ordering};

/// The owned continuation saved in `p->u.terminate` when an exit yields.
pub(crate) struct ContinueExitTrap(NonNull<ExitCont>);

impl ContinueExitTrap {
    // Port of erts/emulator/beam/erl_process.c:14804 (erts_continue_exit_process), OTP-29.1.1.
    pub(crate) fn new(state: ExitCont) -> Self {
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

    pub(crate) fn state_mut(&mut self) -> &mut ExitCont {
        // SAFETY: the trap owns the initialized state and its caller borrows it exclusively.
        unsafe { self.0.as_mut() }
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
pub(crate) use arinsal_sched::erl_process_psd::{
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

type PendingSuspend = crate::process::sig_queue::PendingSuspend;
use arinsal_sched::erl_process_psd::ERTS_PSD_PENDING_SUSPEND;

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
    let old = erts_psd_set_ptr(psd, ERTS_PSD_PENDING_SUSPEND, std::ptr::null_mut());
    let ptr = std::ptr::NonNull::new(old).expect("a pending suspend block");
    // SAFETY: the removed slot transferred its exclusively owned SIG_DATA allocation.
    unsafe { ptr.cast::<PendingSuspend>().as_ptr().drop_in_place() };
    arinsal_alloc::typed::erts_free(arinsal_alloc::typed::ErtsAlcType::SIG_DATA, ptr.cast());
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
pub(crate) fn destroy_psd(process_psd: &mut AtomicPtr<ErtsPSD>) {
    if pending_suspend(process_psd).is_some() {
        free_pending_suspend(process_psd);
    }
    // `psd = erts_atomic_read_nob(&p->psd)`: the process is being freed, so no other thread
    // reaches the field and no read-modify-write is needed (`&mut` proves it).
    let psd = std::mem::replace(process_psd.get_mut(), std::ptr::null_mut());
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
        drop_slot::<crate::signals::SysTaskQueues>(psd, ERTS_PSD_DELAYED_GC_TASK_QS);
        drop_slot::<crate::erl_nfunc_sched::NativeFuncBox>(psd, ERTS_PSD_NFUNC_TRAP_WRAPPER);
        drop_dist_entry_slot(psd, ERTS_PSD_DIST_ENTRY);
        drop_slot::<Vec<crate::trace_bp::ProcBpTrace>>(psd, ERTS_PSD_CALL_MEMORY_BP);
        drop_slot::<crate::receive::PrioQInfo>(psd, ERTS_PSD_PRIO_Q_INFO);
        // `if (psd->data[ERTS_PSD_SYSMON_MSGQ_LEN_LOW]) erts_clear_all_msgq_low_sessions(p)`.
        drop_slot::<crate::natives::erts_debug::ErtsSysMonMsgqLow>(
            psd,
            ERTS_PSD_SYSMON_MSGQ_LEN_LOW,
        );
        drop(Box::from_raw(psd));
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // erts_proc_sig_cleanup_queues: both lists must be unlinked before freeing their
        // receive marker block or the priority queue's marker owner.
        self.inbox.entries.clear();
        self.sig_cont_mut().clear();
        crate::receive::raw::recv_marker_free_block(&mut self.heap.abi.sig_qs.recv_mrk_blk);
        arg_reg_free(&mut self.heap.abi);
        destroy_psd(&mut self.psd);
        if self.heap.abi.msg_frag.is_some() {
            self.heap.clear_for_exit_with_messages(&mut self.inbox);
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
    let apply_inline = [Term::NIL, Term::NIL, Term::NIL];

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
        (*process).heap.abi.arg_reg = (*process).heap.abi.def_arg_reg.as_mut_ptr().cast();
        std::ptr::addr_of_mut!((*process).psd).write(AtomicPtr::new(std::ptr::null_mut()));
        std::ptr::addr_of_mut!((*process).dictionary).write(None);
        std::ptr::addr_of_mut!((*process).seq_trace_token).write(None);
        std::ptr::addr_of_mut!((*process).seq_token_root).write(Term::NIL);
        std::ptr::addr_of_mut!((*process).seq_trace_clock).write(0);
        std::ptr::addr_of_mut!((*process).seq_trace_lastcnt).write(0);
        std::ptr::addr_of_mut!((*process).seq_trace_spawn_pending).write(false);
        std::ptr::addr_of_mut!((*process).initial).write(arinsal_term::ErtsCodeMfa {
            module: 0,
            function: 0,
            arity: 0,
        });
        std::ptr::addr_of_mut!((*process).gc_live).write(x_registers);
        std::ptr::addr_of_mut!((*process).gc_deferred).write(false);
        std::ptr::addr_of_mut!((*process).stats).write(stats);
        std::ptr::addr_of_mut!((*process).runtime).write(runtime);
        std::ptr::addr_of_mut!((*process).scheduler_data)
            .write(arinsal_sched::ProcSchedData::default());
        std::ptr::addr_of_mut!((*process).signal_probe).write(None);
        std::ptr::addr_of_mut!((*process).native_call_pc).write(0);
        std::ptr::addr_of_mut!((*process).native_transfer).write(false);
        std::ptr::addr_of_mut!((*process).native_resume_after_call).write(None);
        std::ptr::addr_of_mut!((*process).inbox).write(inbox);
        std::ptr::addr_of_mut!((*process).receive_timeout_pos).write(None);
        std::ptr::addr_of_mut!((*process).receive_timeout_next).write(0);
        std::ptr::addr_of_mut!((*process).receive_infinity).write(false);
        std::ptr::addr_of_mut!((*process).links).write(links);
        std::ptr::addr_of_mut!((*process).monitors).write(monitors);
        std::ptr::addr_of_mut!((*process).lt_monitors).write(lt_monitors);
        std::ptr::addr_of_mut!((*process).next).write(None);
        std::ptr::addr_of_mut!((*process).persistent_get_all).write(None);
        std::ptr::addr_of_mut!((*process).dirty_sys_tasks).write(Vec::new());
        std::ptr::addr_of_mut!((*process).user_priority).write(None);
        std::ptr::addr_of_mut!((*process).monitor_nodes).write(0);
        std::ptr::addr_of_mut!((*process).parent_external).write(None);
        std::ptr::addr_of_mut!((*process).resource_monitors).write(Default::default());
        std::ptr::addr_of_mut!((*process).rla_block).write(None);
        std::ptr::addr_of_mut!((*process).timer_pause).write(None);
        std::ptr::addr_of_mut!((*process).group_leader).write(None);
        std::ptr::addr_of_mut!((*process).parent).write(None);
        std::ptr::addr_of_mut!((*process).exit_cont).write(None);
        std::ptr::addr_of_mut!((*process).apply_inline).write(apply_inline);
        std::ptr::addr_of_mut!((*process).apply_inline_len).write(0);
        std::ptr::addr_of_mut!((*process).native_continuation_resume).write(false);
        std::ptr::addr_of_mut!((*process).native_arity_set).write(false);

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

/// `p->arg_reg[0..p->arity]`. `arg_reg` is `def_arg_reg` while `max_arg_reg` is the inline
/// six; it is read through the field so that a `Process` value moved before its block bind
/// still finds its own registers.
// Port of erts/emulator/beam/erl_process.h (`Process.arg_reg`, `max_arg_reg`), OTP-29.1.1.
pub(super) fn arg_reg(abi: &arinsal_term::NativeAbi) -> &[Term] {
    let len = usize::from(abi.arity);
    if usize::from(abi.max_arg_reg) <= DEF_ARG_REG {
        &abi.def_arg_reg[..len]
    } else {
        assert!(
            len <= usize::from(abi.max_arg_reg),
            "c_p->arity exceeds max_arg_reg"
        );
        // SAFETY: `arg_reg_grow` allocated `max_arg_reg` initialized terms at `arg_reg`, owned
        // by this process until `arg_reg_free`; `len` is within the block.
        unsafe { std::slice::from_raw_parts(abi.arg_reg.cast::<Term>(), len) }
    }
}

/// `p->arg_reg[0..p->arity]`, mutably.
pub(super) fn arg_reg_mut(abi: &mut arinsal_term::NativeAbi) -> &mut [Term] {
    let len = usize::from(abi.arity);
    if usize::from(abi.max_arg_reg) <= DEF_ARG_REG {
        &mut abi.def_arg_reg[..len]
    } else {
        assert!(
            len <= usize::from(abi.max_arg_reg),
            "c_p->arity exceeds max_arg_reg"
        );
        // SAFETY: as `arg_reg`; `abi` is borrowed mutably, so the block has no other borrow.
        unsafe { std::slice::from_raw_parts_mut(abi.arg_reg.cast::<Term>(), len) }
    }
}

/// `erts_alloc`/`erts_realloc(ERTS_ALC_T_ARG_REG, arg_reg, arity)` and `max_arg_reg = arity`,
/// keeping the saved registers as `erts_realloc` does.
// Port of erts/emulator/beam/beam_common.c:306-328 (copy_out_registers), OTP-29.1.1.
#[cold]
pub(super) fn arg_reg_grow(abi: &mut arinsal_term::NativeAbi, arity: u8) {
    let max = usize::from(abi.max_arg_reg);
    let mut block = vec![Term::NIL; usize::from(arity)].into_boxed_slice();
    if max <= DEF_ARG_REG {
        block[..max].copy_from_slice(&abi.def_arg_reg[..max]);
    } else {
        // SAFETY: the old block holds `max` initialized terms (see `arg_reg`).
        block[..max].copy_from_slice(unsafe {
            std::slice::from_raw_parts(abi.arg_reg.cast::<Term>(), max)
        });
        arg_reg_free(abi);
    }
    abi.arg_reg = Box::into_raw(block).cast::<u64>();
    abi.max_arg_reg = arity;
}

/// `if (p->arg_reg != p->def_arg_reg) erts_free(ERTS_ALC_T_ARG_REG, p->arg_reg)`.
// Port of erts/emulator/beam/erl_process.c:13455-13457 (delete_process), OTP-29.1.1.
pub(super) fn arg_reg_free(abi: &mut arinsal_term::NativeAbi) {
    let max = usize::from(abi.max_arg_reg);
    if max > DEF_ARG_REG {
        // SAFETY: `arg_reg_grow` leaked a boxed slice of exactly `max` terms at `arg_reg`;
        // it is reclaimed once, and `max_arg_reg` returns to the inline six below.
        drop(unsafe {
            Box::from_raw(std::ptr::slice_from_raw_parts_mut(
                abi.arg_reg.cast::<Term>(),
                max,
            ))
        });
        abi.arg_reg = abi.def_arg_reg.as_mut_ptr().cast();
        abi.max_arg_reg = DEF_ARG_REG as u8;
    }
}

#[cfg(test)]
mod psd_tests {
    use super::*;
    use arinsal_sched::erl_process_psd::ERTS_PSD_SCHED_ID;
    use arinsal_sched::erl_process_psd::ERTS_PSD_TS_EVENT;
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
