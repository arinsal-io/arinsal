//! Raw access to the `GenericBp` chains that hang off `ErtsCodeInfo.gen_bp`.
//!
//! Port of erts/emulator/beam/beam_bp.c and beam_bp.h (`GenericBp`, `ErtsCodeInfo.u.gen_bp`),
//! OTP-29.1.1. Readers (the breakpoint fragments, through `erts_generic_breakpoint`) walk the
//! chain without a lock and read only the active slot of each `GenericBp`; the holder of the
//! code modification permission is the only writer, changes only the staging
//! slot and relinks the chain across code barriers, exactly as `set_function_break`,
//! `erts_install_additional_session_bp`, `consolidate_bp_data` and `erts_free_breakpoints` do.

use super::{
    BpCount, BpMetaTracer, GenericBpData, TimemBucket, consolidate_bp_data_session,
    erts_active_bp_ix, erts_staging_bp_ix,
};
use crate::module::ModuleInstance;
use crate::trace::raw::SessionPointer;
use arinsal_alloc::ethread::{ErtsMtx, EthrMutexGuard};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_term::{ErtsCodeInfo, Term};
use arinsal_thr_progress::erts_cache_aligned;
use std::cell::UnsafeCell;
use std::marker::PhantomData;
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicIsize, AtomicPtr, AtomicUsize, Ordering};

// Port of erts/emulator/beam/beam_bp.c (Alloc, Free), OTP-29.1.1.
const BPD: ErtsAlcType = ErtsAlcType::from_number(arinsal_alloc::types::type_value("BPD")).unwrap();

fn alloc_bpd(bytes: usize) -> NonNull<u8> {
    erts_alloc_fnf(BPD, bytes).unwrap_or_else(|_| erts_alloc_enomem(BPD, bytes))
}

// Port of erts/emulator/beam/sys.h (erts_refc_inc), OTP-29.1.1.
pub(super) fn erts_refc_inc(refc: &AtomicIsize, min_val: isize) {
    let old = refc.fetch_add(1, Ordering::Relaxed);
    debug_assert!(old >= min_val - 1);
}

// Port of erts/emulator/beam/sys.h (erts_refc_dectest), OTP-29.1.1.
fn erts_refc_dectest(refc: &AtomicIsize) -> isize {
    let old = refc.fetch_sub(1, Ordering::Relaxed);
    debug_assert!(old > 0);
    old - 1
}

// Port of erts/emulator/beam/beam_bp.c (set_function_break: BpMetaTracer), OTP-29.1.1.
pub(super) fn bp_meta_alloc(tracer: Option<&crate::trace::ErtsTracer>) -> NonNull<BpMetaTracer> {
    let ptr = alloc_bpd(size_of::<BpMetaTracer>()).cast::<BpMetaTracer>();
    let refc = AtomicIsize::new(1);
    let tracer = crate::trace::AtomicErtsTracer::new(tracer.cloned().unwrap_or_default());
    // SAFETY: this is a fresh, aligned BPD block sized for BpMetaTracer.
    unsafe { ptr.write(BpMetaTracer { tracer, refc }) };
    ptr
}

// Port of erts/emulator/beam/beam_bp.c (bp_meta_unref), OTP-29.1.1.
pub(super) fn bp_meta_unref(ptr: NonNull<BpMetaTracer>) {
    // SAFETY: the caller releases one live slot reference under code modification permission.
    // On the last reference the prior active slot is past its thread progress barrier.
    unsafe {
        if erts_refc_dectest(&ptr.as_ref().refc) <= 0 {
            std::ptr::drop_in_place(ptr.as_ptr());
            erts_free(BPD, ptr.cast());
        }
    }
}

// Port of erts/emulator/beam/beam_bp.c (set_function_break: BpCount), OTP-29.1.1.
pub(super) fn bp_count_alloc() -> NonNull<BpCount> {
    let ptr = alloc_bpd(size_of::<BpCount>()).cast::<BpCount>();
    let refc = AtomicIsize::new(1);
    // SAFETY: this is a fresh, aligned BPD block sized for BpCount.
    unsafe {
        ptr.write(BpCount {
            acount: AtomicUsize::new(0),
            refc,
        });
    }
    ptr
}

