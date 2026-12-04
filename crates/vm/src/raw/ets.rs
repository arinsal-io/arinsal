//! Raw ETS table pointers.
// Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.

use crate::Process;
use arinsal_ets::flxctr::{ATOMICS_PER_CACHE_LINE, BegunSnapshot};
use arinsal_sched::{ErtsSchedulerData, ErtsThrPrgrLaterOp, ProcRef, psflg};
use arinsal_term::{MagicBin, Term};
use std::cell::{Cell, UnsafeCell};
use std::sync::Arc;
use std::sync::atomic::Ordering;

// Port of erts/emulator/beam/erl_flxctr.c (DecentralizedReadSnapshotInfo), OTP-29.1.1.
struct DecentralizedReadSnapshotInfo {
    later_op: ErtsThrPrgrLaterOp,
    process: usize,
    work: Cell<Option<BegunSnapshot>>,
    result: UnsafeCell<[isize; ATOMICS_PER_CACHE_LINE]>,
    structure_words: usize,
}

// SAFETY: the aux callback alone takes work and writes result. Only the requesting
// process has the magic reference, and STATUS prevents it from reading until resume.
unsafe impl Sync for DecentralizedReadSnapshotInfo {}

arinsal_term::magic_payload!(DecentralizedReadSnapshotInfo => erts_flxctr_read_ctx_bin_dtor);

// Port of erts/emulator/beam/erl_flxctr.c (ErtsFlxCtrWakeUpLaterInfo), OTP-29.1.1.
struct ErtsFlxCtrWakeUpLaterInfo {
    later_op: ErtsThrPrgrLaterOp,
    process: usize,
}

arinsal_term::magic_payload!(ErtsFlxCtrWakeUpLaterInfo => erts_flxctr_wait_dtor);

/// Read the counters from a snapshot reference returned by an info trap.
// Port of erts/emulator/beam/erl_flxctr.c (erts_flxctr_get_snapshot_result_after_trap), OTP-29.1.1.
pub(crate) fn snapshot_result_of(term: Term) -> Option<arinsal_ets::CounterValues> {
    term.with_magic_payload::<DecentralizedReadSnapshotInfo, _>(|info| {
        // SAFETY: the reference is private to the trap, which resumes only after aux work
        // has published the result and released STATUS.
        let result = unsafe { &*info.result.get() };
        arinsal_ets::CounterValues {
            size: result[arinsal_ets::NITEMS_COUNTER_ID],
            memory_words: info.structure_words
                + result[arinsal_ets::MEM_COUNTER_ID].max(0) as usize,
        }
    })
}

/// Suspend the caller and publish the result through its magic reference after thread progress.
// Port of erts/emulator/beam/erl_flxctr.c (erts_flxctr_snapshot), OTP-29.1.1.
pub(crate) fn schedule_snapshot(
    process: &mut Process,
    esdp: &ErtsSchedulerData<Process>,
    work: BegunSnapshot,
    structure_words: usize,
) -> Term {
    let refn = esdp.erts_sched_make_ref_in_array();
    let bin = MagicBin::with_erts_payload_size_and_refn(
        DecentralizedReadSnapshotInfo {
            later_op: ErtsThrPrgrLaterOp::new(),
            process: retain_snapshot_requester(process),
            work: Cell::new(Some(work)),
            result: UnsafeCell::new([0; ATOMICS_PER_CACHE_LINE]),
            structure_words,
        },
        std::mem::size_of::<DecentralizedReadSnapshotInfo>(),
        refn,
    );
    let reference =
        arinsal_term::TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
            .magic_ref(bin.clone());
    let info = crate::code_ix::raw_magic_payload::<DecentralizedReadSnapshotInfo>(&bin);
    schedule_snapshot_later_op(
        process,
        esdp,
        thr_prg_wake_up_and_count,
        &bin,
        &info.later_op,
    );
    reference
}

