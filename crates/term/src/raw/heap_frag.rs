// Port of erts/emulator/beam/erl_message.h:72-78 (ErlHeapFragment, ERTS_HEAP_FRAG_SIZE,
// ERTS_INIT_HEAP_FRAG) and erl_message.c (new_message_buffer, free_message_buffer), OTP-29.1.1.
//
//! The process heap fragment (`ErlHeapFragment`): one `ERTS_ALC_T_HEAP_FRAG` block holding the
//! `next` link of the `c_p->mbuf` list, the fragment's off-heap list, `alloc_size`,
//! `used_size` and then the words (`mem`). All `unsafe` for heap fragment headers lives here;
//! the rest of the crate holds a [`HeapFrag`] and calls its safe accessors.

use std::alloc::Layout;
use std::ptr::NonNull;

use crate::ErlOffHeap;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc, erts_free};

/// erts `ErlHeapFragment`. The words follow the header in the same block.
#[repr(C)]
pub struct ErlHeapFragment {
    /// Next fragment of the list (`next`), null at its end.
    pub(crate) next: *mut ErlHeapFragment,
    /// Off-heap objects of the words (`off_heap`).
    pub(crate) off_heap: ErlOffHeap,
    /// Words allocated after the header (`alloc_size`).
    pub(crate) alloc_size: usize,
    /// Words in use (`used_size`).
    pub(crate) used_size: usize,
    pub(crate) mem: [u64; 0],
}

/// `offsetof(ErlHeapFragment, mem)`.
pub const HEAP_FRAG_MEM_OFFSET: usize = std::mem::offset_of!(ErlHeapFragment, mem);
const _: () = assert!(HEAP_FRAG_MEM_OFFSET == std::mem::size_of::<ErlHeapFragment>());

const NEXT: usize = std::mem::offset_of!(ErlHeapFragment, next);
const OFF_HEAP_FIRST: usize =
    std::mem::offset_of!(ErlHeapFragment, off_heap) + std::mem::offset_of!(ErlOffHeap, first);
const OFF_HEAP_OVERHEAD: usize =
    std::mem::offset_of!(ErlHeapFragment, off_heap) + std::mem::offset_of!(ErlOffHeap, overhead);
const ALLOC_SIZE: usize = std::mem::offset_of!(ErlHeapFragment, alloc_size);
const USED_SIZE: usize = std::mem::offset_of!(ErlHeapFragment, used_size);

/// `ERTS_INVALID_HFRAG_PTR` (erl_gc.h): `((ErlHeapFragment *) ~((UWord) 7))`, the value of
/// `live_hf_end` that names no fragment, as an address.
pub const INVALID_HFRAG_PTR: usize = !7;

/// One live heap fragment. The handle does not own the block: the list it is on does, and
/// [`free_message_buffer`] frees it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(transparent)]
pub struct HeapFrag(NonNull<ErlHeapFragment>);

impl HeapFrag {
    /// The fragment at `ptr`, `None` for null.
    ///
    /// Contract: a non-null `ptr` is a live fragment of [`HeapFrag::new_message_buffer`].
    #[inline(always)]
    pub fn from_ptr(ptr: *mut ErlHeapFragment) -> Option<Self> {
        NonNull::new(ptr).map(Self)
    }

    /// The fragment whose words start at `mem`.
    ///
    /// Contract: `mem` is the `mem` of a live fragment.
    #[inline(always)]
    pub fn from_mem(mem: *mut u64) -> Self {
        let header = mem
            .cast::<u8>()
            .wrapping_sub(HEAP_FRAG_MEM_OFFSET)
            .cast::<ErlHeapFragment>();
        Self(NonNull::new(header).expect("heap fragment words follow a header"))
    }

