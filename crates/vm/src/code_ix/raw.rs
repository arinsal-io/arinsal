//! Raw code indexes and code barriers.
//!
//! Port of code_ix.h (`erts_active_code_ix`), code_ix.c (`erts_commit_staging_code_ix`), and
//! erl_process.c (`erts_schedule_thr_prgr_later_cleanup_op`), OTP-29.1.1.

use std::cell::UnsafeCell;
use std::mem::size_of;
use std::pin::Pin;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

use crate::{ErtsMiscAuxWorkFunction, ErtsThrPrgrLaterOp, ProcRef, Process};
use arinsal_alloc::ethread::ErtsMtx;
use arinsal_alloc::typed::{
    ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free, erts_realloc,
};

use crate::beam_ranges::Range;

/// Seize code modification permission from an auxiliary job.
// Port of erts/emulator/beam/code_ix.c:363 (erts_try_seize_code_mod_permission_aux), OTP-29.1.1.
#[unsafe(export_name = "erts_try_seize_code_mod_permission_aux")]
pub(crate) extern "Rust" fn try_seize_code_mod_permission_aux(
    func: ErtsMiscAuxWorkFunction,
    arg: usize,
) -> bool {
    super::CODE_MOD_PERMISSION.try_seize(None, Some(func), arg)
}
const _: arinsal_nif::ErtsTrySeizeCodeModPermissionAuxFn = try_seize_code_mod_permission_aux;

/// Release code modification permission and hand it to the next eligible waiter.
// Port of erts/emulator/beam/code_ix.c:388 (erts_release_code_mod_permission), OTP-29.1.1.
#[unsafe(export_name = "erts_release_code_mod_permission")]
pub(crate) extern "Rust" fn release_code_mod_permission() {
    super::CODE_MOD_PERMISSION.release();
}
const _: arinsal_nif::ErtsReleaseCodeModPermissionFn = release_code_mod_permission;

/// Static code modification or staging permission and its wait queue.
// Port of erts/emulator/beam/code_ix.c:51-93 (code_permission), OTP-29.1.1.
#[repr(C)]
pub(super) struct CodePermission {
    lock: ErtsMtx,
    state: UnsafeCell<CodePermissionState>,
    queue: CodePermissionQueue,
    pub(super) handover_flag: arinsal_term::PxsFlg,
}

// SAFETY: The mutex serializes the permission state and both queue links.
unsafe impl Sync for CodePermission {}

#[repr(C)]
pub(super) struct CodePermissionState {
    pub(super) owner: *mut Process,
    pub(super) aux_func: Option<ErtsMiscAuxWorkFunction>,
    pub(super) aux_arg: usize,
    pub(super) seized: bool,
}

impl CodePermission {
    pub(super) const fn new(handover_flag: arinsal_term::PxsFlg) -> Self {
        Self {
            lock: ErtsMtx::new(),
            state: UnsafeCell::new(CodePermissionState {
                owner: ptr::null_mut(),
                aux_func: None,
                aux_arg: 0,
                seized: false,
            }),
            queue: CodePermissionQueue {
                first: UnsafeCell::new(ptr::null_mut()),
                tail_p: UnsafeCell::new(ptr::null_mut()),
            },
            handover_flag,
        }
    }

    // Port of erts/emulator/beam/code_ix.c:84-93 (code_permission_init), OTP-29.1.1.
    pub(super) fn init(&'static self) {
        self.with_lock(|_, queue| {
            // SAFETY: The queue is static and empty during code-index initialization.
            unsafe { queue.tail_p.get().write(queue.first.get()) };
        });
    }

    pub(super) fn with_lock<R>(
        &'static self,
        f: impl FnOnce(&mut CodePermissionState, &CodePermissionQueue) -> R,
    ) -> R {
        // SAFETY: The mutex is in a static code permission and never moves.
        let _lock = unsafe { Pin::new_unchecked(&self.lock) }.lock();
        // SAFETY: The mutex gives this closure exclusive access to the state and queue.
        f(unsafe { &mut *self.state.get() }, &self.queue)
    }
}