/// Suspend a caller that lost the counter-array exchange until it can try again.
// Port of erts/emulator/beam/erl_flxctr.c (suspend_until_thr_prg), OTP-29.1.1.
pub(crate) fn suspend_until_thr_prg(process: &mut Process, esdp: &ErtsSchedulerData<Process>) {
    let bin = MagicBin::with_erts_payload_size_and_refn(
        ErtsFlxCtrWakeUpLaterInfo {
            later_op: ErtsThrPrgrLaterOp::new(),
            process: retain_snapshot_requester(process),
        },
        std::mem::size_of::<ErtsFlxCtrWakeUpLaterInfo>(),
        esdp.erts_sched_make_ref_in_array(),
    );
    let info = crate::code_ix::raw_magic_payload::<ErtsFlxCtrWakeUpLaterInfo>(&bin);
    schedule_snapshot_later_op(process, esdp, thr_prg_wake_up_later, &bin, &info.later_op);
}

fn retain_snapshot_requester(process: &Process) -> usize {
    process
        .signal_probe()
        .expect("snapshot caller holds MAIN")
        .erts_proc_inc_refc::<Process>()
        .into_raw() as usize
}

// Port of erts/emulator/beam/erl_flxctr.c (erts_flxctr_snapshot, suspend_until_thr_prg),
// OTP-29.1.1.
fn schedule_snapshot_later_op(
    process: &mut Process,
    esdp: &ErtsSchedulerData<Process>,
    callback: fn(*mut ()),
    bin: &MagicBin,
    later_op: &ErtsThrPrgrLaterOp,
) {
    crate::suspend::suspend_self(process);
    if process.heap.abi.fcalls > 0 {
        esdp.add_virtual_reds(process.heap.abi.fcalls as u32);
    }
    process.heap.abi.fcalls = 0;
    let data = MagicBin::as_ptr(bin) as *mut ();
    std::mem::forget(bin.clone());
    arinsal_sched::erts_schedule_thr_prgr_later_op(esdp, callback, data, later_op.as_list_node());
}

// Port of erts/emulator/beam/erl_flxctr.c (thr_prg_wake_up_and_count), OTP-29.1.1.
fn thr_prg_wake_up_and_count(data: *mut ()) {
    let bin = crate::code_ix::magic_from_later_data(data);
    let info = crate::code_ix::raw_magic_payload::<DecentralizedReadSnapshotInfo>(&bin);
    let work = info.work.take().expect("a snapshot has one aux callback");
    // SAFETY: the suspended caller cannot read this result until STATUS has been released.
    let result = unsafe { &mut *info.result.get() };
    let old = work.complete(result);
    resume_snapshot_requester(info.process, old);
}

// Port of erts/emulator/beam/erl_flxctr.c (thr_prg_wake_up_later), OTP-29.1.1.
fn thr_prg_wake_up_later(data: *mut ()) {
    let bin = crate::code_ix::magic_from_later_data(data);
    let info = crate::code_ix::raw_magic_payload::<ErtsFlxCtrWakeUpLaterInfo>(&bin);
    resume_snapshot_requester(info.process, ());
}

// Port of erts/emulator/beam/erl_flxctr.c (thr_prg_wake_up_and_count, thr_prg_wake_up_later),
// OTP-29.1.1.
fn resume_snapshot_requester(process: usize, old_array: impl Sized) {
    // SAFETY: the aux callback runs once and consumes the reference retained by its request.
    let process = unsafe { ProcRef::<Process>::from_raw(process as *mut ()) };
    let mut status = process.lock_status();
    if process.proc_state().load(Ordering::Relaxed) & (psflg::EXITING | psflg::FREE) == 0 {
        arinsal_sched::erts_get_scheduler_data::<Process, _>(|esdp| {
            arinsal_sched::erts_resume_process_locked(esdp, &process, &mut status);
        })
        .expect("snapshot aux work runs on a scheduler");
    }
    drop(old_array);
}

/// `ErtsEtsAllReq` retains one process reference for each scheduler's reply.
pub(crate) struct EtsAllRequest {
    pub(crate) refn: [u32; 3],
    links: Box<[EtsAllRequestLink]>,
}

