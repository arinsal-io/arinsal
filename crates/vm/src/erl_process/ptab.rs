// Port of erts/emulator/beam/erl_process.c, OTP-29.1.1.

#[cfg(debug_assertions)]
use super::thr_progress;
use super::{
    CP, ErtsPsState, ErtsRunQueueHead, ErtsSchedulerData, ErtsTracerRefOwners, ErtsTracerRefs,
    HeldMainLock, MainLock, MessageNode, Priority, ProcPtr, ProcRef, Process, PsFlg, Scheduler,
    creator_run_queue, erts_no_schedulers, erts_proc_trylock_main,
    erts_thr_progress_unmanaged_delay, in_dirty_state, normal_run_queues, proc_ref, process_lock,
    psflg, run_queue, runq, runq_word,
};
use crate::erl_ptab::ErtsPTab;
use arinsal_term::ptab::PtabIdRing;
use std::fmt;
use std::sync::atomic::Ordering;

const PID_LIMIT: u32 = 1 << 28;

/// The sentinel pid for an absent sender: erts' `am_undefined` where a `Pid` is required.
///
/// Not a live process-table id. Identifier data `0` is the first pid erts hands out
/// (`<0.0.0>`), so the sentinel is the invalid element (`ERTS_PTAB_ID_DATA_MASK`), which
/// `erts_ptab_new_element` never returns.
// Port of erts/emulator/beam/erl_nif.c:963 (`from = c_p ? c_p->common.id : am_undefined`)
// and erl_ptab.h (`ERTS_PTAB_INVALID_DATA`), OTP-29.1.1.
// The invalid data is all ones, which the index permutation maps to itself under every layout.
pub const UNDEFINED_PID: Pid = Pid::from_pixdata(arinsal_term::ptab::PTAB_INVALID_DATA);

/// Local pid: the tagged pid word (`Eterm`) erts passes everywhere. The word carries the
/// permuted table data (`pixdata`), so the table index is a mask of it and identity is a word
/// compare (erts/emulator/beam/erl_ptab.h, erts_ptab_pixdata2pix; erl_process.h,
/// erts_proc_lookup_raw). The unpermuted data is decoded only for printing and ordering.
///
/// Ordering follows the data, as erts compares internal pids
/// (erts/emulator/beam/utils.c:1768, erts_cmp_compound), OTP-29.1.1.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub struct Pid {
    pub(super) id: arinsal_term::Term,
}

impl Ord for Pid {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.data().cmp(&other.data())
    }
}

impl PartialOrd for Pid {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Debug for Pid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<0.{}.{}>", self.number(), self.serial())
    }
}

impl From<Pid> for arinsal_term::Term {
    #[inline]
    fn from(pid: Pid) -> Self {
        pid.id
    }
}

impl Pid {
    /// Pid from its number (at most 28 bits) and serial.
    pub fn new(number: u32, serial: u32) -> Self {
        debug_assert!(number <= arinsal_term::ptab::MAX_INTERNAL_PID_NUMBER);
        Self::from_data((u64::from(serial) << arinsal_term::ptab::PID_NUM_SIZE) | u64::from(number))
    }

    /// Pid from process-table data.
    // Port of erts/emulator/beam/erl_ptab.h (erts_ptab_make_id), OTP-29.1.1.
    #[inline]
    pub fn from_data(data: u64) -> Self {
        Self {
            id: arinsal_term::Term::pid_from_data(data),
        }
    }

    /// Process-table data.
    // Port of erts/emulator/beam/erl_ptab.h (erts_ptab_id2data), OTP-29.1.1.
    #[inline]
    pub fn data(self) -> u64 {
        arinsal_term::ptab::process_table_layout().pixdata2data(self.pixdata())
    }

    /// The permuted table data stored in the word (`internal_pid_data`).
    #[inline]
    pub const fn pixdata(self) -> u64 {
        self.id.word() >> 4
    }

    /// Pid from the permuted table data of its word (`make_internal_pid`).
    #[inline]
    pub const fn from_pixdata(pixdata: u64) -> Self {
        Self {
            id: arinsal_term::Term::pid_from_pixdata(pixdata),
        }
    }

    /// The tagged pid word (`common.id`).
    #[inline]
    pub const fn word(self) -> u64 {
        self.id.word()
    }

    /// Number printed as `N` in `<0.N.S>`.
    pub fn number(self) -> u32 {
        (self.data() & arinsal_term::ptab::MAX_INTERNAL_PID_NUMBER as u64) as u32
    }

    /// Serial printed as `S` in `<0.N.S>`.
    pub fn serial(self) -> u32 {
        (self.data() >> arinsal_term::ptab::PID_NUM_SIZE) as u32
    }

    /// Convert to the term crate's tagged local pid.
    #[inline]
    pub fn to_term(self) -> Option<arinsal_term::Term> {
        Some(self.id)
    }

    /// Whether this is the sentinel for an absent sender (`am_undefined` in erts'
    /// `enif_send` when `c_p == NULL`). A live pid, including `<0.0.0>`, is not absent.
    #[inline]
    pub const fn is_undefined(self) -> bool {
        self.id.word() == UNDEFINED_PID.id.word()
    }

    /// The local pid held in an `Eterm` slot that holds only internal pids, such as a local
    /// link's or monitor's `other.item` (erts uses the word as it is).
    #[inline]
    pub fn from_internal(term: arinsal_term::Term) -> Self {
        debug_assert!(term.is_pid(), "not an internal pid: {:#x}", term.word());
        Self { id: term }
    }

