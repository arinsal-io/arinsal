// Port of erts/emulator/beam/erl_process.c (erts_schedule), OTP-29.1.1.
use super::{CP, ProcPtr, ProcRef};
use crate::erl_process::{
    ErtsTracerRefOwners, ErtsTracerRefs, ProcSysTaskQs, Process, TraceMessageQueues,
};
use crate::process_lock::ErtsProcLocks;
use crate::process_lock::flags;
use arinsal_alloc::typed::{ErtsAlcType, fix_alloc_payload_at, fix_free_payload_at};
use arinsal_term::erl_hl_timer::{ErtsBifTimers, ErtsPausedBifTimers};
use arinsal_term::erl_proc_sig_queue::{BufferArraySlot, ErtsSignalInQueue};
use arinsal_term::ptab::{ErtsPTabElementCommon, INVALID_PID};
use arinsal_term::{ErtsCodeMfa, NativeAbi};
use std::cell::UnsafeCell;
use std::marker::PhantomData;
use std::mem::{ManuallyDrop, MaybeUninit};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// Static process table element and process lock-busy address.
// Port of erts/emulator/beam/erl_process.c (erts_invalid_process), OTP-29.1.1.
pub(crate) static ERTS_INVALID_PROCESS: MaybeUninit<Process> = {
    let mut process = MaybeUninit::<Process>::zeroed();
    // SAFETY: this writes the common field without forming a reference to the Process.
    unsafe {
        (&raw mut (*process.as_mut_ptr()).heap.abi.common)
            .write(ErtsPTabElementCommon::invalid(INVALID_PID));
    }
    process
};

/// `&erts_invalid_process.common` for `erts_ptab_init_table`.
pub(crate) fn invalid_process_common() -> &'static ErtsPTabElementCommon {
    // SAFETY: the static initializes this field and process lookups only read its id.
    unsafe { &(*ERTS_INVALID_PROCESS.as_ptr()).heap.abi.common }
}

impl Process {
    // Port of erts/emulator/beam/erl_process.c:13485 (set_self_exiting), OTP-29.1.1.
    pub(crate) fn set_exit_reason(&self, reason: arinsal_term::Term) {
        // SAFETY: set_self_exiting holds all process locks and owns this exception field.
        unsafe { (*self.native_abi_ptr().cast_mut()).exc.fvalue = reason.tagged_word() };
    }

    /// `c_p->common.timer`: the receive timer word.
    // Port of erts/emulator/beam/erl_hl_timer.h (ERTS_PTMR_INIT), OTP-29.1.1.
    #[inline(always)]
    pub fn receive_timer(&self) -> &AtomicU64 {
        // SAFETY: the initialized task contains its native prefix at the checked offset.
        unsafe { &(*self.native_abi_ptr()).common.timer }
    }

    /// `ets:give_away/3` and `give_away_to_heir` mark the recipient under its MAIN lock.
    // Port of erts/emulator/beam/erl_db.c (ets_give_away_3, give_away_to_heir), OTP-29.1.1.
    pub(crate) fn set_using_db(&self) {
        #[cfg(debug_assertions)]
        assert!(self.lc_owns(crate::process_lock::ERTS_PROC_LOCK_MAIN));
        // SAFETY: the recipient holds MAIN and its task is initialized.
        unsafe { (*self.native_abi_ptr().cast_mut()).flags |= arinsal_term::pflags::F_USING_DB };
    }