// Port of erts/emulator/beam/code_ix.c:69-75 (code_permission_queue_item), OTP-29.1.1.
#[repr(C)]
struct CodePermissionQueueItem {
    process: Option<ProcRef>,
    aux_func: Option<ErtsMiscAuxWorkFunction>,
    aux_arg: usize,
    next: *mut Self,
}

#[repr(C)]
pub(super) struct CodePermissionQueue {
    first: UnsafeCell<*mut CodePermissionQueueItem>,
    tail_p: UnsafeCell<*mut *mut CodePermissionQueueItem>,
}

impl CodePermissionQueue {
    // Port of erts/emulator/beam/code_ix.c:261-284 (try_seize_code_permission), OTP-29.1.1.
    pub(super) fn push(
        &self,
        process: impl FnOnce() -> Option<ProcRef>,
        aux_func: Option<ErtsMiscAuxWorkFunction>,
        aux_arg: usize,
    ) {
        let size = size_of::<CodePermissionQueueItem>();
        let item = erts_alloc_fnf(ErtsAlcType::CODE_IX_LOCK_Q, size)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::CODE_IX_LOCK_Q, size))
            .cast::<CodePermissionQueueItem>();
        let process = process();
        // SAFETY: The block is fresh. Under the permission mutex tail_p points to the empty
        // head link or the last node's empty next link.
        unsafe {
            item.as_ptr().write(CodePermissionQueueItem {
                process,
                aux_func,
                aux_arg,
                next: ptr::null_mut(),
            });
            let tail_p = self.tail_p.get().read();
            debug_assert!(tail_p.read().is_null());
            tail_p.write(item.as_ptr());
            self.tail_p
                .get()
                .write(ptr::addr_of_mut!((*item.as_ptr()).next));
        }
    }

    // Port of erts/emulator/beam/code_ix.c:307-314 (release_code_permission), OTP-29.1.1.
    pub(super) fn pop(&self) -> Option<CodePermissionWaiter> {
        // SAFETY: The locked FIFO owns the initialized first node and both links.
        unsafe {
            let item = NonNull::new(self.first.get().read())?;
            let next = (*item.as_ptr()).next;
            self.first.get().write(next);
            if next.is_null() {
                self.tail_p.get().write(self.first.get());
            }
            Some(CodePermissionWaiter(item))
        }
    }
}

/// One dequeued node, freed after the process reference or aux job has been handed off.
pub(super) struct CodePermissionWaiter(NonNull<CodePermissionQueueItem>);

impl CodePermissionWaiter {
    pub(super) fn take_process(&mut self) -> Option<ProcRef> {
        // SAFETY: This waiter exclusively owns the unlinked node.
        unsafe { self.0.as_mut().process.take() }
    }

    pub(super) fn aux_job(&self) -> (ErtsMiscAuxWorkFunction, usize) {
        // SAFETY: The dequeued node remains initialized until it is freed.
        let item = unsafe { self.0.as_ref() };
        (
            item.aux_func.expect("auxiliary permission waiter"),
            item.aux_arg,
        )
    }
}

impl Drop for CodePermissionWaiter {
    fn drop(&mut self) {
        // SAFETY: This unlinked node owns the initialized allocation until this drop.
        unsafe {
            ptr::drop_in_place(self.0.as_ptr());
        }
        erts_free(ErtsAlcType::CODE_IX_LOCK_Q, self.0.cast());
    }
}

// SAFETY: erts treats `ErtsCodeBarrier` as a plain C struct. The later-op node is enqueued
// only while the code-modification permission (or the NIF load) serializes reuse of the same
// barrier; `func` may run on another scheduler after unlink.
unsafe impl Send for super::ErtsCodeBarrier {}
// SAFETY: as for `Send`: shared access is the same serialized reuse of one barrier node.
unsafe impl Sync for super::ErtsCodeBarrier {}

