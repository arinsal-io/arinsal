//! Raw code-table slots with ERTS-style grace-period reclamation.
//!
//! Port of code_ix.h (`erts_active_code_ix`), code_ix.c (`erts_commit_staging_code_ix`), and
//! erl_process.c (`erts_schedule_thr_prgr_later_cleanup_op`), OTP-29.1.1.

use std::cell::UnsafeCell;
use std::mem::size_of;
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_sched::{ErtsThrPrgrLaterOp, Scheduler};

use crate::{Process, beam_ranges::Range};

// Port of erts/emulator/beam/code_ix.c:52-79 (code_permission_queue_item), OTP-29.1.1.
struct CodePermissionQueueItem {
    waiter: super::CodePermissionWaiter,
    next: *mut Self,
}

#[derive(Default)]
pub(super) struct CodePermissionQueue {
    first: *mut CodePermissionQueueItem,
    last: *mut CodePermissionQueueItem,
}

// SAFETY: the queue owns the boxes and is touched only under the permission mutex.
unsafe impl Send for CodePermissionQueue {}

impl CodePermissionQueue {
    pub(super) fn push(&mut self, waiter: super::CodePermissionWaiter) {
        let item = Box::into_raw(Box::new(CodePermissionQueueItem {
            waiter,
            next: std::ptr::null_mut(),
        }));
        if self.last.is_null() {
            self.first = item;
        } else {
            // SAFETY: last points to the final node owned by this locked queue.
            unsafe { (*self.last).next = item };
        }
        self.last = item;
    }

    pub(super) fn pop(&mut self) -> Option<super::CodePermissionWaiter> {
        if self.first.is_null() {
            return None;
        }
        // SAFETY: first is an owned Box pointer and this queue removes it exactly once.
        let item = unsafe { Box::from_raw(self.first) };
        self.first = item.next;
        if self.first.is_null() {
            self.last = std::ptr::null_mut();
        }
        Some(item.waiter)
    }
}

impl Drop for CodePermissionQueue {
    fn drop(&mut self) {
        while self.pop().is_some() {}
    }
}

impl super::CodeIndexes {
    /// Save the reference taken by the stager, until the publication callback.
    // Port of erts/emulator/beam/beam_bif_load.c:550-562 (staging_epilogue), OTP-29.1.1.
    pub(crate) fn save_stager(&self, stager: arinsal_sched::ProcRef<Process>) {
        debug_assert!(self.commit_stager.load(Ordering::Relaxed).is_null());
        self.commit_stager
            .store(stager.into_raw(), Ordering::Relaxed);
    }

    /// Take the stager's reference back before releasing the load permissions.
    // Port of erts/emulator/beam/beam_bif_load.c:301-320 (commit_code_ix), OTP-29.1.1.
    pub(crate) fn take_stager(&self) -> arinsal_sched::ProcRef<Process> {
        let stager = self
            .commit_stager
            .swap(std::ptr::null_mut(), Ordering::Relaxed);
        // SAFETY: save_stager retained this Process and only the publication callback takes it.
        unsafe { arinsal_sched::ProcRef::from_raw(stager) }
    }
}

// SAFETY: erts treats `ErtsCodeBarrier` as a plain C struct. The later-op node is enqueued
// only while the code-modification permission (or the NIF load) serializes reuse of the same
// barrier; `func` may run on another scheduler after unlink.
unsafe impl Send for super::ErtsCodeBarrier {}
// SAFETY: as for `Send`: shared access is the same serialized reuse of one barrier node.
unsafe impl Sync for super::ErtsCodeBarrier {}

/// One ownership reference to a replaced slot value, released after thread progress.
pub(crate) struct RetireOp {
    later_op: ErtsThrPrgrLaterOp,
    ptr: *const (),
    release: fn(*const ()),
}

// SAFETY: `ptr` is an owned `Arc` reference transferred from a slot, and `release` only drops it.
unsafe impl Send for RetireOp {}

impl RetireOp {
    /// Schedule `release` after thread progress, with the node in this object.
    // Port of erts/emulator/beam/code_ix.c (`erts_schedule_code_barrier` /
    // `erts_schedule_thr_prgr_later_op` of a caller-owned `ErtsThrPrgrLaterOp`), OTP-29.1.1.
    pub(crate) fn schedule(self, scheduler: &Scheduler<Process>) {
        let ptr = Box::into_raw(Box::new(self));
        scheduler.erts_schedule_thr_prgr_later_op(
            run_retire,
            ptr.cast(),
            // SAFETY: `ptr` is the live box; `run_retire` takes it back after unlink.
            unsafe { &raw mut (*ptr).later_op },
        );
    }

