// Port of erts/emulator/beam/erl_process.c (erts_schedule), OTP-29.1.1.
use super::{CP, ErasedProcPtr, ProcPtr, ProcRef, SignalProbe, TaskCell};
use crate::erl_process::{
    ErtsTracerRefOwners, ErtsTracerRefs, Event, Incoming, ProcBtm, ProcStatus, Process,
    SignalMessage, Task, TraceMessageQueues,
};
use crate::process_lock::ErtsProcLocks;
use crate::process_lock::flags::{self, ErtsProcLock};
use arinsal_alloc::typed::{ErtsAlcType, fix_alloc_payload_at, fix_free_payload_at};
use arinsal_term::{ErtsCodeMfa, NativeAbi};
use std::any::TypeId;
#[cfg(debug_assertions)]
use std::cell::RefCell;
use std::marker::PhantomData;
use std::mem::{ManuallyDrop, MaybeUninit};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};

impl<T: Task> Process<T> {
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
        unsafe { &(*self.native_abi_ptr()).timer }
    }

    /// `ets:give_away/3` and `give_away_to_heir` mark the recipient under its MAIN lock.
    // Port of erts/emulator/beam/erl_db.c (ets_give_away_3, give_away_to_heir), OTP-29.1.1.
    pub(crate) fn set_using_db(&self) {
        #[cfg(debug_assertions)]
        assert!(self.cell.is_owned());
        // SAFETY: the recipient holds MAIN and its task is initialized.
        unsafe { (*self.native_abi_ptr().cast_mut()).flags |= arinsal_term::pflags::F_USING_DB };
    }

    /// `p->common.refc.atmc`, at its erts offset in the native prefix.
    // Port of erts/emulator/beam/erl_ptab.h (ErtsPTabElementCommon.refc), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn refc(&self) -> &AtomicUsize {
        // SAFETY: a `Process<T>` reference exists only after its prefix was written; the count
        // is atomic and the prefix is `!Unpin`, so no `&mut` to the process excludes this read.
        unsafe { &(*self.native_abi_ptr()).refc }
    }

    /// `p->common.tracee.all_trace_flags` (`ERTS_P_ALL_TRACE_FLAGS`), at its erts offset in the
    /// native prefix.
    // Port of erts/emulator/beam/erl_ptab.h (ErtsTracee.all_trace_flags), OTP-29.1.1.
    #[inline(always)]
    pub fn trace_flags_word(&self) -> &AtomicU32 {
        // SAFETY: the initialized task contains its native prefix at the checked offset.
        unsafe { &(*self.native_abi_ptr()).all_trace_flags }
    }

    /// `p->common.u.alive.started_interval`: the process table interval at creation.
    // Port of erts/emulator/beam/erl_ptab.c (erts_ptab_new_element), OTP-29.1.1.
    #[inline(always)]
    pub fn started_interval(&self) -> u64 {
        // SAFETY: u.alive.started_interval and u.release.later are both atomic u64s
        // at the first word of the union. Table readers may race with publication of the
        // release operation after removing the slot, as in erts_db.c (set_heir).
        unsafe {
            (&*(*self.native_abi_ptr()).ptab_data.get().cast::<AtomicU64>()).load(Ordering::Relaxed)
        }
    }

    /// `&p->common.u.release`, used after the EXIT_DONE phase detaches the live data.
    pub(crate) fn release_op(&self) -> *mut arinsal_thr_progress::raw::ErtsThrPrgrLaterOp {
        // SAFETY: the initialized prefix has live storage for both union members.
        unsafe { (*self.native_abi_ptr()).ptab_data.get().cast() }
    }

    fn reg_slot(&self) -> *mut *mut () {
        // SAFETY: the initialized prefix has live storage for the union. MAIN protects the
        // caller's access to the register slot in its alive member.
        unsafe { (*self.native_abi_ptr()).ptab_data.get() }
            .wrapping_byte_add(std::mem::offset_of!(arinsal_term::ErtsPTabAlive, reg))
            .cast()
    }

    /// `p->rcount` under the STATUS lock whose guarded data is `status`.
    // Port of erts/emulator/beam/erl_process.h (`Process.rcount`, ERTS_PROC_LOCK_STATUS),
    // OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn rcount_mut<'s>(&self, status: &'s mut ProcStatus) -> &'s mut u32 {
        rcount_mut(self.native_abi_ptr(), status)
    }

    #[inline(always)]
    pub(super) fn native_abi_ptr(&self) -> *const NativeAbi {
        const { assert!(Self::TASK_OFFSET == 0) };
        std::ptr::from_ref(self)
            .wrapping_byte_add(T::COMMON_ID_OFFSET)
            .cast()
    }

    /// `p->sig_inq` and the adjacent buffer and lock fields.
    #[inline(always)]
    pub fn sig_inq(&self) -> &Incoming<Event<T::Message>> {
        // SAFETY: alloc_process initialized the queue and locks before publication.
        unsafe { &*sig_inq_at::<T::Message>(self.native_abi_ptr()) }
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

/// Port of erts/emulator/beam/erl_ptab.c (erts_ptab_new_element), OTP-29.1.1.
pub(crate) fn init_ptab_interval(abi: &mut NativeAbi, interval: u64) {
    // SAFETY: the ABI initializes the alive member and no release operation exists before
    // the process table publishes this process.
    unsafe { *(*abi.ptab_data.get().cast::<AtomicU64>()).get_mut() = interval };
}

impl Process<crate::Process> {
    /// `p->common.u.alive.reg->name` under MAIN.
    // Port of erts/emulator/beam/erl_bif_info.c (process_info_aux), OTP-29.1.1.
    pub(crate) fn registered_name(&self) -> Option<arinsal_term::Atom> {
        #[cfg(debug_assertions)]
        assert!(self.cell.is_owned());
        // SAFETY: the name is immutable while registered. A writer must clear this slot
        // under MAIN before erasing the hash object and freeing its storage.
        unsafe {
            let entry = self.reg_slot().read().cast::<crate::register::RegProc>();
            NonNull::new(entry).map(|p| (*p.as_ptr()).name)
        }
    }

    /// Publish or erase the process's `RegProc *` while MAIN and the registry lock are held.
    // Port of erts/emulator/beam/register.c (erts_register_name, erts_unregister_name), OTP-29.1.1.
    pub(crate) fn set_registered_name(&self, entry: Option<NonNull<crate::register::RegProc>>) {
        #[cfg(debug_assertions)]
        assert!(self.cell.is_owned());
        // SAFETY: MAIN excludes process readers. The registry writer either owns the new
        // hash object or clears the old pointer before erasing it.
        unsafe {
            self.reg_slot()
                .write(entry.map_or(std::ptr::null_mut(), |p| p.as_ptr().cast()))
        };
    }
}

impl<M: SignalMessage> SignalProbe<M> {
    /// `p->rcount` of the probed process under the STATUS lock whose guarded data is `status`.
    // Port of erts/emulator/beam/erl_process.h (`Process.rcount`, ERTS_PROC_LOCK_STATUS),
    // OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn rcount_mut<'s>(&self, status: &'s mut ProcStatus) -> &'s mut u32 {
        rcount_mut(self.native, status)
    }

    /// `p->common.tracee.all_trace_flags` of the probed process.
    // Port of erts/emulator/beam/erl_ptab.h (ErtsTracee.all_trace_flags), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn native_trace_flags_word(&self) -> &AtomicU32 {
        // SAFETY: the process owns its probe and its native prefix outlives the probe.
        unsafe { &(*self.native).all_trace_flags }
    }

    /// `c_p->common.timer`: the receive timer word.
    // Port of erts/emulator/beam/erl_hl_timer.h (ERTS_PTMR_INIT), OTP-29.1.1.
    #[inline(always)]
    pub fn receive_timer(&self) -> &AtomicU64 {
        // SAFETY: the process owns its probe and its native prefix outlives the probe.
        unsafe { &(*self.native).timer }
    }

    /// The process state word (`c_p->state`, [`crate::psflg`]).
    #[inline(always)]
    pub fn proc_state(&self) -> &AtomicU32 {
        // SAFETY: the process owns its probe and its native prefix outlives the probe.
        unsafe { &(*self.native).state }
    }

    /// The process extra state word (`c_p->xstate`, [`crate::pxsflg`]).
    // Port of erts/emulator/beam/erl_process.h (Process.xstate), OTP-29.1.1.
    #[inline(always)]
    pub fn proc_xstate(&self) -> &AtomicU32 {
        // SAFETY: the process owns its probe and its native prefix outlives the probe.
        unsafe { &(*self.native).xstate }
    }

    /// Copy the `p->u.initial` words while MAIN protects them.
    ///
    /// # Safety
    /// Hold the real process's MAIN lock.
    // Port of erts/emulator/beam/erl_bif_info.c (process_info_aux, INITIAL_CALL), OTP-29.1.1.
    pub unsafe fn initial_mfa(&self) -> ErtsCodeMfa {
        // SAFETY: MAIN excludes writes; all three initialized words have integer representation.
        unsafe { (*(*self.native).u.get()).initial }
    }
}