    /// `p->common.refc.atmc`, at its erts offset in the native prefix.
    // Port of erts/emulator/beam/erl_ptab.h (ErtsPTabElementCommon.refc), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn refc(&self) -> &AtomicUsize {
        // SAFETY: a `Process` reference exists only after its prefix was written; the count
        // is atomic and the prefix is `!Unpin`, so no `&mut` to the process excludes this read.
        unsafe { &(*self.native_abi_ptr()).common.refc }
    }

    /// `p->common.tracee.all_trace_flags` (`ERTS_P_ALL_TRACE_FLAGS`), at its erts offset in the
    /// native prefix.
    // Port of erts/emulator/beam/erl_ptab.h (ErtsTracee.all_trace_flags), OTP-29.1.1.
    #[inline(always)]
    pub fn trace_flags_word(&self) -> &AtomicU32 {
        // SAFETY: the initialized task contains its native prefix at the checked offset.
        unsafe { &(*self.native_abi_ptr()).common.tracee.all_trace_flags }
    }

    /// `p->common.u.alive.started_interval`: the process table interval at creation.
    // Port of erts/emulator/beam/erl_ptab.c (erts_ptab_new_element), OTP-29.1.1.
    #[inline(always)]
    pub fn started_interval(&self) -> u64 {
        // SAFETY: u.alive.started_interval and u.release.later are both atomic u64s
        // at the first word of the union. Table readers may race with publication of the
        // release operation after removing the slot, as in erts_db.c (set_heir).
        unsafe {
            (*self.native_abi_ptr())
                .common
                .started_interval_word()
                .load(Ordering::Relaxed)
        }
    }

    /// `&p->common.u.release`, used after the EXIT_DONE phase detaches the live data.
    pub(crate) fn release_op(&self) -> *mut arinsal_thr_progress::raw::ErtsThrPrgrLaterOp {
        // SAFETY: the initialized prefix has live storage for both union members.
        unsafe { (*self.native_abi_ptr()).common.release_ptr().cast() }
    }

    /// Offset of `p->common.u.alive.links` (`ERTS_P_LINKS`) from the process block.
    pub(crate) const LINKS_OFFSET: usize = std::mem::offset_of!(Process, heap.abi.common.u)
        + std::mem::offset_of!(arinsal_term::ptab::ErtsPTabAlive, links);
    /// Offset of `p->common.u.alive.lt_monitors` (`ERTS_P_LT_MONITORS`).
    pub(crate) const LT_MONITORS_OFFSET: usize = std::mem::offset_of!(Process, heap.abi.common.u)
        + std::mem::offset_of!(arinsal_term::ptab::ErtsPTabAlive, lt_monitors);
    /// Offset of `p->common.u.alive.monitors` (`ERTS_P_MONITORS`).
    pub(crate) const MONITORS_OFFSET: usize = std::mem::offset_of!(Process, heap.abi.common.u)
        + std::mem::offset_of!(arinsal_term::ptab::ErtsPTabAlive, monitors);

    /// `&ERTS_P_LINKS(p)` from the process address, for code that holds `p` raw.
    #[inline(always)]
    pub(crate) fn links_at(p: *mut Process) -> *mut crate::proc_create::LinkTree {
        p.wrapping_byte_add(Self::LINKS_OFFSET).cast()
    }

    /// `&ERTS_P_LT_MONITORS(p)` from the process address.
    #[inline(always)]
    pub(crate) fn lt_monitors_at(p: *mut Process) -> *mut crate::proc_create::TargetMonitorList {
        p.wrapping_byte_add(Self::LT_MONITORS_OFFSET).cast()
    }

    /// `&ERTS_P_MONITORS(p)` from the process address.
    #[inline(always)]
    pub(crate) fn monitors_at(p: *mut Process) -> *mut crate::proc_create::MonitorTree {
        p.wrapping_byte_add(Self::MONITORS_OFFSET).cast()
    }

    /// `ERTS_P_LINKS(p)` read by the MAIN holder or the process's single owner.
    #[inline(always)]
    pub(crate) fn links(&self) -> &crate::proc_create::LinkTree {
        // SAFETY: `u.alive` is the live union member until the exit path detaches the links
        // and schedules the release operation; no `&Process` is used for MAIN data after that.
        // MAIN (or sole ownership) excludes writers for the borrow.
        unsafe { &*Self::links_at(std::ptr::from_ref(self).cast_mut()) }
    }

    /// `ERTS_P_LT_MONITORS(p)` read by the MAIN holder or the single owner.
    #[inline(always)]
    pub(crate) fn lt_monitors(&self) -> &crate::proc_create::TargetMonitorList {
        // SAFETY: as for `links`.
        unsafe { &*Self::lt_monitors_at(std::ptr::from_ref(self).cast_mut()) }
    }

    /// `ERTS_P_MONITORS(p)` read by the MAIN holder or the single owner.
    #[inline(always)]
    pub(crate) fn monitors(&self) -> &crate::proc_create::MonitorTree {
        // SAFETY: as for `links`.
        unsafe { &*Self::monitors_at(std::ptr::from_ref(self).cast_mut()) }
    }

    /// `ERTS_P_LINKS(p)` of a process held mutably (unpublished, or its single owner).
    #[inline(always)]
    pub(crate) fn links_mut(&mut self) -> &mut crate::proc_create::LinkTree {
        // SAFETY: as for `links`; `&mut self` excludes every other reference.
        unsafe { &mut *Self::links_at(self) }
    }

    /// `ERTS_P_LT_MONITORS(p)` of a process held mutably.
    #[inline(always)]
    pub(crate) fn lt_monitors_mut(&mut self) -> &mut crate::proc_create::TargetMonitorList {
        // SAFETY: as for `links_mut`.
        unsafe { &mut *Self::lt_monitors_at(self) }
    }

    /// `ERTS_P_MONITORS(p)` of a process held mutably.
    #[inline(always)]
    pub(crate) fn monitors_mut(&mut self) -> &mut crate::proc_create::MonitorTree {
        // SAFETY: as for `links_mut`.
        unsafe { &mut *Self::monitors_at(self) }
    }

    /// Offset of `p->dictionary` from the process block.
    pub(crate) const DICTIONARY_OFFSET: usize = std::mem::offset_of!(Process, heap.abi.dictionary);
    /// Offset of `p->psd`.
    pub(crate) const PSD_OFFSET: usize = std::mem::offset_of!(Process, heap.abi.psd);
    /// Offset of `p->scheduler_data`.
    pub(crate) const SCHEDULER_DATA_OFFSET: usize =
        std::mem::offset_of!(Process, heap.abi.scheduler_data);

    /// `&p->dictionary` from the process address: the typed field of struct process.
    #[inline(always)]
    pub(crate) fn dictionary_at(
        p: *const Process,
    ) -> *mut Option<crate::natives::erl_process_dict::ProcDict> {
        // SAFETY: `p` addresses a live process block; the projection reads nothing.
        std::cell::UnsafeCell::raw_get(unsafe { &raw const (*p).heap.abi.dictionary })
    }

    /// `&p->psd` from the process address.
    #[inline(always)]
    pub(crate) fn psd_at(p: *const Process) -> *mut AtomicPtr<crate::proc_create::raw::ErtsPSD> {
        // SAFETY: `p` addresses a live process block; the projection reads nothing.
        unsafe { &raw mut (*p.cast_mut()).heap.abi.psd }
    }

    /// `p->dictionary`, read by the MAIN holder or the single owner.
    #[inline(always)]
    pub(crate) fn dictionary(&self) -> &Option<crate::natives::erl_process_dict::ProcDict> {
        // SAFETY: the field is written only under MAIN, which the reader holds or excludes.
        unsafe { &*self.heap.abi.dictionary.get() }
    }

    /// `p->dictionary` of a process held mutably.
    #[inline(always)]
    pub(crate) fn dictionary_mut(
        &mut self,
    ) -> &mut Option<crate::natives::erl_process_dict::ProcDict> {
        self.heap.abi.dictionary.get_mut()
    }

    /// `p->psd`: the atomic `ErtsPSD *` word, readable from any thread.
    #[inline(always)]
    pub(crate) fn psd(&self) -> &AtomicPtr<crate::proc_create::raw::ErtsPSD> {
        &self.heap.abi.psd
    }

    /// `p->psd` of a process held mutably.
    #[inline(always)]
    pub(crate) fn psd_mut(&mut self) -> &mut AtomicPtr<crate::proc_create::raw::ErtsPSD> {
        &mut self.heap.abi.psd
    }

    /// `&p->scheduler_data` from the process address: `ProcSchedData` is a transparent
    /// `Cell<*const ErtsSchedulerData>`, the layout of the `UnsafeCell<*const ()>` word.
    #[inline(always)]
    pub(crate) fn scheduler_data_at(p: *const Process) -> *const crate::ProcSchedData {
        p.wrapping_byte_add(Self::SCHEDULER_DATA_OFFSET).cast()
    }

    /// `p->scheduler_data`.
    #[inline(always)]
    pub(crate) fn scheduler_data(&self) -> &crate::ProcSchedData {
        crate::ProcSchedData::from_heap(&self.heap)
    }

    /// Release the links and monitors of a process that never reached the exit path, which
    /// detaches them in a published process before `u.release` reuses their storage.
    pub(crate) fn drop_alive_lists(&mut self) {
        drop(std::mem::take(self.links_mut()));
        drop(std::mem::take(self.lt_monitors_mut()));
        drop(std::mem::take(self.monitors_mut()));
    }

    fn reg_slot(&self) -> *mut *mut () {
        // SAFETY: the initialized prefix has live storage for the union. MAIN protects the
        // caller's access to the register slot in its alive member.
        unsafe { (*self.native_abi_ptr()).common.u.get() }
            .wrapping_byte_add(std::mem::offset_of!(arinsal_term::ptab::ErtsPTabAlive, reg))
            .cast()
    }

    /// `p->rcount`, under STATUS.
    // Port of erts/emulator/beam/erl_process.h (`Process.rcount`, ERTS_PROC_LOCK_STATUS),
    // OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn rcount_mut<'s>(&self, status: &'s mut StatusLock<'_>) -> &'s mut u32 {
        status.check_owner(self);
        // SAFETY: `status` holds this process's STATUS bit, so no other thread reads or writes
        // `rcount` while the guard is mutably borrowed for `'s`. The word is an `UnsafeCell` in
        // a `!Unpin` prefix, so the owner's `&mut` to the process asserts no uniqueness over it.
        unsafe { &mut *NativeAbi::rcount_ptr(self.native_abi_ptr()) }
    }

    /// `p->rcount = 0` of the exiting process in ERTS_CONTINUE_EXIT_CLEAN_SYS_TASKS_AFTER,
    /// written with MAIN only, as erts does: the process is FREE and out of the process table,
    /// so no `erts_suspend` of another process reaches it any more.
    // Port of erts/emulator/beam/erl_process.c:14531 (erts_continue_exit_process,
    // `p->rcount = 0`), OTP-29.1.1.
    pub(crate) fn erts_exit_clear_rcount(&self) {
        debug_assert!(self.proc_state().load(Ordering::Acquire) & crate::psflg::FREE != 0);
        // SAFETY: the process is FREE: erts_pid2proc no longer finds it, so only the exiting
        // process's own thread, which holds MAIN, writes `rcount`, and a self-suspend of the
        // pending-spawn phase comes after this write on the same thread.
        unsafe { *NativeAbi::rcount_ptr(self.native_abi_ptr()) = 0 };
    }

    /// `if (p->common.tracee.first_ref) reds -= delete_unalive_trace_refs(&p->common)` of
    /// ERTS_CONTINUE_EXIT_FREE, under all process locks: the summary flags are left as they are.
    // Port of erts/emulator/beam/erl_process.c:14432 (erts_continue_exit_process) and
    // erl_trace.c:3746 (delete_unalive_trace_refs), OTP-29.1.1.
    pub(crate) fn erts_exit_delete_unalive_trace_refs(&self) -> i32 {
        #[cfg(debug_assertions)]
        assert!(self.lc_owns(crate::process_lock::ERTS_PROC_LOCKS_ALL));
        // The caller holds every process lock, which excludes all readers and writers.
        self.write_tracee(|refs| {
            if refs.is_empty() {
                0
            } else {
                crate::trace::delete_unalive_refs(refs)
            }
        })
    }

    /// `delete_all_trace_refs(&p->common)` of ERTS_CONTINUE_EXIT_DONE, with MAIN only: the
    /// process is FREE and out of the process table, and every tracee reader holds a lock of
    /// a process it found there or MAIN of this one. The summary flags are left as they are.
    // Port of erts/emulator/beam/erl_process.c:14789 (erts_continue_exit_process) and
    // erl_trace.c:3774 (delete_all_trace_refs), OTP-29.1.1.
    pub(crate) fn erts_exit_delete_all_trace_refs(&self) {
        debug_assert!(self.proc_state().load(Ordering::Acquire) & crate::psflg::FREE != 0);
        #[cfg(debug_assertions)]
        assert!(self.lc_owns(crate::process_lock::ERTS_PROC_LOCK_MAIN));
        // MAIN excludes the MAIN readers and no other reader finds the FREE process.
        self.write_tracee(|refs| refs.clear());
    }

    /// Structural write of `p->common.tracee.first_ref`. Callers hold every process lock, or,
    /// at the end of an exit, MAIN of a FREE process (`delete_all_trace_refs`); they check
    /// that with the lock checker, and `write` does not reenter tracee access.
    fn write_tracee<R>(&self, write: impl FnOnce(&mut crate::ErtsTracerRefs) -> R) -> R {
        // SAFETY: by the callers' lock condition no other thread reads or writes the list
        // until `write` returns, and `write` takes no other borrow of it.
        unsafe { self.tracee().write(write) }
    }

    #[inline(always)]
    pub(super) fn native_abi_ptr(&self) -> *const NativeAbi {
        std::ptr::from_ref(self)
            .wrapping_byte_add(crate::Process::COMMON_ID_OFFSET)
            .cast()
    }

    /// The `struct process` the erl_process_lock.c functions take (`p->lock`, and
    /// `p->common.id` for `ERTS_PID2PIXLOCK`).
    #[inline(always)]
    pub(crate) fn native_abi(&self) -> &NativeAbi {
        // SAFETY: the initialized task contains its native prefix at the checked offset; it is
        // shared like the task itself.
        unsafe { &*self.native_abi_ptr() }
    }

    /// `p->sig_inq`, reached under `ERTS_PROC_LOCK_MSGQ` ([`Process::msgq`]).
    #[inline(always)]
    pub(crate) fn sig_inq_cell(&self) -> &UnsafeCell<ErtsSignalInQueue> {
        // SAFETY: as `proc_lock`; the queue is a cell its lock bit guards.
        unsafe { &(*self.native_abi_ptr()).sig_inq }
    }

    /// `p->sig_inq`, under MSGQ.
    // Port of erts/emulator/beam/erl_process.h (Process.sig_inq, ERTS_PROC_LOCK_MSGQ),
    // OTP-29.1.1.
    #[inline(always)]
    pub fn sig_inq<'s>(&self, msgq: &'s mut MsgqLock<'_>) -> &'s mut ErtsSignalInQueue {
        msgq.check_owner(self);
        // SAFETY: the guard holds this process's MSGQ bit and its mutable borrow keeps
        // it from yielding another queue borrow for the duration of this one.
        unsafe { &mut *msgq.p.sig_inq.get() }
    }

    /// The nodes of `p->sig_inq.first`, unlocked: the caller blocks thread progress, so no
    /// sender or receiver changes the queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_debug_foreach_sig),
    // OTP-29.1.1.
    pub(crate) fn erts_debug_foreach_sig_inq(
        &self,
        mut f: impl FnMut(std::ptr::NonNull<arinsal_term::message::SignalNode<crate::Event>>),
    ) {
        debug_assert!(arinsal_thr_progress::erts_thr_progress_is_blocking());
        // SAFETY: thread progress is blocked, so this is the only access to the queue.
        let queue = unsafe { &mut *self.sig_inq_cell().get() };
        queue.nodes::<crate::Event>().for_each(&mut f);
    }

    /// `p->sig_inq_buffers`.
    #[inline(always)]
    pub(crate) fn sig_inq_buffers(&self) -> &BufferArraySlot {
        // SAFETY: as `proc_lock`; the slot is an atomic pointer.
        unsafe { &(*self.native_abi_ptr()).sig_inq_buffers }
    }

    /// `p->sig_inq_contention_counter`.
    #[inline(always)]
    pub(crate) fn sig_inq_contention_counter(&self) -> &AtomicUsize {
        // SAFETY: as `proc_lock`; the counter is atomic.
        unsafe { &(*self.native_abi_ptr()).sig_inq_contention_counter }
    }

    /// The process state word (`c_p->state`, [`crate::psflg`]).
    #[inline(always)]
    pub fn proc_state(&self) -> &AtomicU32 {
        // SAFETY: the initialized task contains its native prefix at the checked offset.
        unsafe { &(*self.native_abi_ptr()).state }
    }

    /// The process extra state word (`c_p->xstate`, [`crate::pxsflg`]).
    // Port of erts/emulator/beam/erl_process.h (Process.xstate), OTP-29.1.1.
    #[inline(always)]
    pub fn proc_xstate(&self) -> &AtomicU32 {
        // SAFETY: the initialized task contains its native prefix at the checked offset.
        unsafe { &(*self.native_abi_ptr()).xstate }
    }

    /// `c_p->static_flags` (`ERTS_STC_FLG_*`), fixed at creation.
    // Port of erts/emulator/beam/erl_process.h (Process.static_flags), OTP-29.1.1.
    #[inline(always)]
    pub fn static_flags(&self) -> u32 {
        // SAFETY: the live process initialized this word before publication and never writes it again.
        unsafe { (*self.native_abi_ptr()).static_flags }
    }

    /// The atomic `p->run_queue` at its offset from the native process prefix.
    #[inline(always)]
    pub(crate) fn run_queue_word(&self) -> &AtomicPtr<()> {
        // SAFETY: the initialized task contains its native prefix at the checked offset.
        unsafe { &(*self.native_abi_ptr()).run_queue }
    }

    /// Read the first word of `p->u` as `p->u.terminate`.
    // Port of erts/emulator/beam/erl_process.c (trace_schedule_in, erts_continue_exit_process),
    // OTP-29.1.1.
    pub fn termination_data(&self) -> *mut () {
        // SAFETY: the initialized union starts with a pointer-sized word. Its writes after
        // publication use an atomic store, paired with the lockless runnable-profile MFA read.
        unsafe {
            let u = std::cell::UnsafeCell::raw_get(&raw const (*self.native_abi_ptr()).u);
            AtomicPtr::from_ptr(&raw mut (*u).terminate).load(Ordering::Relaxed)
        }
    }

    /// Replace the first word of `p->u` with a continuation or a literal-area block reference.
    ///
    /// # Safety
    /// Hold MAIN, or own the allocation after its last reference.
    // Port of erts/emulator/beam/erl_process.c (erts_do_exit_process, erts_continue_exit_process),
    // OTP-29.1.1.
    pub unsafe fn set_termination_data(&self, data: *mut ()) {
        // SAFETY: the caller owns writes to the union and only its first word is replaced.
        unsafe {
            let u = std::cell::UnsafeCell::raw_get(&raw const (*self.native_abi_ptr()).u);
            AtomicPtr::from_ptr(&raw mut (*u).terminate).store(data, Ordering::Relaxed);
        }
    }
}