    /// `new_message_buffer(size)` with `used_size` set to `used` (`ERTS_INIT_HEAP_FRAG`): an
    /// `ERTS_ALC_T_HEAP_FRAG` block of `ERTS_HEAP_FRAG_SIZE(size)` bytes, unlinked, with an
    /// empty off-heap list. The words are not initialized.
    // Port of erts/emulator/beam/erl_message.c:69 (new_message_buffer) and
    // erl_message.h (ERTS_INIT_HEAP_FRAG), OTP-29.1.1.
    pub fn new_message_buffer(size: usize, used: usize) -> Self {
        debug_assert!(used <= size);
        let layout = Layout::new::<ErlHeapFragment>()
            .extend(Layout::array::<u64>(size).expect("heap fragment size fits"))
            .expect("heap fragment size fits")
            .0
            .pad_to_align();
        // `ERTS_HEAP_ALLOC` is `erts_alloc`: exhaustion is `erts_alloc_n_enomem`.
        let block = arinsal_alloc::typed::heap_frag_alloc(layout.size());
        let frag = Self(block.cast::<ErlHeapFragment>());
        // `ERTS_INIT_HEAP_FRAG`: the fresh block is the caller's alone.
        frag.store(NEXT, 0);
        frag.store(OFF_HEAP_FIRST, 0);
        frag.store(OFF_HEAP_OVERHEAD, 0);
        frag.store(ALLOC_SIZE, size as u64);
        frag.store(USED_SIZE, used as u64);
        frag
    }

    /// `ERTS_HEAP_ALLOC(alloc_type, ERTS_HEAP_FRAG_SIZE(size))` and `ERTS_INIT_HEAP_FRAG`: the
    /// fragments of an `ErtsHeapFactory` in `FACTORY_TMP` or `FACTORY_HEAP_FRAGS` mode.
    // Port of erts/emulator/beam/erl_message.c:1376-1440 (erts_reserve_heap__) and
    // beam_file.c:1350-1359 (new_literal_fragment), OTP-29.1.1.
    pub(crate) fn new_tmp_buffer(size: usize, used: usize, alloc_type: ErtsAlcType) -> Self {
        debug_assert!(used <= size);
        let bytes = size
            .checked_mul(size_of::<u64>())
            .and_then(|bytes| HEAP_FRAG_MEM_OFFSET.checked_add(bytes))
            .expect("temporary heap fragment allocation size fits");
        let block = erts_alloc(alloc_type, bytes);
        let frag = Self(block.cast());
        frag.store(NEXT, 0);
        frag.store(OFF_HEAP_FIRST, 0);
        frag.store(OFF_HEAP_OVERHEAD, 0);
        frag.store(ALLOC_SIZE, size as u64);
        frag.store(USED_SIZE, used as u64);
        frag
    }

    /// `ERTS_HEAP_FREE(alloc_type, bp, ERTS_HEAP_FRAG_SIZE(bp->alloc_size))` of a
    /// [`Self::new_tmp_buffer`] fragment.
    // Port of erts/emulator/beam/erl_message.c:1618-1627 (`erts_factory_undo`) and
    // beam_file.c:1361-1371 (free_literal_fragment), OTP-29.1.1.
    pub(crate) fn free_tmp_buffer(self, alloc_type: ErtsAlcType) {
        erts_free(alloc_type, self.0.cast());
    }

    /// The header word at byte offset `field`; the handle names a live fragment.
    #[inline(always)]
    fn load(self, field: usize) -> u64 {
        crate::raw::load(self.0.as_ptr() as usize + field)
    }

    /// Writes the header word at byte offset `field`; the list owner is the caller.
    #[inline(always)]
    fn store(self, field: usize, value: u64) {
        crate::raw::store(self.0.as_ptr() as usize + field, value);
    }

    /// `bp`.
    #[inline(always)]
    pub fn as_ptr(self) -> *mut ErlHeapFragment {
        self.0.as_ptr()
    }

    /// `bp->mem`.
    #[inline(always)]
    pub fn mem(self) -> *mut u64 {
        self.0
            .as_ptr()
            .cast::<u8>()
            .wrapping_add(HEAP_FRAG_MEM_OFFSET)
            .cast::<u64>()
    }

    /// `bp->next`.
    #[inline(always)]
    pub fn next(self) -> *mut ErlHeapFragment {
        self.load(NEXT) as *mut ErlHeapFragment
    }

    #[inline(always)]
    pub(crate) fn set_next(self, next: *mut ErlHeapFragment) {
        self.store(NEXT, next as u64);
    }

    /// `bp->alloc_size`.
    #[inline(always)]
    pub fn alloc_size(self) -> usize {
        // SAFETY: this live fragment has an initialized alloc_size field.
        unsafe { (*self.as_ptr()).alloc_size }
    }