// Port of erts/emulator/beam/beam_bp.c (bp_count_unref), OTP-29.1.1.
pub(super) fn bp_count_unref(ptr: NonNull<BpCount>) {
    // SAFETY: the caller releases one live slot reference. The barrier protects active readers
    // until the prior active slot becomes mutable; a zero refcount leaves no readers.
    if erts_refc_dectest(unsafe { &ptr.as_ref().refc }) <= 0 {
        erts_free(BPD, ptr.cast());
    }
}

impl GenericBpData {
    /// `bp->meta_tracer`, when `ERTS_BPF_META_TRACE` is set.
    pub(crate) fn meta_tracer(&self) -> &BpMetaTracer {
        // SAFETY: the slot's reference keeps this allocation live for the slot borrow.
        unsafe { self.meta_tracer.unwrap().as_ref() }
    }

    pub(super) fn bp_count(&self) -> &BpCount {
        // SAFETY: the slot's reference keeps this allocation live for the slot borrow.
        unsafe { self.count.unwrap().as_ref() }
    }

    /// `bp->count->acount`, when `ERTS_BPF_COUNT` is set.
    pub(crate) fn count(&self) -> &AtomicUsize {
        &self.bp_count().acount
    }

    /// `bp->time`, when `ERTS_BPF_TIME_TRACE` is set.
    pub(crate) fn time(&self) -> TimemTrace<'_> {
        TimemTrace(self.time.as_ref().unwrap())
    }

    /// `bp->memory`, when `ERTS_BPF_MEM_TRACE` is set.
    pub(crate) fn memory(&self) -> TimemTrace<'_> {
        TimemTrace(self.memory.as_ref().unwrap())
    }
}

// Port of erts/emulator/beam/beam_bp.c (breakpoint_free_list), OTP-29.1.1.
erts_cache_aligned! {
    static BREAKPOINT_FREE_LIST: AtomicPtr<GenericBp> = AtomicPtr::new(std::ptr::null_mut());
}

/// Port of erts/emulator/beam/beam_bp.h:85-94 (GenericBp), OTP-29.1.1: one per trace session
/// and function. A session's breakpoints are cleared and freed before the session is
/// (`erts_trace_session` destruction goes through `clear_break` of every function), so
/// `session` is valid while the `GenericBp` is linked.
pub(crate) struct GenericBp {
    pub(crate) session: SessionPointer,
    /// `orig_instr`: the code a call continues with after the breakpoint (the function's code,
    /// or for an export the address its trampoline saved).
    orig_instr: AtomicUsize,
    data: [UnsafeCell<GenericBpData>; 2],
    next: AtomicPtr<GenericBp>,
    next_to_free: AtomicPtr<GenericBp>,
    to_insert: AtomicPtr<GenericBp>,
}

// SAFETY: `data[ix]` is read without a lock only for the active index and written only by the
// holder of the code modification permission for the staging index (beam_bp.h: the two indices
// differ; `consolidate_bp_data` copies after the code barrier), and the links are atomic.
unsafe impl Sync for GenericBp {}

fn info(ci: usize) -> &'static ErtsCodeInfo {
    // SAFETY: callers pass the address of the `ErtsCodeInfo` of a function of a loaded module or
    // of an `Export.info`; both stay allocated while a breakpoint chain hangs off them (the
    // module's breakpoints are cleared before its code is purged, exports are never freed).
    unsafe { &*(ci as *const ErtsCodeInfo) }
}

fn deref(chain: *mut GenericBp) -> Option<&'static GenericBp> {
    // SAFETY: a non-null link is a `Box::into_raw` of `insert_session` that stays allocated
    // until `erts_free_breakpoints` after the code barrier that follows its unlinking.
    unsafe { chain.as_ref() }
}