impl Process {
    /// The published `p->common.u.alive.reg`; the caller holds MAIN.
    // Port of erts/emulator/beam/erl_ptab.h (ErtsPTabElementCommon.u.alive.reg), OTP-29.1.1.
    pub(crate) fn registered_atom(&self) -> Option<arinsal_term::Atom> {
        // The crash dump reads `p->common.u.alive.reg` without the lock (print_process_info).
        #[cfg(debug_assertions)]
        assert!(
            self.lc_owns(crate::process_lock::ERTS_PROC_LOCK_MAIN)
                || crate::erl_crash_dump::erts_is_crash_dumping()
        );
        // SAFETY: the alive member holds the registry slot and MAIN excludes unregister.
        unsafe { crate::register::raw::registered_atom(self.reg_slot().read().cast()) }
    }

    /// Publish or erase the registry entry under MAIN and the register lock.
    // Port of erts/emulator/beam/register.c (erts_register_name, erts_unregister_name), OTP-29.1.1.
    pub(crate) fn set_registered(&self, reg: *const crate::register::RegProc) {
        #[cfg(debug_assertions)]
        assert!(self.lc_owns(crate::process_lock::ERTS_PROC_LOCK_MAIN));
        // SAFETY: MAIN excludes process readers. The registry writer either owns the new
        // hash object or clears the old pointer before erasing it.
        unsafe { self.reg_slot().write(reg.cast_mut().cast()) };
    }

    /// Copy the `p->u.initial` words while MAIN protects them.
    ///
    /// # Safety
    /// Hold the process's MAIN lock.
    // Port of erts/emulator/beam/erl_bif_info.c (process_info_aux, INITIAL_CALL), OTP-29.1.1.
    pub unsafe fn u_initial(&self) -> ErtsCodeMfa {
        // SAFETY: MAIN excludes writes; all three initialized words have integer representation.
        unsafe { (*(*self.native_abi_ptr()).u.get()).initial }
    }
}

// SAFETY: every field another thread reaches through `&Process` is atomic or is reached
// through the guard of the process lock bit that protects it (the MAIN fields through
// [`crate::CP::new`] given a [`MainLock`], the msgq of `sig_inq` given a [`MsgqLock`], and the
// plain fields `sys_task_qs`/`rcount` (STATUS), `bif_timers`/`paused_bif_timers` (BTM) and
// `trace_msg_q` (TRACE) given an [`ErtsProcLockGuard`]), as erts guards the fields of `struct
// process` with `p->lock`. `release` is written only by the scheduler after the process
// table entry is removed, and read only by its later-op list before the table reference drops.
unsafe impl Sync for Process {}

// SAFETY: the count is atomic and shared access goes through `&Process`.
unsafe impl Send for ProcRef where Process: Send + Sync {}
// SAFETY: as for `Send`, shared access goes through `&Process`.
unsafe impl Sync for ProcRef where Process: Send + Sync {}
// SAFETY: as for `ProcRef`, shared access goes through `&Process`.
unsafe impl Send for ProcPtr where Process: Send + Sync {}
// SAFETY: as for `Send`.
unsafe impl Sync for ProcPtr where Process: Send + Sync {}

/// `Process *erts_code_purger = NULL;` and its siblings: a system process pointer that
/// `erl_start` stores once, before the scheduler threads run, and that stays `NULL` until then.
// Port of erts/emulator/beam/beam_bif_load.c (erts_code_purger, erts_literal_area_collector),
// erl_bif_trace.c (erts_trace_cleaner) and erl_init.c (erl_start), OTP-29.1.1.
pub(crate) struct ProcStatic(AtomicPtr<Process>);

impl ProcStatic {
    /// A `NULL` pointer, as a C static.
    pub(crate) const fn new() -> Self {
        Self(AtomicPtr::new(std::ptr::null_mut()))
    }

    /// `erts_code_purger = proc;`. The static keeps the reference for the emulator lifetime.
    pub(crate) fn set(&self, process: ProcRef) {
        let old = self.0.swap(process.into_raw().cast(), Ordering::Release);
        assert!(old.is_null(), "system process pointer set twice");
    }

    /// The process, or `None` while the pointer is still `NULL`.
    #[inline(always)]
    pub(crate) fn get(&self) -> Option<&ProcRef> {
        if self.0.load(Ordering::Acquire).is_null() {
            return None;
        }
        // SAFETY: `ProcRef` is `repr(transparent)` over a non-null `Process` pointer, so the
        // non-null pointer stored in `self.0` is a valid `ProcRef` whose reference is never
        // released.
        Some(unsafe { &*self.0.as_ptr().cast::<ProcRef>() })
    }
}

impl ProcRef {
    /// Allocate the process struct and enter it into `ptab`: `erts_ptab_new_element` runs the
    /// early initialization (identifier, state, run queue, every process lock held by the
    /// caller), sets the table's reference and publishes the struct. Every other field is
    /// still unwritten: the caller sets them through the [`ProcessBlock`]. `None` when there
    /// is no block or the table is full.
    // Port of erts/emulator/beam/erl_process.c (alloc_process), OTP-29.1.1.
    // erl_process.c:12172 (early_init_process_struct: `erts_proc_lock_init(proc); /* All
    // locks locked */`) and :12535 (erl_create_process: "All proc locks are locked by this
    // thread" while the fields are initialized), OTP-29.1.1.
    pub(crate) fn alloc_process(
        ptab: &crate::erl_ptab::ErtsPTab,
        run_queue: *mut (),
        state: u32,
    ) -> Option<Self> {
        const { assert!(std::mem::align_of::<Process>() <= std::mem::align_of::<u64>()) };
        let ix = arinsal_alloc::thread_alloc_ix();
        let payload = fix_alloc_payload_at(ix, ErtsAlcType::PROC, Process::ALLOCATION_SIZE).ok()?;
        let process = NonNull::new(payload.cast::<Process>())?;
        const { assert!(std::mem::offset_of!(Process, heap.abi.common) == 0) };
        // SAFETY: the block is a fresh allocation no other thread reads before the table
        // publishes it; `common` is at offset zero. `early_init_process_struct` runs after
        // `started_interval` is written and before the slot store.
        let inserted = unsafe {
            ptab.erts_ptab_new_element(process.as_ptr().cast(), |data| {
                let id = crate::Pid::from_data(data)
                    .to_term()
                    .map_or(0, arinsal_term::Term::tagged_word);
                arinsal_term::raw::process_create::early_init_process_struct(
                    std::ptr::addr_of_mut!((*process.as_ptr()).heap.abi),
                    id,
                    state,
                    run_queue,
                );
                // Port of erts/emulator/beam/erl_process_lock.c (erts_proc_lock_init,
                // erts_proc_lc_trylock), OTP-29.1.1. The creator owns all locks before a
                // process-table reader can queue a waiter.
                #[cfg(debug_assertions)]
                for bit in 0..=flags::ERTS_PROC_LOCK_MAX_BIT {
                    crate::erl_lock_check::erts_lc_lock(
                        crate::erl_lock_check::ErtsLcLock::process(1 << bit, id),
                    );
                }
            })
        };
        if !inserted {
            fix_free_payload_at(ErtsAlcType::PROC, payload);
            return None;
        }
        Some(Self { process })
    }

    /// The block of this process the creator writes its late fields into.
    pub(crate) fn block(&self) -> crate::proc_create::raw::ProcessBlock {
        crate::proc_create::raw::ProcessBlock::new(self.process)
    }

    /// Take back a reference given up by [`ProcRef::into_raw`].
    ///
    /// # Safety
    ///
    /// `raw` came from `ProcRef::into_raw` and its reference was not taken back before.
    pub unsafe fn from_raw(raw: *mut ()) -> Self {
        Self {
            // SAFETY: `into_raw` returned a non-null process address.
            process: unsafe { NonNull::new_unchecked(raw.cast()) },
        }
    }

    /// Run `f` on the process without taking a reference.
    ///
    /// # Safety
    ///
    /// The caller must keep `raw` alive for `f`, for example through thread progress when the
    /// address came from a process table slot.
    pub(crate) unsafe fn with_borrowed<R>(raw: *mut (), f: impl FnOnce(&Self) -> R) -> R {
        let borrowed = ManuallyDrop::new(Self {
            // SAFETY: the caller retains the process, and this borrow leaves refc alone.
            process: unsafe { NonNull::new_unchecked(raw.cast()) },
        });
        f(&borrowed)
    }
}

