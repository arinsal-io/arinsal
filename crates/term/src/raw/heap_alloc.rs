//! `HAlloc` on a process heap: allocation with fragment fallback, record instances at HTOP, heap teardown and the GC-desired test.
//!
//! Port of erts/emulator/beam/erl_vm.h (`HAllocX`, `HeapOnlyAlloc`), utils.c (`erts_heap_alloc`), erl_process.c
//! (`erts_cleanup_offheap`, `delete_process`) and erl_record.c, OTP-29.1.1.

use super::heap_frag;
use super::heap_frag::INVALID_HFRAG_PTR;
use super::heap_words;
use super::store_at;
use crate::{ProcessHeap, Term};
use arinsal_alloc::typed::ErtsAlcType;

impl ProcessHeap {
    /// Allocate `words`, with `extra` available if allocation needs a new fragment.
    // Port of erts/emulator/beam/erl_vm.h:154-160 (HAllocX), OTP-29.1.1.
    #[inline(always)]
    pub fn alloc_halloc_with_extra(&mut self, words: usize, extra: usize) -> *mut u64 {
        // SAFETY: self owns both the heap and its fragment list.
        unsafe { halloc(self, words, extra) }
    }

    /// Extend the newest fragment or link a new one to the process's fragment list.
    // Port of erts/emulator/beam/utils.c:135-192 (erts_heap_alloc), OTP-29.1.1.
    pub fn heap_fragment_with_extra(&mut self, words: usize, extra: usize) -> *mut u64 {
        // SAFETY: self owns the process's fragment list.
        unsafe { erts_heap_alloc(self, words, extra) }
    }
}

// Port of erts/emulator/beam/erl_process.h:997-999 (HEAP_LIMIT), OTP-29.1.1.
#[inline(always)]
pub(crate) fn heap_limit_addr(htop: *mut u64, stop: *mut u64) -> usize {
    let top = htop as usize;
    let red = (stop as usize).wrapping_sub(crate::erl_vm_h::s_redzone_bytes());
    top.max(red)
}

impl crate::ProcessHeap {
    /// Write `ErtsRecordInstance` at HTOP. The caller ensures room before writing and advances
    /// HTOP only after every explicit field has matched the definition.
    // Port of erts/emulator/beam/erl_record.c (erl_create_local_native_record,
    // erl_update_native_record), OTP-29.1.1.
    pub fn write_record_at_htop(
        &mut self,
        definition: Term,
        field_count: usize,
        field: impl FnMut(usize) -> Term,
    ) -> Term {
        debug_assert!(self.heap_words_left() >= field_count + 2);
        write_record_instance(self.abi.htop, definition, field_count, field)
    }
}

// Port of erts/emulator/beam/erl_record.h (ErtsRecordInstance, MAKE_RECORD_HEADER), OTP-29.1.1.
pub(super) fn write_record_instance(
    hp: *mut u64,
    definition: Term,
    field_count: usize,
    mut field: impl FnMut(usize) -> Term,
) -> Term {
    store_at(hp, ((1 + field_count) as u64) << 6 | crate::RECORD);
    store_at(hp.wrapping_add(1), definition.bits());
    for index in 0..field_count {
        store_at(hp.wrapping_add(2 + index), field(index).bits());
    }
    Term::from_ptr(hp, 2)
}

/// Allocate `words` from HTOP, or from the process's fragment list when its heap is full.
// Port of erts/emulator/beam/erl_vm.h:154-160 (HAllocX), OTP-29.1.1.
///
/// # Safety
/// The caller owns the heap cursors and fragment list of the live process at `p`.
#[inline(always)]
pub unsafe fn halloc(p: *mut ProcessHeap, words: usize, extra: usize) -> *mut u64 {
    // SAFETY: MAIN covers HTOP.
    let top = unsafe { (*p).abi.htop };
    // SAFETY: MAIN covers the heap start.
    let heap = unsafe { (*p).abi.heap };
    if heap.is_null() || {
        // SAFETY: MAIN covers the live heap's stack cursor.
        let stop = unsafe { (*p).abi.stop };
        (heap_limit_addr(top, stop).wrapping_sub(top as usize) >> 3) < words
    } {
        // SAFETY: the caller owns the process fragment list under MAIN.
        return unsafe { erts_heap_alloc(p, words, extra) };
    }
    // SAFETY: MAIN permits advancing HTOP into the space checked above.
    unsafe { (*p).abi.htop = top.wrapping_add(words) };
    top
}

// Port of erts/emulator/beam/utils.c:135-192 (erts_heap_alloc), OTP-29.1.1.
#[cold]
#[inline(never)]
unsafe fn erts_heap_alloc(p: *mut ProcessHeap, words: usize, extra: usize) -> *mut u64 {
    // SAFETY: MAIN owns the fragment list.
    let mbuf = unsafe { &mut (*p).abi.mbuf };
    if let Some(bp) = mbuf.head() {
        let used = bp.used_size();
        if words <= bp.alloc_size() - used {
            bp.set_used_size(used + words);
            // SAFETY: MAIN owns the count of words used in process fragments.
            unsafe { (*p).abi.mbuf_sz += words };
            return bp.mem().wrapping_add(used);
        }
    }
    // SAFETY: MAIN owns the used-word count, which is disjoint from the borrowed list.
    let mbuf_sz = unsafe { &mut (*p).abi.mbuf_sz };
    erts_heap_alloc_new_fragment(mbuf, words, extra, mbuf_sz)
}