    /// Release the slot's former ownership reference.
    pub(crate) fn release(mut self) {
        let ptr = std::mem::replace(&mut self.ptr, std::ptr::null());
        if ptr.is_null() {
            return;
        }
        (self.release)(ptr);
    }
}

impl Drop for RetireOp {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            (self.release)(self.ptr);
        }
    }
}

/// Range arrays of all code indexes and the staging writer's cursor.
// Port of erts/emulator/beam/beam_ranges.c (`r`, `mem_used`, `write_ptr`), OTP-29.1.1.
pub(crate) struct CodeRanges {
    slots: [CodeRangeSlot; super::ERTS_NUM_CODE_IX],
    mem_used: AtomicUsize,
    write_ptr: UnsafeCell<*mut Range>,
}

// SAFETY: the code staging permission serializes structural writes. Readers use only the
// active slot, until a thread-progress point. Startup before the first rotation is single-threaded.
unsafe impl Sync for CodeRanges {}

/// Statically owned module ranges, selected by the active code index.
// Port of erts/emulator/beam/beam_ranges.c:59-61 (r, mem_used, write_ptr), OTP-29.1.1.
pub(crate) static RANGES: CodeRanges = CodeRanges::new();

/// The mutable `Range*` array of one code index (`r[code_ix]`).
// Port of erts/emulator/beam/beam_ranges.c (`struct ranges`), OTP-29.1.1.
#[repr(C)]
pub(crate) struct CodeRangeSlot {
    modules: UnsafeCell<RangeArray>,
    mid: AtomicPtr<Range>,
}

#[repr(C)]
struct RangeArray {
    base: *mut Range,
    n: usize,
    allocated: usize,
}

impl CodeRanges {
    /// Initializes the per-index arrays before loading preloaded modules.
    // Port of erts/emulator/beam/beam_ranges.c:98-114 (erts_init_ranges), OTP-29.1.1.
    const fn new() -> Self {
        Self {
            slots: [const {
                CodeRangeSlot {
                    modules: UnsafeCell::new(RangeArray {
                        base: ptr::null_mut(),
                        n: 0,
                        allocated: 0,
                    }),
                    mid: AtomicPtr::new(ptr::null_mut()),
                }
            }; super::ERTS_NUM_CODE_IX],
            mem_used: AtomicUsize::new(0),
            write_ptr: UnsafeCell::new(ptr::null_mut()),
        }
    }