impl std::ops::Deref for ProcRef {
    type Target = Process;

    fn deref(&self) -> &Process {
        // SAFETY: this reference is counted or borrowed from a live process.
        unsafe { self.process.as_ref() }
    }
}

impl std::ops::Deref for ProcPtr {
    type Target = ProcRef;

    #[inline(always)]
    fn deref(&self) -> &ProcRef {
        // SAFETY: both types are transparent over the same process pointer. The borrowed
        // `ProcRef` is never dropped. The `ProcPtr` contract keeps the process alive.
        unsafe { &*std::ptr::from_ref(self).cast::<ProcRef>() }
    }
}

impl ProcPtr {
    /// The process address that BeamAsm holds as `c_p`.
    // Port of erts/emulator/beam/erl_process.c (erts_schedule returns p), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn task_ptr(self) -> *mut crate::Process {
        self.process.as_ptr().cast()
    }
}

impl<'a> CP<'a> {
    /// `BIF_P`: the process header in `ErtsBifFunc`, held live by the running scheduler's
    /// MAIN lock or by its exclusive ownership of the dirty shadow or match pseudo process.
    // Port of erts/emulator/beam/bif.h:35 (BIF_P) and jit/arm/beam_asm.hpp
    // (emit_enter_runtime), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn bif_p(c_p: *mut arinsal_term::NativeAbi) -> Self {
        // SAFETY: the caller passes a non-null header at offset zero of a live process.
        // The scheduler holds MAIN or owns the private process for the duration of the call.
        let process = unsafe { NonNull::new_unchecked(c_p.cast()) };
        Self {
            p: ProcPtr { process },
            _locked: PhantomData,
        }
    }

    /// The complete process allocation (`esdp->current_process` at schedule-in).
    // Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData_.current_process), OTP-29.1.1.
    #[inline(always)]
    pub fn process(&self) -> &'a Process {
        // SAFETY: the process block stays allocated while its main lock is held for `'a`.
        unsafe { self.p.process.as_ref() }
    }

    /// The live process address under the main lock.
    // Port of erts/emulator/beam/erl_process.c (erts_schedule returns p), OTP-29.1.1.
    #[inline(always)]
    pub fn as_ptr(&self) -> *mut crate::Process {
        self.p.task_ptr()
    }

    /// `c_p` as a bare `Process *` without a reference of its own.
    #[inline(always)]
    pub(crate) fn proc_ptr(&self) -> ProcPtr {
        self.p
    }

    /// Borrow the running process as a receiver while MAIN keeps it live.
    // Port of erts/emulator/beam/erl_process.c (erts_send_local_spawn_reply), OTP-29.1.1.
    pub(crate) fn with_proc_ref<R>(&self, body: impl FnOnce(&ProcRef) -> R) -> R {
        // SAFETY: the MAIN-locked process allocation remains live for this call.
        unsafe { ProcRef::with_borrowed(self.as_ptr().cast(), body) }
    }

    /// The live process address under the main lock, never null.
    #[inline(always)]
    pub(crate) fn as_non_null(&self) -> NonNull<crate::Process> {
        self.p.process
    }

    /// `c_p->field` for a field `ERTS_PROC_LOCK_MAIN` protects: the one place a `c_p` field is
    /// reached mutably.
    // Port of erts/emulator/beam/erl_process.h (`struct process`: the MAIN-protected members
    // code holding ERTS_PROC_LOCK_MAIN writes through `c_p`), OTP-29.1.1.
    #[inline(always)]
    fn main_field<T>(&mut self, offset: usize) -> &mut T {
        // SAFETY: `offset` is the `offset_of!` of a MAIN field of type `T` in the process. The
        // handle holds MAIN for `'a` and is borrowed mutably for the result, so no other
        // reference to that field is live; other threads touch only atomics and the fields of
        // the other lock bits.
        unsafe { &mut *self.as_ptr().wrapping_byte_add(offset).cast::<T>() }
    }

    /// `c_p->heap`, `c_p->htop`, `c_p->stop`, the fragments and the native prefix.
    #[inline(always)]
    pub(crate) fn heap_mut(&mut self) -> &mut crate::ProcessHeap {
        self.main_field(std::mem::offset_of!(crate::Process, heap))
    }

    /// `c_p->heap` read under MAIN.
    #[inline(always)]
    pub(crate) fn heap(&self) -> &crate::ProcessHeap {
        &self.process().heap
    }

    /// `ERTS_P_LINKS(c_p)`.
    #[inline(always)]
    pub(crate) fn links_mut(&mut self) -> &mut crate::proc_create::LinkTree {
        self.main_field(crate::Process::LINKS_OFFSET)
    }

    /// `ERTS_P_MONITORS(c_p)`.
    #[inline(always)]
    pub(crate) fn monitors_mut(&mut self) -> &mut crate::proc_create::MonitorTree {
        self.main_field(crate::Process::MONITORS_OFFSET)
    }

    /// `ERTS_P_LT_MONITORS(c_p)`.
    #[inline(always)]
    pub(crate) fn lt_monitors_mut(&mut self) -> &mut crate::proc_create::TargetMonitorList {
        self.main_field(crate::Process::LT_MONITORS_OFFSET)
    }

    /// `ERTS_P_MONITORS(c_p)` with `ERTS_P_LT_MONITORS(c_p)`: the two MAIN monitor trees a
    /// monitor signal changes together.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_incoming:
    // ERTS_SIG_Q_OP_MONITOR / ERTS_SIG_Q_OP_DEMONITOR on ERTS_P_MONITORS and
    // ERTS_P_LT_MONITORS of c_p), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn monitor_trees_mut(
        &mut self,
    ) -> (
        &mut crate::proc_create::MonitorTree,
        &mut crate::proc_create::TargetMonitorList,
    ) {
        let p = self.as_ptr();
        // SAFETY: the two members are disjoint MAIN fields of the live process; the handle
        // holds MAIN for `'a` and is borrowed mutably for the results.
        unsafe {
            (
                &mut *Process::monitors_at(p),
                &mut *Process::lt_monitors_at(p),
            )
        }
    }

    /// `c_p->dictionary`.
    #[inline(always)]
    pub(crate) fn dictionary_mut(
        &mut self,
    ) -> &mut Option<crate::natives::erl_process_dict::ProcDict> {
        self.main_field(crate::Process::DICTIONARY_OFFSET)
    }

    /// `c_p->psd`, whose slots the process changes under MAIN.
    #[inline(always)]
    pub(crate) fn psd_mut(&mut self) -> &mut AtomicPtr<crate::proc_create::raw::ErtsPSD> {
        self.main_field(crate::Process::PSD_OFFSET)
    }

    /// The MAIN fields `setup_rootset` reads together: `c_p->heap` (and its native prefix),
    /// `c_p->dictionary` and `c_p->psd`.
    // Port of erts/emulator/beam/erl_gc.c:2616 (setup_rootset), OTP-29.1.1.
    #[inline(always)]
    #[allow(clippy::type_complexity)]
    pub(crate) fn rootset_mut(
        &mut self,
    ) -> (
        &mut crate::ProcessHeap,
        &mut Option<crate::natives::erl_process_dict::ProcDict>,
        &mut AtomicPtr<crate::proc_create::raw::ErtsPSD>,
    ) {
        let p = self.as_ptr();
        // SAFETY: the three members are disjoint MAIN fields of the live process; the handle
        // holds MAIN for `'a` and is borrowed mutably for the results.
        unsafe {
            (
                &mut (*p).heap,
                &mut *Process::dictionary_at(p),
                &mut *Process::psd_at(p),
            )
        }
    }

    /// `ERTS_P_LINKS(c_p)` with `c_p->heap` (its `sig_qs` and `uniq`) and `c_p->psd`: the MAIN
    /// fields an unlink changes while it holds the link it found.
    // Port of erts/emulator/beam/bif.c (unlink_1: `lnk` from erts_link_tree_lookup, then
    // erts_proc_sig_prio_item_deleted and erts_proc_sig_new_unlink_id on BIF_P), OTP-29.1.1.
    #[inline(always)]
    #[allow(clippy::type_complexity)]
    pub(crate) fn links_rootset_mut(
        &mut self,
    ) -> (
        &mut crate::proc_create::LinkTree,
        &mut crate::ProcessHeap,
        &mut AtomicPtr<crate::proc_create::raw::ErtsPSD>,
    ) {
        let p = self.as_ptr();
        // SAFETY: the three members are disjoint MAIN fields of the live process; the handle
        // holds MAIN for `'a` and is borrowed mutably for the results.
        unsafe {
            (
                &mut *Process::links_at(p),
                &mut (*p).heap,
                &mut *Process::psd_at(p),
            )
        }
    }
}

impl Process {
    /// Flush postponed trace messages with MAIN held.
    // Port of erts/emulator/beam/erl_trace.c (erts_flush_trace_messages), OTP-29.1.1.
    pub fn erts_flush_trace_messages(&self, esdp: &crate::ErtsSchedulerData) -> i32 {
        crate::erl_process::erl_trace::flush_trace_messages(self, esdp.as_normal())
    }
}

/// Port of erts/emulator/beam/erl_process.c:12142-12150 (erts_free_proc), OTP-29.1.1.
/// The final reference finishes the process locks, releases a dirty-exited process's heap and
/// then its allocation.
pub(super) fn erts_free_proc(reference: &mut ProcRef) {
    let process = reference.process.as_ptr();
    // SAFETY: ProcRef::drop decremented the last reference and acquired the preceding writes.
    // No thread holds a reference or process lock now, and this path destroys the process once.
    unsafe {
        (*process).erts_proc_lock_fin();
        if p_flags(reference.ptr()) & arinsal_term::pflags::F_DELAYED_DEL_PROC != 0 {
            crate::proc_create::raw::delete_process(process);
        }
    }
    // `erts_free(ERTS_ALC_T_PROC, p)`: delete_process released everything the process owned,
    // so the struct is freed as it is.
    fix_free_payload_at(ErtsAlcType::PROC, process.cast::<u64>());
}