// Port of erts/emulator/beam/utils.c:171-191 (erts_heap_alloc), OTP-29.1.1.
// Keep the allocator's register-save frame off the existing-fragment path.
#[cold]
#[inline(never)]
fn erts_heap_alloc_new_fragment(
    mbuf: &mut heap_frag::MbufList,
    words: usize,
    extra: usize,
    mbuf_sz: &mut usize,
) -> *mut u64 {
    let bp = heap_frag::HeapFrag::new_message_buffer(words.wrapping_add(extra), words);
    mbuf.push(bp);
    *mbuf_sz += words;
    bp.mem()
}

pub(crate) fn clear_for_exit(p: &mut ProcessHeap) {
    // SAFETY: the unique heap borrow owns the off-heap chain and writable binary list.
    unsafe { cleanup_process_off_heap(p) };
    // SAFETY: the unique borrow owns the heap generations after off-heap cleanup.
    unsafe { deallocate_process_heap(p) };
}

/// Release off-heap owners before freeing the heap and fragments that link them.
// Port of erts/emulator/beam/erl_process.c:13444-13453 (delete_process), OTP-29.1.1.
///
/// # Safety
/// `p` is a real process heap with its off-heap state exclusively owned by the caller.
pub unsafe fn cleanup_process_off_heap(p: *mut ProcessHeap) {
    debug_assert!(
        // SAFETY: the caller owns the live process heap and can read its flags.
        !unsafe { (*p).abi.static_flags }.intersects(crate::ERTS_STC_FLG_SHADOW_PROC)
    );
    // SAFETY: the caller owns the chain head for this process.
    let first = unsafe { (*p).abi.off_heap.first };
    crate::gc::release_off_heap_chain(first);
    // SAFETY: the caller exclusively owns the now released off-heap chain.
    unsafe { (*p).abi.off_heap = crate::ErlOffHeap::default() };
    // SAFETY: the caller exclusively owns the writable binary list.
    let writable = unsafe { std::mem::take(&mut (*p).abi.wrt_bins) };
    crate::gc::release_off_heap_chain(writable);
}

/// Release the young and old generations of an exiting process.
// Port of erts/emulator/beam/erl_process.c:13459-13473 (delete_process), OTP-29.1.1.
///
/// # Safety
/// The caller owns the heap fields of `p`, and its off-heap owners have been released.
pub unsafe fn deallocate_process_heap(p: *mut ProcessHeap) {
    let null = std::ptr::null_mut();
    // SAFETY: the caller exclusively owns the young generation.
    let heap = unsafe { std::mem::replace(&mut (*p).abi.heap, null) };
    // SAFETY: the caller exclusively owns the abandoned generation.
    let abandoned = unsafe { std::mem::replace(&mut (*p).abi.abandoned_heap, null) };
    // SAFETY: the caller owns the process flags under the heap's exclusive access.
    unsafe { (*p).abi.flags &= !crate::pflags::F_ABANDONED_HEAP_USE };
    // SAFETY: the caller uniquely owns the fragment list and its disjoint accounting fields.
    let fragments = unsafe { (*p).abi.mbuf.take() };
    // SAFETY: the caller owns the saved-message head, disjoint from the other fields.
    let msg_frag = unsafe { &mut (*p).abi.msg_frag };
    // SAFETY: the caller owns the fragment word count, disjoint from the saved-message head.
    let mbuf_size = unsafe { &mut (*p).abi.mbuf_sz };
    crate::gc::deallocate_young_generation(heap, abandoned, fragments, msg_frag, mbuf_size);
    // SAFETY: the caller owns the heap fields and the token state. The process header
    // permits concurrent writes to the other locks' fields through their own cells.
    let abi = unsafe { &mut (*p).abi };
    abi.heap_sz = 0;
    abi.hend = null;
    abi.htop = null;
    abi.stop = null;
    abi.high_water = null;
    abi.clear_map_callers();
    abi.old_htop = null;
    abi.old_hend = null;
    let old_heap = std::mem::replace(&mut abi.old_heap, null);
    heap_words::heap_free(ErtsAlcType::OLD_HEAP, old_heap);
    abi.live_hf_end = INVALID_HFRAG_PTR;
}

/// `ERTS_IS_GC_DESIRED_INTERNAL`, with the live heap and stack cursor values.
// Port of erts/emulator/beam/erl_gc.h:132-142, OTP-29.1.1.
///
/// # Safety
/// The caller owns MAIN for the live process at `p` and supplies its current cursors.
#[inline(always)]
pub unsafe fn is_gc_desired_internal(
    p: *const crate::NativeAbi,
    htop: *const u64,
    stop: *const u64,
    extra_flags: crate::PFlags,
) -> bool {
    let free = (stop.addr() as isize).wrapping_sub(htop.addr() as isize) >> 3;
    // SAFETY: MAIN covers the fragment size.
    let mbuf_size = unsafe { (*p).mbuf_sz };
    // SAFETY: MAIN covers the off-heap overhead.
    let overhead = unsafe { (*p).off_heap.overhead };
    // SAFETY: MAIN covers the binary heap threshold.
    let bin_heap_size = unsafe { (*p).bin_vheap_sz };
    // SAFETY: MAIN covers the process flags.
    let flags = unsafe { (*p).flags };
    (free < mbuf_size as isize)
        | (overhead > bin_heap_size)
        | flags.intersects(crate::pflags::F_FORCE_GC | extra_flags)
}

/// Advance HTOP after the caller has reserved `used_words` below the heap limit.
// Port of erts/emulator/beam/erl_vm.h:202-210 (`HeapOnlyAlloc`), OTP-29.1.1.
#[inline(always)]
pub fn heap_only_alloc(htop: &mut *mut u64, used_words: usize) -> *mut u64 {
    let top = *htop;
    *htop = top.wrapping_add(used_words);
    top
}