/// `ci_rw->gen_bp = value`: a function's code info is written through the module's writable
/// alias, an export's directly.
// Port of erts/emulator/beam/beam_bp.c (set_break, erts_install_additional_session_bp,
// consolidate_bp_data), OTP-29.1.1.
fn set_head(ci: usize, instance: Option<&ModuleInstance>, value: usize) {
    match instance {
        Some(mi) => mi.write_gen_bp(ci, value),
        None => info(ci).gen_bp.store(value, Ordering::Release),
    }
}

/// `ci->gen_bp`.
pub(super) fn head(ci: usize) -> Option<&'static GenericBp> {
    deref(info(ci).gen_bp.load(Ordering::Acquire) as *mut GenericBp)
}

/// `for (g = ci->gen_bp; g; g = g->next)`.
pub(super) fn chain(ci: usize) -> impl Iterator<Item = &'static GenericBp> {
    std::iter::successors(head(ci), |g| g.next())
}

/// The chain as the writer sees it, which starts at a not yet linked `to_insert` session.
// Port of erts/emulator/beam/beam_bp.c:2113-2135 (get_bp_session, is_staging), OTP-29.1.1.
fn staging_chain(ci: usize) -> impl Iterator<Item = &'static GenericBp> {
    let first = head(ci).map(|g| deref(g.to_insert.load(Ordering::Acquire)).unwrap_or(g));
    std::iter::successors(first, |g| g.next())
}

/// `get_staging_bp_session`: the `GenericBp` of the staging session.
pub(super) fn staging_session(ci: usize, session: SessionPointer) -> Option<&'static GenericBp> {
    staging_chain(ci).find(|g| g.session == session)
}

/// A `GenericBp` of a session that has none on `ci` yet, with both data slots disabled.
// Port of erts/emulator/beam/beam_bp.c:2176-2215 (set_function_break: the `g == 0` branch),
// OTP-29.1.1: the first one becomes `ci->gen_bp`; an additional one is only prepared to be
// linked first (`to_insert`), which `install_additional_session` does after thread progress.
pub(super) fn insert_session(
    ci: usize,
    instance: Option<&ModuleInstance>,
    session: SessionPointer,
) -> &'static GenericBp {
    // `instr_word[2]` of the code after `ci`: in an export's trampoline, the address global
    // tracing continues with, which `set_export_trace_breakpoint` stored before this. Local
    // breakpoints never read it.
    let code = ci + std::mem::size_of::<ErtsCodeInfo>();
    let mut instr_word = [0u8; std::mem::size_of::<usize>()];
    crate::beamasm_integration::read_code(code + 2 * instr_word.len(), &mut instr_word);
    let orig_instr = usize::from_ne_bytes(instr_word);
    let g = Box::into_raw(Box::new(GenericBp {
        session,
        orig_instr: AtomicUsize::new(orig_instr),
        data: Default::default(),
        next: AtomicPtr::new(std::ptr::null_mut()),
        next_to_free: AtomicPtr::new(std::ptr::null_mut()),
        to_insert: AtomicPtr::new(std::ptr::null_mut()),
    }));
    super::ERTS_ACTIVE_BP_INDEX.fetch_add(super::ONE_BREAKPOINT, Ordering::Relaxed);
    let code_info = info(ci);
    let old = code_info.gen_bp.load(Ordering::Acquire) as *mut GenericBp;
    // SAFETY: `g` was just allocated, and `old` is a live chain head (see `deref`).
    unsafe {
        match old.as_ref() {
            None => set_head(ci, instance, g as usize),
            Some(first) => {
                (*g).next.store(old, Ordering::Release);
                first.to_insert.store(g, Ordering::Release);
                (*g).orig_instr.store(first.orig_instr(), Ordering::Relaxed);
            }
        }
        &*g
    }
}

/// Link the prepared additional session first, once every scheduler can see its data.
// Port of erts/emulator/beam/beam_bp.c:565-580 (erts_install_additional_session_bp),
// OTP-29.1.1.
pub(super) fn install_additional_session(ci: usize, instance: Option<&ModuleInstance>) {
    let Some(first) = head(ci) else {
        return;
    };
    let to_insert = first.to_insert.load(Ordering::Acquire);
    if !to_insert.is_null() {
        set_head(ci, instance, to_insert as usize);
        first
            .to_insert
            .store(std::ptr::null_mut(), Ordering::Release);
    }
}