impl Process {
    /// Tear down the prefix fields `alloc_process` or `erts_init_empty_process` set up in
    /// place: `first_ref`, `sig_inq` with its locks, and `sys_task_qs`. erts_free_proc and
    /// erts_cleanup_empty_process call it; dropping the struct leaves the prefix alone.
    ///
    /// # Safety
    /// The process is being freed: no reference to it or lock on it is held, and this runs
    /// once.
    // Port of erts/emulator/beam/erl_process.c:12144 (erts_free_proc: erts_proc_lock_fin) and
    // :13387 (erts_cleanup_empty_process: erts_proc_lock_fin), OTP-29.1.1.
    pub(crate) unsafe fn erts_proc_lock_fin(&mut self) {
        let abi = self.native_abi_mut();
        // What an exit left in `p->sig_inq`, its sender buffers and `p->trace_msg_q`: erts
        // empties them in erts_continue_exit_process (erts_proc_sig_cleanup_queues,
        // erts_proc_sig_queue_flush_and_deinstall_buffers); a process freed before it ran
        // never had any.
        abi.sig_inq
            .get_mut()
            .erts_cleanup_messages::<crate::Event>();
        abi.sig_inq_buffers.free_exclusive::<crate::Event>();
        abi.trace_msg_q.get_mut().cleanup::<crate::Event>();
        // SAFETY: the caller owns the set-up prefix exclusively and drops it once.
        unsafe {
            abi.common
                .tracee
                .first_ref
                .get()
                .cast::<ErtsTracerRefs>()
                .drop_in_place();
        }
        drop(abi.sys_task_qs.get_mut().take());
    }
}

/// A process struct that no process table entry holds: a test or host-side process, or a dirty
/// scheduler's shadow process. `erts_init_empty_process` sets every field up at the struct's
/// final address, the signal in-queue and the process locks of the never-published id
/// `ERTS_INVALID_PID` included, so the struct reads like any process; dropping it is
/// `erts_cleanup_empty_process`. erts keeps such a struct on the stack (erl_init.c `parent`)
/// or in scheduler data (`dirty_shadow_process`), never as an `ERTS_ALC_T_PROC` block, so it
/// is not process memory.
// Port of erts/emulator/beam/erl_process.c:13205 (erts_init_empty_process) and :13373
// (erts_cleanup_empty_process), OTP-29.1.1.
pub struct EmptyProcess(ManuallyDrop<Box<Process>>);

impl ProcPtr {
    /// `p` as `c_p`, for code that holds `ERTS_PROC_LOCK_MAIN` of `p` without a guard of its
    /// own (`esdp->current_process` or `esdp->free_process` of this scheduler, or a
    /// `MainLock` the caller keeps), or that writes the crash dump, which passes process
    /// locks once every managed thread is blocked (`ERTS_IS_CRASH_DUMPING`).
    // Port of erts/emulator/beam/break.c (process_info: `locks = ERTS_PROC_LOCK_MAIN` for
    // `esdp->current_process` / `esdp->free_process`; print_process_info) and
    // erl_process_dump.c (erts_process_memory with ERTS_IS_CRASH_DUMPING), OTP-29.1.1.
    pub(crate) fn with_main_held<R>(self, f: impl FnOnce(&mut CP<'_>) -> R) -> R {
        #[cfg(debug_assertions)]
        assert!(
            crate::erl_crash_dump::erts_is_crash_dumping()
                || self
                    .process()
                    .lc_owns(crate::process_lock::ERTS_PROC_LOCK_MAIN)
        );
        f(&mut CP {
            p: self,
            _locked: PhantomData,
        })
    }
}

impl EmptyProcess {
    /// Let `build` write the fields into a new struct, then set the prefix up in place for
    /// `ERTS_INVALID_PID`.
    // Port of erts/emulator/beam/erl_process.c:13205-13317 (erts_init_empty_process:
    // `p->common.id = ERTS_INVALID_PID`, `p->sig_qs.last = &p->sig_qs.first`,
    // `p->sig_inq.last = &p->sig_inq.first`, erts_proc_lock_init(p)), OTP-29.1.1.
    pub(crate) fn erts_init_empty_process(
        build: impl for<'a> FnOnce(&'a mut MaybeUninit<Process>) -> &'a mut Process,
    ) -> Self {
        let mut slot = Box::<Process>::new_uninit();
        erts_init_empty_process_at(&mut slot, build);
        // SAFETY: `build` returned the struct written into `slot`, and its prefix is set up.
        Self(ManuallyDrop::new(unsafe { slot.assume_init() }))
    }

    /// Give up ownership as the `Process *` a dirty NIF environment binds
    /// (`env->proc = esdp->dirty_shadow_process`).
    pub(crate) fn into_raw(self) -> *mut Process {
        let mut this = ManuallyDrop::new(self);
        std::ptr::from_mut::<Process>(&mut this.0)
    }

    /// `c_p` of the empty process: its owner holds the never-published struct alone, so it
    /// holds every lock of it, as the scheduler holds `esdp->dirty_shadow_process`.
    // Port of erts/emulator/beam/erl_process.c:6032-6040 (init_scheduler_data:
    // erts_init_empty_process(shadow_proc), then used as `c_p` of dirty calls), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn c_p(&mut self) -> crate::CP<'_> {
        crate::CP {
            p: ProcPtr {
                process: NonNull::from(&mut **self.0),
            },
            _locked: PhantomData,
        }
    }

    /// Take back ownership given up by [`Self::into_raw`].
    ///
    /// # Safety
    /// `process` came from `into_raw` and was not taken back before.
    pub(crate) unsafe fn from_raw(process: *mut Process) -> Self {
        // SAFETY: `into_raw` leaked this box without dropping it.
        Self(ManuallyDrop::new(unsafe { Box::from_raw(process) }))
    }
}

impl std::ops::Deref for EmptyProcess {
    type Target = Process;

    #[inline(always)]
    fn deref(&self) -> &Process {
        &self.0
    }
}

impl std::ops::DerefMut for EmptyProcess {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Process {
        &mut self.0
    }
}

impl Drop for EmptyProcess {
    // Port of erts/emulator/beam/erl_process.c:13373 (erts_cleanup_empty_process), OTP-29.1.1.
    fn drop(&mut self) {
        // SAFETY: the struct `erts_init_empty_process` set up is owned here alone; it is never
        // in the process table, so no reference or lock on it outlives this value. The locks
        // are finished first, then the struct goes, once each.
        unsafe {
            self.0.erts_proc_lock_fin();
            ManuallyDrop::drop(&mut self.0);
        }
    }
}

/// `erts_init_empty_process(p)` on a struct embedded in another allocation, at its final
/// address: `build` writes the fields into `slot`, then the prefix is set up in place for
/// `ERTS_INVALID_PID`.
// Port of erts/emulator/beam/erl_process.c:13205-13317 (erts_init_empty_process), OTP-29.1.1.
pub(crate) fn erts_init_empty_process_at(
    slot: &mut MaybeUninit<Process>,
    build: impl for<'a> FnOnce(&'a mut MaybeUninit<Process>) -> &'a mut Process,
) -> &mut Process {
    let task = build(slot);
    let abi = task.native_abi_mut();
    // `p->common.id = ERTS_INVALID_PID`, read by `ERTS_PID2PIXLOCK` in the lock functions.
    *abi.common.id.get_mut() = arinsal_term::ptab::INVALID_PID.tagged_word();
    init_sig_inq(abi);
    // `erts_proc_lock_init(p); erts_proc_unlock(p, ERTS_PROC_LOCKS_ALL);`
    flags::erts_proc_unlock(task.native_abi(), crate::process_lock::ERTS_PROC_LOCKS_ALL);
    task.init_in_place();
    task
}

/// `erts_cleanup_empty_process(p)` before the allocation embedding `p` is freed: the
/// locks are finished, then the struct is dropped.
///
/// # Safety
/// `p` was set up by [`erts_init_empty_process_at`] and is never in the process table; no
/// reference to it or lock on it outlives this call, which runs once.
// Port of erts/emulator/beam/erl_process.c:13373 (erts_cleanup_empty_process), OTP-29.1.1.
pub(crate) unsafe fn erts_cleanup_empty_process_at(p: *mut Process) {
    // SAFETY: the caller owns the set-up struct exclusively and tears it down once.
    unsafe {
        (*p).erts_proc_lock_fin();
        p.drop_in_place();
    }
}

/// `erts_atomic_init_nob(&proc->sig_inq_buffers, NULL)` and `erts_proc_lock_init(proc)` (all
/// locks locked), then `p->sig_inq.last =
/// &p->sig_inq.first` at the struct's final address.
// Port of erts/emulator/beam/erl_process.c:12159 (early_init_process_struct) and
// erl_create_process (`p->sig_inq.last = &p->sig_inq.first`), OTP-29.1.1.
fn init_sig_inq(abi: &mut NativeAbi) {
    abi.sig_inq_buffers = BufferArraySlot::new();
    abi.lock = arinsal_term::erl_process_lock::ErtsProcLock::new();
    abi.sig_inq.get_mut().init();
}

/// Read `p->flags` while MAIN is held or when the last reference owns the allocation.
// Port of erts/emulator/beam/erl_process.h (`Process.flags`), OTP-29.1.1.
#[inline(always)]
pub(crate) fn p_flags(p: ProcPtr) -> u32 {
    let word = p
        .task_ptr()
        .cast::<u8>()
        .wrapping_add(crate::Process::P_FLAGS_OFFSET)
        .cast::<u32>();
    // SAFETY: `p->flags` is an aligned word of the process struct, and the calling scheduler
    // holds MAIN or owns the allocation after its final reference.
    unsafe { word.read() }
}

// Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw), OTP-29.1.1.
/// Index the process table directly, test the slot, and compare `common.id` before borrowing.
#[inline(always)]
pub(crate) fn with_slot_managed_word<R>(
    base: usize,
    pix: usize,
    id: u64,
    f: impl FnOnce(&ProcRef) -> R,
) -> Option<R> {
    let slot = (base as *const u8)
        .wrapping_add(pix * std::mem::size_of::<AtomicPtr<()>>())
        .cast::<AtomicPtr<()>>();
    // SAFETY: `erts_proc().process_slots` points into its owned, contiguous pointer table;
    // `pix` is masked by the table's `pix_mask`, and thread progress keeps the table and slot
    // allocation alive for this managed lookup.
    let raw = unsafe { &*slot }.load(Ordering::Acquire);
    if raw.is_null() {
        return None;
    }
    // `proc->common.id != pid`: read through the common header, so the static invalid
    // process fails the compare before a reference to the complete Process is formed.
    // SAFETY: a non-null slot holds a process or the invalid element, both starting with an
    // `ErtsPTabElementCommon`, inside the thread-progress interval that retains them.
    if unsafe { &*raw.cast::<arinsal_term::ptab::ErtsPTabElementCommon>() }
        .id
        .load(Ordering::Relaxed)
        != id
    {
        return None;
    }
    // SAFETY: a managed scheduler lookup is inside the thread-progress interval that retains
    // the slot's process reference until after this call.
    unsafe { ProcRef::with_borrowed(raw, |process| Some(f(process))) }
}