    /// A tagged local pid.
    #[inline]
    pub fn from_term(term: arinsal_term::Term) -> Option<Self> {
        term.is_pid().then_some(Self { id: term })
    }
}

/// A child inserted by `spawn_unscheduled_*` and not yet scheduled, with its main lock held
/// by the creator. The spawner keeps the process it created, as `erl_create_process` keeps its
/// `Process *`, so scheduling needs no process table lookup.
///
/// The child is in the process table, so signals may reach it before it is scheduled; they
/// enqueue it as any inactive process (`active_sys_enqueue`), and the scheduler that dequeues
/// it waits in `erts_proc_lock(p, ERTS_PROC_LOCK_MAIN)` until the creator releases the lock in
/// [`erts_schedule_spawned`] or [`Scheduler::schedule_spawned`]. Dropping the handle without
/// scheduling releases the lock and leaves the child inactive.
// Port of erts/emulator/beam/erl_process.c:12535 (erl_create_process: `alloc_process` returns
// the process with ERTS_PROC_LOCKS_ALL held by the creating thread) and :13121
// (`schedule_process` after the locks are released), OTP-29.1.1.
pub struct SpawnedProcess {
    pid: Pid,
    /// `Process *p` of `erl_create_process`: no reference of its own. The process table's
    /// reference (`refc` 1 of `erts_ptab_new_element`) keeps the struct alive, and the child
    /// cannot exit before the creator releases its main lock.
    pub(super) process: ProcPtr,
    /// The child's main lock, held since `erts_proc_lock_init`.
    main_lock: Option<HeldMainLock>,
    /// The minor lock bits of `ErtsProcLocks locks` the creator still holds, without a
    /// guard: `ERTS_PROC_LOCKS_ALL_MINOR` from `erts_proc_lock_init` until released.
    minor_locks: process_lock::ErtsProcLocks,
}

impl SpawnedProcess {
    /// The new process while its creator still holds MAIN.
    // Port of erts/emulator/beam/erl_process.c (erl_create_process), OTP-29.1.1.
    pub fn with_process<R>(&self, body: impl FnOnce(&Process) -> R) -> R {
        body(&self.process)
    }

    fn new(process: ProcPtr, main_lock: HeldMainLock) -> Self {
        Self {
            pid: process.pid(),
            process,
            main_lock: Some(main_lock),
            minor_locks: process_lock::ERTS_PROC_LOCKS_ALL_MINOR,
        }
    }

    /// Queue the undecoded distributed spawn argument list followed by `dist_spawn_init` and
    /// fetch them into the child's private queue while `MAIN` and `MSGQ` are held.
    // Port of erts/emulator/beam/erl_process.c:13025-13058 (erl_create_process, distributed spawn),
    // OTP-29.1.1.
    pub(crate) fn queue_dist_spawn_messages(
        &mut self,
        dist_msg: MessageNode,
        init_msg: MessageNode,
    ) {
        debug_assert_ne!(
            self.minor_locks & process_lock::ERTS_PROC_LOCK_MSGQ,
            0,
            "erl_create_process holds MSGQ while queueing distributed spawn messages"
        );
        self.with_task(|child| {
            crate::proc_create::raw::queue_dist_spawn_messages_locked(child, dist_msg, init_msg);
        });
    }

    /// `locks &= ~unlock; erts_proc_unlock(p, unlock)` for minor bits the creator still
    /// holds; bits already released are skipped, as erl_create_process tests `locks` first.
    // Port of erts/emulator/beam/erl_process.c:12813-12814, 12879-12897 and 13059
    // (erl_create_process), OTP-29.1.1.
    pub(crate) fn unlock_minor(&mut self, unlock: process_lock::ErtsProcLocks) {
        let unlock = unlock & self.minor_locks;
        self.minor_locks &= !unlock;
        self.process.unlock_creator_locks(unlock);
    }

    /// The child's pid.
    pub fn pid(&self) -> Pid {
        self.pid
    }

    /// Run `f` on the not yet scheduled child under the main lock the creator holds.
    pub fn with_task<R>(&mut self, f: impl FnOnce(&mut CP<'_>) -> R) -> R {
        let held = self
            .main_lock
            .take()
            .expect("the creator holds the child's main lock");
        let mut cell = self.process.resume_main(held);
        let result = f(&mut CP::new(&self.process, &mut cell));
        self.main_lock = Some(cell.keep_locked());
        result
    }

    /// Change the tracer references of the not yet scheduled child and publish its summary
    /// word, under the locks the creator holds on it. erl_create_process writes
    /// `p->common.tracee` of the process it still holds with ERTS_PROC_LOCKS_ALL; looking the
    /// pid up with `erts_pid2proc_opt` would wait for the main lock the creator itself holds.
    // Port of erts/emulator/beam/erl_process.c:12666-12719 (erl_create_process: new_tracer_ref,
    // erts_tracer_update on the new process) and erl_trace.c (erts_sum_all_trace_flags),
    // OTP-29.1.1.
    pub fn erts_change_tracee<R>(
        &mut self,
        sensitive: u32,
        change: impl FnOnce(&mut ErtsTracerRefs) -> R,
    ) -> R {
        debug_assert_eq!(self.minor_locks, process_lock::ERTS_PROC_LOCKS_ALL_MINOR);
        self.process.change_tracee_locked(sensitive, change)
    }

    /// `ERTS_P_ALL_TRACE_FLAGS(p)` of the child the creator holds: read through its `Process *`,
    /// without a table lookup.
    // Port of erts/emulator/beam/erl_ptab.h (ERTS_P_ALL_TRACE_FLAGS), OTP-29.1.1.
    pub fn erts_trace_flags(&self) -> u32 {
        self.process.trace_flags_word().load(Ordering::Acquire)
    }

    /// The process with its main lock released: `erts_proc_unlock(p, locks)` before
    /// `schedule_process(p, state, 0)`.
    pub(super) fn unlock(mut self) -> ProcPtr {
        self.release();
        self.process
    }

    /// `erts_proc_unlock(p, locks)`: every lock bit the creator still holds.
    fn release(&mut self) {
        self.unlock_minor(self.minor_locks);
        if let Some(held) = self.main_lock.take() {
            drop(self.process.resume_main(held));
        }
    }
}

impl Drop for SpawnedProcess {
    fn drop(&mut self) {
        self.release();
    }
}

// Port of erts/emulator/beam/erl_process.c (erts_proc), OTP-29.1.1.
static ERTS_PROC: crate::erl_ptab::raw::ErtsPTabStatic =
    crate::erl_ptab::raw::ErtsPTabStatic::new();

#[inline(always)]
pub(crate) fn erts_proc() -> &'static ErtsPTab {
    ERTS_PROC.get()
}