impl GenericBp {
    pub(super) fn next(&self) -> Option<&'static GenericBp> {
        deref(self.next.load(Ordering::Acquire))
    }

    /// `orig_instr`.
    pub(crate) fn orig_instr(&self) -> usize {
        self.orig_instr.load(Ordering::Relaxed)
    }

    /// The data of slot `ix`; the readers of the breakpoint fragments pass the active index.
    pub(crate) fn data(&self, ix: usize) -> &GenericBpData {
        // SAFETY: only the writer changes a slot and never the active one (see `Sync` above).
        unsafe { &*self.data[ix].get() }
    }

    /// Change the staging slot while holding the code modification permission.
    pub(super) fn with_data_mut<R>(
        &self,
        ix: usize,
        change: impl FnOnce(&mut GenericBpData) -> R,
    ) -> R {
        // SAFETY: the permission serializes writers and `ix` is the staging index, which no
        // reader looks at (see `Sync` above).
        change(unsafe { &mut *self.data[ix].get() })
    }
}

/// Copy the active data to the staging area and unlink disabled breakpoints into the free
/// list while holding the code modification permission. When the last one goes, the
/// function no longer counts in `mi->num_breakpoints` (a local function, `local`) or
/// `mi->num_traced_exports` (an export).
// Port of erts/emulator/beam/beam_bp.c:443-560 (consolidate_bp_data, consolidate_bp_data_session),
// OTP-29.1.1.
pub(super) fn consolidate(ci: usize, mi: Option<&ModuleInstance>, local: bool) {
    let Some(first) = head(ci) else {
        return;
    };
    let (active, staging) = (erts_active_bp_ix(), erts_staging_bp_ix());
    let code_mi = if local { mi } else { None };
    let mut prev: Option<&'static GenericBp> = None;
    let mut cursor = Some(first);
    while let Some(g) = cursor {
        let next = g.next();
        g.with_data_mut(staging, |dst| {
            consolidate_bp_data_session(g.data(active), dst)
        });
        if g.data(active).flags == 0 {
            let link = next.map_or(std::ptr::null_mut(), |n| std::ptr::from_ref(n).cast_mut());
            match prev {
                Some(p) => p.next.store(link, Ordering::Release),
                None => set_head(ci, code_mi, link as usize),
            }
            let free = BREAKPOINT_FREE_LIST.load(Ordering::Relaxed);
            g.next_to_free.store(free, Ordering::Relaxed);
            BREAKPOINT_FREE_LIST.store(std::ptr::from_ref(g).cast_mut(), Ordering::Relaxed);
            super::ERTS_ACTIVE_BP_INDEX.fetch_sub(super::ONE_BREAKPOINT, Ordering::Relaxed);
        } else {
            prev = Some(g);
        }
        cursor = next;
    }
    if head(ci).is_none()
        && let Some(mi) = mi
    {
        if local {
            mi.add_num_breakpoints(-1);
        } else {
            mi.add_num_traced_exports(-1);
        }
    }
}

/// Free the unlinked `GenericBp`s; every scheduler passed a code barrier since the unlinking.
// Port of erts/emulator/beam/beam_bp.c:430-441 (erts_free_breakpoints), OTP-29.1.1.
pub(crate) fn erts_free_breakpoints() {
    let mut free = BREAKPOINT_FREE_LIST.swap(std::ptr::null_mut(), Ordering::Relaxed);
    while !free.is_null() {
        // SAFETY: every entry is a `Box::into_raw` of `insert_session`, unlinked from its chain
        // and listed once.
        let g = unsafe { Box::from_raw(free) };
        free = g.next_to_free.load(Ordering::Acquire);
    }
}

/// The per-scheduler hash slot of the running thread: its normal scheduler's own, or the dirty
/// one with `erts_dirty_bp_ix_mtx` held. Only `acquire_bp_sched_ix` creates one, and it stays
/// on the thread that acquired it.
pub(super) struct BpSchedIx<'a> {
    /// `None` is the dirty hash, the last of `TimemThreads`.
    normal: Option<usize>,
    _dirty: Option<EthrMutexGuard<'a>>,
    _not_send: PhantomData<*const ()>,
}