/// Lock the main lock of a task reached through its `Process *` address.
// Port of erts/emulator/beam/erl_process_lock.c (erts_proc_lock with ERTS_PROC_LOCK_MAIN), OTP-29.1.1.
///
/// # Safety
///
/// `task` is the address of the initialized task at offset zero of a live process block. The
/// caller holds no main lock for it, and the process block remains allocated until `f` returns.
pub unsafe fn with_task_main_lock<R>(
    task: *mut crate::Process,
    f: impl FnOnce(*mut crate::Process) -> R,
) -> R {
    // SAFETY: the caller guarantees `task` is a live process block.
    let process = unsafe { &*task };
    let _main = process.lock_main();
    f(task)
}

/// `p->common.id`: the tagged pid word at `Process::COMMON_ID_OFFSET` from `c_p`, which is the
/// start of the process struct.
///
/// Port of erts/emulator/beam/erl_ptab.h (`ErtsPTabElementCommon.id`, read by
/// erts_ptab_pix2intptr_* lookups without the process lock), OTP-29.1.1.
pub(crate) fn common_id(process: &Process) -> u64 {
    let id = std::ptr::from_ref(process)
        .cast::<u8>()
        .wrapping_add(crate::Process::COMMON_ID_OFFSET)
        .cast::<u64>();
    // SAFETY: the task is the first member of the process struct (asserted above) and was
    // written before the process became reachable (a `Process` reference exists only for
    // a published or an initializing block); `early_init_process_struct` checked that the task's `u64`
    // field sits at `COMMON_ID_OFFSET` and wrote it once before publication, after which no
    // one writes it, so this read races with no write.
    unsafe { id.read() }
}

/// `p->current` and `p->i`: the task's two code-location words at `Process::CURRENT_OFFSET` and
/// `Process::CODE_I_OFFSET` from `c_p`, read by another thread without the main lock. A task without
/// either word reads zero.
///
/// Port of erts/emulator/beam/erl_trace.c:2357 (profile_runnable_proc: "We possibly don't have
/// the MAIN_LOCK for the process p here. We assume that we can read from p->current and p->i
/// atomically"), OTP-29.1.1.
pub(crate) fn code_location(process: &Process) -> (usize, usize) {
    let read = |offset: usize| {
        let word = std::ptr::from_ref(process)
            .cast::<u8>()
            .wrapping_add(offset)
            .cast::<usize>()
            .cast_mut();
        // SAFETY: the task is the first member of the process struct (asserted above) and its
        // implementation declares a pointer-sized, pointer-aligned word at the offset, written
        // in place before publication. The running thread rewrites it with plain stores, the
        // way erts' `p->current` and `p->i` are; the read is one aligned word, so it sees an
        // old or a new value, which is what erts assumes.
        unsafe {
            std::sync::atomic::AtomicUsize::from_ptr(word)
                .load(std::sync::atomic::Ordering::Relaxed)
        }
    };
    (
        read(crate::Process::CURRENT_OFFSET),
        read(crate::Process::CODE_I_OFFSET),
    )
}

/// `p->psd`, reached without the main lock (erts reads `p->psd` with
/// `erts_atomic_read_nob` under whatever lock the slot needs).
///
/// Port of erts/emulator/beam/erl_process.h:2307-2325 (erts_psd_get: `p->psd`), OTP-29.1.1.
pub(crate) fn psd(
    process: &Process,
) -> Option<&std::sync::atomic::AtomicPtr<crate::erl_process_psd::ErtsPSD>> {
    Some(&process.heap.abi.psd)
}

/// `Process.common.tracee.first_ref`. Any process lock protects a read, and all protect a write.
#[repr(transparent)]
pub(crate) struct TraceeCell<C>(std::cell::UnsafeCell<C>);

// SAFETY: readers hold a process lock; structural writers hold them all. Concurrent writes to
// the return-to mark use the atomic flag word of the reference.
unsafe impl<C: Send + Sync> Sync for TraceeCell<C> {}

impl<C> TraceeCell<C> {
    /// The caller must hold a process lock and prevent structural writes until `read` returns.
    pub(crate) unsafe fn read<R>(&self, read: impl FnOnce(&C) -> R) -> R {
        // SAFETY: the caller holds a lock that excludes writers for the duration of the read.
        read(unsafe { &*self.0.get() })
    }

    /// The caller must hold all process locks and prevent other borrows until `write` returns.
    pub(crate) unsafe fn write<R>(&self, write: impl FnOnce(&mut C) -> R) -> R {
        // SAFETY: the caller holds all locks and does not expose a competing borrow.
        write(unsafe { &mut *self.0.get() })
    }
}

fn tracee_at(native: *const NativeAbi) -> *const TraceeCell<ErtsTracerRefs> {
    // SAFETY: the live ABI slot holds a nullable tracer-list head. `ErtsTracerRefs` and
    // `TraceeCell` are transparent over that pointer and preserve its layout.
    unsafe { &raw const (*native).common.tracee.first_ref }.cast()
}

fn snapshot_tracee(tracee: &TraceeCell<ErtsTracerRefs>) -> ErtsTracerRefOwners {
    // SAFETY: callers hold TRACE, which excludes structural writers. Snapshots own their data.
    unsafe {
        tracee.read(|refs| {
            refs.iter()
                .filter_map(|reference| Some(reference.snapshot(reference.session.reference()?)))
                .collect()
        })
    }
}