// Port of erts/emulator/beam/erl_db.c:3726 (ets_internal_request_all_0), OTP-29.1.1.
pub(crate) fn schedule_ets_all_request(schedulers: usize, request: &Arc<EtsAllRequest>) {
    let ptr = Arc::into_raw(Arc::clone(request));
    // SAFETY: each queued scheduler gets one reference to the common request. The requester
    // keeps its original reference and starts its own request after publication.
    unsafe {
        for _ in 2..schedulers {
            Arc::increment_strong_count(ptr);
        }
        arinsal_sched::erts_schedule_multi_misc_aux_work(
            true,
            1,
            schedulers,
            scheduled_ets_all_request,
            ptr.cast_mut().cast(),
        );
    }
}

// Port of erts/emulator/beam/erl_db.c (handle_ets_all_request), OTP-29.1.1.
unsafe fn scheduled_ets_all_request(arg: *mut std::ffi::c_void) {
    // SAFETY: schedule_ets_all_request assigned one reference to this scheduler.
    let request = unsafe { Arc::from_raw(arg.cast::<EtsAllRequest>()) };
    crate::natives::erl_db::scheduled_ets_all_request(request);
}

// Port of erts/emulator/beam/erl_db.c:625 (delete_sched_table), OTP-29.1.1.
pub(crate) fn schedule_remove_sched_table(tid: usize, table: arinsal_ets::OwnedTable) {
    // SAFETY: the scheduler's list keeps the table alive until its scheduled removal.
    unsafe {
        arinsal_sched::erts_schedule_misc_aux_work(
            tid,
            scheduled_remove_sched_table,
            std::ptr::with_exposed_provenance_mut(table.address()),
        );
    }
}

// Port of erts/emulator/beam/erl_db.c (scheduled_remove_sched_table), OTP-29.1.1.
unsafe fn scheduled_remove_sched_table(arg: *mut std::ffi::c_void) {
    // SAFETY: the scheduler's list still owns its reference to this table.
    let table = unsafe { arinsal_ets::raw::owned_table_from_address(arg.addr()) }.unwrap();
    crate::natives::erl_db::scheduled_remove_sched_table(table);
}

struct EtsAllRequestLink {
    next: Cell<*const EtsAllRequest>,
    prev: Cell<*const EtsAllRequest>,
    recipient: Cell<Option<ProcRef<Process>>>,
}

// SAFETY: the slot belongs to one scheduler. It alone reads and writes the links and takes
// its recipient reference. Once all schedulers are suspended, teardown owns all slots.
unsafe impl Sync for EtsAllRequestLink {}

// SAFETY: the raw links name requests retained by the owning scheduler's ring. Moving a
// reference to the request between schedulers does not move the allocation or its links.
unsafe impl Send for EtsAllRequestLink {}

impl EtsAllRequest {
    // Port of erts/emulator/beam/erl_db.c (ets_internal_request_all_0), OTP-29.1.1.
    pub(crate) fn new(recipient: ProcRef<Process>, refn: [u32; 3], schedulers: usize) -> Arc<Self> {
        let mut links = Vec::with_capacity(schedulers);
        for _ in 1..schedulers {
            links.push(EtsAllRequestLink::new(recipient.clone()));
        }
        links.push(EtsAllRequestLink::new(recipient));
        Arc::new(Self {
            refn,
            links: links.into_boxed_slice(),
        })
    }

    pub(crate) fn take_recipient(&self, ix: usize) -> ProcRef<Process> {
        self.links[ix]
            .recipient
            .take()
            .expect("one reply per scheduler")
    }
}

impl EtsAllRequestLink {
    fn new(recipient: ProcRef<Process>) -> Self {
        Self {
            next: Cell::new(std::ptr::null()),
            prev: Cell::new(std::ptr::null()),
            recipient: Cell::new(Some(recipient)),
        }
    }
}

/// Circular `ErtsEtsAllYieldData.queue`, using the current scheduler's links in each request.
pub(crate) struct EtsAllRequests(*const EtsAllRequest);