/// Range arrays of all code indexes and the staging writer's cursor.
// Port of erts/emulator/beam/beam_ranges.c (`r`, `mem_used`, `write_ptr`), OTP-29.1.1.
pub(crate) struct CodeRanges {
    slots: [CodeRangeSlot; super::ERTS_NUM_CODE_IX],
    mem_used: AtomicUsize,
    write_ptr: UnsafeCell<*mut Range>,
    /// `erts_dump_lit_areas` and `erts_dump_num_lit_areas`.
    dump_lit_areas: UnsafeCell<DumpLitAreas>,
    /// Beyond erts: the published tier-2 region ranges, rotated apart from the code index.
    pub(crate) regions: RegionRanges,
}

/// The crash dump's preallocated array of module literal areas, at least as long as the
/// number of active ranges.
// Port of erts/emulator/beam/beam_ranges.c (erts_dump_lit_areas, erts_dump_num_lit_areas), OTP-29.1.1.
struct DumpLitAreas {
    base: *mut usize,
    num: usize,
}

// SAFETY: the code staging permission serializes structural writes. Readers use only the
// active slot, until a thread-progress point. Startup before the first rotation is single-threaded.
// The region ranges are written under the code modification permission, and read as the module
// ranges are (see `RegionRanges`).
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

/// Beyond erts: one published tier-2 region, a `Range` of the region area whose PCs map to the
/// baseline instructions of its module through `span`.
// Shaped as erts/emulator/beam/beam_ranges.c (`Range`), OTP-29.1.1.
#[repr(C)]
pub(crate) struct RegionRange {
    start: usize,
    /// As `Range::end`: unpublishing sets `end = start` in the active code index.
    end: AtomicUsize,
    /// The map in the region's memory, freed only after the range is unpublished and a
    /// thread-progress round has passed.
    span: NonNull<arinsal_tier2_rt::RegionPcSpan>,
}

impl RegionRange {
    /// A range for the staging index over the published `span`.
    pub(crate) fn new(span: &arinsal_tier2_rt::RegionPcSpan) -> Self {
        Self {
            start: span.start,
            end: AtomicUsize::new(span.end),
            span: NonNull::from(span),
        }
    }

    /// The PC map of the region.
    pub(crate) fn span(&self) -> &arinsal_tier2_rt::RegionPcSpan {
        // SAFETY: a range found live in the active index points at a span that stays allocated
        // until a thread-progress round after the range was unpublished.
        unsafe { self.span.as_ref() }
    }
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
            dump_lit_areas: UnsafeCell::new(DumpLitAreas {
                base: ptr::null_mut(),
                num: 0,
            }),
            regions: RegionRanges::new(),
        }
    }

    /// Allocates the crash dump's literal area array, as `init_load` does before any module is
    /// loaded; the slots themselves are initialized by `const fn new`.
    // Port of erts/emulator/beam/beam_ranges.c:98-114 (erts_init_ranges), OTP-29.1.1.
    pub(crate) fn init(&self) {
        let num = 8;
        let bytes = num * size_of::<usize>();
        let base = erts_alloc_fnf(ErtsAlcType::CRASH_DUMP, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::CRASH_DUMP, bytes));
        // SAFETY: startup is single-threaded and nothing reads the array before this call.
        unsafe {
            *self.dump_lit_areas.get() = DumpLitAreas {
                base: base.cast().as_ptr(),
                num,
            };
        }
    }

    /// `erts_dump_lit_areas[0..erts_dump_num_lit_areas]` for the crash dump to fill.
    // Port of erts/emulator/beam/erl_process_dump.c (init_literal_areas), OTP-29.1.1.
    pub(crate) fn dump_lit_areas(&self) -> &'static mut [usize] {
        // SAFETY: only the crash dumping thread calls this, while every other managed thread
        // is blocked; `end_staging` (the only writer) cannot run then.
        unsafe {
            let areas = &*self.dump_lit_areas.get();
            std::slice::from_raw_parts_mut(areas.base, areas.num)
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
            // The dump needs a slot for every literal area of a module's current and old code.
            let areas = &mut *self.dump_lit_areas.get();
            if dst.allocated > areas.num {
                let num = dst.allocated * 2;
                let bytes = num * size_of::<usize>();
                let block = NonNull::new(areas.base.cast::<u8>()).expect("erts_init_ranges ran");
                let block = erts_realloc(ErtsAlcType::CRASH_DUMP, block, bytes);
                *areas = DumpLitAreas {
                    base: block.cast().as_ptr(),
                    num,
                };
            }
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
    /// Return the matched end observed by the search, which a purge can subsequently change.
    // Port of erts/emulator/beam/beam_ranges.c:307-327 (find_range), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn find_range(&self, pc: usize) -> Option<(&Range, usize)> {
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
                } else {
                    let end = range.end();
                    if pc < end {
                        self.mid.store(mid.cast_mut(), Ordering::Relaxed);
                        return Some((range, end));
                    }
                    low = mid.add(1);
                }
                mid = low.add(high.offset_from_unsigned(low) / 2);
            }
        }
        None
    }
}