    /// The published range array. The borrow must end before a thread-progress point.
    // Port of erts/emulator/beam/beam_ranges.c:307-327 (find_range), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn active(&self) -> &CodeRangeSlot {
        let index = super::erts_active_code_ix();
        // SAFETY: the initial index and each index published by commit are in bounds.
        unsafe { self.slots.get_unchecked(index) }
    }

    /// Reserved bytes across the indexes, as reported by the allocator statistics BIFs.
    // Port of erts/emulator/beam/beam_ranges.c:231-234 (erts_ranges_sz), OTP-29.1.1.
    pub(crate) fn size(&self) -> usize {
        self.mem_used.load(Ordering::Relaxed) * size_of::<Range>()
    }

    /// Reclaims the staging slot's previous allocation and allocates its new range array.
    // Port of erts/emulator/beam/beam_ranges.c:118-134 (erts_start_staging_ranges), OTP-29.1.1.
    pub(super) fn start_staging(&self, active: usize, staging: usize, num_new: usize) {
        debug_assert_ne!(active, staging);
        // SAFETY: the contiguous slots have distinct indices. The staging permission grants
        // exclusive access to the cursor and destination. The preceding code barrier completed
        // thread progress for readers of the destination's last active generation.
        unsafe {
            let src = &*self.slots[active].modules.get();
            let dst = &mut *self.slots[staging].modules.get();
            if let Some(base) = NonNull::new(dst.base) {
                self.mem_used.fetch_sub(dst.allocated, Ordering::Relaxed);
                erts_free(ErtsAlcType::MODULE_REFS, base.cast());
            }
            dst.allocated = src.n + num_new;
            self.mem_used.fetch_add(dst.allocated, Ordering::Relaxed);
            dst.base = alloc_ranges(dst.allocated);
            *self.write_ptr.get() = dst.base;
        }
    }

    /// Writes the next range using the capacity reserved by start-staging or preloading.
    // Port of erts/emulator/beam/beam_ranges.c:194-219 (erts_update_ranges), OTP-29.1.1.
    pub(super) fn push_staging(&self, staging: usize, preloading: bool, range: Range) {
        // SAFETY: this is the staging writer, or the sole startup thread. start_staging or
        // the first preloaded module allocated at least one slot for each new module.
        unsafe {
            let dst = &mut *self.slots[staging].modules.get();
            let cursor = &mut *self.write_ptr.get();
            if preloading && dst.base.is_null() {
                dst.allocated = 128;
                self.mem_used.fetch_add(dst.allocated, Ordering::Relaxed);
                dst.base = alloc_ranges(dst.allocated);
                *cursor = dst.base;
            }
            debug_assert!(!dst.base.is_null() && *cursor < dst.base.add(dst.allocated));
            cursor.write(range);
            *cursor = cursor.add(1);
        }
    }

    /// Copies the live active ranges, orders the array and sets its initial search midpoint.
    // Port of erts/emulator/beam/beam_ranges.c:137-180 (erts_end_staging_ranges), OTP-29.1.1.
    pub(super) fn end_staging(&self, active: usize, staging: usize) {
        let slot = &self.slots[staging];
        // SAFETY: the staging writer owns the destination allocation and cursor. The source
        // has `n` initialized entries. At startup both indices are equal and the source count
        // is zero, so the destination is never simultaneously read through the source pointer.
        unsafe {
            let src = self.slots[active].modules.get();
            let (src_base, src_n) = ((*src).base, (*src).n);
            let dst = &mut *slot.modules.get();
            let cursor = &mut *self.write_ptr.get();
            let base = dst.base;
            let num_inserted = cursor.offset_from_unsigned(base);
            for index in 0..src_n {
                let range = &*src_base.add(index);
                if range.start() < range.end() {
                    cursor.write(Range::new(range.start(), range.end()));
                    *cursor = cursor.add(1);
                }
            }
            dst.n = cursor.offset_from_unsigned(base);
            if num_inserted > 1 {
                libc::qsort(base.cast(), dst.n, size_of::<Range>(), Some(range_compare));
            } else if num_inserted == 1 {
                let first = base.read();
                let mut dest = base;
                let mut next = dest.add(1);
                while next < *cursor && first.start() > (*next).start() {
                    dest.write(next.read());
                    dest = next;
                    next = next.add(1);
                }
                dest.write(first);
            }
            slot.mid
                .store(base.wrapping_add(dst.n / 2), Ordering::Relaxed);
        }
    }
}

// Port of erts/emulator/beam/beam_ranges.c:129-134 (erts_start_staging_ranges), OTP-29.1.1.
fn alloc_ranges(count: usize) -> *mut Range {
    let bytes = count * size_of::<Range>();
    erts_alloc_fnf(ErtsAlcType::MODULE_REFS, bytes)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::MODULE_REFS, bytes))
        .cast::<Range>()
        .as_ptr()
}

// Port of erts/emulator/beam/beam_ranges.c:86-95 (rangecompare), OTP-29.1.1.
extern "C" fn range_compare(a: *const libc::c_void, b: *const libc::c_void) -> libc::c_int {
    // SAFETY: qsort calls this with two aligned, initialized Range entries.
    unsafe {
        (*a.cast::<Range>())
            .start()
            .cmp(&(*b.cast::<Range>()).start()) as libc::c_int
    }
}

impl CodeRangeSlot {
    /// Borrows the initialized ranges for inspecting the order of the published array.
    #[cfg(test)]
    pub(crate) fn with<R>(&self, read: impl FnOnce(&[Range]) -> R) -> R {
        // SAFETY: the active array stays published until this reader reaches a progress point.
        // An empty array before the first rotation can have a null base.
        unsafe {
            let modules = &*self.modules.get();
            let base = NonNull::new(modules.base).unwrap_or_else(NonNull::dangling);
            read(std::slice::from_raw_parts(base.as_ptr(), modules.n))
        }
    }

    /// Find a PC in the sorted module array using its last successful midpoint.
    // Port of erts/emulator/beam/beam_ranges.c:307-327 (find_range), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn find_range(&self, pc: usize) -> Option<&Range> {
        // SAFETY: the published array stays alive until this reader reaches a progress point.
        // Its midpoint is initialized before publication and only updated with hits in the array.
        unsafe {
            let modules = &*self.modules.get();
            let mut low = modules.base.cast_const();
            let mut high = low.wrapping_add(modules.n);
            let mut mid = self.mid.load(Ordering::Relaxed).cast_const();
            while low < high {
                let range = &*mid;
                if pc < range.start() {
                    high = mid;
                } else if pc >= range.end() {
                    low = mid.add(1);
                } else {
                    self.mid.store(mid.cast_mut(), Ordering::Relaxed);
                    return Some(range);
                }
                mid = low.add(high.offset_from_unsigned(low) / 2);
            }
        }
        None
    }
}