/// The `rcount` word of the native prefix at `native`, borrowed for as long as the STATUS
/// guard data of the same process.
#[inline(always)]
fn rcount_mut(native: *const NativeAbi, _status: &mut ProcStatus) -> &mut u32 {
    // SAFETY: `native` is the live prefix of the process whose STATUS lock is held, so no other
    // thread reads or writes `rcount` while the guard is borrowed. The word is an `UnsafeCell`
    // in a `!Unpin` prefix, so the owner's `&mut` to the process asserts no uniqueness over it.
    unsafe { &mut *NativeAbi::rcount_ptr(native) }
}

// SAFETY: `release` is written only by the scheduler after the process table entry is
// removed. Only the scheduler's later-op list reads it, before dropping the table reference.
unsafe impl<T: Task> Sync for Process<T>
where
    ProcLock<TaskCell<T>>: Sync,
    ProcLock<ProcBtm<T>>: Sync,
{
}

// SAFETY: the count is atomic and shared access goes through `&Process<T>`.
unsafe impl<T: Task> Send for ProcRef<T> where Process<T>: Send + Sync {}
// SAFETY: as for `Send`, shared access goes through `&Process<T>`.
unsafe impl<T: Task> Sync for ProcRef<T> where Process<T>: Send + Sync {}
// SAFETY: as for `ProcRef`, shared access goes through `&Process<T>`.
unsafe impl<T: Task> Send for ProcPtr<T> where Process<T>: Send + Sync {}
// SAFETY: as for `Send`.
unsafe impl<T: Task> Sync for ProcPtr<T> where Process<T>: Send + Sync {}

impl<T: Task> ProcRef<T> {
    /// Port of erts/emulator/beam/erl_process.c (alloc_process), OTP-29.1.1.
    /// Allocate the process before reserving its table entry. The new process has one reference.
    pub(crate) fn new_with<C, R>(
        alloc_ix: Option<usize>,
        prepare: impl FnOnce() -> Option<C>,
        build: impl FnOnce(&C) -> Process<T>,
        init: impl FnOnce(&mut Process<T>, &C) -> R,
    ) -> Option<(Self, R, C)> {
        const { assert!(std::mem::align_of::<Process<T>>() <= std::mem::align_of::<u64>()) };
        let size = Process::<T>::ALLOCATION_SIZE;
        let ix = alloc_ix.unwrap_or_else(arinsal_alloc::thread_alloc_ix);
        let payload = fix_alloc_payload_at(ix, ErtsAlcType::PROC, size).ok()?;
        let process = NonNull::new(payload.cast::<Process<T>>())?;
        let Some(context) = prepare() else {
            let _ = fix_free_payload_at(ErtsAlcType::PROC, payload);
            return None;
        };
        // SAFETY: the allocator returned a live word-aligned block large enough for the
        // process. Its table slot is reserved but unpublished, so `init` has exclusive access.
        let result = unsafe {
            process.as_ptr().write(build(&context));
            init(&mut *process.as_ptr(), &context)
        };
        Some((Self { process }, result, context))
    }