/// `erts_ptab_initialized(&erts_proc)`.
// Port of erts/emulator/beam/erl_ptab.h (erts_ptab_initialized), OTP-29.1.1.
pub(crate) fn erts_proc_ptab_initialized() -> bool {
    ERTS_PROC.initialized()
}

/// `for (i = 0; i < erts_ptab_max(&erts_proc); i++) erts_pix2proc(i)`: every occupied slot.
// Port of erts/emulator/beam/break.c (process_info: the erts_pix2proc loop), OTP-29.1.1.
pub(crate) fn erts_pix2proc_foreach(f: impl FnMut(&ProcRef)) {
    let table = erts_proc();
    table.with_slot_range(0, table.ids.process_slot_count(), f);
}

/// Every process a debug walk of the whole system visits: the process table's elements, then
/// the exiting (`FREE`) processes that have left it and still sit in a run queue. The caller
/// blocks thread progress.
// Port of erts/emulator/beam/erl_node_tables.c (setup_reference_table: "Insert all
// processes") and erl_process.c (erts_debug_free_process_foreach), OTP-29.1.1.
pub(crate) fn erts_debug_process_foreach(mut f: impl FnMut(&Process)) {
    erts_pix2proc_foreach(|process| f(process));
    for rq in normal_run_queues() {
        rq.procs.foreach_blocked(|p| {
            // A proxy never has FREE.
            if p.proc_state().read_nob().intersects(psflg::FREE) {
                f(&p);
            }
        });
    }
}

// Port of erts/emulator/beam/erl_process.c (erts_init_process), OTP-29.1.1.
pub(crate) fn erts_init_process(
    ncpu: i32,
    proc_tab_size: u32,
    legacy_proc_tab: bool,
    no_schedulers: usize,
) {
    assert!(proc_tab_size > 0);
    // erts_init_proc_lock(ncpu): a non-positive count (-ENOTSUP) is "unknown".
    let ncpu = usize::try_from(ncpu).ok().filter(|&ncpu| ncpu > 0);
    process_lock::flags::erts_init_proc_lock(ncpu, no_schedulers);
    ERTS_PROC.init(init_proc_table(proc_tab_size, legacy_proc_tab));
}

// Port of erts/emulator/beam/erl_process.c (erts_init_process: erts_ptab_init_table(&erts_proc)),
// OTP-29.1.1.
fn init_proc_table(proc_tab_size: u32, legacy: bool) -> ErtsPTab {
    let new_table = if legacy {
        PtabIdRing::new_legacy_table
    } else {
        PtabIdRing::new_table
    };
    let ids = new_table(
        arinsal_alloc::typed::ErtsAlcType::PROC_TABLE,
        proc_tab_size,
        proc_ref::raw::invalid_process_common(),
    );
    assert!(ids.layout().max() <= PID_LIMIT);
    // erts_ptab_init_table fills in `erts_proc.r.o`, the one layout every pid word
    // (`erts_ptab_make_id`) and `internal_pid_index` use: install it before any pid exists.
    // Port of erts/emulator/beam/erl_ptab.c:383 (erts_ptab_init_table), OTP-29.1.1.
    arinsal_term::ptab::set_process_table_layout(ids.layout());
    ErtsPTab::erts_ptab_init_table(ids)
}

/// The process side of `erl_process.c` on `erts_proc`.
impl ErtsPTab {
    /// Table index of a pid, the order `erlang:processes/0` reports.
    /// `internal_pid_index`: the mask of the word's payload.
    // Port of erts/emulator/beam/erl_ptab.h (erts_ptab_pixdata2pix), OTP-29.1.1.
    #[inline]
    pub(super) fn index(&self, pid: Pid) -> u32 {
        self.erts_ptab_pixdata2pix(pid.pixdata())
    }

    #[cfg(test)]
    /// Create a process with no code to run yet, the fields written into the allocated
    /// block (erl_create_process: alloc_process, then the fields in place).
    pub(super) fn insert(
        &self,
        priority: Priority,
        run_queue: *mut ErtsRunQueueHead,
        static_flags: arinsal_term::StcFlags,
    ) -> Option<SpawnedProcess> {
        self.insert_init(
            crate::Process::erl_create_process_fields,
            |_, _| {},
            priority,
            run_queue,
            static_flags,
            false,
        )
    }