/// An immutable `Arc` value published through one atomic code-index slot.
pub(crate) struct RawSlot<T> {
    ptr: AtomicPtr<T>,
}

impl<T> RawSlot<T> {
    /// Create a slot owning `value`.
    pub(crate) fn new(value: Arc<T>) -> Self {
        Self {
            ptr: AtomicPtr::new(Arc::into_raw(value).cast_mut()),
        }
    }

    /// Read an index-selected table like ERTS `module_tables[ix]`, `bccix[ix]`, and `r[ix]`:
    /// one acquire load and a plain borrow.
    ///
    /// The caller must run on a thread covered by the slot's thread-progress domain, or ensure
    /// that no concurrent publisher can retire the loaded value until `read` returns.
    #[inline(always)]
    pub(crate) fn read<R>(&self, read: impl FnOnce(&T) -> R) -> R {
        let ptr = self.ptr.load(Ordering::Acquire);
        assert!(!ptr.is_null(), "code table slot is empty");
        // SAFETY: publication transfers an Arc ownership reference to the slot. Replaced values
        // are released only by a later operation after every covered reader passed a progress
        // point; the returned reference cannot escape this closure.
        read(unsafe { &*ptr })
    }

    /// The published value as erts readers see `module_tables[ix]` / `export_tables[ix]`: a
    /// plain pointer load with no lock, no reference count and no guard.
    ///
    /// The value stays alive while the caller has not passed a thread-progress point since
    /// the load: a replaced value is released only by a thread-progress later operation
    /// ([`RetireOp`]), as erts frees an old code index generation only after
    /// `erts_commit_staging_code_ix` and thread progress.
    // Port of erts/emulator/beam/code_ix.h (erts_active_code_ix) and module.c / export.c
    // (`module_tables[code_ix]`, `export_tables[code_ix]` read without a lock), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn get(&self) -> &T {
        let ptr = self.ptr.load(Ordering::Acquire);
        assert!(!ptr.is_null(), "code table slot is empty");
        // SAFETY: publication transfers an Arc ownership reference to the slot; a replaced
        // value is released only by a thread-progress later operation, after every reader that
        // loaded it reached a progress point (erts' code index publication rule). Readers do
        // not keep the reference across a scheduler progress point.
        unsafe { &*ptr }
    }

    /// Clone the slot's `Arc` ownership while its table pointer is protected by the caller's
    /// reader lifetime. Used only by non-hot snapshot paths.
    #[inline]
    pub(crate) fn clone_arc(&self) -> Arc<T> {
        let ptr = self.ptr.load(Ordering::Acquire);
        assert!(!ptr.is_null(), "code table slot is empty");
        // SAFETY: the slot's owned Arc remains alive through the same reader lifetime required
        // by `read`, so its strong count can be incremented before constructing the new owner.
        unsafe { Arc::increment_strong_count(ptr) };
        // SAFETY: the preceding increment transfers one new Arc ownership reference to this call.
        unsafe { Arc::from_raw(ptr) }
    }

    /// Publish `value` and transfer the former slot ownership to a later operation.
    pub(crate) fn store(&self, value: Arc<T>) -> Option<RetireOp> {
        let next = Arc::into_raw(value).cast_mut();
        let old = self.ptr.swap(next, Ordering::AcqRel);
        (!old.is_null()).then_some(RetireOp {
            later_op: ErtsThrPrgrLaterOp::new(),
            ptr: old.cast(),
            release: release_arc::<T>,
        })
    }
}

impl<T> Drop for RawSlot<T> {
    fn drop(&mut self) {
        let ptr = self.ptr.swap(std::ptr::null_mut(), Ordering::AcqRel);
        if !ptr.is_null() {
            // SAFETY: dropping the slot means no slot reader can begin; its outstanding readers
            // must already have ended with the owning scope or scheduler.
            release_arc::<T>(ptr.cast());
        }
    }
}

fn release_arc<T>(ptr: *const ()) {
    // SAFETY: callers pass exactly one live Arc ownership reference transferred by `into_raw`.
    drop(unsafe { Arc::from_raw(ptr.cast::<T>()) });
}