    /// Take back a reference given up by [`ProcRef::into_raw`].
    ///
    /// # Safety
    ///
    /// `raw` came from `ProcRef::<T>::into_raw` and its reference was not taken back before.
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

impl<T: Task> std::ops::Deref for ProcRef<T> {
    type Target = Process<T>;

    fn deref(&self) -> &Process<T> {
        // SAFETY: this reference is counted or borrowed from a live process.
        unsafe { self.process.as_ref() }
    }
}

impl<T: Task> std::ops::Deref for ProcPtr<T> {
    type Target = ProcRef<T>;

    #[inline(always)]
    fn deref(&self) -> &ProcRef<T> {
        // SAFETY: both types are transparent over the same process pointer. The borrowed
        // `ProcRef` is never dropped. The `ProcPtr` contract keeps the process alive.
        unsafe { &*std::ptr::from_ref(self).cast::<ProcRef<T>>() }
    }
}

impl<T: Task> ProcPtr<T> {
    /// The process address that BeamAsm holds as `c_p`.
    // Port of erts/emulator/beam/erl_process.c (erts_schedule returns p), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn task_ptr(self) -> *mut T {
        const { assert!(Process::<T>::TASK_OFFSET == 0) };
        self.process.as_ptr().cast()
    }
}

impl<T: Task> CP<'_, T> {
    /// The live process address under the main lock.
    // Port of erts/emulator/beam/erl_process.c (erts_schedule returns p), OTP-29.1.1.
    #[inline(always)]
    pub fn as_ptr(&self) -> *mut T {
        ProcPtr::of(self.p).task_ptr()
    }

    /// Exclusive access to the task part of the process.
    #[inline(always)]
    pub fn task(&mut self) -> &mut T {
        // SAFETY: the live cell is reached through its UnsafeCell. The main lock is held and
        // its guard is mutably borrowed, so no other borrow of MAIN data overlaps this one.
        unsafe { (*self.p.cell.data_ptr()).task_mut() }
    }
}

impl ErasedProcPtr {
    /// The pointer as a `ProcPtr<T>`, if the process type is `T`.
    pub(crate) fn downcast<T: Task>(&self) -> Option<ProcPtr<T>> {
        if self.type_id != TypeId::of::<T>() {
            return None;
        }
        Some(ProcPtr {
            // SAFETY: `of` stored a non-null process address of this type.
            process: unsafe { NonNull::new_unchecked(self.raw.cast()) },
        })
    }
}

impl<T: Task> Process<T> {
    /// Queue the task on this live process under STATUS, after testing its failure mask.
    // Port of erts/emulator/beam/erl_process.c:7221 (schedule_process_sys_task), OTP-29.1.1.
    pub fn schedule_process_sys_task(
        &self,
        esdp: &crate::ErtsSchedulerData<T>,
        prio: crate::Priority,
        task: crate::SysTask,
        fail_state: u32,
    ) -> Result<(), crate::SysTaskRefused> {
        let process = std::ptr::from_ref(self).cast_mut().cast();
        // SAFETY: the live process borrow covers the call and the scheduler takes its own
        // reference if the state change enqueues the process.
        unsafe {
            ProcRef::with_borrowed(process, |rp| {
                esdp.run_queue
                    .schedule_process_sys_task(rp, prio, task, fail_state)
            })
        }
    }

    /// Flush postponed trace messages with MAIN held.
    // Port of erts/emulator/beam/erl_trace.c (erts_flush_trace_messages), OTP-29.1.1.
    pub fn erts_flush_trace_messages(&self, esdp: &crate::ErtsSchedulerData<T>) -> i32 {
        let process = std::ptr::from_ref(self).cast_mut().cast();
        // SAFETY: the process stays live and MAIN is held by the caller.
        unsafe {
            ProcRef::with_borrowed(process, |p| {
                esdp.run_queue.flush_trace_messages(p, esdp.local())
            })
        }
    }
}

/// Port of erts/emulator/beam/erl_process.c:12143 (erts_free_proc), OTP-29.1.1.
/// The final reference releases a dirty-exited process's heap and then its allocation.
pub(super) fn erts_free_proc<T: Task>(reference: &mut ProcRef<T>) {
    let process = reference.process.as_ptr();
    // SAFETY: ProcRef::drop decremented the last reference and acquired the preceding writes.
    // No thread holds a reference or process lock now, and this path destroys the process once.
    unsafe {
        if (*process).cell.get_mut().initialized {
            if p_flags(ProcPtr::of(reference)) & arinsal_term::pflags::F_DELAYED_DEL_PROC != 0 {
                (*process).cell.get_mut().task_mut().delete_process();
            }
            let abi = (*process).cell.get_mut().task_mut().native_abi_mut();
            abi.first_ref
                .get()
                .cast::<ErtsTracerRefs<T::Message>>()
                .drop_in_place();
            let input = sig_inq_at::<T::Message>(abi);
            trace_msg_q_at(input).cast_mut().drop_in_place();
            input.cast_mut().drop_in_place();
            abi.sys_task_qs.get().cast::<ProcStatus>().drop_in_place();
        }
        std::ptr::drop_in_place(process);
    }
    let _ = fix_free_payload_at(ErtsAlcType::PROC, process.cast::<u64>());
}

/// Port of erts/emulator/beam/erl_process.c (alloc_process), OTP-29.1.1.
fn init_sig_inq<M: SignalMessage>(abi: &mut NativeAbi, pid_data: u64) {
    let input = sig_inq_at::<M>(abi).cast_mut();
    // SAFETY: the task was constructed at its final address and is unpublished.
    // The block is uninitialized and matches Incoming's size and alignment.
    unsafe {
        input.write(Incoming::new(pid_data));
        (*input).init_queue();
    }
}