/// Beyond erts: the published tier-2 region ranges, in three arrays rotated by the region
/// publications alone, as the module ranges are by the code index: erts rotates the code index
/// only to load, delete and purge modules, so a region publication leaves the module tables and
/// their range arrays as erts has them. A publication stages the next array (the live ranges of
/// the active one and the new regions, sorted), ends staging, passes a code barrier and commits;
/// the slot it stages was active two commits ago, and the barrier before the last commit came
/// after every reader of it, as for `erts_start_staging_ranges`. The caller holds the code
/// modification permission from staging to the commit, which also orders the unpublishing
/// (`retire_region`) of the purge and the unlink with the copy of the live ranges.
// Shaped as erts/emulator/beam/beam_ranges.c (`r[ix]`, erts_start_staging_ranges,
// erts_end_staging_ranges) and code_ix.c (erts_commit_staging_code_ix), OTP-29.1.1.
pub(crate) struct RegionRanges {
    slots: [RegionRangeSlot; super::ERTS_NUM_CODE_IX],
    /// The index of the published array.
    active: AtomicUsize,
}

/// One array of [`RegionRanges`], sorted by `start`.
pub(crate) struct RegionRangeSlot {
    regions: UnsafeCell<Vec<RegionRange>>,
    /// The last successful midpoint of `regions`, as `CodeRangeSlot::mid`.
    mid: AtomicUsize,
}

impl RegionRanges {
    const fn new() -> Self {
        Self {
            slots: [const {
                RegionRangeSlot {
                    regions: UnsafeCell::new(Vec::new()),
                    mid: AtomicUsize::new(0),
                }
            }; super::ERTS_NUM_CODE_IX],
            active: AtomicUsize::new(0),
        }
    }

    fn staging_ix(&self) -> usize {
        (self.active.load(Ordering::Relaxed) + 1) % super::ERTS_NUM_CODE_IX
    }

    /// The published array. The borrow must end before a thread-progress point.
    #[inline(always)]
    pub(crate) fn active(&self) -> &RegionRangeSlot {
        &self.slots[self.active.load(Ordering::Relaxed)]
    }

    /// The staging array, written by the holder of the code modification permission alone.
    fn with_staging<R>(&self, write: impl FnOnce(&mut Vec<RegionRange>) -> R) -> R {
        // SAFETY: the code modification permission makes the caller the only writer, and no
        // reader uses the staging slot (see `RegionRanges`).
        write(unsafe { &mut *self.slots[self.staging_ix()].regions.get() })
    }

    /// Frees the staging array of its last active generation and starts the next one.
    // Shaped as erts/emulator/beam/beam_ranges.c:118-134 (erts_start_staging_ranges), OTP-29.1.1.
    pub(crate) fn start_staging(&self) {
        self.with_staging(Vec::clear);
    }

    /// Adds a tier-2 region to the staging array, as `erts_update_ranges` a module.
    pub(crate) fn push_staging(&self, range: RegionRange) {
        self.with_staging(|regions| regions.push(range));
    }