    /// `bp->used_size`.
    #[inline(always)]
    pub fn used_size(self) -> usize {
        // SAFETY: the fragment's owner serializes access to used_size.
        unsafe { (*self.as_ptr()).used_size }
    }

    #[inline(always)]
    pub(crate) fn set_used_size(self, used: usize) {
        debug_assert!(used <= self.alloc_size());
        self.store(USED_SIZE, used as u64);
    }

    /// Whether the fragment has off-heap objects of its own (`bp->off_heap.first`).
    #[inline]
    pub fn has_off_heap(self) -> bool {
        self.load(OFF_HEAP_FIRST) != 0
    }

    /// `bp->off_heap.first` of a live message buffer.
    #[inline(always)]
    pub fn off_heap_first(self) -> usize {
        // SAFETY: the fragment owns a live, initialized off-heap list head.
        unsafe { (*self.as_ptr()).off_heap.first }
    }
}

/// The `heap_fragments` list of a loader literal (`BeamFile_LiteralEntry`): the
/// `ERTS_ALC_T_PREPARED_CODE` fragments the literal was built on, newest first, null when the
/// literal needs no heap. The owner frees it with [`LiteralFragments::free`].
// Port of erts/emulator/beam/beam_file.h (BeamFile_LiteralEntry.heap_fragments), OTP-29.1.1.
#[repr(transparent)]
#[derive(Clone, Copy, Debug)]
pub struct LiteralFragments(*mut ErlHeapFragment);

impl LiteralFragments {
    /// No fragment.
    pub const NULL: Self = Self(std::ptr::null_mut());

    /// The list `factory.heap_frags` left after `erts_factory_close`.
    pub(crate) fn from_head(head: *mut ErlHeapFragment) -> Self {
        Self(head)
    }

    /// `heap_fragments`: the newest fragment, null when there is none.
    pub fn head(self) -> *mut ErlHeapFragment {
        self.0
    }

    /// Whether the literal has no fragment.
    pub fn is_null(self) -> bool {
        self.0.is_null()
    }

    /// `erts_used_frag_sz(bp)`: the used words of every fragment of the list.
    // Port of erts/emulator/beam/erl_message.h:637-645 (erts_used_frag_sz), OTP-29.1.1.
    pub fn used_frag_sz(self) -> usize {
        iter(self.0).map(HeapFrag::used_size).sum()
    }

    /// `(bp->mem, bp->used_size)` of each fragment, newest first.
    pub(crate) fn areas(self) -> impl Iterator<Item = (usize, usize)> {
        iter(self.0).map(|frag| (frag.mem() as usize, frag.used_size()))
    }

    /// `bp->off_heap.first = NULL` of each fragment: `move_one_frag` relinked its off-heap
    /// objects into the destination's list.
    // Port of erts/emulator/beam/copy.c (move_one_frag), OTP-29.1.1.
    pub(crate) fn forget_off_heap(self) {
        for frag in iter(self.0) {
            frag.store(OFF_HEAP_FIRST, 0);
            frag.store(OFF_HEAP_OVERHEAD, 0);
        }
    }

    /// `free_literal_fragment(fragment)`: releases the off-heap objects of each fragment and
    /// frees it; the list is null afterwards.
    // Port of erts/emulator/beam/beam_file.c:1361-1371 (free_literal_fragment), OTP-29.1.1.
    pub fn free(&mut self) {
        free_heap_frags(
            std::mem::replace(&mut self.0, std::ptr::null_mut()),
            ErtsAlcType::PREPARED_CODE,
        );
    }
}

/// `erts_cleanup_offheap(&bp->off_heap)` and `ERTS_HEAP_FREE(alloc_type, bp, ...)` of each
/// fragment of the list at `head`.
fn free_heap_frags(head: *mut ErlHeapFragment, alloc_type: ErtsAlcType) {
    let mut bp = HeapFrag::from_ptr(head);
    while let Some(frag) = bp {
        bp = HeapFrag::from_ptr(frag.next());
        crate::gc::release_off_heap_chain(frag.off_heap_first());
        frag.free_tmp_buffer(alloc_type);
    }
}

/// Iterator over a fragment list from its head along `next`.
pub struct HeapFragIter(*mut ErlHeapFragment);

impl Iterator for HeapFragIter {
    type Item = HeapFrag;

    #[inline]
    fn next(&mut self) -> Option<HeapFrag> {
        let frag = HeapFrag::from_ptr(self.0)?;
        self.0 = frag.next();
        Some(frag)
    }
}