    /// `alloc_process`, which allocates the process struct and enters it into the table with
    /// its early fields, then the rest of `erl_create_process`: `build` writes the other
    /// fields, `init` sets the process up in place while the creator holds every lock.
    ///
    /// Port of erts/emulator/beam/erl_process.c (erl_create_process, alloc_process) and
    /// erl_ptab.c (erts_ptab_new_element), OTP-29.1.1.
    #[inline(always)]
    fn insert_init(
        &self,
        build: impl FnOnce(crate::proc_create::raw::ProcessBlock),
        init: impl FnOnce(Pid, &mut CP<'_>),
        priority: Priority,
        run_queue: *mut ErtsRunQueueHead,
        static_flags: arinsal_term::StcFlags,
        off_heap_msgq: bool,
    ) -> Option<SpawnedProcess> {
        // erl_process.c:12511-12520 (erl_create_process): `state` holds the priority bits and
        // ERTS_PSFLG_OFF_HEAP_MSGQ.
        let state = psflg::initial(priority.index() as u32)
            | if off_heap_msgq {
                psflg::OFF_HEAP_MSGQ
            } else {
                PsFlg::EMPTY
            };
        let process = ProcRef::alloc_process(self, run_queue, state)?;
        build(process.block());
        // Port of erts/emulator/beam/erl_process.c:12535 (alloc_process: "All proc locks are
        // locked by this thread" until erl_create_process releases them and schedules the
        // process), OTP-29.1.1.
        let pid = process.pid();
        let mut main_lock = MainLock::from_held(process.native_abi());
        {
            let mut c_p = CP::new(&process, &mut main_lock);
            // erl_process.c (erl_create_process): static flags are set before the locks drop.
            c_p.heap_mut().abi.static_flags = static_flags;
            init(pid, &mut c_p);
        }
        CP::new(&process, &mut main_lock).erl_create_process_group_leader();
        let main_lock = main_lock.keep_locked();
        // The table's reference is the `refc` 1 that `erts_ptab_new_element` set; the creator
        // keeps `Process *` without a reference.
        let child = process.ptr();
        std::mem::forget(process);
        Some(SpawnedProcess::new(child, main_lock))
    }

    /// Run `f` on the process in slot `pix`. Thread progress keeps it alive: a managed thread
    /// passes no progress point meanwhile, and another thread delays progress.
    ///
    /// Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw and the
    /// erts_thr_progress_unmanaged_delay of erts_proc_lookup_inc_refc), OTP-29.1.1.
    fn with_slot<R>(&self, pix: u32, f: impl FnOnce(&ProcRef) -> R) -> Option<R> {
        let mut result = None;
        let mut f = Some(f);
        self.with_slot_range(pix, pix.saturating_add(1), |process| {
            result = Some(f.take().expect("one slot callback is called once")(process));
        });
        result
    }

    /// Scan one range while delaying thread progress once for the whole chunk.
    // Port of erts/emulator/beam/erl_ptab.c:888 (ptab_list_bif_engine), OTP-29.1.1.
    // Out of line: inlined next to a managed-thread branch, LLVM hoists the thread-local address of
    // the tpd key above the branch and a managed caller still pays the lookup.
    #[inline(never)]
    pub(crate) fn with_slot_range(&self, first: u32, limit: u32, mut f: impl FnMut(&ProcRef)) {
        self.with_slot_range_inner(first, limit, None, &mut f);
    }

    /// Scan slots until the range ends or `max` occupied slots have been visited, returning
    /// the first slot after the scan. The single thread-progress scope matches the process-table
    /// scan in `erts_ptab_processes_next`.
    // Port of erts/emulator/beam/erl_ptab.c:1515 (erts_ptab_processes_next), OTP-29.1.1.
    #[inline(never)]
    fn with_slot_range_limit(
        &self,
        first: u32,
        limit: u32,
        max: usize,
        mut f: impl FnMut(&ProcRef),
    ) -> u32 {
        self.with_slot_range_inner(first, limit, Some(max), &mut f)
    }

    fn load_slot(&self, pix: u32) -> Option<ProcRef> {
        if pix >= self.ids.process_slot_count() {
            return None;
        }
        self.with_slot(pix, ProcRef::clone)
    }

    pub(crate) fn lookup(&self, pid: Pid) -> Option<ProcRef> {
        self.load_slot(self.index(pid))
            .filter(|process| process.pid() == pid)
    }

    /// Move the table interval past `ic`, so an element created later never shares it.
    // Port of erts/emulator/beam/utils.c:3324 (ensure_later_interval_nob), OTP-29.1.1.
    pub(super) fn ensure_later_interval_nob(&self, ic: u64) -> u64 {
        let curr = self.list.interval().load(Ordering::Relaxed);
        if curr > ic {
            return curr;
        }
        self.list.interval().fetch_add(1, Ordering::Relaxed) + 1
    }

    /// `erts_proc_lookup_raw(pid)`: `f` on the live process, without touching its reference
    /// count. The caller is a managed thread or holds an `erts_thr_progress_unmanaged_delay()`,
    /// which keeps the process struct alive during the lookup.
    // Port of erts/emulator/beam/erl_process_lock.h:1135 (erts_proc_lookup_raw), OTP-29.1.1.
    #[inline]
    pub(crate) fn erts_proc_lookup_raw<R>(
        &self,
        pid: Pid,
        f: impl FnOnce(&ProcRef) -> R,
    ) -> Option<R> {
        self.erts_proc_lookup_raw_word(pid.word(), f)
    }

    /// [`ErtsPTab::erts_proc_lookup_raw`] by the tagged pid word: `internal_pid_index` is the
    /// mask of the payload (`erts_ptab_id2pix`) and the element's `common.id` is compared with
    /// the word.
    // Port of erts/emulator/beam/erl_process_lock.h:1135 (erts_proc_lookup_raw), OTP-29.1.1.
    #[inline]
    pub(super) fn erts_proc_lookup_raw_word<R>(
        &self,
        word: u64,
        f: impl FnOnce(&ProcRef) -> R,
    ) -> Option<R> {
        // `ERTS_LC_ASSERT(erts_thr_progress_lc_is_delaying())`.
        #[cfg(debug_assertions)]
        assert!(thr_progress::erts_thr_progress_lc_is_delaying());
        let pix = ((word >> 4) as usize) & self.pix_mask;
        ProcRef::with_slot_managed(self.tab, pix, word, f)
    }

    // Port of erts/emulator/beam/erl_process_lock.c (erts_proc_lookup_raw_inc_refc), OTP-29.1.1.
    pub(crate) fn lookup_raw_inc_refc(&self, pid: Pid) -> Option<ProcRef> {
        let _dhndl = erts_thr_progress_unmanaged_delay();
        self.erts_proc_lookup_raw(pid, ProcRef::clone)
    }

    fn live_count(&self) -> usize {
        (0..self.ids.process_slot_count())
            .filter(|&pix| {
                self.ids
                    .process_slot_load(pix, Ordering::Acquire)
                    .is_some_and(|slot| !slot.is_null() && slot != self.ids.invalid_element())
            })
            .count()
    }

    /// Live pids in slots `first..limit`, at most `max`, and the slot after the last
    /// one inspected.
    ///
    /// Port of erts/emulator/beam/erl_ptab.c:1515 (erts_ptab_processes_next scan loop), OTP-29.1.1.
    fn pids_in_range(&self, first: u32, limit: u32, max: usize) -> (Vec<Pid>, u32) {
        let mut pids = Vec::new();
        let limit = limit.min(self.ids.process_slot_count());
        let scan_end = self.with_slot_range_limit(first, limit, max, |process| {
            pids.push(process.pid());
        });
        (pids, scan_end)
    }
}

/// Return the user priority of a live process.
// Port of erts/emulator/beam/erl_process.c:9444 (`erts_get_process_priority`), OTP-29.1.1.
pub fn erts_proc_priority(_esdp: &ErtsSchedulerData, pid: Pid) -> Option<Priority> {
    let process = erts_proc().lookup(pid)?;
    Some(process.user_priority())
}

/// Release a spawned child's main lock and schedule it on its initialized run queue
/// (erl_create_process: `erts_proc_unlock(p, locks)`, then `schedule_process`).
// Port of erts/emulator/beam/erl_process.c:13006-13121 (erl_create_process), OTP-29.1.1.
pub fn erts_schedule_spawned(spawned: SpawnedProcess) {
    let process = spawned.unlock();
    // erl_create_process passes the state it built; senders may have set bits since.
    process.schedule_process(process.proc_state().read_nob(), 0);
}

/// The `Process *` that `erts_proc_lookup_raw` returns: no reference count is taken, so it
/// is valid only inside the lookup (the managed thread passes no progress point meanwhile).
pub struct RawProc<'a> {
    pub(crate) process: &'a ProcRef,
}