#[inline(always)]
fn sig_inq_at<M: SignalMessage>(native: *const NativeAbi) -> *const Incoming<Event<M>> {
    const {
        assert!(Incoming::<Event<M>>::NATIVE_SIZE == 112);
        assert!(std::mem::align_of::<Incoming<Event<M>>>() == 8);
    }
    native
        .wrapping_byte_add(std::mem::offset_of!(NativeAbi, sig_inq_and_lock))
        .cast()
}

/// Read `p->flags` while MAIN is held or when the last reference owns the allocation.
// Port of erts/emulator/beam/erl_process.h (`Process.flags`), OTP-29.1.1.
#[inline(always)]
pub(crate) fn p_flags<T: Task>(p: ProcPtr<T>) -> u32 {
    T::P_FLAGS_OFFSET.map_or(0, |offset| {
        let word = p.task_ptr().cast::<u8>().wrapping_add(offset).cast::<u32>();
        // SAFETY: the task declares its aligned flags word, and the calling scheduler
        // holds MAIN or owns the allocation after its final reference.
        unsafe { word.read() }
    })
}

// Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw), OTP-29.1.1.
/// Index the process table directly, test the slot, and compare `common.id` before borrowing.
#[inline(always)]
pub(crate) fn with_slot_managed_word<T: Task, R>(
    base: usize,
    pix: usize,
    id: u64,
    f: impl FnOnce(&ProcRef<T>) -> R,
) -> Option<R> {
    let slot = (base as *const u8)
        .wrapping_add(pix * std::mem::size_of::<AtomicPtr<()>>())
        .cast::<AtomicPtr<()>>();
    // SAFETY: `ProcessTable::process_slots` points into its owned, contiguous pointer table;
    // `pix` is masked by the table's `pix_mask`, and thread progress keeps the table and slot
    // allocation alive for this managed lookup.
    let raw = unsafe { &*slot }.load(Ordering::Acquire);
    if raw.is_null() {
        return None;
    }
    // SAFETY: a managed scheduler lookup is inside the thread-progress interval that retains
    // the slot's process reference until after this call.
    unsafe {
        ProcRef::<T>::with_borrowed(raw, |process| {
            if process.id() != id {
                return None;
            }
            Some(f(process))
        })
    }
}

/// Lock the main lock of a task reached through its `Process *` address.
// Port of erts/emulator/beam/erl_process_lock.c (erts_proc_lock with ERTS_PROC_LOCK_MAIN), OTP-29.1.1.
///
/// # Safety
///
/// `task` is the address of the initialized task at offset zero of a live process block. The
/// caller holds no main lock for it, and the process block remains allocated until `f` returns.
pub unsafe fn with_task_main_lock<T: Task, R>(task: *mut T, f: impl FnOnce(*mut T) -> R) -> R {
    const { assert!(Process::<T>::TASK_OFFSET == 0) };
    // SAFETY: the caller guarantees the task is the first member of a live process block.
    let process = unsafe { &*task.cast::<Process<T>>() };
    let _main = process.lock_main();
    f(task)
}

impl<T: Task> TaskCell<T> {
    // Port of erts/emulator/beam/erl_process.c (alloc_process), OTP-29.1.1.
    /// Let a raw constructor initialize the task in the cell's final process block.
    ///
    /// The returned reference must identify this cell's storage. The address check keeps a
    /// safe callback from marking some separate value initialized here.
    #[inline(always)]
    pub(crate) fn init_in_place(
        &mut self,
        pid: crate::Pid,
        init: impl for<'a> FnOnce(&'a mut MaybeUninit<T>) -> &'a mut T,
    ) {
        assert!(!self.initialized, "a task is written once");
        let slot = self.task.as_mut_ptr();
        let task = init(&mut self.task);
        assert!(std::ptr::eq(slot, task));
        early_init_process_struct(task, pid);
        task.init_in_place(pid);
        self.initialized = true;
    }
}

/// Initialize `p->common.id` and `p->xstate` before publishing the process.
///
/// Port of erts/emulator/beam/erl_ptab.c (erts_ptab_new_element: `ptab_el->id = ...` before
/// the init callback runs), OTP-29.1.1.
pub(crate) fn early_init_process_struct<T: Task>(task: &mut T, pid: crate::Pid) {
    let base = std::ptr::from_mut(task).cast::<u8>();
    let abi = task.native_abi_mut();
    // The scheduler reads the prefix at `T::COMMON_ID_OFFSET`.
    assert!(std::ptr::eq(
        std::ptr::from_mut(abi).cast::<u8>(),
        base.wrapping_add(T::COMMON_ID_OFFSET)
    ));
    abi.self_pid = pid.to_term().map_or(0, arinsal_term::Term::tagged_word);
    // Port of erts/emulator/beam/erl_process.c (early_init_process_struct), OTP-29.1.1.
    *abi.xstate.get_mut() = 0;
    init_sig_inq::<T::Message>(abi, pid.data());
}

/// `p->common.id`: the tagged pid word at `T::COMMON_ID_OFFSET` from `c_p`, which is the
/// start of the process struct.
///
/// Port of erts/emulator/beam/erl_ptab.h (`ErtsPTabElementCommon.id`, read by
/// erts_ptab_pix2intptr_* lookups without the process lock), OTP-29.1.1.
pub(crate) fn common_id<T: Task>(process: &Process<T>) -> u64 {
    const { assert!(Process::<T>::TASK_OFFSET == 0) };
    let id = std::ptr::from_ref(process)
        .cast::<u8>()
        .wrapping_add(T::COMMON_ID_OFFSET)
        .cast::<u64>();
    // SAFETY: the task is the first member of the process struct (asserted above) and was
    // written before the process became reachable (a `Process<T>` reference exists only for
    // a published or an initializing block); `early_init_process_struct` checked that the task's `u64`
    // field sits at `COMMON_ID_OFFSET` and wrote it once before publication, after which no
    // one writes it, so this read races with no write.
    unsafe { id.read() }
}