/// The fragments of the list starting at `head`, newest first.
///
/// Contract: `head` is null or a live list that does not change during the walk.
#[inline]
pub fn iter(head: *mut ErlHeapFragment) -> HeapFragIter {
    HeapFragIter(head)
}

/// Release the off-heap references before freeing the fragments that store their headers.
///
/// Contract: `bp` is the head of a list nothing else refers to any more.
// Port of erts/emulator/beam/erl_message.c (erts_factory_undo, free_message_buffer), OTP-29.1.1.
pub fn free_message_buffer(bp: HeapFrag) {
    // A message factory keeps its off-heap anchor in the initial fragment while prepending
    // new fragments. Its list can therefore refer to headers in any fragment in the chain.
    for frag in iter(bp.as_ptr()) {
        crate::gc::release_off_heap_chain(frag.off_heap_first());
    }
    let mut bp = Some(bp);
    while let Some(frag) = bp {
        bp = HeapFrag::from_ptr(frag.next());
        arinsal_alloc::typed::heap_frag_free(frag.0.cast());
    }
}

/// The head of the `c_p->mbuf` list, which owns its fragments: dropping it frees them.
#[repr(transparent)]
pub struct MbufList(*mut ErlHeapFragment);

impl MbufList {
    /// `NULL`.
    pub const EMPTY: Self = Self(std::ptr::null_mut());

    /// Take ownership of a chain of standalone heap fragments.
    pub(crate) fn from_head(head: *mut ErlHeapFragment) -> Self {
        Self(head)
    }

    /// `c_p->mbuf`.
    #[inline(always)]
    pub fn head(&self) -> Option<HeapFrag> {
        HeapFrag::from_ptr(self.0)
    }

    /// `c_p->mbuf` as a pointer.
    #[inline(always)]
    pub fn as_ptr(&self) -> *mut ErlHeapFragment {
        self.0
    }

    /// The head address saved in `c_p->live_hf_end` across a BIF call.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:598, OTP-29.1.1.
    #[inline(always)]
    pub fn head_addr(&self) -> usize {
        self.0.addr()
    }

    /// Whether `c_p->mbuf` is null.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.0.is_null()
    }

    /// `bp->next = MBUF(p); MBUF(p) = bp;`.
    #[inline(always)]
    pub fn push(&mut self, bp: HeapFrag) {
        bp.set_next(self.0);
        self.0 = bp.as_ptr();
    }

    /// Take the whole list, leaving `NULL`.
    #[inline(always)]
    pub(crate) fn take(&mut self) -> Self {
        Self(std::mem::replace(&mut self.0, std::ptr::null_mut()))
    }

    /// Splice `other` in front of this list (erts_flush_dirty_shadow_proc).
    pub fn prepend(&mut self, other: Self) {
        let Some(first) = HeapFrag::from_ptr(other.0) else {
            return;
        };
        let mut last = first;
        while let Some(next) = HeapFrag::from_ptr(last.next()) {
            last = next;
        }
        self.prepend_with_tail(other, last);
    }

    /// Link the tail of the incoming buffers to the former `MBUF(p)`.
    // Port of erts/emulator/beam/erl_message.c:586-587 (erts_link_mbuf_to_proc), OTP-29.1.1.
    pub(crate) fn prepend_with_tail(&mut self, mut other: Self, last: HeapFrag) {
        last.set_next(self.0);
        self.0 = std::mem::replace(&mut other.0, std::ptr::null_mut());
    }

    /// Free the fragments from the head up to `keep` (not included), which becomes the head:
    /// the rollback of `erts_factory_undo`.
    pub fn free_until(&mut self, keep: *mut ErlHeapFragment) {
        while self.0 != keep {
            let Some(frag) = HeapFrag::from_ptr(self.0) else {
                return;
            };
            self.0 = frag.next();
            frag.set_next(std::ptr::null_mut());
            free_message_buffer(frag);
        }
    }

    /// The fragments, newest first.
    #[inline]
    pub fn iter(&self) -> HeapFragIter {
        iter(self.0)
    }
}

impl Default for MbufList {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl Drop for MbufList {
    fn drop(&mut self) {
        if let Some(head) = self.head() {
            free_message_buffer(head);
        }
    }
}