fn run_retire(data: *mut ()) {
    // SAFETY: `data` is the `RetireOp` box `RetireOp::schedule` allocated; this later op runs once.
    drop(unsafe { Box::from_raw(data.cast::<RetireOp>()) });
}

/// The live object `erts_schedule_thr_prgr_later_op` stored as `later_data`.
pub(crate) fn later_data<'a, T>(data: *mut ()) -> &'a T {
    debug_assert!(!data.is_null());
    // SAFETY: `data` is the object the later-op caller stored; it stays alive until `func`
    // returns (erts `lop->func(lop->data)`).
    unsafe { &*data.cast() }
}

/// `erts_bin_release` of a `Binary *` stored as later-op `data`.
pub(crate) fn magic_from_later_data(data: *mut ()) -> arinsal_term::MagicBin {
    debug_assert!(!data.is_null());
    // SAFETY: `data` is the magic binary the later-op caller retained; this later op runs once.
    unsafe { arinsal_term::MagicBin::from_raw_held(data.cast()) }
}

/// `ERTS_MAGIC_BIN_DATA` of a live counted magic binary.
pub(crate) fn magic_payload<T: arinsal_term::MagicPayload>(bin: &arinsal_term::MagicBin) -> &T {
    // SAFETY: `bin` holds a live `intern.refc`; the payload sits at `ERTS_MAGIC_BIN_DATA`.
    unsafe { &*arinsal_term::MagicBin::as_ptr(bin) }
        .downcast_ref::<T>()
        .expect("magic later-op payload type")
}

/// Port of erts/emulator/beam/code_ix.c:531 (`schedule_code_barrier_later_op`), OTP-29.1.1.
fn schedule_code_barrier_later_op(barrier: &super::ErtsCodeBarrier) {
    let (func, data, lop, size) = barrier_enqueue_args(barrier);
    let scheduled = if size == 0 {
        arinsal_sched::erts_schedule_thr_prgr_later_op_current::<crate::Process>(func, data, lop)
    } else {
        arinsal_sched::erts_schedule_thr_prgr_later_cleanup_op_current::<crate::Process>(
            func, data, lop, size,
        )
    };
    debug_assert!(
        scheduled,
        "issue_instruction_barrier runs on a normal scheduler (erts enqueue_later_op)"
    );
}

/// Port of erts/emulator/beam/code_ix.c:547 (`issue_instruction_barrier`), OTP-29.1.1.
fn issue_instruction_barrier(barrier: &super::ErtsCodeBarrier) {
    arinsal_sched::erts_thr_instruction_barrier();
    let pending = barrier.pending_schedulers.fetch_sub(1, Ordering::AcqRel) - 1;
    if pending == 0 {
        schedule_code_barrier_later_op(barrier);
    }
}

fn issue_instruction_barrier_addr(barrier_addr: usize) {
    // SAFETY: the owner keeps the barrier alive until the later op runs, after every
    // instruction-barrier request has completed.
    issue_instruction_barrier(unsafe { &*(barrier_addr as *const super::ErtsCodeBarrier) });
}

/// Port of erts/emulator/beam/code_ix.c:564 (`erts_schedule_code_barrier_cleanup`), OTP-29.1.1.
pub(super) fn erts_schedule_code_barrier_cleanup(
    barrier: &super::ErtsCodeBarrier,
    later_function: fn(*mut ()),
    later_data: *mut (),
    size: usize,
) {
    // SAFETY: the caller owns this barrier until the later op runs. The request to each
    // scheduler publishes these arguments, and the final acknowledgement reads them.
    unsafe {
        *barrier.args.get() = super::CodeBarrierArgs {
            size,
            later_function: Some(later_function),
            later_data,
        };
    }
    arinsal_sched::erts_get_scheduler_data::<Process, _>(|esdp| {
        let no_schedulers = esdp.scheduler_count();
        barrier
            .pending_schedulers
            .store(no_schedulers as i32, Ordering::Release);
        let barrier_addr = barrier as *const super::ErtsCodeBarrier as usize;
        arinsal_sched::erts_schedule_multi_misc_aux_work_tids(
            esdp,
            true,
            1,
            no_schedulers,
            move || issue_instruction_barrier_addr(barrier_addr),
        );
    })
    .expect("code barriers are scheduled on a normal scheduler");
    issue_instruction_barrier(barrier);
}