    /// Copies the live ranges of the active array, orders the staging array and sets its
    /// initial search midpoint. The `end` words of the active array only change under the
    /// permission this writer holds.
    // Shaped as erts/emulator/beam/beam_ranges.c:137-180 (erts_end_staging_ranges), OTP-29.1.1.
    pub(crate) fn end_staging(&self) {
        let mid = self.with_staging(|regions| {
            regions.extend(
                self.active()
                    .published()
                    .iter()
                    .filter(|r| r.start < r.end.load(Ordering::Relaxed))
                    .map(|r| RegionRange {
                        start: r.start,
                        end: AtomicUsize::new(r.end.load(Ordering::Relaxed)),
                        span: r.span,
                    }),
            );
            regions.sort_unstable_by_key(|r| r.start);
            regions.len() / 2
        });
        self.slots[self.staging_ix()]
            .mid
            .store(mid, Ordering::Relaxed);
    }

    /// Publishes the ended staging array.
    // Shaped as erts/emulator/beam/code_ix.c (erts_commit_staging_code_ix), OTP-29.1.1.
    pub(crate) fn commit(&self) {
        self.active.store(self.staging_ix(), Ordering::Relaxed);
    }
}

impl RegionRangeSlot {
    /// Only `end` is written through the result, atomically.
    #[inline]
    fn published(&self) -> &[RegionRange] {
        // SAFETY: an active array is only rewritten by a staging two commits later, after a
        // code barrier that every reader of it passed.
        unsafe { &*self.regions.get() }
    }

    /// Borrows the published tier-2 region ranges.
    #[cfg(test)]
    pub(crate) fn with_regions<R>(&self, read: impl FnOnce(&[RegionRange]) -> R) -> R {
        read(self.published())
    }

    /// The published tier-2 region containing `pc`, searched as `find_range` searches the
    /// modules.
    // Shaped as erts/emulator/beam/beam_ranges.c:307-327 (find_range), OTP-29.1.1.
    #[inline]
    pub(crate) fn find_region(&self, pc: usize) -> Option<&RegionRange> {
        let regions = self.published();
        let (mut low, mut high) = (0, regions.len());
        let mut mid = self.mid.load(Ordering::Relaxed);
        while low < high {
            let range = &regions[mid];
            if pc < range.start {
                high = mid;
            } else if pc >= range.end.load(Ordering::Relaxed) {
                low = mid + 1;
            } else {
                self.mid.store(mid, Ordering::Relaxed);
                return Some(range);
            }
            mid = low + (high - low) / 2;
        }
        None
    }

    /// Ends the range of an unlinked or purged tier-2 region at its start, as
    /// `erts_remove_from_ranges` ends a purged module's. The caller holds the code modification
    /// permission, so no region staging copies the active ranges meanwhile.
    // Shaped as erts/emulator/beam/beam_ranges.c:221-227 (erts_remove_from_ranges), OTP-29.1.1.
    pub(crate) fn retire_region(&self, start: usize) {
        let regions = self.published();
        let at = regions
            .binary_search_by_key(&start, |r| r.start)
            .expect("range of a published region");
        regions[at].end.store(start, Ordering::Relaxed);
    }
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
    if size == 0 {
        crate::erts_schedule_thr_prgr_later_op(func, data, lop);
    } else {
        crate::erts_schedule_thr_prgr_later_cleanup_op(func, data, lop, size);
    }
}

/// Port of erts/emulator/beam/code_ix.c:547 (`issue_instruction_barrier`), OTP-29.1.1.
fn issue_instruction_barrier(barrier: &super::ErtsCodeBarrier) {
    crate::erts_thr_instruction_barrier();
    let pending = barrier.pending_schedulers.fetch_sub(1, Ordering::AcqRel) - 1;
    if pending == 0 {
        schedule_code_barrier_later_op(barrier);
    }
}