/// `acquire_bp_sched_ix`: a normal scheduler uses its own hash without a lock, a dirty
/// scheduler takes `erts_dirty_bp_ix_mtx`. Dropping the result is `release_bp_sched_ix`.
// Port of erts/emulator/beam/beam_bp.c (acquire_bp_sched_ix, release_bp_sched_ix), OTP-29.1.1.
pub(super) fn acquire_bp_sched_ix() -> BpSchedIx<'static> {
    match crate::erts_get_scheduler_id() {
        0 => acquire_dirty_bp_ix(),
        no => BpSchedIx {
            normal: Some(no - 1),
            _dirty: None,
            _not_send: PhantomData,
        },
    }
}

erts_cache_aligned! {
    /// `erts_dirty_bp_ix_mtx`: serializes the dirty schedulers' shared call time/memory hash.
    // Port of erts/emulator/beam/beam_bp.c:68 (erts_dirty_bp_ix_mtx), OTP-29.1.1.
    static ERTS_DIRTY_BP_IX_MTX: ErtsMtx = ErtsMtx::new();
}

/// `erts_mtx_lock(&erts_dirty_bp_ix_mtx)` and the dirty hash slot.
pub(super) fn acquire_dirty_bp_ix() -> BpSchedIx<'static> {
    BpSchedIx {
        normal: None,
        _dirty: Some(Pin::static_ref(&*ERTS_DIRTY_BP_IX_MTX).lock()),
        _not_send: PhantomData,
    }
}

// Port of erts/emulator/beam/beam_bp.h (BpTimemTrace), OTP-29.1.1.
#[repr(C)]
pub(super) struct BpTimemTrace {
    nthreads: usize,
    refc: AtomicIsize,
    threads: [UnsafeCell<Option<TimemHash>>; 0],
}

// Port of erts/emulator/beam/beam_bp.c (bp_calltrace_alloc), OTP-29.1.1.
pub(super) fn bp_calltrace_alloc() -> NonNull<BpTimemTrace> {
    let nthreads = crate::erts_no_schedulers() + 1;
    let ptr = alloc_bpd(size_of::<BpTimemTrace>() + size_of::<Option<TimemHash>>() * nthreads)
        .cast::<BpTimemTrace>();
    // SAFETY: this block has space for the header and nthreads inline pointer slots.
    unsafe {
        ptr.write(BpTimemTrace {
            nthreads,
            refc: AtomicIsize::new(1),
            threads: [],
        });
        let threads = std::ptr::addr_of_mut!((*ptr.as_ptr()).threads).cast::<Option<TimemHash>>();
        for i in 0..nthreads {
            threads.add(i).write(None);
        }
    }
    ptr
}

// Port of erts/emulator/beam/beam_bp.c (bp_calltrace_unref), OTP-29.1.1.
pub(super) fn bp_calltrace_unref(ptr: NonNull<BpTimemTrace>) {
    // SAFETY: the caller releases one live slot reference. Once zero, the code barrier has
    // retired the last active readers and each of the initialized slots can drop its hash.
    unsafe {
        let header = ptr.as_ref();
        if erts_refc_dectest(&header.refc) <= 0 {
            let threads =
                std::ptr::addr_of_mut!((*ptr.as_ptr()).threads).cast::<Option<TimemHash>>();
            std::ptr::drop_in_place(std::ptr::slice_from_raw_parts_mut(threads, header.nthreads));
            erts_free(BPD, ptr.cast());
        }
    }
}

/// A borrowed `BpTimemTrace*`. The breakpoint slot owns the reference.
pub(crate) struct TimemTrace<'a>(&'a NonNull<BpTimemTrace>);