fn barrier_enqueue_args(
    barrier: &super::ErtsCodeBarrier,
) -> (
    fn(*mut ()),
    *mut (),
    *mut arinsal_sched::ErtsThrPrgrLaterOp,
    usize,
) {
    // SAFETY: the final acknowledgement owns these published arguments until it queues
    // the later op. Its owner cannot reuse the barrier before that callback.
    let args = unsafe { &*barrier.args.get() };
    (
        args.later_function.expect("the barrier has a callback"),
        args.later_data,
        barrier.later_op.as_list_node(),
        args.size,
    )
}

/// Port of erts/emulator/beam/code_ix.c:595 (`global_code_barrier_lop`), OTP-29.1.1: writable
/// static storage the thread-progress later-op list links and fills; only its address is taken
/// (`&raw mut`). An immutable `static` lands in read-only memory and the first enqueue faults.
static mut GLOBAL_CODE_BARRIER_LOP: ErtsThrPrgrLaterOp = ErtsThrPrgrLaterOp::new();

/// Port of erts/emulator/beam/code_ix.c:597 (`decrement_blocking_code_barriers`), OTP-29.1.1.
fn decrement_blocking_code_barriers(_ignored: *mut ()) {
    if arinsal_sched::outstanding_blocking_code_barriers().fetch_sub(1, Ordering::Relaxed) - 1 > 0 {
        arinsal_sched::outstanding_blocking_code_barriers().store(1, Ordering::Relaxed);
        let scheduled = arinsal_sched::erts_schedule_thr_prgr_later_op_current::<crate::Process>(
            decrement_blocking_code_barriers,
            std::ptr::null_mut(),
            &raw mut GLOBAL_CODE_BARRIER_LOP,
        );
        debug_assert!(
            scheduled,
            "decrement_blocking_code_barriers runs on a normal scheduler"
        );
    }
}

/// Port of erts/emulator/beam/code_ix.c:612 (`schedule_blocking_code_barriers`), OTP-29.1.1.
fn schedule_blocking_code_barriers(_ignored: *mut ()) {
    arinsal_sched::erts_thr_instruction_barrier();
    if arinsal_sched::outstanding_blocking_code_barriers().fetch_add(1, Ordering::Relaxed) + 1 == 1
    {
        let scheduled = arinsal_sched::erts_schedule_thr_prgr_later_op_current::<crate::Process>(
            decrement_blocking_code_barriers,
            std::ptr::null_mut(),
            &raw mut GLOBAL_CODE_BARRIER_LOP,
        );
        debug_assert!(
            scheduled,
            "schedule_blocking_code_barriers runs with thread progress blocked on a scheduler"
        );
    }
}

/// Port of erts/emulator/beam/code_ix.c:629 (`erts_blocking_code_barrier`), OTP-29.1.1.
pub(super) fn erts_blocking_code_barrier() {
    schedule_blocking_code_barriers(std::ptr::null_mut());
}

// Port of erts/emulator/beam/beam_code.h (BeamCodeHeader, BeamCodeLineTab), OTP-29.1.1. Both
// loaders emit them at the start of the module image that the `Range` of the module spans;
// the image stays mapped until `erts_remove_from_ranges` retired the range and the module
// was purged, so the reads below see live memory.

use arinsal_beamasm::common::beam_code::{BEAM_CODE_LINE_TAB_HEADER_BYTES, BeamCodeHeader};

/// `hdr->functions[0..=num_functions]`: the `ErtsCodeInfo` address of each function, then the
/// end of the module code.
pub(crate) fn code_header_functions<'a>(hdr: usize) -> &'a [usize] {
    // SAFETY: `hdr` is the start of a registered `Range`, a `BeamCodeHeader` followed by
    // `num_functions + 1` pointers (beam_asm_module codegen / the arm loader's header fill).
    unsafe {
        let header = hdr as *const BeamCodeHeader;
        let functions = (&raw const (*header).functions).cast::<usize>();
        std::slice::from_raw_parts(functions, (*header).num_functions as usize + 1)
    }
}