fn issue_instruction_barrier_aux(arg: *mut std::ffi::c_void) {
    // SAFETY: the owner keeps the barrier alive until the later op runs, after every
    // instruction-barrier request has completed.
    issue_instruction_barrier(unsafe { &*arg.cast::<super::ErtsCodeBarrier>() });
}

// Port of erts/emulator/beam/code_ix.c:352 (release_code_ix_permission), OTP-29.1.1.
pub(crate) fn schedule_code_mod_aux(tid: usize, func: super::ErtsMiscAuxWorkFunction, arg: usize) {
    // SAFETY: the permission waiter keeps the argument alive until its callback runs.
    unsafe {
        crate::erts_schedule_misc_aux_work(tid, func, std::ptr::with_exposed_provenance_mut(arg));
    }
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
    crate::erts_get_scheduler_data(|esdp| {
        let no_schedulers = esdp.scheduler_count();
        barrier
            .pending_schedulers
            .store(no_schedulers as i32, Ordering::Release);
        // SAFETY: the same retained barrier is shared by every scheduler. Its later op starts
        // only after the final scheduler acknowledges the barrier.
        unsafe {
            crate::erts_schedule_multi_misc_aux_work(
                true,
                1,
                no_schedulers,
                issue_instruction_barrier_aux,
                std::ptr::from_ref(barrier).cast_mut().cast(),
            );
        }
    })
    .expect("code barriers are scheduled on a normal scheduler");
    issue_instruction_barrier(barrier);
}