impl Default for EtsAllRequests {
    fn default() -> Self {
        Self(std::ptr::null())
    }
}

impl EtsAllRequests {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_null()
    }

    // Port of erts/emulator/beam/erl_db.c (handle_ets_all_request), OTP-29.1.1.
    pub(crate) fn push(&mut self, ix: usize, request: Arc<EtsAllRequest>) {
        let ptr = Arc::into_raw(request);
        // SAFETY: the queue owns the Arc just converted to a raw pointer and owns each
        // preexisting request in the ring. Only scheduler ix accesses these links.
        unsafe {
            let request = &*ptr;
            let link = &request.links[ix];
            if self.is_empty() {
                link.next.set(ptr);
                link.prev.set(ptr);
                self.0 = ptr;
            } else {
                let first = &self
                    .0
                    .as_ref()
                    .expect("nonempty ETS all request queue")
                    .links[ix];
                let last = first.prev.get();
                link.next.set(self.0);
                link.prev.set(last);
                first.prev.set(ptr);
                (&*last).links[ix].next.set(ptr);
            }
        }
    }

    // Port of erts/emulator/beam/erl_db.c (erts_handle_yielded_ets_all_request), OTP-29.1.1.
    pub(crate) fn pop(&mut self, ix: usize) -> Option<Arc<EtsAllRequest>> {
        if self.is_empty() {
            return None;
        }
        let ptr = self.0;
        // SAFETY: all pointers name Arcs owned by this scheduler's ring. Unlinking the
        // head transfers precisely its ring reference to the returned Arc.
        unsafe {
            let link = &(&*ptr).links[ix];
            let next = link.next.get();
            if next == ptr {
                self.0 = std::ptr::null();
            } else {
                let prev = link.prev.get();
                (&*next).links[ix].prev.set(prev);
                (&*prev).links[ix].next.set(next);
                self.0 = next;
            }
            Some(Arc::from_raw(ptr))
        }
    }
}

/// The `DbTable *` that `db_get_table_aux` resolved on this normal scheduler.
///
/// Built only by [`tid2tab`] and [`name_tab_lookup`]; not `Send`, so it is used on the scheduler
/// that resolved it, before that scheduler can report thread progress.
pub(crate) struct DbTablePtr(std::ptr::NonNull<arinsal_ets::DbTable>);

impl DbTablePtr {
    /// Run the BIF body on the resolved table.
    #[inline(always)]
    pub(crate) fn with<R>(self, body: impl FnOnce(&arinsal_ets::DbTable) -> R) -> R {
        // SAFETY: the pointer was read from a tid or name bucket on this normal scheduler during
        // the current BIF. Unlinked tables are freed only by a later-op after thread progress,
        // which this scheduler does not report before the BIF returns.
        body(unsafe { self.0.as_ref() })
    }
}

/// Resolve a tid term (`tid2tab`).
// Port of erts/emulator/beam/erl_db.c (tid2tab, btid2tab), OTP-29.1.1.
#[inline(always)]
pub(crate) fn tid2tab(term: arinsal_term::Term) -> Result<DbTablePtr, arinsal_ets::EtsError> {
    debug_assert_ne!(arinsal_sched::erts_get_scheduler_id(), 0);
    arinsal_ets::Tid::term_table(term).map(DbTablePtr)
}

/// Resolve the magic binary retained by a trapping ETS BIF.
// Port of erts/emulator/beam/erl_db.c (btid2tab), OTP-29.1.1.
pub(crate) fn btid2tab(tid: &arinsal_ets::Tid) -> Option<DbTablePtr> {
    debug_assert_ne!(arinsal_sched::erts_get_scheduler_id(), 0);
    tid.table_pointer().map(DbTablePtr)
}