/// `p->current` and `p->i`: the task's two code-location words at `T::CURRENT_OFFSET` and
/// `T::CODE_I_OFFSET` from `c_p`, read by another thread without the main lock. A task without
/// either word reads zero.
///
/// Port of erts/emulator/beam/erl_trace.c:2357 (profile_runnable_proc: "We possibly don't have
/// the MAIN_LOCK for the process p here. We assume that we can read from p->current and p->i
/// atomically"), OTP-29.1.1.
pub(crate) fn code_location<T: Task>(process: &Process<T>) -> (usize, usize) {
    const { assert!(Process::<T>::TASK_OFFSET == 0) };
    let read = |offset: Option<usize>| {
        offset.map_or(0, |offset| {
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
        })
    };
    (read(T::CURRENT_OFFSET), read(T::CODE_I_OFFSET))
}

/// `p->psd`: the task's `AtomicPtr<ErtsPSD>` field at `T::PSD_OFFSET` from `c_p`, reached
/// without the main lock (erts reads `p->psd` with `erts_atomic_read_nob` under whatever lock
/// the slot needs).
///
/// Port of erts/emulator/beam/erl_process.h:2307-2325 (erts_psd_get: `p->psd`), OTP-29.1.1.
pub(crate) fn psd<T: Task>(
    process: &Process<T>,
) -> Option<&std::sync::atomic::AtomicPtr<crate::erl_process_psd::ErtsPSD>> {
    const { assert!(Process::<T>::TASK_OFFSET == 0) };
    let offset = T::PSD_OFFSET?;
    let psd = std::ptr::from_ref(process)
        .cast::<u8>()
        .wrapping_add(offset)
        .cast::<std::sync::atomic::AtomicPtr<crate::erl_process_psd::ErtsPSD>>();
    // SAFETY: the task is the first member of the process struct (asserted above) and its
    // implementation declares an `AtomicPtr<ErtsPSD>` field at `PSD_OFFSET`, written in place
    // before publication. The field is only accessed atomically (its slots too), so a shared
    // reference to it is valid for as long as `process` is borrowed, as `common_id` and the
    // prefix state word are read by other threads.
    Some(unsafe { &*psd })
}

/// Data guarded by one of the process locks, and nothing else: the lock itself is a bit of the
/// process lock word (`p->lock.flags`, [`ErtsProcLock`]), which a guard holds with its bit.
///
/// Port of erts/emulator/beam/erl_process_lock.h (`erts_proc_lock_t lock` embedded in
/// `Process`, the data it guards as plain fields of `Process`), OTP-29.1.1. The task is the
/// first member so the pointer generated code gets as `c_p` is the address of the process
/// struct itself, and the process state word is at a fixed offset from it
/// (`offsetof(Process, state)`).
#[repr(C)]
pub(crate) struct ProcLock<C> {
    data: std::cell::UnsafeCell<C>,
}

// SAFETY: the data is reached only through a guard that holds its process lock bit, or through
// `&mut self`; that is the contract of a mutex, which is `Send`/`Sync` for `C: Send`.
unsafe impl<C: Send> Send for ProcLock<C> {}
// SAFETY: as for `Send`.
unsafe impl<C: Send> Sync for ProcLock<C> {}

/// A held [`ProcLock`]: `locks` held in the process lock word `lock`.
pub struct ProcLockGuard<'a, C> {
    cell: &'a ProcLock<C>,
    lock: &'a ErtsProcLock,
    locks: ErtsProcLocks,
    _thread: PhantomData<*mut ()>,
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

fn tracee_at<M: SignalMessage>(native: *const NativeAbi) -> *const TraceeCell<ErtsTracerRefs<M>> {
    // SAFETY: the live ABI slot holds a nullable tracer-list head. `ErtsTracerRefs` and
    // `TraceeCell` are transparent over that pointer and preserve its layout.
    unsafe { &raw const (*native).first_ref }.cast()
}

fn trace_msg_q_at<M: SignalMessage>(
    input: *const Incoming<Event<M>>,
) -> *const ProcLock<TraceMessageQueues<M>> {
    input
        .wrapping_byte_add(std::mem::offset_of!(Incoming<Event<M>>, trace_msg_q))
        .cast()
}

fn status_at(native: *const NativeAbi) -> *const ProcLock<ProcStatus> {
    native
        .wrapping_byte_add(std::mem::offset_of!(NativeAbi, sys_task_qs))
        .cast()
}

fn snapshot_tracee<M: SignalMessage>(
    tracee: &TraceeCell<ErtsTracerRefs<M>>,
) -> ErtsTracerRefOwners<M> {
    // SAFETY: callers hold TRACE, which excludes structural writers. Snapshots own their data.
    unsafe {
        tracee.read(|refs| {
            refs.iter()
                .filter_map(|reference| {
                    Some(reference.snapshot(M::trace_session_owner(&reference.session)?))
                })
                .collect()
        })
    }
}

impl<T: Task> Process<T> {
    /// `p->sys_task_qs` is the nullable pointer protected by STATUS.
    pub(crate) fn status(&self) -> &ProcLock<ProcStatus> {
        // SAFETY: ProcStatus is transparent over the nullable queue-set pointer.
        unsafe { &*status_at(self.native_abi_ptr()) }
    }

    /// `erts_proc_lock(p, ERTS_PROC_LOCK_STATUS)`.
    pub fn lock_status(&self) -> ProcLockGuard<'_, ProcStatus> {
        self.status().lock(
            self.sig_inq().proc_lock(),
            crate::process_lock::ERTS_PROC_LOCK_STATUS,
        )
    }

    /// `p->common.tracee.first_ref` as the list owned by this process.
    pub(crate) fn tracee(&self) -> &TraceeCell<ErtsTracerRefs<T::Message>> {
        // SAFETY: this process owns the ABI slot and keeps it alive for the borrow.
        unsafe { &*tracee_at::<T::Message>(self.native_abi_ptr()) }
    }

    /// `p->trace_msg_q` at its offset in the native prefix.
    pub(crate) fn trace_msg_q(&self) -> &ProcLock<TraceMessageQueues<T::Message>> {
        // SAFETY: this process owns the ABI slot and keeps it alive for the borrow.
        unsafe { &*trace_msg_q_at::<T::Message>(self.sig_inq()) }
    }

    /// `erts_proc_lock(p, ERTS_PROC_LOCK_TRACE)` for `p->trace_msg_q`.
    pub(crate) fn lock_trace(&self) -> ProcLockGuard<'_, TraceMessageQueues<T::Message>> {
        self.trace_msg_q().lock(
            self.sig_inq().proc_lock(),
            crate::process_lock::ERTS_PROC_LOCK_TRACE,
        )
    }

    pub(crate) fn snapshot_tracee(&self) -> ErtsTracerRefOwners<T::Message> {
        let _trace = self.lock_trace();
        snapshot_tracee::<T::Message>(self.tracee())
    }
}