impl TimemTrace<'_> {
    pub(super) fn refc(&self) -> &AtomicIsize {
        // SAFETY: the slot borrow keeps the header live.
        unsafe { &self.0.as_ref().refc }
    }

    fn threads(&self) -> &[UnsafeCell<Option<TimemHash>>] {
        // SAFETY: bp_calltrace_alloc initializes exactly nthreads inline UnsafeCell slots.
        // They are live for the slot borrow, with hash access synchronized separately.
        unsafe {
            let threads = std::ptr::addr_of!((*self.0.as_ptr()).threads).cast();
            std::slice::from_raw_parts(threads, self.0.as_ref().nthreads)
        }
    }

    /// `&bdt->threads[six]`.
    #[inline(always)]
    pub(super) fn with_hash(
        &self,
        six: &BpSchedIx<'_>,
        change: impl FnOnce(&mut Option<TimemHash>),
    ) {
        let threads = self.threads();
        let cell = &threads[six.normal.unwrap_or(threads.len() - 1)];
        // SAFETY: each normal scheduler owns its slot; dirty schedulers hold the shared lock
        // in `six`. No reference into the hash outlives this call.
        change(unsafe { &mut *cell.get() });
    }

    /// Every used bucket of every thread's hash.
    // Port of erts/emulator/beam/beam_bp.c (collect_timem_info), OTP-29.1.1.
    pub(super) fn for_each_item(&self, mut item: impl FnMut(TimemBucket)) {
        for cell in self.threads() {
            // SAFETY: the counters are paused, or a code barrier has retired this active slot.
            if let Some(hash) = unsafe { &*cell.get() } {
                hash.buckets()
                    .iter()
                    .filter(|bucket| bucket.pid != Term::NIL)
                    .for_each(|bucket| item(*bucket));
            }
        }
    }
}

// Port of erts/emulator/beam/beam_bp.h (bp_pid_timem_hash_t), OTP-29.1.1.
#[repr(C)]
struct BpPidTimemHash {
    n: usize,
    used: usize,
    buckets: [TimemBucket; 0],
}

/// The `bp_pid_timem_hash_t*` owned by a scheduler slot or a result accumulator.
#[repr(transparent)]
pub(super) struct TimemHash(NonNull<BpPidTimemHash>);

impl TimemHash {
    // Port of erts/emulator/beam/beam_bp.c (bp_hash_alloc), OTP-29.1.1.
    pub(super) fn new(n: usize, empty: TimemBucket) -> Self {
        let ptr = alloc_bpd(size_of::<BpPidTimemHash>() + size_of::<TimemBucket>() * n)
            .cast::<BpPidTimemHash>();
        // SAFETY: this block has space for the header and n inline buckets.
        unsafe {
            ptr.write(BpPidTimemHash {
                n,
                used: 0,
                buckets: [],
            });
            let buckets = std::ptr::addr_of_mut!((*ptr.as_ptr()).buckets).cast::<TimemBucket>();
            for i in 0..n {
                buckets.add(i).write(empty);
            }
        }
        Self(ptr)
    }

    pub(super) fn used(&self) -> usize {
        // SAFETY: the owner holds a live hash for this borrow.
        unsafe { self.0.as_ref().used }
    }

    pub(super) fn set_used(&mut self, used: usize) {
        // SAFETY: the unique borrow of the owner permits modification of the live header.
        unsafe { self.0.as_mut().used = used };
    }

    pub(super) fn buckets(&self) -> &[TimemBucket] {
        // SAFETY: bp_hash_alloc initializes exactly n inline buckets for the owner's lifetime.
        unsafe {
            let buckets = std::ptr::addr_of!((*self.0.as_ptr()).buckets).cast();
            std::slice::from_raw_parts(buckets, self.0.as_ref().n)
        }
    }

    pub(super) fn buckets_mut(&mut self) -> &mut [TimemBucket] {
        // SAFETY: the unique borrow gives exclusive access to the n initialized buckets.
        unsafe {
            let buckets = std::ptr::addr_of_mut!((*self.0.as_ptr()).buckets).cast();
            std::slice::from_raw_parts_mut(buckets, self.0.as_ref().n)
        }
    }
}

impl Drop for TimemHash {
    // Port of erts/emulator/beam/beam_bp.c (bp_hash_dealloc), OTP-29.1.1.
    fn drop(&mut self) {
        erts_free(BPD, self.0.cast());
    }
}