/// Find the CodeInfo interval containing `pc` and return its MFA and function index.
// Port of erts/emulator/beam/beam_ranges.c:258-278 (erts_lookup_function_info), OTP-29.1.1.
#[inline(always)]
pub(crate) fn lookup_function(
    hdr: usize,
    pc: usize,
) -> Option<(*const arinsal_term::ErtsCodeMfa, usize)> {
    // SAFETY: `hdr` is a live module image from `find_range`. The function array has
    // `num_functions` entries followed by its end sentinel, so both `mid` and `mid + 1`
    // stay within that allocation for every interval visited by the search.
    unsafe {
        let header = hdr as *const BeamCodeHeader;
        let functions = (&raw const (*header).functions).cast::<usize>();
        let mut low = functions;
        let mut high = functions.add((*header).num_functions as usize);
        while low < high {
            let mid = low.add(high.offset_from_unsigned(low) / 2);
            let info = *mid;
            if pc < info {
                high = mid;
            } else if pc < *mid.add(1) {
                let mfa = &raw const (*(info as *const arinsal_term::ErtsCodeInfo)).mfa;
                return Some((mfa, mid.offset_from_unsigned(functions)));
            } else {
                low = mid.add(1);
            }
        }
    }
    None
}

/// `hdr->line_table`: the address of the `BeamCodeLineTab`, or 0.
pub(crate) fn code_header_line_table(hdr: usize) -> usize {
    // SAFETY: as for [`code_header_functions`].
    unsafe { (*(hdr as *const BeamCodeHeader)).line_table }
}

/// `hdr->coverage_mode`.
// Port of erts/emulator/beam/erl_bif_coverage.c (coverage_mode), OTP-29.1.1.
#[cfg(target_arch = "aarch64")]
pub(crate) fn code_header_coverage_mode(hdr: usize) -> u64 {
    // SAFETY: `hdr` is the start of a registered module range, as for `code_header_functions`.
    unsafe { (*(hdr as *const BeamCodeHeader)).coverage_mode }
}

/// `hdr->line_coverage_len`.
// Port of erts/emulator/beam/erl_bif_coverage.c (get_line_coverage), OTP-29.1.1.
#[cfg(target_arch = "aarch64")]
pub(crate) fn code_header_line_coverage_len(hdr: usize) -> usize {
    // SAFETY: `hdr` is the start of a registered module range, as for `code_header_functions`.
    unsafe { (*(hdr as *const BeamCodeHeader)).line_coverage_len as usize }
}

/// `hdr->coverage`, the coverage table owned by the module instance.
// Port of erts/emulator/beam/erl_bif_coverage.c (hdr->coverage), OTP-29.1.1.
pub(crate) fn code_header_coverage(hdr: usize) -> *mut u8 {
    // SAFETY: `hdr` is the start of a registered module range, as for [`code_header_functions`].
    unsafe { (*(hdr as *const BeamCodeHeader)).coverage as *mut u8 }
}

/// `hdr->coverage[index]` for flag coverage.
// Port of erts/emulator/beam/erl_bif_coverage.c (get_function_coverage, get_line_coverage), OTP-29.1.1.
pub(crate) fn code_header_coverage_byte(hdr: usize, index: usize) -> u8 {
    // SAFETY: the module instance owns the header's coverage allocation, and coverage callers
    // use an index bounded by `num_functions` or `line_coverage_len` according to its mode.
    unsafe {
        let coverage = (*(hdr as *const BeamCodeHeader)).coverage as *const u8;
        #[cfg(target_arch = "aarch64")]
        {
            (*coverage.add(index).cast::<std::sync::atomic::AtomicU8>())
                .load(std::sync::atomic::Ordering::Relaxed)
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            *coverage.add(index)
        }
    }
}

/// `((Uint *) hdr->coverage)[index]` for counter coverage.
// Port of erts/emulator/beam/erl_bif_coverage.c (get_function_coverage, get_line_coverage), OTP-29.1.1.
pub(crate) fn code_header_coverage_word(hdr: usize, index: usize) -> u64 {
    // SAFETY: the module instance owns the aligned coverage allocation, and coverage callers
    // use an index bounded by `num_functions` or `line_coverage_len` according to its mode.
    unsafe {
        let coverage = (*(hdr as *const BeamCodeHeader)).coverage as *const u64;
        #[cfg(target_arch = "aarch64")]
        {
            (*coverage.add(index).cast::<std::sync::atomic::AtomicU64>())
                .load(std::sync::atomic::Ordering::Relaxed)
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            *coverage.add(index)
        }
    }
}

/// `hdr->line_coverage_valid[index]`.
// Port of erts/emulator/beam/erl_bif_coverage.c (get_line_coverage), OTP-29.1.1.
pub(crate) fn code_header_line_coverage_valid(hdr: usize, index: usize) -> bool {
    // SAFETY: the module instance owns this byte table, and callers bound `index` by
    // `line_coverage_len`.
    unsafe { *((*(hdr as *const BeamCodeHeader)).line_coverage_valid as *const u8).add(index) != 0 }
}