impl<M: crate::SignalMessage> crate::SignalProbe<M> {
    /// The process's outer signal queue.
    #[inline(always)]
    pub fn input(&self) -> &Incoming<Event<M>> {
        // SAFETY: this probe belongs to the process containing the in-queue.
        unsafe { &*sig_inq_at::<M>(self.native) }
    }

    pub(crate) fn lock_status(&self) -> ProcLockGuard<'_, ProcStatus> {
        // SAFETY: the probe is owned by the live process that contains the STATUS cell.
        unsafe { &*status_at(self.native) }.lock(
            self.input().proc_lock(),
            crate::process_lock::ERTS_PROC_LOCK_STATUS,
        )
    }

    /// Copy the process's refs while holding TRACE, for a reader without MAIN.
    pub fn erts_tracee(&self) -> crate::ErtsTracerRefOwners<M> {
        // SAFETY: the probe is owned by the live process that contains both fields.
        unsafe {
            let _trace = (*trace_msg_q_at::<M>(self.input())).lock(
                self.input().proc_lock(),
                crate::process_lock::ERTS_PROC_LOCK_TRACE,
            );
            snapshot_tracee::<M>(&*tracee_at::<M>(self.native))
        }
    }

    /// Read the process's live tracer refs under MAIN.
    ///
    /// # Safety
    /// The probe's process must hold MAIN on this thread. `read` must keep it held and
    /// must not change the tracee list or take a mutable reference to any of its refs.
    pub unsafe fn erts_read_tracee<R>(
        &self,
        read: impl FnOnce(&crate::ErtsTracerRefs<M>) -> R,
    ) -> R {
        // SAFETY: MAIN remains held and the callback only reads the list.
        unsafe { (*tracee_at::<M>(self.native)).read(read) }
    }
}

impl<T: Task> Process<T> {
    /// The native address of this process. Access to the returned pointer obeys the field locks.
    // Port of erts/emulator/beam/erl_process.c (erts_schedule returns p), OTP-29.1.1.
    pub fn as_ptr(&self) -> *mut T {
        const { assert!(TaskCell::<T>::TASK_OFFSET == 0) };
        self.cell.data_ptr().cast()
    }

    // Port of erts/emulator/beam/erl_process.c:9726-9735 (erts_schedule), OTP-29.1.1.
    #[inline]
    pub(crate) fn schedule_out_locks(&self, esdp: &crate::ErtsSchedulerData<T>) {
        use crate::process_lock::ERTS_PROC_LOCKS_SCHEDULE_OUT;
        let lck = self.sig_inq().proc_lock();
        flags::erts_proc_lock(lck, ERTS_PROC_LOCKS_SCHEDULE_OUT);
        // SAFETY: TRACE protects the queue and this borrow ends before any lock release.
        if !unsafe { &*self.trace_msg_q().data.get() }.is_empty() {
            flags::erts_proc_unlock(lck, ERTS_PROC_LOCKS_SCHEDULE_OUT);
            esdp.run_queue.schedule_flush_trace_messages(self, true);
            flags::erts_proc_lock(lck, ERTS_PROC_LOCKS_SCHEDULE_OUT);
        }
        #[cfg(debug_assertions)]
        {
            self.status().record_lock();
            self.trace_msg_q().record_lock();
        }
    }

    // Port of erts/emulator/beam/erl_process.c:9756 (erts_schedule), OTP-29.1.1.
    #[inline]
    pub(crate) fn unlock_schedule_out(&self, main: ProcLockGuard<'_, super::TaskCell<T>>) {
        use crate::process_lock::ERTS_PROC_LOCKS_SCHEDULE_OUT;
        #[cfg(debug_assertions)]
        {
            self.trace_msg_q().record_unlock();
            self.status().record_unlock();
        }
        let locks = main.into_unlocked_by_caller() | ERTS_PROC_LOCKS_SCHEDULE_OUT;
        flags::erts_proc_unlock(self.sig_inq().proc_lock(), locks);
    }