impl Process {
    /// `p->sys_task_qs`, under STATUS.
    // Port of erts/emulator/beam/erl_process.h (`Process.sys_task_qs`, ERTS_PROC_LOCK_STATUS),
    // OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn sys_task_qs<'s>(&self, status: &'s mut StatusLock<'_>) -> &'s mut ProcSysTaskQs {
        status.check_owner(self);
        // SAFETY: `status` holds this process's STATUS bit, which protects the field; the guard
        // is mutably borrowed for `'s`.
        unsafe { &mut *(*self.native_abi_ptr()).sys_task_qs.get() }
    }

    /// `p->bif_timers`, under BTM.
    // Port of erts/emulator/beam/erl_process.h (`Process.bif_timers`, ERTS_PROC_LOCK_BTM),
    // OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn bif_timers<'s>(
        &self,
        btm: &'s mut BtmLock<'_>,
    ) -> crate::erl_process::BifTimerTree<'s> {
        self.btm_fields(btm).0
    }

    /// `p->bif_timers` and `p->paused_bif_timers`, the two plain fields `btm` (the
    /// `ERTS_PROC_LOCK_BTM` bit of this process) protects.
    // Port of erts/emulator/beam/erl_process.h (`Process.bif_timers`, `Process.paused_bif_timers`,
    // both under ERTS_PROC_LOCK_BTM), OTP-29.1.1.
    pub(crate) fn btm_fields<'s>(
        &self,
        btm: &'s mut BtmLock<'_>,
    ) -> (
        crate::erl_process::BifTimerTree<'s>,
        crate::erl_process::PausedBifTimersPtr<'s>,
    ) {
        btm.check_owner(self);
        let abi = self.native_abi_ptr();
        // SAFETY: `btm` holds this process's BTM lock bit, which protects both words; they are
        // disjoint, and the guard is mutably borrowed for `'s`.
        unsafe {
            (
                crate::erl_process::BifTimerTree::new(&mut *(*abi).bif_timers.get()),
                crate::erl_process::PausedBifTimersPtr::new(&mut *(*abi).paused_bif_timers.get()),
            )
        }
    }

    /// `p->paused_bif_timers` read by the exiting process, which needs no BTM: see
    /// `continue_exit_timers`.
    pub(crate) fn paused_bif_timers_ptr(&self) -> *mut *mut ErtsPausedBifTimers {
        self.native_abi().paused_bif_timers.get()
    }

    /// `p->bif_timers` of a process past the point where any other thread may take its BTM:
    /// see `continue_exit_timers`.
    pub(crate) fn bif_timers_ptr(&self) -> *mut *mut ErtsBifTimers {
        self.native_abi().bif_timers.get()
    }

    /// `erts_proc_lock(p, ERTS_PROC_LOCK_STATUS)`.
    pub fn lock_status(&self) -> StatusLock<'_> {
        ErtsProcLockGuard::lock(self.native_abi())
    }

    /// `p->common.tracee.first_ref` as the list owned by this process.
    pub(crate) fn tracee(&self) -> &TraceeCell<ErtsTracerRefs> {
        // SAFETY: this process owns the ABI slot and keeps it alive for the borrow.
        unsafe { &*tracee_at(self.native_abi_ptr()) }
    }

    /// `p->trace_msg_q`, under TRACE.
    // Port of erts/emulator/beam/erl_process.h (`Process.trace_msg_q`, ERTS_PROC_LOCK_TRACE),
    // OTP-29.1.1.
    pub(crate) fn trace_msg_q<'s>(
        &self,
        trace: &'s mut TraceLock<'_>,
    ) -> &'s mut TraceMessageQueues {
        trace.check_owner(self);
        // SAFETY: `trace` holds this process's TRACE bit, which protects the word; the guard is
        // mutably borrowed for `'s`. `TraceMessageQueues` is the nullable chain pointer.
        unsafe { &mut *(*self.native_abi_ptr()).trace_msg_q.get() }
    }

    /// `erts_proc_lock(p, ERTS_PROC_LOCK_TRACE)` for `p->trace_msg_q`.
    pub(crate) fn lock_trace(&self) -> TraceLock<'_> {
        ErtsProcLockGuard::lock(self.native_abi())
    }

    /// `erts_proc_lock(p, ERTS_PROC_LOCK_BTM)` for `p->bif_timers` and `p->paused_bif_timers`.
    #[inline(always)]
    pub(crate) fn lock_btm(&self) -> BtmLock<'_> {
        ErtsProcLockGuard::lock(self.native_abi())
    }

    /// `erts_proc_unlock(p, locks)` of minor bits the creator has held since `erts_proc_lock_init`.
    // Port of erts/emulator/beam/erl_process.c:12814, 12882, 12895, 13006 and 13059
    // (erl_create_process: `erts_proc_unlock(p, ...)` of the minor locks), OTP-29.1.1.
    pub(crate) fn unlock_creator_locks(&self, locks: ErtsProcLocks) {
        debug_assert_eq!(locks & !crate::process_lock::ERTS_PROC_LOCKS_ALL_MINOR, 0);
        if locks == 0 {
            return;
        }
        let p = self.native_abi();
        #[cfg(debug_assertions)]
        for bit in (0..ErtsProcLocks::BITS).map(|bit| 1 << bit) {
            if locks & bit != 0 {
                lc_record_unlock(p, bit);
            }
        }
        flags::erts_proc_unlock(p, locks);
    }

    /// Whether this thread holds the lock bits `locks` of this process, as in
    /// `erts_proc_lc_my_proc_locks`.
    #[cfg(debug_assertions)]
    pub(crate) fn lc_owns(&self, locks: ErtsProcLocks) -> bool {
        use crate::process_lock::ERTS_PROC_LOCK_MAX_BIT;
        let p = self.native_abi();
        let held = crate::erl_lock_check::erts_lc_have_locks::<
            { ERTS_PROC_LOCK_MAX_BIT as usize + 1 },
        >(std::array::from_fn(|index| lc_process_lock(p, 1 << index)));
        held.into_iter()
            .enumerate()
            .all(|(index, held)| locks & (1 << index) == 0 || held)
    }

    pub(crate) fn snapshot_tracee(&self) -> ErtsTracerRefOwners {
        let _trace = self.lock_trace();
        snapshot_tracee(self.tracee())
    }

    /// Read the process's live tracer refs under MAIN.
    ///
    /// # Safety
    /// The process must hold MAIN on this thread. `read` must keep it held and
    /// must not change the tracee list or take a mutable reference to any of its refs.
    pub unsafe fn erts_read_tracee<R>(&self, read: impl FnOnce(&crate::ErtsTracerRefs) -> R) -> R {
        // SAFETY: MAIN remains held and the callback only reads the list.
        unsafe { self.tracee().read(read) }
    }

    /// `c_p->sig_qs.cont == NULL`, read with MAIN held.
    // Port of erts/emulator/beam/erl_process.c:14836 (erts_try_lock_sig_free_proc), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn sig_qs_cont_is_empty(&self, main: &MainLock<'_>) -> bool {
        main.check_owner(self);
        self.heap.abi.sig_qs.cont == 0
    }

    // Port of erts/emulator/beam/erl_process.c:9726-9735 (erts_schedule), OTP-29.1.1.
    #[inline]
    pub(crate) fn schedule_out_locks(&self) {
        use crate::process_lock::ERTS_PROC_LOCKS_SCHEDULE_OUT;
        let p = self.native_abi();
        flags::erts_proc_lock(p, ERTS_PROC_LOCKS_SCHEDULE_OUT);
        // SAFETY: TRACE protects the queue and this borrow ends before any lock release.
        if !unsafe { &*(*self.native_abi_ptr()).trace_msg_q.get() }.is_empty() {
            flags::erts_proc_unlock(p, ERTS_PROC_LOCKS_SCHEDULE_OUT);
            crate::erl_process::erl_trace::schedule_flush_trace_messages(self, true);
            flags::erts_proc_lock(p, ERTS_PROC_LOCKS_SCHEDULE_OUT);
        }
        #[cfg(debug_assertions)]
        {
            lc_record_lock(p, crate::process_lock::ERTS_PROC_LOCK_STATUS);
            lc_record_lock(p, crate::process_lock::ERTS_PROC_LOCK_TRACE);
        }
    }

    // Port of erts/emulator/beam/erl_process.c:9756 (erts_schedule), OTP-29.1.1.
    #[inline]
    pub(crate) fn unlock_schedule_out(&self, main: MainLock<'_>) {
        use crate::process_lock::ERTS_PROC_LOCKS_SCHEDULE_OUT;
        #[cfg(debug_assertions)]
        {
            let p = self.native_abi();
            lc_record_unlock(p, crate::process_lock::ERTS_PROC_LOCK_TRACE);
            lc_record_unlock(p, crate::process_lock::ERTS_PROC_LOCK_STATUS);
        }
        let locks = main.into_unlocked_by_caller() | ERTS_PROC_LOCKS_SCHEDULE_OUT;
        flags::erts_proc_unlock(self.native_abi(), locks);
    }

    // Port of erts/emulator/beam/erl_trace.c:3792 (erts_sum_all_trace_flags), OTP-29.1.1.
    pub(crate) fn change_tracee_locked<R>(
        &self,
        sensitive: u32,
        change: impl FnOnce(&mut crate::ErtsTracerRefs) -> R,
    ) -> R {
        #[cfg(debug_assertions)]
        assert!(self.lc_owns(
            crate::process_lock::ERTS_PROC_LOCK_MAIN | crate::process_lock::ERTS_PROC_LOCK_TRACE
        ));
        // The caller holds ALL, including TRACE. Reentering a tracee writer would have to
        // take those locks again. The callback has exclusive access to the list.
        {
            self.write_tracee(|refs| {
                let result = change(refs);
                let sensitive = self.trace_flags_word().load(Ordering::Relaxed) & sensitive;
                refs.retain(|reference| reference.flags() != u64::from(sensitive));
                let flags = refs
                    .iter()
                    .fold(0, |all, reference| all | reference.flags());
                self.trace_flags_word().store(
                    if sensitive != 0 {
                        sensitive
                    } else {
                        flags as u32
                    },
                    Ordering::Release,
                );
                result
            })
        }
    }

    // Port of erts/emulator/beam/bif.c:2173 (process_flag_2, sensitive), OTP-29.1.1.
    pub(crate) fn set_tracee_sensitive_locked(&self, on: bool, sensitive: u32) {
        #[cfg(debug_assertions)]
        assert!(self.lc_owns(
            crate::process_lock::ERTS_PROC_LOCK_MAIN | crate::process_lock::ERTS_PROC_LOCK_TRACE
        ));
        // The caller holds ALL and the callback does not reenter tracee access.
        {
            self.write_tracee(|refs| {
                let mut flags = 0;
                for reference in refs.iter() {
                    reference.set_mark(sensitive, on);
                    flags |= reference.flags() as u32;
                }
                self.trace_flags_word()
                    .store(if on { sensitive } else { flags }, Ordering::Release);
            });
        }
    }
}

/// Record that this thread took lock bit `bit` of process `p`.
// Port of erts/emulator/beam/erl_process_lock.c (erts_proc_lc_trylock), OTP-29.1.1.
#[cfg(debug_assertions)]
fn lc_record_lock(p: &NativeAbi, bit: ErtsProcLocks) {
    crate::erl_lock_check::erts_lc_lock(lc_process_lock(p, bit));
}

// Port of erts/emulator/beam/erl_process_lock.c (erts_proc_lc_unlock), OTP-29.1.1.
#[cfg(debug_assertions)]
fn lc_record_unlock(p: &NativeAbi, bit: ErtsProcLocks) {
    crate::erl_lock_check::erts_lc_unlock(
        lc_process_lock(p, bit),
        "process lock is held by this thread",
    );
}

// Port of erts/emulator/beam/erl_process_lock.c (erts_proc_lc_my_proc_locks), OTP-29.1.1.
#[cfg(debug_assertions)]
fn lc_is_owned(p: &NativeAbi, bit: ErtsProcLocks) -> bool {
    crate::erl_lock_check::erts_lc_have_locks([lc_process_lock(p, bit)])[0]
}

// Port of erts/emulator/beam/erl_process_lock.c (ERTS_LC_LOCK_INIT for proc locks), OTP-29.1.1.
#[cfg(debug_assertions)]
fn lc_process_lock(p: &NativeAbi, bit: ErtsProcLocks) -> crate::erl_lock_check::ErtsLcLock {
    crate::erl_lock_check::ErtsLcLock::process(bit, p.common.id.load(Ordering::Relaxed))
}

impl Process {
    /// `erts_proc_lock(p, locks)` for a caller that keeps the lock mask.
    // Port of erts/emulator/beam/erl_process_lock.h (erts_proc_lock), OTP-29.1.1.
    pub(crate) fn erts_proc_lock(&self, locks: ErtsProcLocks) {
        let p = self.native_abi();
        flags::erts_proc_lock(p, locks);
        #[cfg(debug_assertions)]
        for bit in 0..=flags::ERTS_PROC_LOCK_MAX_BIT {
            let lock = 1 << bit;
            if lock & locks != 0 {
                lc_record_lock(p, lock);
            }
        }
    }

    /// `erts_proc_raw_trylock__(p, locks)` acquires the requested bits together.
    // Port of erts/emulator/beam/erl_process_lock.h (erts_proc_raw_trylock__), OTP-29.1.1.
    pub(crate) fn erts_proc_trylock(&self, locks: ErtsProcLocks) -> bool {
        let p = self.native_abi();
        if !flags::erts_proc_trylock(p, locks) {
            return false;
        }
        #[cfg(debug_assertions)]
        for bit in 0..=flags::ERTS_PROC_LOCK_MAX_BIT {
            let lock = 1 << bit;
            if lock & locks != 0 {
                lc_record_lock(p, lock);
            }
        }
        true
    }

    /// `erts_proc_unlock(p, locks)` for a caller holding the lock mask.
    // Port of erts/emulator/beam/erl_process_lock.h (erts_proc_unlock), OTP-29.1.1.
    pub(crate) fn erts_proc_unlock(&self, locks: ErtsProcLocks) {
        let p = self.native_abi();
        #[cfg(debug_assertions)]
        for bit in (0..=flags::ERTS_PROC_LOCK_MAX_BIT).rev() {
            let lock = 1 << bit;
            if lock & locks != 0 {
                lc_record_unlock(p, lock);
            }
        }
        flags::erts_proc_unlock(p, locks);
    }
}

/// A held lock bit `BIT` (one `ERTS_PROC_LOCK_*`) of one process: `erts_proc_lock(p, BIT)`.
/// The data the bit protects are plain fields of the process, which accessors of `Process`
/// reach mutably given the guard, as erts code holding the bit reads and writes `p->field`.
// Port of erts/emulator/beam/erl_process_lock.h (`erts_proc_lock_t` with one bit per lock,
// erts_proc_lock / erts_proc_unlock), OTP-29.1.1.
#[must_use = "the lock bit is released when the guard drops"]
pub struct ErtsProcLockGuard<'p, const BIT: ErtsProcLocks> {
    /// The process whose `p->lock` bit is held.
    p: &'p NativeAbi,
    _thread: PhantomData<*mut ()>,
}