/// `hdr->loc_index_to_cover_id[index]`.
// Port of erts/emulator/beam/erl_bif_coverage.c (get_cover_id_line), OTP-29.1.1.
pub(crate) fn code_header_loc_index_to_cover_id(hdr: usize, index: usize) -> u32 {
    // SAFETY: the module instance owns this table, and callers bound `index` by
    // `line_coverage_len`.
    unsafe { *((*(hdr as *const BeamCodeHeader)).loc_index_to_cover_id as *const u32).add(index) }
}

/// `hdr->on_load`: the `ErtsCodeInfo` of the `-on_load` function, or 0.
pub(crate) fn code_header_on_load(hdr: usize) -> usize {
    // SAFETY: as for [`code_header_functions`].
    unsafe { (*(hdr as *const BeamCodeHeader)).on_load }
}

/// `lt->fname_ptr`: the filename terms of the module.
pub(crate) fn line_tab_fname_ptr(lt: usize) -> *const u64 {
    // SAFETY: `lt` is the `BeamCodeLineTab` a header points at; word 0 is `fname_ptr`.
    unsafe { *(lt as *const *const u64) }
}

/// The location items `func_tab[idx]..func_tab[idx + 1]` of function `idx` plus the next item
/// (the upper bound of the last one), and the index of the first in `loc_tab`.
pub(crate) fn line_tab_function_items<'a>(lt: usize, idx: usize) -> (&'a [usize], usize) {
    // SAFETY: `func_tab` has `num_functions + 1` entries, pointing into the item array that
    // ends with one terminating item, so `[func_tab[idx], func_tab[idx + 1]]` is in bounds.
    unsafe {
        let func_tab =
            (lt as *const u8).add(BEAM_CODE_LINE_TAB_HEADER_BYTES) as *const *const usize;
        let (first, low, high) = (*func_tab, *func_tab.add(idx), *func_tab.add(idx + 1));
        let len = high.offset_from(low) as usize + 1;
        (
            std::slice::from_raw_parts(low, len),
            low.offset_from(first) as usize,
        )
    }
}

/// `lt->func_tab[idx] - lt->func_tab[0]`, in `BeamCodeLineItem` counts.
// Port of erts/emulator/beam/erl_bif_coverage.c (get_function_coverage), OTP-29.1.1.
pub(crate) fn line_tab_func_index(lt: usize, idx: usize) -> usize {
    // SAFETY: `func_tab` has `num_functions + 1` entries, and `idx` is a function index from
    // that header. Both pointers refer into the same line-table item array.
    unsafe {
        let func_tab =
            (lt as *const u8).add(BEAM_CODE_LINE_TAB_HEADER_BYTES) as *const *const usize;
        (*func_tab.add(idx)).offset_from(*func_tab) as usize
    }
}

/// `lt->loc_tab[index]`, `loc_size` 2 or 4.
pub(crate) fn line_tab_loc(lt: usize, index: usize) -> u32 {
    // SAFETY: `loc_size` and `loc_tab` are words 1 and 2 of the table and `loc_tab` holds one
    // entry per item (and the invalid terminator).
    unsafe {
        let loc_size = *((lt + 8) as *const i32);
        let loc_tab = *((lt + 16) as *const usize);
        if loc_size == 2 {
            u32::from(*(loc_tab as *const u16).add(index))
        } else {
            *(loc_tab as *const u32).add(index)
        }
    }
}

/// `lt->func_tab[0][index]`: the native address of location item `index`, and the number of
/// items (`func_tab[num_functions] - func_tab[0]`).
pub(crate) fn line_tab_item(lt: usize, num_functions: usize, index: usize) -> (usize, usize) {
    // SAFETY: as for [`line_tab_function_items`].
    unsafe {
        let func_tab =
            (lt as *const u8).add(BEAM_CODE_LINE_TAB_HEADER_BYTES) as *const *const usize;
        let first = *func_tab;
        let num_lines = (*func_tab.add(num_functions)).offset_from(first) as usize;
        (
            if index < num_lines {
                *first.add(index)
            } else {
                0
            },
            num_lines,
        )
    }
}

/// `fname_ptr[file]`: the filename term of a location.
pub(crate) fn fname_term(
    fname_ptr: std::mem::MaybeUninit<*const u64>,
    file: usize,
) -> arinsal_term::Term {
    // SAFETY: a valid location means lookup_loc initialized fname_ptr, and its LOC_FILE
    // is below the filename count of that same table.
    crate::native_hooks::from_raw(unsafe { *fname_ptr.assume_init().add(file) })
}