    // Port of erts/emulator/beam/erl_trace.c:3792 (erts_sum_all_trace_flags), OTP-29.1.1.
    pub(crate) fn change_tracee_locked<R>(
        &self,
        sensitive: u32,
        change: impl FnOnce(&mut crate::ErtsTracerRefs<T::Message>) -> R,
    ) -> R {
        #[cfg(debug_assertions)]
        assert!(self.cell.is_owned() && self.trace_msg_q().is_owned());
        // SAFETY: the caller holds ALL, including TRACE. Reentering a tracee writer would
        // have to take those locks again. The callback has exclusive access to the list.
        unsafe {
            self.tracee().write(|refs| {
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
        assert!(self.cell.is_owned() && self.trace_msg_q().is_owned());
        // SAFETY: the caller holds ALL and the callback does not reenter tracee access.
        unsafe {
            self.tracee().write(|refs| {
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

// Port of erts/emulator/beam/erl_lock_check.c (get_my_locked_locks, erts_lc_have_locks),
// OTP-29.1.1. The records belong to the locking thread, including across a kept guard.
#[cfg(debug_assertions)]
thread_local! {
    static HELD_PROC_LOCKS: RefCell<Vec<*const ()>> = const { RefCell::new(Vec::new()) };
}

impl<C> ProcLock<C> {
    /// Offset of the data from the start of the lock (zero: the data is first).
    pub(crate) const DATA_OFFSET: usize = std::mem::offset_of!(ProcLock<C>, data);

    pub(crate) fn new(data: C) -> Self {
        Self {
            data: std::cell::UnsafeCell::new(data),
        }
    }

    /// `erts_proc_lock(p, locks)` for the data `locks` guard.
    #[inline(always)]
    pub(crate) fn lock<'a>(
        &'a self,
        lock: &'a ErtsProcLock,
        locks: ErtsProcLocks,
    ) -> ProcLockGuard<'a, C> {
        self.lock_raw(lock, locks);
        self.guard(lock, locks)
    }

    /// `erts_proc_trylock(p, locks)` for the data `locks` guard.
    #[inline(always)]
    pub(crate) fn try_lock<'a>(
        &'a self,
        lock: &'a ErtsProcLock,
        locks: ErtsProcLocks,
    ) -> Option<ProcLockGuard<'a, C>> {
        flags::erts_proc_trylock(lock, locks).then(|| {
            #[cfg(debug_assertions)]
            self.record_lock();
            self.guard(lock, locks)
        })
    }

    /// The guard of `locks` on `lock`, which the caller just took together with other locks
    /// of the same process in one `erts_proc_lock(p, locks)` / `erts_proc_trylock`.
    #[inline(always)]
    pub(crate) fn guard_locked<'a>(
        &'a self,
        lock: &'a ErtsProcLock,
        locks: ErtsProcLocks,
    ) -> ProcLockGuard<'a, C> {
        debug_assert_eq!(lock.flags_read() & locks, locks);
        #[cfg(debug_assertions)]
        self.record_lock();
        self.guard(lock, locks)
    }

    #[inline(always)]
    fn guard<'a>(&'a self, lock: &'a ErtsProcLock, locks: ErtsProcLocks) -> ProcLockGuard<'a, C> {
        ProcLockGuard {
            cell: self,
            lock,
            locks,
            _thread: PhantomData,
        }
    }

    #[inline(always)]
    fn lock_raw(&self, lock: &ErtsProcLock, locks: ErtsProcLocks) {
        flags::erts_proc_lock(lock, locks);
        #[cfg(debug_assertions)]
        self.record_lock();
    }

    #[cfg(debug_assertions)]
    fn record_lock(&self) {
        HELD_PROC_LOCKS.with_borrow_mut(|held| held.push(std::ptr::from_ref(self).cast()));
    }

    /// Whether this thread holds the lock, as in `erts_proc_lc_my_proc_locks`.
    #[cfg(debug_assertions)]
    pub(crate) fn is_owned(&self) -> bool {
        HELD_PROC_LOCKS.with_borrow(|held| held.contains(&std::ptr::from_ref(self).cast()))
    }

    #[inline(always)]
    fn unlock_raw(&self, lock: &ErtsProcLock, locks: ErtsProcLocks) {
        #[cfg(debug_assertions)]
        self.record_unlock();
        flags::erts_proc_unlock(lock, locks);
    }

    #[cfg(debug_assertions)]
    fn record_unlock(&self) {
        HELD_PROC_LOCKS.with_borrow_mut(|held| {
            let index = held
                .iter()
                .rposition(|&lock| lock == std::ptr::from_ref(self).cast())
                .expect("process lock is held by this thread");
            held.remove(index);
        });
    }

    pub(crate) fn get_mut(&mut self) -> &mut C {
        self.data.get_mut()
    }

    /// The data's address, with the lock's interior-mutable provenance; dereferencing it
    /// mutably requires that the caller holds the lock.
    pub(crate) fn data_ptr(&self) -> *mut C {
        self.data.get()
    }
}

/// The main lock of a process held past its guard: `erts_schedule` returns the process with
/// `ERTS_PROC_LOCK_MAIN` held, `process_main` runs the slice under it, and the next
/// `erts_schedule` releases it. Not `Send` (the raw pointer), so the lock is resumed on the
/// thread that holds it; dropping it without [`ProcLock::resume_locked`] leaves the lock held.
///
/// Port of erts/emulator/beam/erl_process.c:9607 (erts_schedule takes `p` and returns the next
/// process with ERTS_PROC_LOCK_MAIN held), OTP-29.1.1.
#[must_use = "the main lock stays held until it is resumed"]
pub(crate) struct HeldMainLock {
    lock: *const (),
}

impl<C> ProcLockGuard<'_, C> {
    /// Check the address protected by the guard without borrowing the protected data.
    pub(crate) fn data_ptr(&self) -> *mut C {
        self.cell.data_ptr()
    }

    /// End this guard without unlocking: the caller releases its locks together with other
    /// locks of the same process in one `erts_proc_unlock(p, locks)`; returns its locks.
    #[inline(always)]
    pub(crate) fn into_unlocked_by_caller(self) -> ErtsProcLocks {
        #[cfg(debug_assertions)]
        self.cell.record_unlock();
        let locks = self.locks;
        std::mem::forget(self);
        locks
    }

    /// Keep the lock held after this guard ends.
    pub(crate) fn keep_locked(self) -> HeldMainLock {
        let lock = std::ptr::from_ref(self.cell).cast::<()>();
        std::mem::forget(self);
        HeldMainLock { lock }
    }
}

impl ProcLockGuard<'_, TaskCell<crate::Process>> {
    /// Read the middle queue head while MAIN is held.
    // Port of erts/emulator/beam/erl_process.c:14836 (erts_try_lock_sig_free_proc), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn sig_qs_cont_is_empty(&self) -> bool {
        const { assert!(TaskCell::<crate::Process>::TASK_OFFSET == 0) };
        let process = self.data_ptr().cast::<crate::Process>();
        // SAFETY: this guard holds MAIN on the published process, which protects sig_qs.cont.
        unsafe { (*process).heap.abi.sig_qs.cont == 0 }
    }
}