impl RawProc<'_> {
    /// The process to which this lookup refers, valid for the duration of the lookup.
    pub fn proc_ref(&self) -> &ProcRef {
        self.process
    }

    /// The receiver's `p->state` while the raw process lookup is live.
    pub fn state(&self) -> PsFlg {
        self.process.proc_state().read_nob()
    }

    /// `ERTS_PROC_IN_DIRTY_STATE(p->state)`.
    // Port of erts/emulator/beam/erl_process.h:1367, OTP-29.1.1.
    pub fn in_dirty_state(&self) -> bool {
        in_dirty_state(self.process)
    }

    /// Try the target's MAIN lock without scheduling it or changing its scheduler data.
    // Port of erts/emulator/beam/beam_bif_load.c:634 (erts_internal_check_dirty_process_code_2).
    pub fn try_lock_main<R>(&self, body: impl FnOnce(&mut CP<'_>, PsFlg) -> R) -> Option<R> {
        erts_proc_trylock_main(self.process, body)
    }
}

/// `erts_proc_lookup_raw(pid)` by a thread with scheduler data `esdp`, and `f` on the found
/// process. `None`: no process with that id (`do_send` returns 0).
// Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw), OTP-29.1.1: a normal
// scheduler is a managed thread; a dirty one delays thread progress for the lookup.
pub fn erts_proc_lookup_raw<R>(
    esdp: &ErtsSchedulerData,
    to: Pid,
    f: impl FnOnce(&RawProc<'_>) -> R,
) -> Option<R> {
    // `!ERTS_SCHEDULER_IS_DIRTY(esdp)`: a normal scheduler is a managed thread.
    if esdp.as_normal().is_some() {
        erts_proc().erts_proc_lookup_raw(to, |process| f(&RawProc { process }))
    } else {
        dirty_proc_lookup_raw(to, f)
    }
}

/// [`erts_proc_lookup_raw`] on a dirty scheduler, an unmanaged thread: the lookup runs under
/// `erts_thr_progress_unmanaged_delay()`. Out of line, as erts' `erts_thr_progress_unmanaged_delay__`
/// is: the normal scheduler's lookup keeps no delay state across `f`.
#[cold]
#[inline(never)]
fn dirty_proc_lookup_raw<R>(to: Pid, f: impl FnOnce(&RawProc<'_>) -> R) -> Option<R> {
    let _dhndl = erts_thr_progress_unmanaged_delay();
    erts_proc().erts_proc_lookup_raw(to, |process| f(&RawProc { process }))
}

/// Look up a process that has not entered exit, as `erts_proc_lookup` does.
// Port of erts/emulator/beam/erl_process_lock.h (erts_proc_lookup), OTP-29.1.1.
pub fn erts_proc_lookup<R>(
    esdp: &ErtsSchedulerData,
    to: Pid,
    f: impl FnOnce(&RawProc<'_>) -> R,
) -> Option<R> {
    erts_proc_lookup_raw(esdp, to, |rp| {
        (!rp.state().intersects(psflg::EXITING)).then(|| f(rp))
    })
    .flatten()
}

/// Read the dirty running bits of a live process through the process table.
// Port of erts/emulator/beam/erl_process.c:9216 (erts_internal_is_process_executing_dirty_1),
// OTP-29.1.1.
pub fn erts_internal_is_process_executing_dirty_1(esdp: &ErtsSchedulerData, pid: Pid) -> bool {
    erts_proc_lookup(esdp, pid, |process| {
        process
            .state()
            .intersects(psflg::DIRTY_RUNNING | psflg::DIRTY_RUNNING_SYS)
    })
    .unwrap_or(false)
}

pub(crate) fn erts_ptab_delete_element(pid: Pid) {
    // Port of erts/emulator/beam/erl_process.c:14448-14456
    // (`erts_ptab_delete_element` while this process is still current), OTP-29.1.1.
    // One delete: the free-id ring hands the slot to the next spawn, and a second
    // delete of the same pix would destroy that process.
    erts_proc().erts_ptab_delete_element(pid.id);
}

impl Scheduler {
    /// Retain the process in `erts_proc_lookup(pid)` past the current progress point.
    // Port of erts/emulator/beam/erl_process.h (erts_proc_lookup, erts_proc_inc_refc).
    pub fn erts_proc_lookup_ref(&self, pid: Pid) -> Option<ProcRef> {
        erts_proc().lookup(pid)
    }
}

impl Scheduler {
    /// Run `f` on the state word (`p->state`, [`psflg`]) of `pid`.
    // Port of erts/emulator/beam/erl_process_lock.h:1135 (erts_proc_lookup_raw) followed by a
    // read or cmpxchg of `rp->state`, OTP-29.1.1.
    pub fn with_proc_state<R>(&self, pid: Pid, f: impl FnOnce(&ErtsPsState) -> R) -> Option<R> {
        erts_proc().erts_proc_lookup_raw(pid, |process| f(process.proc_state()))
    }
    /// Whether `pid` is alive with no exit started and no signals queued: the state word has none of
    /// `ERTS_PSFLG_EXITING | SIG_Q | MSG_SIG_IN_Q | NMSG_SIG_IN_Q`. `None` when the process is gone.
    // Port of erts/emulator/beam/erl_bif_info.c (is_process_alive_1: the state test before BIF_TRAP1),
    // OTP-29.1.1.
    // Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw: the thread-progress delay
    // only on an unmanaged thread, erts_thr_progress_is_managed_thread), OTP-29.1.1.
    pub fn is_quiet(&self, pid: Pid) -> Option<bool> {
        let check = |process: &ProcRef| {
            !process
                .proc_state()
                .read_acqb()
                .intersects(psflg::EXITING | psflg::SIG_Q | psflg::SIG_IN_Q)
        };
        let _dhndl = erts_thr_progress_unmanaged_delay();
        erts_proc().erts_proc_lookup_raw(pid, check)
    }
    /// [`Scheduler::is_quiet`] of a managed caller, by the tagged pid word
    /// (`erts_proc_lookup_raw(pid)` followed by the state test of `is_process_alive_1`).
    pub fn is_quiet_word(&self, word: u64) -> Option<bool> {
        erts_proc().erts_proc_lookup_raw_word(word, |process| {
            !process
                .proc_state()
                .read_acqb()
                .intersects(psflg::EXITING | psflg::SIG_Q | psflg::SIG_IN_Q)
        })
    }
}

impl Scheduler {
    #[cfg(test)]
    /// Spawn a normal-priority process with no code to run yet.
    pub(crate) fn spawn(&self) -> Option<Pid> {
        self.spawn_priority(Priority::Normal)
    }
    #[cfg(test)]
    /// Insert a child at `priority` with its main lock held by the caller, who schedules it
    /// with [`erts_schedule_spawned`] or [`Self::schedule_spawned`].
    pub(crate) fn spawn_unscheduled_handle(&self, priority: Priority) -> Option<SpawnedProcess> {
        let run_queue = runq_word(creator_run_queue(), false);
        erts_proc().insert(priority, run_queue, arinsal_term::StcFlags::EMPTY)
    }
    /// Insert a child whose fields `build` writes into the allocated block and `init` sets up
    /// in place while the creator holds its locks, on the one-based scheduler `scheduler_id`
    /// when given; the caller schedules it with [`erts_schedule_spawned`].
    ///
    /// Port of erts/emulator/beam/erl_process.c (erl_create_process: alloc_process, then the
    /// fields initialized in place), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn spawn_unscheduled_init(
        &self,
        build: impl FnOnce(crate::proc_create::raw::ProcessBlock),
        init: impl FnOnce(Pid, &mut CP<'_>),
        priority: Priority,
        scheduler_id: Option<usize>,
        off_heap_msgq: bool,
    ) -> Option<SpawnedProcess> {
        let bound = scheduler_id.map(|id| {
            debug_assert!((1..=erts_no_schedulers()).contains(&id));
            id - 1
        });
        erts_proc().insert_init(
            build,
            init,
            priority,
            bound.map_or_else(
                || runq_word(creator_run_queue(), false),
                |worker| runq_word(runq(worker), true),
            ),
            arinsal_term::StcFlags::EMPTY,
            off_heap_msgq,
        )
    }

    /// [`Self::spawn_unscheduled_init`] for a child of `parent`: an unbound child inherits its
    /// parent's run queue, and `static_flags` is `p->static_flags`.
    // Port of erts/emulator/beam/erl_process.c (erl_create_process/alloc_process), OTP-29.1.1.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)] // The ErlSpawnOpts fields erl_create_process reads.
    pub(crate) fn spawn_unscheduled_child_init(
        &self,
        parent: &Process,
        build: impl FnOnce(crate::proc_create::raw::ProcessBlock),
        init: impl FnOnce(Pid, &mut CP<'_>),
        priority: Priority,
        scheduler_id: Option<usize>,
        static_flags: arinsal_term::StcFlags,
        off_heap_msgq: bool,
    ) -> Option<SpawnedProcess> {
        let bound = scheduler_id.map(|id| {
            debug_assert!((1..=erts_no_schedulers()).contains(&id));
            id - 1
        });
        erts_proc().insert_init(
            build,
            init,
            priority,
            bound.map_or_else(
                || {
                    runq_word(
                        run_queue::raw::runq_from_ptr(parent.get_runq_proc().0),
                        false,
                    )
                },
                |worker| runq_word(runq(worker), true),
            ),
            static_flags,
            off_heap_msgq,
        )
    }
    #[cfg(test)]
    /// [`Self::spawn_unscheduled_handle`] bound to the one-based scheduler `scheduler_id`.
    pub(crate) fn spawn_unscheduled_on_handle(
        &self,
        scheduler_id: usize,
        priority: Priority,
    ) -> Option<SpawnedProcess> {
        debug_assert!((1..=erts_no_schedulers()).contains(&scheduler_id));
        erts_proc().insert(
            priority,
            runq_word(runq(scheduler_id - 1), true),
            arinsal_term::StcFlags::EMPTY,
        )
    }
    /// Release the main lock of a child returned by `spawn_unscheduled_*` and schedule it, from
    /// a thread that is not a normal scheduler (erl_create_process's `schedule_process`).
    // Port of erts/emulator/beam/erl_process.c:13006-13121 (erl_create_process), OTP-29.1.1.
    pub fn schedule_spawned(&self, spawned: SpawnedProcess) {
        // A thread that is not a managed scheduler passes no progress point of its own: the
        // reference taken before the unlock keeps the child alive if it exits at once.
        let counted = spawned.process.inc_refc();
        spawned.unlock();
        // erl_create_process passes the state it built; senders may have set bits since.
        counted.schedule_process(counted.proc_state().read_nob(), 0);
    }
    /// Spawn onto the boot run queue after initializing the task and `p->u.initial` in place.
    // Port of erts/emulator/beam/erl_process.c:12610-12614 (erl_create_process), OTP-29.1.1.
    pub(crate) fn spawn_priority_on_init(
        &self,
        build: impl FnOnce(crate::proc_create::raw::ProcessBlock),
        init: impl FnOnce(Pid, &mut CP<'_>),
        priority: Priority,
        worker: usize,
        static_flags: arinsal_term::StcFlags,
        off_heap_msgq: bool,
    ) -> Option<Pid> {
        debug_assert!(worker < erts_no_schedulers());
        let spawned = erts_proc().insert_init(
            build,
            init,
            priority,
            runq_word(runq(worker), false),
            static_flags,
            off_heap_msgq,
        )?;
        let pid = spawned.pid();
        // erl_create_process: `erts_proc_unlock(p, locks)`, then schedule_process with the
        // entry on run queue `worker`.
        erts_schedule_spawned(spawned);
        Some(pid)
    }
    #[cfg(test)]
    /// Spawn a task at a chosen scheduler priority.
    pub(crate) fn spawn_priority(&self, priority: Priority) -> Option<Pid> {
        let spawned = self.spawn_unscheduled_handle(priority)?;
        let pid = spawned.pid;
        self.schedule_spawned(spawned);
        Some(pid)
    }
    /// User priority of a live process.
    pub fn process_priority(&self, pid: Pid) -> Option<Priority> {
        erts_proc().erts_proc_lookup_raw(pid, |process| process.user_priority())
    }
}

impl Scheduler {
    /// Whether a pid currently identifies a live task.
    // Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw: a managed thread
    // delays no thread progress), OTP-29.1.1.
    pub fn lookup(&self, pid: Pid) -> bool {
        self.with_proc_lookup_raw(pid, |_| ()).is_some()
    }

    /// Whether a pid identifies a process that has yet to begin exiting.
    // Port of erts/emulator/beam/erl_process_lock.h (erts_proc_lookup), OTP-29.1.1.
    pub fn erts_proc_lookup(&self, pid: Pid) -> bool {
        self.with_proc_lookup_raw(pid, |process| {
            !process.proc_state().read_acqb().intersects(psflg::EXITING)
        }) == Some(true)
    }

    /// Look up the full pid before executing `f`, including a receiver that is exiting.
    // Port of erts/emulator/beam/erl_process_lock.h (erts_proc_lookup_raw), OTP-29.1.1.
    // The callers run on any thread: `erts_thr_progress_unmanaged_delay()` around the lookup,
    // a no-op on a managed thread (erts_thr_progress_is_managed_thread).
    pub fn with_proc_lookup_raw<R>(&self, pid: Pid, f: impl FnOnce(&ProcRef) -> R) -> Option<R> {
        let _dhndl = erts_thr_progress_unmanaged_delay();
        erts_proc().erts_proc_lookup_raw(pid, f)
    }

    /// The tracer references of `pid` (`common.tracee.first_ref`), read under its
    /// ERTS_PROC_LOCK_TRACE, or `None` when no process has that pid.
    // Port of erts/emulator/beam/erl_trace.c (get_tracer_ref on a process locked with
    // ERTS_PROC_LOCK_TRACE), OTP-29.1.1.
    pub fn erts_proc_tracee(&self, pid: Pid) -> Option<ErtsTracerRefOwners> {
        erts_proc()
            .lookup(pid)
            .map(|process| process.snapshot_tracee())
    }

    /// `ERTS_TRACE_FLAGS(erts_proc_lookup(pid))`: the trace flags summary word of `pid`, read
    /// without a lock, or `None` when no process has that pid.
    // Port of erts/emulator/beam/erl_ptab.h (ERTS_P_ALL_TRACE_FLAGS: `common.tracee.
    // all_trace_flags`, read by other processes without a lock), OTP-29.1.1.
    pub fn erts_proc_trace_flags(&self, pid: Pid) -> Option<u32> {
        erts_proc()
            .lookup(pid)
            .map(|process| process.trace_flags_word().load(Ordering::Acquire))
    }

    /// The process table interval the live task with this pid started in.
    /// Port of erts/emulator/beam/erl_db.c (heir_started_interval), OTP-29.1.1.
    pub fn started_interval(&self, pid: Pid) -> Option<u64> {
        erts_proc()
            .lookup(pid)
            .map(|process| process.started_interval())
    }
    /// `p->static_flags` of the live process `pid`, read without its lock: erl_create_process
    /// sets it before the process is published and nothing writes it later.
    ///
    /// Port of erts/emulator/beam/erl_bif_info.c (erts_internal_is_system_process_1:
    /// `erts_proc_lookup(pid)->static_flags`), OTP-29.1.1.
    pub fn static_flags(&self, pid: Pid) -> Option<arinsal_term::StcFlags> {
        erts_proc()
            .lookup(pid)
            .map(|process| process.static_flags())
    }
    /// [`Self::started_interval`] of a new ETS heir, after making sure the table interval is
    /// later, so a later incarnation of the same pid starts in a different interval.
    ///
    /// Port of erts/emulator/beam/erl_db.c (set_heir) and utils.c
    /// (ensure_later_interval_nob), OTP-29.1.1.
    pub fn heir_started_interval(&self, pid: Pid) -> Option<u64> {
        let started = self.started_interval(pid)?;
        erts_proc().ensure_later_interval_nob(started);
        Some(started)
    }
}

impl Scheduler {
    /// Number of live process table elements, O(1) like `erts_ptab_count`.
    pub fn process_count(&self) -> usize {
        erts_proc().erts_ptab_count()
    }
    /// Number of live tasks; this scan is for diagnostics.
    pub fn live_count(&self) -> usize {
        erts_proc().live_count()
    }
}

impl Scheduler {
    /// Inspect or set the next free process table id for internal-state tests.
    ///
    /// Returns the data of the next pid to hand out (the invalid data when the table is full).
    pub fn test_next_process_id(&self, set: bool, next_id: u64) -> u64 {
        erts_proc().erts_ptab_test_next_id(set, next_id)
    }

    /// Process-table slot of a pid; `erlang:processes/0` lists pids in this order.
    pub fn process_table_index(&self, pid: Pid) -> u32 {
        erts_proc().index(pid)
    }

    /// Live pids in process-table slots `first..limit`, at most `max`, and the slot
    /// after the last one inspected (`erts_ptab_processes_next`).
    pub fn pids_in_table_range(&self, first: u32, limit: u32, max: usize) -> (Vec<Pid>, u32) {
        erts_proc().pids_in_range(first, limit, max)
    }

    /// Bytes reported by `erts_ptab_mem_size(&erts_proc)`.
    // Port of erts/emulator/beam/erl_ptab.c:349 (erts_ptab_mem_size), OTP-29.1.1.
    pub fn process_table_bytes(&self) -> u64 {
        erts_proc().erts_ptab_mem_size()
    }

    /// Process-table size (`erlang:system_info(process_limit)`).
    pub fn process_table_size(&self) -> u32 {
        erts_proc().erts_ptab_max()
    }
    /// The number of BIF timers in `pid`'s bif-timer tree (`p->bif_timers`).
    pub fn bif_timers_of(&self, pid: Pid) -> usize {
        erts_proc()
            .erts_proc_lookup_raw(pid, |process| {
                let mut btm = process.lock_btm();
                if process.proc_state().read_acqb().intersects(psflg::EXITING) {
                    return 0;
                }
                process.bif_timers(&mut btm).len()
            })
            .unwrap_or(0)
    }
}