/// `ERTS_PROC_LOCK_MAIN` held: the plain fields of `c_p`, through [`crate::CP::new`].
pub type MainLock<'p> = ErtsProcLockGuard<'p, { crate::process_lock::ERTS_PROC_LOCK_MAIN }>;
/// `ERTS_PROC_LOCK_MSGQ` held: `p->sig_inq` (the outer signal queue).
pub type MsgqLock<'p> = ErtsProcLockGuard<'p, { crate::process_lock::ERTS_PROC_LOCK_MSGQ }>;
/// `ERTS_PROC_LOCK_STATUS` held: `p->sys_task_qs`, `p->rcount`.
pub type StatusLock<'p> = ErtsProcLockGuard<'p, { crate::process_lock::ERTS_PROC_LOCK_STATUS }>;
/// `ERTS_PROC_LOCK_BTM` held: `p->bif_timers`, `p->paused_bif_timers`.
pub type BtmLock<'p> = ErtsProcLockGuard<'p, { crate::process_lock::ERTS_PROC_LOCK_BTM }>;
/// `ERTS_PROC_LOCK_TRACE` held: `p->trace_msg_q`.
pub type TraceLock<'p> = ErtsProcLockGuard<'p, { crate::process_lock::ERTS_PROC_LOCK_TRACE }>;

impl<'p, const BIT: ErtsProcLocks> ErtsProcLockGuard<'p, BIT> {
    /// `erts_proc_lock(p, BIT)`.
    #[inline(always)]
    pub(crate) fn lock(p: &'p NativeAbi) -> Self {
        flags::erts_proc_lock(p, BIT);
        Self::locked(p)
    }

    /// `erts_proc_trylock(p, BIT)`.
    #[inline(always)]
    pub(crate) fn try_lock(p: &'p NativeAbi) -> Option<Self> {
        flags::erts_proc_trylock(p, BIT).then(|| Self::locked(p))
    }

    /// Keep `BIT` held after this guard ends, on this thread: `erts_schedule` returns the
    /// process with MAIN held, a receive keeps MSGQ across the JIT's loop.
    #[inline(always)]
    pub(crate) fn keep_locked(self) -> HeldLock<BIT> {
        let p = std::ptr::from_ref(self.p);
        std::mem::forget(self);
        HeldLock { p }
    }

    /// The guard of `BIT` of `p`, which `held` (from [`Self::keep_locked`] on the same
    /// process) proves this thread holds.
    #[inline(always)]
    pub(crate) fn resume(p: &'p NativeAbi, held: HeldLock<BIT>) -> Self {
        assert!(
            std::ptr::eq(held.p, p),
            "a kept process lock resumes on its own process"
        );
        debug_assert_eq!(p.lock.flags_read() & BIT, BIT);
        Self {
            p,
            _thread: PhantomData,
        }
    }

    /// The guard of `BIT`, which the caller just took together with other locks of the same
    /// process in one `erts_proc_lock(p, locks)` / `erts_proc_trylock`.
    #[inline(always)]
    pub(crate) fn locked(p: &'p NativeAbi) -> Self {
        const { assert!(BIT.count_ones() == 1) };
        debug_assert_eq!(p.lock.flags_read() & BIT, BIT);
        #[cfg(debug_assertions)]
        lc_record_lock(p, BIT);
        Self {
            p,
            _thread: PhantomData,
        }
    }

    /// Guard a process lock this thread already holds.
    pub(crate) fn from_held(p: &'p NativeAbi) -> Self {
        #[cfg(debug_assertions)]
        assert!(lc_is_owned(p, BIT));
        Self {
            p,
            _thread: PhantomData,
        }
    }

    /// End this guard without unlocking: the caller releases `BIT` together with other locks
    /// of the same process in one `erts_proc_unlock(p, locks)`; returns `BIT`.
    #[inline(always)]
    pub(crate) fn into_unlocked_by_caller(self) -> ErtsProcLocks {
        #[cfg(debug_assertions)]
        lc_record_unlock(self.p, BIT);
        std::mem::forget(self);
        BIT
    }

    /// `erts_proc_unlock(p, BIT)` of a bit [`Self::keep_locked`] kept held on this thread
    /// across a boundary no guard or token spans (the receive's MSGQ across generated code).
    pub(crate) fn unlock_kept(p: &NativeAbi) {
        #[cfg(debug_assertions)]
        lc_record_unlock(p, BIT);
        flags::erts_proc_unlock(p, BIT);
    }

    /// `erts_proc_unlock(c_p, BIT)` inside erts_proc_safelock, of a bit `c_p` holds without a
    /// guard here; [`Self::safelock_relock`] retakes it.
    // Port of erts/emulator/beam/erl_process_lock.c:690-711 (proc_safelock), OTP-29.1.1.
    pub(crate) fn safelock_unlock(p: &NativeAbi) {
        #[cfg(debug_assertions)]
        lc_record_unlock(p, BIT);
        flags::erts_proc_unlock(p, BIT);
    }

    /// `erts_proc_lock(c_p, BIT)` inside erts_proc_safelock.
    pub(crate) fn safelock_relock(p: &NativeAbi) {
        flags::erts_proc_lock(p, BIT);
        #[cfg(debug_assertions)]
        lc_record_lock(p, BIT);
    }

    /// Whether the guard holds a lock bit of `p`.
    #[inline(always)]
    pub(crate) fn is_of(&self, p: &NativeAbi) -> bool {
        std::ptr::eq(self.p, p)
    }

    /// Assert that the guard holds a lock bit of `p`.
    #[inline(always)]
    pub(crate) fn check_owner(&self, p: &Process) {
        debug_assert!(std::ptr::eq(self.p, p.native_abi()));
    }
}

impl<const BIT: ErtsProcLocks> Drop for ErtsProcLockGuard<'_, BIT> {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        lc_record_unlock(self.p, BIT);
        flags::erts_proc_unlock(self.p, BIT);
    }
}

/// A process lock bit held past its guard: `erts_schedule` returns the process with
/// `ERTS_PROC_LOCK_MAIN` held, `process_main` runs the slice under it, and the next
/// `erts_schedule` releases it. Not `Send` (the raw pointer), so the lock is resumed on the
/// thread that holds it; dropping it without [`ErtsProcLockGuard::resume`] leaves the lock held.
///
/// Port of erts/emulator/beam/erl_process.c:9607 (erts_schedule takes `p` and returns the next
/// process with ERTS_PROC_LOCK_MAIN held), OTP-29.1.1.
#[must_use = "the lock stays held until it is resumed"]
pub(crate) struct HeldLock<const BIT: ErtsProcLocks> {
    p: *const NativeAbi,
}

/// MAIN held past its guard.
pub(crate) type HeldMainLock = HeldLock<{ crate::process_lock::ERTS_PROC_LOCK_MAIN }>;

/// `esdp->current_process` of a normal scheduler, or `esdp->free_process` when it finished or
/// yielded its exit, with the main lock its slice keeps: the `p` a C call of `erts_schedule`
/// passes (the generated process_main carries only the `Process *` from one call to the
/// next). Asserts that `p` is that process.
// Port of erts/emulator/beam/erl_process.c:9673 (erts_schedule: `ASSERT(esdp->current_process
// == p || esdp->free_process == p)` with ERTS_PROC_LOCK_MAIN held), OTP-29.1.1.
pub(crate) fn current_process_held(
    esdp: &crate::ErtsSchedulerData,
    p: *mut crate::Process,
) -> (crate::ProcPtr, HeldMainLock) {
    debug_assert!(
        !esdp.sched_type.is_dirty(),
        "erts_schedule: a normal scheduler"
    );
    let current = esdp
        .current_process()
        .or_else(|| esdp.free_process())
        .expect("erts_schedule: p is esdp->current_process or esdp->free_process");
    debug_assert!(
        std::ptr::eq(current.task_ptr(), p),
        "erts_schedule: p is esdp->current_process or esdp->free_process"
    );
    // `esdp` is the scheduler data of the calling thread (a reference to it cannot leave the
    // thread: it is not `Sync`). On a normal scheduler `current_process` is set just before the
    // schedule-in takes the main lock and cleared just before the schedule-out releases it, both
    // on this thread, so the lock is held here.
    let held = HeldMainLock {
        p: std::ptr::from_ref(current.native_abi()),
    };
    (current, held)
}

/// `erts_proc_dec_refc` as the later op of ERTS_CONTINUE_EXIT_DONE: drop the reference the
/// process table held until the ptab delete, after thread progress.
///
/// Port of erts/emulator/beam/erl_process.c:14762-14766 (erts_continue_exit_process:
/// `erts_schedule_thr_prgr_later_cleanup_op(erts_proc_dec_refc, &p->common, ...)`),
/// OTP-29.1.1.
pub(crate) fn release_process(data: *mut ()) {
    // SAFETY: `data` is the process address of the table slot's reference, which the ptab
    // delete left with the process and erts_proc_exit_free hands over once; this later op
    // runs once, after every managed thread passed a progress point.
    drop(unsafe { super::ProcRef::from_raw(data) });
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use super::MainLock;
    use crate::process_lock::ERTS_PROC_LOCK_MAIN as MAIN;
    use similar_asserts::assert_eq;

    #[test]
    fn pid2proc_safelock_rejects_another_threads_main_lock() {
        crate::boot::test_scheduler_unstarted(1);
        let heap = arinsal_term::ProcessHeap::empty_process();
        let word = &heap.abi;
        crate::process_lock::flags::erts_proc_unlock(
            word,
            crate::process_lock::ERTS_PROC_LOCKS_ALL,
        );
        let guard = MainLock::lock(word);
        assert!(super::lc_is_owned(word, MAIN));
        std::thread::scope(|scope| {
            let attempted_unlock = scope.spawn(|| {
                assert!(!super::lc_is_owned(word, MAIN));
                MainLock::safelock_unlock(word);
            });
            let panic = attempted_unlock
                .join()
                .expect_err("the caller owns no lock");
            assert_eq!(
                panic.downcast_ref::<String>().map(String::as_str),
                Some("process lock is held by this thread")
            );
        });
        assert!(super::lc_is_owned(word, MAIN));
        assert!(MainLock::try_lock(word).is_none());
        drop(guard);
        assert!(!super::lc_is_owned(word, MAIN));
    }
}