/// Create and link a table on the scheduler of its owner.
// Port of erts/emulator/beam/erl_db.c (ets_new_2, db_create_table), OTP-29.1.1.
pub(crate) fn db_create_table(
    db: &arinsal_ets::Db,
    tables: &arinsal_ets::SchedulerTables,
    cursor: &mut arinsal_ets::EtsAllCursor,
    options: arinsal_ets::TableOptions,
    refn: [u32; 3],
    owner_tables: impl FnMut(&arinsal_ets::DbTable, bool) -> Result<(), arinsal_ets::EtsError>,
) -> Result<arinsal_ets::Tid, arinsal_ets::EtsError> {
    // SAFETY: ets_new_2 runs on a normal scheduler. It links the table under the owner's
    // STATUS lock; only ETS work on normal schedulers can reach the table.
    unsafe { db.create_with_magic_ref_numbers(tables, cursor, options, refn, owner_tables) }
}

/// Take the name-bucket locks in the order required by `ets_rename_2`.
// Port of erts/emulator/beam/erl_db.c (ets_rename_2), OTP-29.1.1.
pub(crate) fn lock_rename_names(
    old: Option<arinsal_term::Atom>,
    new: arinsal_term::Atom,
) -> arinsal_ets::raw::RenameNameLocks {
    // SAFETY: only the scheduled rename BIF takes these locks before resolving its table.
    unsafe { arinsal_ets::raw::RenameNameLocks::lock(old, new) }
}

/// Resolve an atom through its thread-progress-protected name bucket.
// Port of erts/emulator/beam/erl_db.c (meta_name_tab_bucket, db_get_table_aux), OTP-29.1.1.
#[inline(always)]
pub(crate) fn name_tab_lookup(name: arinsal_term::Atom) -> Option<DbTablePtr> {
    debug_assert_ne!(arinsal_sched::erts_get_scheduler_id(), 0);
    // SAFETY: ETS BIFs run on a normal scheduler. The bucket vector and the table it names are
    // freed only after this scheduler passes thread progress, after the BIF.
    unsafe { arinsal_ets::raw::meta_name_tab_lookup(name) }.map(DbTablePtr)
}

/// Retain the table pointer stored in `ERTS_PSD_ETS_OWNED_TABLES` as the list's direct identity.
// Port of erts/emulator/beam/erl_db.c (`erts_psd_get` in `erts_db_process_exiting`), OTP-29.1.1.
pub(crate) fn owned_table_from_word(word: usize) -> Option<arinsal_ets::OwnedTable> {
    if word == 0 {
        return None;
    }
    // SAFETY: callers read this word while holding ERTS_PROC_LOCK_STATUS. Its owner-list links
    // keep the table allocation live until the owner unlinks it under the same lock.
    unsafe { arinsal_ets::raw::owned_table_from_address(word) }
}

// Port of erts/emulator/beam/erl_db.c (ets_delete_trap), OTP-29.1.1.
pub(crate) fn delete_trap_table(continuation: Term) -> arinsal_ets::OwnedTable {
    let word = arinsal_term::raw::with_bignum_digits(continuation, |digits, negative| {
        assert!(!negative);
        let &[word] = digits else {
            unreachable!("ets:delete packs one pointer word")
        };
        word as usize
    })
    .expect("ets:delete packs its table pointer into the trap bignum");
    // SAFETY: this hidden trap is entered only by the deleting process. Its MAIN lock keeps
    // the same process from entering exit, and its owned-table link retains the allocation.
    unsafe { arinsal_ets::raw::owned_table_from_address(word) }
        .expect("a live delete continuation points to its owned table")
}

/// Reconstitute the current `ERTS_PSD_ETS_FIXED_TABLES` circular-list head.
pub(crate) fn process_fixations_from_word(word: usize) -> arinsal_ets::raw::ProcessFixations {
    if word == 0 {
        arinsal_ets::raw::ProcessFixations::new()
    } else {
        // SAFETY: callers read this word with ERTS_PROC_LOCK_MAIN. Nodes leave this list only
        // while the same lock is held, and each node remains allocated until then.
        unsafe { arinsal_ets::raw::ProcessFixations::from_word(word) }
    }
}