fn barrier_enqueue_args(
    barrier: &super::ErtsCodeBarrier,
) -> (fn(*mut ()), *mut (), *mut crate::ErtsThrPrgrLaterOp, usize) {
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

/// Writable storage for the caller-owned node linked by the thread-progress later-op list.
// Port of erts/emulator/beam/code_ix.c:595 (global_code_barrier_lop), OTP-29.1.1.
#[repr(transparent)]
struct GlobalCodeBarrierLaterOp(UnsafeCell<ErtsThrPrgrLaterOp>);

// SAFETY: The first outstanding barrier owns the node until thread progress unlinks it.
// Only its callback may re-enqueue the node while more barriers remain outstanding.
unsafe impl Sync for GlobalCodeBarrierLaterOp {}

static GLOBAL_CODE_BARRIER_LOP: GlobalCodeBarrierLaterOp =
    GlobalCodeBarrierLaterOp(UnsafeCell::new(ErtsThrPrgrLaterOp::new()));

/// Port of erts/emulator/beam/code_ix.c:597 (`decrement_blocking_code_barriers`), OTP-29.1.1.
fn decrement_blocking_code_barriers(_ignored: *mut ()) {
    if crate::outstanding_blocking_code_barriers().fetch_sub(1, Ordering::Relaxed) - 1 > 0 {
        crate::outstanding_blocking_code_barriers().store(1, Ordering::Relaxed);
        crate::erts_schedule_thr_prgr_later_op(
            decrement_blocking_code_barriers,
            std::ptr::null_mut(),
            GLOBAL_CODE_BARRIER_LOP.0.get(),
        );
    }
}

/// Port of erts/emulator/beam/code_ix.c:612 (`schedule_blocking_code_barriers`), OTP-29.1.1.
fn schedule_blocking_code_barriers(_ignored: *mut ()) {
    crate::erts_thr_instruction_barrier();
    if crate::outstanding_blocking_code_barriers().fetch_add(1, Ordering::Relaxed) + 1 == 1 {
        crate::erts_schedule_thr_prgr_later_op(
            decrement_blocking_code_barriers,
            std::ptr::null_mut(),
            GLOBAL_CODE_BARRIER_LOP.0.get(),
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

/// `&hdr->functions[index]->mfa`: the MFA of the `ErtsCodeInfo` of function `index`.
pub(crate) fn code_header_function_mfa<'a>(
    hdr: usize,
    index: usize,
) -> &'a arinsal_term::ErtsCodeMfa {
    let info = code_header_functions(hdr)[..code_header_num_functions(hdr)][index];
    // SAFETY: `functions[index]` of a live module image is the address of the function's
    // `ErtsCodeInfo` in the same image.
    unsafe { &(*(info as *const arinsal_term::ErtsCodeInfo)).mfa }
}

/// `hdr->num_functions`.
pub(crate) fn code_header_num_functions(hdr: usize) -> usize {
    code_header_functions(hdr).len() - 1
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

/// Beyond erts (docs/runtime/maps-in-place-update.md): the Y slot of site `ra` in the
/// threading-site table of the module image (the number of sites, then `(return address, slot)`
/// pairs sorted by return address), by the binary search
/// [`lookup_function`] makes over `functions[]`: an address below the pair's goes left, its
/// own address is the hit.
#[inline]
pub(crate) fn code_range_linear_site(end: usize, ra: usize) -> Option<u16> {
    // SAFETY: `end` is the matched end of the live module image from `find_range`.
    // The final word may be unaligned and holds 0 or the aligned table from beam_load_finish_emit.
    // Its count precedes that many pairs of words. `low..high` always spans whole pairs.
    unsafe {
        let table = (end as *const usize).sub(1).read_unaligned() as *const usize;
        if table.is_null() {
            return None;
        }
        let mut low = table.add(1);
        let mut high = low.add(2 * *table);
        while low < high {
            let mid = low.add(high.offset_from_unsigned(low) / 4 * 2);
            if ra < *mid {
                high = mid;
            } else if ra == *mid {
                return Some(*mid.add(1) as u16);
            } else {
                low = mid.add(2);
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

/// `check_is_nifable`: `are_nifs` is null when no function starts with `nif_start`, and then
/// every function may become a NIF.
// Port of erts/emulator/beam/erl_nif.c:4700-4704 (check_is_nifable), OTP-29.1.1.
pub(crate) fn check_is_nifable(hdr: usize, func_ix: usize) -> bool {
    // SAFETY: `hdr` is the start of a registered `Range`, as for [`code_header_functions`];
    // `are_nifs` is null or the `num_functions` bytes `beam_load_finalize_code` moved to it.
    unsafe {
        let header = &*(hdr as *const BeamCodeHeader);
        debug_assert!(func_ix < header.num_functions as usize);
        let are_nifs = header.are_nifs as *const u8;
        are_nifs.is_null() || *are_nifs.add(func_ix) != 0
    }
}

/// `hdr->coverage_mode`.
// Port of erts/emulator/beam/erl_bif_coverage.c (coverage_mode), OTP-29.1.1.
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

/// `hdr->literal_area`: the address of the module's `ErtsLiteralArea`, 0 without one.
// Port of erts/emulator/beam/erl_process_dump.c (init_literal_areas), OTP-29.1.1.
pub(crate) fn code_header_literal_area(hdr: usize) -> usize {
    // SAFETY: as for [`code_header_functions`]; the field is a plain pointer read.
    unsafe { (*(hdr as *const BeamCodeHeader)).literal_area as usize }
}

/// `[hdr->literal_area->start, hdr->literal_area->end)` as byte addresses, or `(0, 0)`.
// Port of erts/emulator/beam/global.h (ErtsLiteralArea), OTP-29.1.1.
pub(crate) fn code_header_literal_area_range(hdr: usize) -> (usize, usize) {
    // SAFETY: as for [`code_header_functions`]; a non-null `literal_area` is the module's
    // initialized `ErtsLiteralArea`, owned by the header until purge.
    unsafe {
        let area = (*(hdr as *const BeamCodeHeader)).literal_area;
        if area.is_null() {
            return (0, 0);
        }
        (*area).range()
    }
}

/// `(lit->end - lit->start) * sizeof(Eterm)` of `hdr->literal_area`, 0 without one.
// Port of erts/emulator/beam/break.c (code_size), OTP-29.1.1.
pub(crate) fn code_header_literal_area_bytes(hdr: usize) -> usize {
    let (start, end) = code_header_literal_area_range(hdr);
    end - start
}

/// `hdr->attr_ptr[0..attr_size]` with `hdr->attr_size_on_heap`,
/// `hdr->compile_ptr[0..compile_size]` with `hdr->compile_size_on_heap`, and
/// `hdr->md5_ptr[0..MD5_SIZE]`, in the module's image.
// Port of erts/emulator/beam/beam_code.h:66-78 and erl_bif_info.c:5866-5916, OTP-29.1.1.
pub(crate) struct CodeHeaderChunks<'a> {
    pub(crate) attr: Option<(&'a [u8], usize)>,
    pub(crate) compile: Option<(&'a [u8], usize)>,
    pub(crate) md5: &'a [u8; 16],
}

/// Read the attribute, compile-info and md5 fields of a loaded module's `BeamCodeHeader`.
pub(crate) fn code_header_chunks<'a>(hdr: usize) -> CodeHeaderChunks<'a> {
    // SAFETY: as for [`code_header_functions`]; `beam_load_finish_emit` points each non-null
    // pointer at its section of the image, `attr_size` and `compile_size` bytes long with
    // `attr_size_on_heap` and `compile_size_on_heap` computed by `erts_decode_ext_size`, and
    // `md5_ptr` at the 16-byte checksum, which live as long as the image.
    unsafe {
        let header = &*(hdr as *const BeamCodeHeader);
        let chunk = |ptr: usize, size: u64, size_on_heap: u64| {
            if ptr == 0 {
                None
            } else {
                Some((
                    std::slice::from_raw_parts(ptr as *const u8, size as usize),
                    size_on_heap as usize,
                ))
            }
        };
        CodeHeaderChunks {
            attr: chunk(header.attr_ptr, header.attr_size, header.attr_size_on_heap),
            compile: chunk(
                header.compile_ptr,
                header.compile_size,
                header.compile_size_on_heap,
            ),
            md5: &*(header.md5_ptr as *const [u8; 16]),
        }
    }
}

/// `hdr->debug->items[0..item_count]`, `None` without a debug table. The table lies where
/// `beamasm_embed_bss` put it, which aligns nothing (the `line` table before it may end on
/// any even byte), so it is read unaligned.
pub(crate) fn code_header_debug_items(hdr: usize) -> Option<Vec<arinsal_beamops::BeamDebugItem>> {
    // SAFETY: as for [`code_header_functions`]; a non-null `debug` is the `BeamDebugTab` of
    // `finish_debug_table` with `item_count` items, in the image.
    unsafe {
        let debug = (*(hdr as *const BeamCodeHeader)).debug as *const arinsal_beamops::BeamDebugTab;
        if debug.is_null() {
            return None;
        }
        let debug = debug.read_unaligned();
        Some(
            (0..debug.item_count as usize)
                .map(|i| debug.items.add(i).read_unaligned())
                .collect(),
        )
    }
}

/// `item->first[0..2 * num_vars + num_calls_terms]`: the terms of a debug item of
/// [`code_header_debug_items`], read unaligned as the table.
pub(crate) fn debug_item_terms(item: &arinsal_beamops::BeamDebugItem) -> Vec<arinsal_term::Term> {
    let len = 2 * item.num_vars as usize + item.num_calls_terms as usize;
    // SAFETY: `first` points at the item's terms in the `debug` section of the image that
    // `finish_debug_table` filled, which lives as long as the image the item is in.
    (0..len)
        .map(|i| unsafe {
            item.first
                .cast::<arinsal_term::Term>()
                .add(i)
                .read_unaligned()
        })
        .collect()
}

/// `hdr->debugger_flags`.
pub(crate) fn code_header_debugger_flags(hdr: usize) -> u64 {
    // SAFETY: as for [`code_header_functions`].
    unsafe { (*(hdr as *const BeamCodeHeader)).debugger_flags }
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
    unsafe {
        *fname_ptr
            .assume_init()
            .cast::<arinsal_term::Term>()
            .add(file)
    }
}