impl<C> ProcLock<C> {
    /// The guard of this lock, which `held` (from [`ProcLockGuard::keep_locked`] of a guard of
    /// this lock) proves is held.
    pub(crate) fn resume_locked<'a>(
        &'a self,
        lock: &'a ErtsProcLock,
        locks: ErtsProcLocks,
        held: HeldMainLock,
    ) -> ProcLockGuard<'a, C> {
        assert!(
            std::ptr::eq(held.lock, std::ptr::from_ref(self).cast::<()>()),
            "a held main lock resumes on its own process"
        );
        debug_assert_eq!(lock.flags_read() & locks, locks);
        self.guard(lock, locks)
    }
}

impl<C> ProcLock<C> {
    /// `erts_proc_unlock(c_p, ERTS_PROC_LOCK_MAIN)` inside erts_proc_safelock: release the main
    /// lock `c_p` holds without a guard here (the slice's [`HeldMainLock`], or the guard of a
    /// caller acting as `c_p`), so the other process's locks are taken in lock order. The
    /// caller retakes it with [`Self::safelock_relock`] before it returns to `c_p`'s code.
    // Port of erts/emulator/beam/erl_process_lock.c:690-711 (proc_safelock: unlock the locks
    // in the range that must be retaken in order), OTP-29.1.1.
    pub(crate) fn safelock_unlock(&self, lock: &ErtsProcLock, locks: ErtsProcLocks) {
        self.unlock_raw(lock, locks);
    }

    /// `erts_proc_lock(c_p, ERTS_PROC_LOCK_MAIN)` inside erts_proc_safelock: retake the main
    /// lock [`Self::safelock_unlock`] released, leaving it held without a guard as before.
    pub(crate) fn safelock_relock(&self, lock: &ErtsProcLock, locks: ErtsProcLocks) {
        self.lock_raw(lock, locks);
    }

    /// `erts_proc_unlock(p, locks)` of locks held without a guard after
    /// [`ProcLockGuard::keep_locked`] on this thread.
    pub(crate) fn unlock_kept(&self, lock: &ErtsProcLock, locks: ErtsProcLocks) {
        self.unlock_raw(lock, locks);
    }
}

impl<C> std::ops::Deref for ProcLockGuard<'_, C> {
    type Target = C;
    fn deref(&self) -> &C {
        // SAFETY: the guard holds the lock, so no other reference to the data exists.
        unsafe { &*self.cell.data.get() }
    }
}

impl<C> std::ops::DerefMut for ProcLockGuard<'_, C> {
    fn deref_mut(&mut self) -> &mut C {
        // SAFETY: as for `deref`; `&mut self` makes this the only guard reference.
        unsafe { &mut *self.cell.data.get() }
    }
}

impl<C> Drop for ProcLockGuard<'_, C> {
    fn drop(&mut self) {
        self.cell.unlock_raw(self.lock, self.locks);
    }
}

/// `esdp->current_process` of a normal scheduler with the main lock its slice keeps: the `p`
/// a C call of `erts_schedule` passes (the generated process_main carries only the
/// `Process *` from one call to the next). Asserts that `p` is that process.
// Port of erts/emulator/beam/erl_process.c:9667 (erts_schedule: `ASSERT(esdp->current_process
// == p)` with ERTS_PROC_LOCK_MAIN held), OTP-29.1.1.
pub(crate) fn current_process_held<T: Task>(
    esdp: &crate::ErtsSchedulerData<T>,
    p: *mut T,
) -> (crate::ProcPtr<T>, HeldMainLock) {
    debug_assert!(esdp.worker.is_some(), "erts_schedule: a normal scheduler");
    let current = esdp
        .current_process
        .get()
        .expect("erts_schedule: p is esdp->current_process");
    debug_assert!(
        std::ptr::eq(current.task_ptr(), p),
        "erts_schedule: p is esdp->current_process"
    );
    // `esdp` is the scheduler data of the calling thread (a reference to it cannot leave the
    // thread: it is not `Sync`). On a normal scheduler `current_process` is set just before the
    // schedule-in takes the main lock and cleared just before the schedule-out releases it, both
    // on this thread, so the lock is held here.
    let held = HeldMainLock {
        lock: std::ptr::from_ref(&current.cell).cast::<()>(),
    };
    (current, held)
}

/// `erts_proc_dec_refc` as the later op of ERTS_CONTINUE_EXIT_DONE: drop the reference the
/// process table held until the ptab delete, after thread progress.
///
/// Port of erts/emulator/beam/erl_process.c:14762-14766 (erts_continue_exit_process:
/// `erts_schedule_thr_prgr_later_cleanup_op(erts_proc_dec_refc, &p->common, ...)`),
/// OTP-29.1.1.
pub(crate) fn release_process<T: crate::Task>(data: *mut ()) {
    // SAFETY: `data` is the process address of the table slot's reference, which the ptab
    // delete left with the process and erts_proc_exit_free hands over once; this later op
    // runs once, after every managed thread passed a progress point.
    drop(unsafe { super::ProcRef::<T>::from_raw(data) });
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use super::ProcLock;
    use crate::process_lock::ERTS_PROC_LOCK_MAIN as MAIN;
    use crate::process_lock::flags::ErtsProcLock;
    use similar_asserts::assert_eq;

    #[test]
    fn pid2proc_safelock_rejects_another_threads_main_lock() {
        let word = ErtsProcLock::new(0);
        let lock = ProcLock::new(());
        let guard = lock.lock(&word, MAIN);
        assert!(lock.is_owned());
        std::thread::scope(|scope| {
            let attempted_unlock = scope.spawn(|| {
                assert!(!lock.is_owned());
                lock.safelock_unlock(&word, MAIN);
            });
            let panic = attempted_unlock
                .join()
                .expect_err("the caller owns no lock");
            assert_eq!(
                panic.downcast_ref::<String>().map(String::as_str),
                Some("process lock is held by this thread")
            );
        });
        assert!(lock.is_owned());
        assert!(lock.try_lock(&word, MAIN).is_none());
        drop(guard);
        assert!(!lock.is_owned());
    }
}
