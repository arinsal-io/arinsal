//! Port of erts/emulator/beam/erl_vm.h (heap allocation and frame layout), OTP-29.1.1.
use crate::heap::{link_magic_thing, link_node_thing};
use crate::raw::{OffHeapHeader, Uninit};
use crate::{Node, ProcessHeap, Term};
use arinsal_alloc::typed::ErtsAlcType;

/// Allocator for word-aligned, stable term objects.
pub trait HeapAlloc {
    /// Reserve contiguous words, or return `None` so the caller can collect.
    fn alloc(&mut self, words: usize) -> Option<*mut u64>;

    /// Reserve a contiguous block for typed term construction.
    // Port of erts/emulator/beam/erl_vm.h (HAlloc), OTP-29.1.1.
    #[inline]
    fn halloc(&mut self, words: usize) -> Uninit<'_> {
        let hp = self.alloc_halloc(words);
        Uninit::from_allocation(self, hp, words)
    }

    /// Reserve a block with additional space available for subsequent writes.
    // Port of erts/emulator/beam/erl_vm.h (HAllocX), OTP-29.1.1.
    #[inline]
    fn halloc_with_extra(&mut self, words: usize, extra: usize) -> Uninit<'_> {
        let hp = self.alloc_halloc_with_extra(words, extra);
        Uninit::from_allocation(self, hp, words)
    }
    /// Reserve words with the `HAlloc` cursor check used by native term construction.
    ///
    /// Port of `HAlloc` in `erts/emulator/beam/erl_vm.h`, OTP-29.1.1.
    #[inline]
    fn alloc_halloc(&mut self, words: usize) -> *mut u64 {
        self.alloc_with_extra(words, 0)
            .unwrap_or_else(|| allocation_oom(words, 0))
    }
    /// Reserve `words` with `HAlloc`, requiring `extra` additional free words without consuming them.
    ///
    /// Port of `HeapWordsLeft` plus `HAlloc` in `erts/emulator/beam/erl_vm.h`, OTP-29.1.1.
    #[inline]
    fn alloc_halloc_with_extra(&mut self, words: usize, extra: usize) -> *mut u64 {
        self.alloc_with_extra(words, extra)
            .unwrap_or_else(|| allocation_oom(words, extra))
    }
    /// Stable identity for reservations which outlive one borrowing call.
    fn allocator_identity(&self) -> usize {
        std::ptr::from_ref(self).cast::<()>() as usize
    }
    /// Reserve words with spare capacity for later allocations from a heap fragment.
    ///
    /// Port of `HAllocX` in `erts/emulator/beam/erl_vm.h:154-159`, OTP-29.1.1.
    fn alloc_with_extra(&mut self, words: usize, _extra: usize) -> Option<*mut u64> {
        self.alloc(words)
    }
    /// Allocate words in a heap fragment without first trying the young heap.
    ///
    /// Port of `HeapFragOnlyAlloc` in erts/emulator/beam/erl_vm.h:219-224, OTP-29.1.1.
    fn alloc_fragment_only(&mut self, words: usize) -> Option<*mut u64> {
        self.alloc(words)
    }
    /// Young-heap words [`alloc`](Self::alloc) can still return.
    ///
    /// `None` when this allocator does not expose a young-heap limit (a heap
    /// fragment, or a process whose allocations are detached). Port of
    /// erts/emulator/beam/erl_vm.h:175 (`HeapWordsLeft`), OTP-29.1.1.
    fn words_left(&self) -> Option<usize> {
        None
    }
    /// Link a BinRef into this heap's ERTS off-heap or writable-binary chain.
    ///
    /// Port of `erts_wrap_refc_bitstring` in `erts/emulator/beam/erl_bits.c`, OTP-29.1.1:
    /// the ProcBin/BinRef is always chained; `erts_bin_nrml_alloc` does not fail.
    fn link_bin_ref(
        &mut self,
        _bin_ref: *mut u64,
        _writable: bool,
        _overhead_words: u64,
        _owner: Option<arinsal_alloc::raw::OwnedBinaryRef>,
    ) {
        unreachable!("a BinRef requires an off-heap list");
    }
    /// Account for one retained Binary reference on the young virtual heap.
    fn add_bin_vheap(&mut self, words: u64) {
        let _ = words;
    }
    /// Add the overhead change performed by `update_wb_overhead` before a writable append.
    #[inline(always)]
    fn update_writable_binary_overhead(
        &mut self,
        _source: Term,
        _old_size_bits: usize,
        _new_size_bits: usize,
    ) {
    }
    /// Apply a writable-binary overhead change when the bit-syntax parse already has its BinRef.
    #[inline(always)]
    fn update_writable_binary_overhead_at(
        &mut self,
        source: Term,
        _bin_ref: usize,
        old_size_bits: usize,
        new_size_bits: usize,
    ) {
        self.update_writable_binary_overhead(source, old_size_bits, new_size_bits)
    }
    /// Whether this heap can retain a writable owner without losing it at GC.
    fn supports_writable_binary(&self) -> bool {
        false
    }
    /// Link an external pid, port or reference thing into this heap's off-heap list. The
    /// thing's node word names `node`, and the list entry takes over the counted reference.
    // Port of erts/emulator/beam/external.c (erts_ref_node_entry with `ohp->first`), OTP-29.1.1.
    fn link_node(&mut self, thing: *mut u64, node: Node);
    /// Link a magic reference thing into this heap's off-heap list. The thing's pointer
    /// word names `owner`, and the list entry takes over the counted reference.
    // Port of erts/emulator/beam/erl_bif_unique.h (erts_mk_magic_ref), OTP-29.1.1.
    fn link_magic_ref(&mut self, thing: *mut u64, owner: crate::MagicBin) {
        let header = OffHeapHeader::from_ptr(thing);
        header.set_opaque(crate::MagicBin::into_raw(owner) as u64);
        header.set_next(0);
    }
    /// Whether the allocator keeps an off-heap list for magic references.
    fn supports_magic(&self) -> bool {
        false
    }
    /// `HRelease(p, endp, ptr)`: give back `[ptr, endp)`, the unused tail of the newest
    /// allocation. Releasing any other block is not allowed.
    // Port of erts/emulator/beam/erl_vm.h:164-173 (HRelease), OTP-29.1.1.
    fn hrelease(&mut self, endp: *mut u64, ptr: *mut u64);
    /// Trim a result built in the most recent fragment-only allocation.
    ///
    /// Port of `maybe_shrink` in `erts/emulator/beam/erl_arith.c:43-49`, OTP-29.1.1.
    #[inline(always)]
    fn shrink_fragment_tail(&mut self, start: *mut u64, allocated: usize, used: usize) {
        self.hrelease(start.wrapping_add(allocated), start.wrapping_add(used));
    }
}

/// `HRelease` on a single bump block `[base, base + *used)`.
// Port of erts/emulator/beam/erl_vm.h:164-173 (HRelease), OTP-29.1.1.
#[inline]
pub(crate) fn hrelease_bump(base: *const u64, used: &mut usize, endp: *mut u64, ptr: *mut u64) {
    if ptr != endp {
        debug_assert_eq!(base.wrapping_add(*used), endp.cast_const());
        *used = (ptr.addr() - base.addr()) / std::mem::size_of::<u64>();
    }
}

impl<H: HeapAlloc + ?Sized> HeapAlloc for &mut H {
    fn allocator_identity(&self) -> usize {
        (**self).allocator_identity()
    }
    #[inline(always)]
    fn alloc_halloc(&mut self, words: usize) -> *mut u64 {
        (**self).alloc_halloc(words)
    }
    #[inline(always)]
    fn alloc_halloc_with_extra(&mut self, words: usize, extra: usize) -> *mut u64 {
        (**self).alloc_halloc_with_extra(words, extra)
    }
    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        (**self).alloc(words)
    }
    fn alloc_with_extra(&mut self, words: usize, extra: usize) -> Option<*mut u64> {
        (**self).alloc_with_extra(words, extra)
    }
    fn alloc_fragment_only(&mut self, words: usize) -> Option<*mut u64> {
        (**self).alloc_fragment_only(words)
    }
    #[inline(always)]
    fn shrink_fragment_tail(&mut self, start: *mut u64, allocated: usize, used: usize) {
        (**self).shrink_fragment_tail(start, allocated, used)
    }
    fn words_left(&self) -> Option<usize> {
        (**self).words_left()
    }
    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_alloc::raw::OwnedBinaryRef>,
    ) {
        (**self).link_bin_ref(bin_ref, writable, overhead_words, owner)
    }
    fn add_bin_vheap(&mut self, words: u64) {
        (**self).add_bin_vheap(words)
    }
    fn update_writable_binary_overhead(
        &mut self,
        source: Term,
        old_size_bits: usize,
        new_size_bits: usize,
    ) {
        (**self).update_writable_binary_overhead(source, old_size_bits, new_size_bits)
    }
    fn update_writable_binary_overhead_at(
        &mut self,
        source: Term,
        bin_ref: usize,
        old_size_bits: usize,
        new_size_bits: usize,
    ) {
        (**self).update_writable_binary_overhead_at(source, bin_ref, old_size_bits, new_size_bits)
    }
    fn supports_writable_binary(&self) -> bool {
        (**self).supports_writable_binary()
    }
    fn link_node(&mut self, thing: *mut u64, node: Node) {
        (**self).link_node(thing, node)
    }
    fn link_magic_ref(&mut self, thing: *mut u64, owner: crate::MagicBin) {
        (**self).link_magic_ref(thing, owner)
    }
    fn supports_magic(&self) -> bool {
        (**self).supports_magic()
    }
    #[inline(always)]
    fn hrelease(&mut self, endp: *mut u64, ptr: *mut u64) {
        (**self).hrelease(endp, ptr)
    }
}

/// Follow the erts allocator failure path when the backing allocation itself cannot be made.
// Port of erts/emulator/beam/erl_alloc.c:2099 (`erts_alloc_enomem`), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn allocation_oom(words: usize, extra: usize) -> ! {
    let bytes = words
        .saturating_add(extra)
        .saturating_mul(std::mem::size_of::<u64>());
    arinsal_alloc::typed::erts_alloc_enomem(ErtsAlcType::HEAP_FRAG, bytes)
}

/// HAlloc space validated for a fixed heap object plus words reserved for following stores.
pub struct HAllocReservation<'a> {
    pub(crate) heap: &'a mut ProcessHeap,
    pub(crate) used_words: usize,
}

impl<'a> HAllocReservation<'a> {
    /// Advance HTOP by the object size after the caller's single HeapWordsLeft check.
    // Port of `HeapOnlyAlloc` in erts/emulator/beam/erl_vm.h:195-210, OTP-29.1.1.
    #[inline(always)]
    pub fn allocate(self) -> Uninit<'a> {
        self.heap.heap_only_alloc(self.used_words)
    }
}

/// Word kinds found while walking the live Erlang stack.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StackWord {
    /// A tagged Erlang term.
    Term(Term),
    /// A frame pointer into the live Erlang stack.
    FramePtr(usize),
}

/// The native FP_RA frame layout: `[frame pointer, return address]`.
pub struct FrameLayout;

impl FrameLayout {
    /// Word offset of the saved frame pointer.
    pub const FRAME_POINTER_WORD: usize = 0;
    /// Word offset of the saved return address.
    pub const RETURN_ADDRESS_WORD: usize = 1;
    /// Number of words in a frame header.
    pub const WORDS: usize = 2;
}

/// Erlang stack frame layout (`ErtsFrameLayout`).
// Port of erts/emulator/beam/erl_vm.h:70-86, OTP-29.1.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ErtsFrameLayout {
    /// Each frame holds only its return address (`ERTS_FRAME_LAYOUT_RA`).
    Ra = 0,
    /// Each frame holds a frame pointer and the return address (`ERTS_FRAME_LAYOUT_FP_RA`).
    FpRa = 1,
}

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
static ERTS_FRAME_LAYOUT: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(ErtsFrameLayout::Ra as u8);

/// Returns the active Erlang stack frame layout (`erts_frame_layout`).
// Port of erts/emulator/beam/erl_vm.h:80-86, OTP-29.1.1.
#[inline(always)]
pub fn erts_frame_layout() -> ErtsFrameLayout {
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    {
        match ERTS_FRAME_LAYOUT.load(std::sync::atomic::Ordering::Relaxed) {
            0 => ErtsFrameLayout::Ra,
            _ => ErtsFrameLayout::FpRa,
        }
    }
    #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
    {
        ErtsFrameLayout::Ra
    }
}

/// Sets the active Erlang stack frame layout (`erts_frame_layout`) during `beamasm_init`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:276-289 (beamasm_init), OTP-29.1.1.
pub fn set_erts_frame_layout(layout: ErtsFrameLayout) {
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    {
        ERTS_FRAME_LAYOUT.store(layout as u8, std::sync::atomic::Ordering::Relaxed);
    }
    #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
    {
        assert_eq!(layout, ErtsFrameLayout::Ra);
    }
}

/// Number of words reserved for a default (`ERTS_FRAME_LAYOUT_RA`) continuation pointer.
pub const CP_WORDS: usize = 1;
/// Stack redzone words under the default `ERTS_FRAME_LAYOUT_RA` layout.
// Port of erts/emulator/beam/erl_vm.h:108-110, OTP-29.1.1, BEAMAsm AArch64.
pub const S_REDZONE: usize = CP_WORDS * 3;
/// Minimum free gap kept between the young heap and Erlang stack under `ERTS_FRAME_LAYOUT_RA`.
// Port of erts/emulator/beam/erl_vm.h:120, OTP-29.1.1.
pub const S_RESERVED: usize = CP_WORDS + S_REDZONE;

/// Words a return address (and optional frame pointer) takes in an Erlang frame (`CP_SIZE` /
/// `erts_cp_size`).
// Port of erts/emulator/beam/erl_vm.h:82-86,330-338 (erts_cp_size), OTP-29.1.1.
#[inline(always)]
pub fn erts_cp_size() -> usize {
    match erts_frame_layout() {
        ErtsFrameLayout::Ra => 1,
        ErtsFrameLayout::FpRa => 2,
    }
}

/// Runtime stack redzone in bytes (`S_REDZONE * sizeof(Eterm)`), for `HEAP_LIMIT`.
// Port of erts/emulator/beam/erl_process.h:997-999 (HEAP_LIMIT), OTP-29.1.1.
#[inline(always)]
pub(crate) fn s_redzone_bytes() -> usize {
    s_redzone() * std::mem::size_of::<u64>()
}

/// Runtime stack redzone (`S_REDZONE = CP_SIZE * 3`), accounting for `erts_frame_layout`.
// Port of erts/emulator/beam/erl_vm.h:106-110, OTP-29.1.1.
#[inline(always)]
pub fn s_redzone() -> usize {
    erts_cp_size() * 3
}

/// Runtime minimum free gap between young heap and Erlang stack (`S_RESERVED = CP_SIZE + S_REDZONE`).
// Port of erts/emulator/beam/erl_vm.h:117, OTP-29.1.1.
#[inline(always)]
pub fn s_reserved() -> usize {
    erts_cp_size() + s_redzone()
}

impl ProcessHeap {
    /// Reserve process-heap words, borrowing the heap until the reservation is consumed.
    // Port of `HAlloc` in erts/emulator/beam/erl_vm.h, OTP-29.1.1.
    #[inline(always)]
    pub fn halloc(&mut self, words: usize) -> Uninit<'_> {
        HeapAlloc::halloc(self, words)
    }

    /// Advance the young heap after the caller has ensured that it has room.
    // Port of erts/emulator/beam/erl_vm.h (HeapOnlyAlloc), OTP-29.1.1.
    #[inline(always)]
    pub fn heap_only_alloc(&mut self, words: usize) -> Uninit<'_> {
        let hp = crate::raw::heap_only_alloc(&mut self.abi.htop, words);
        Uninit::from_allocation(self, hp, words)
    }

    /// Reserve contiguous words for a process object.
    pub fn alloc(&mut self, words: usize) -> Option<*mut Term> {
        <Self as HeapAlloc>::alloc(self, words).map(|ptr| ptr.cast::<Term>())
    }

    /// Young-heap words `alloc` will accept, or `None` when the heap has no allocated block.
    pub fn alloc_words_left(&self) -> Option<usize> {
        if self.abi.heap.is_null() {
            None
        } else {
            Some(self.words_left())
        }
    }
    /// erts `HeapWordsLeft`: `HEAP_LIMIT - HTOP`.
    // Port of erts/emulator/beam/erl_vm.h:175 (HeapWordsLeft), OTP-29.1.1.
    pub fn words_left(&self) -> usize {
        if self.abi.heap.is_null() {
            return 0;
        }
        self.heap_limit_addr()
            .saturating_sub(self.abi.htop as usize)
            >> 3
    }
    /// Number of words between the heap and stack pointers.
    #[inline(always)]
    pub fn free_words(&self) -> usize {
        self.stop_index() - self.htop_index()
    }
    /// `HEAP_LIMIT(p)` as an address: `MAX(htop, stop - S_REDZONE)`.
    ///
    /// Port of erts/emulator/beam/erl_process.h:997-999 (`HEAP_LIMIT`), OTP-29.1.1. Uses only
    /// `c_p->htop` and `c_p->stop` so the HAlloc fast path stays in the erts process prefix.
    #[inline(always)]
    pub fn heap_limit_addr(&self) -> usize {
        crate::raw::heap_limit_addr(self.abi.htop, self.abi.stop)
    }
    /// Runtime heap allocation boundary, leaving the stack redzone unused.
    // Port of erts/emulator/beam/erl_process.h:990-998, OTP-29.1.1.
    #[inline(always)]
    pub fn heap_limit_words(&self) -> usize {
        let heap = self.abi.heap as usize;
        if heap == 0 {
            return 0;
        }
        self.heap_limit_addr().wrapping_sub(heap) >> 3
    }
    /// `E - HTOP` as the erts BIF epilogue sees it.
    // Port of erts/emulator/beam/erl_gc.h:132-139 (`ERTS_IS_GC_DESIRED_INTERNAL`
    // `(STop) - (HTop)`), OTP-29.1.1.
    pub fn bif_free_words(&self) -> usize {
        (self.abi.stop as usize).wrapping_sub(self.abi.htop as usize) >> 3
    }
    /// `HeapWordsLeft(p)` of a process that owns a heap.
    // Port of erts/emulator/beam/erl_vm.h (HeapWordsLeft), OTP-29.1.1.
    #[inline(always)]
    pub fn heap_words_left(&self) -> usize {
        debug_assert!(!self.abi.heap.is_null());
        self.heap_limit_addr().wrapping_sub(self.abi.htop as usize) >> 3
    }
    /// Young-heap words available to `HAlloc` before it uses a fragment.
    // Port of erts/emulator/beam/erl_vm.h:150-175 (HAllocX/HeapWordsLeft), OTP-29.1.1.
    #[inline(always)]
    pub fn halloc_words_left(&self) -> Option<usize> {
        (!self.abi.heap.is_null())
            .then(|| self.heap_limit_addr().wrapping_sub(self.abi.htop as usize) >> 3)
    }
    /// Check `HeapWordsLeft` once and reserve object words plus a following-store allowance.
    #[inline(always)]
    pub fn reserve_halloc(
        &mut self,
        used_words: usize,
        extra_words: usize,
    ) -> Option<HAllocReservation<'_>> {
        if self.abi.heap.is_null() {
            return None;
        }
        let required = used_words.checked_add(extra_words)?;
        let top = self.abi.htop as usize;
        let available_words = self.heap_limit_addr().wrapping_sub(top) >> 3;
        (available_words >= required).then_some(HAllocReservation {
            heap: self,
            used_words,
        })
    }
    /// Reserve process-heap words using the attached-process `HeapWordsLeft` path.
    // Port of erts/emulator/beam/erl_vm.h:175 (`HeapWordsLeft`), OTP-29.1.1.
    #[inline(always)]
    pub fn reserve_native_halloc(
        &mut self,
        used_words: usize,
        extra_words: usize,
    ) -> Option<HAllocReservation<'_>> {
        debug_assert!(!self.abi.heap.is_null());
        let required = used_words.checked_add(extra_words)?;
        if self.heap_words_left() < required {
            None
        } else {
            Some(HAllocReservation {
                heap: self,
                used_words,
            })
        }
    }

    /// `HRelease(p, endp, ptr)`: give back `ptr..endp`, the unused tail of the newest `HAlloc`.
    // Port of erts/emulator/beam/erl_vm.h:164-173 (HRelease), OTP-29.1.1.
    #[inline(always)]
    pub fn hrelease(&mut self, endp: *mut u64, ptr: *mut u64) {
        if ptr == endp {
        } else if self.abi.heap <= ptr && ptr < self.abi.htop {
            debug_assert_eq!(self.abi.htop, endp);
            self.abi.htop = ptr;
        } else {
            debug_assert!(self.abi.mbuf.head().is_some_and(|hf| {
                hf.mem().wrapping_add(hf.used_size()).cast_const() == endp.cast_const()
            }));
            self.erts_heap_frag_shrink(ptr);
        }
    }
    /// Shrink the newest heap fragment, that of the last `HAlloc`, to end at `ptr`.
    // Port of erts/emulator/beam/erl_process.h:1584-1596 (erts_heap_frag_shrink), OTP-29.1.1.
    fn erts_heap_frag_shrink(&mut self, ptr: *mut u64) {
        let hf = self
            .abi
            .mbuf
            .head()
            .expect("HRelease off the young heap shrinks a fragment");
        let size = (ptr.addr() - hf.mem().addr()) / std::mem::size_of::<u64>();
        debug_assert!(size <= hf.used_size());
        self.abi.mbuf_sz -= hf.used_size() - size;
        hf.set_used_size(size);
    }

    /// Allocate a side fragment when a BIF cannot collect at this point.
    pub fn heap_fragment(&mut self, words: usize) -> *mut u64 {
        self.heap_fragment_with_extra(words, 0)
    }
}

impl HeapAlloc for ProcessHeap {
    fn allocator_identity(&self) -> usize {
        self.abi.heap as usize
    }
    fn words_left(&self) -> Option<usize> {
        self.alloc_words_left()
    }
    #[inline(always)]
    fn hrelease(&mut self, endp: *mut u64, ptr: *mut u64) {
        ProcessHeap::hrelease(self, endp, ptr)
    }
    #[inline]
    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        let top = self.abi.htop as usize;
        let end = top.wrapping_add(words << 3);
        // Port of erts/emulator/beam/erl_process.h:997-999 (HEAP_LIMIT), OTP-29.1.1.
        if end > self.heap_limit_addr() || end < top {
            return None;
        }
        self.abi.htop = end as *mut u64;
        Some(top as *mut u64)
    }
    // HAlloc / HAllocX are macros in erl_vm.h.
    #[inline(always)]
    fn alloc_halloc(&mut self, words: usize) -> *mut u64 {
        self.alloc_halloc_with_extra(words, 0)
    }
    #[inline(always)]
    fn alloc_halloc_with_extra(&mut self, words: usize, extra: usize) -> *mut u64 {
        ProcessHeap::alloc_halloc_with_extra(self, words, extra)
    }
    #[inline]
    fn alloc_with_extra(&mut self, words: usize, extra: usize) -> Option<*mut u64> {
        Some(ProcessHeap::alloc_halloc_with_extra(self, words, extra))
    }
    fn alloc_fragment_only(&mut self, words: usize) -> Option<*mut u64> {
        // HeapFragOnlyAlloc reserves 512 extra words outside Valgrind builds.
        Some(self.heap_fragment_with_extra(words, 512))
    }
    #[inline(always)]
    fn shrink_fragment_tail(&mut self, _start: *mut u64, allocated: usize, used: usize) {
        // erts_heap_frag_shrink on the newest fragment.
        let released = allocated - used;
        let bp = self
            .abi
            .mbuf
            .head()
            .expect("a fragment allocation is on the mbuf list");
        bp.set_used_size(bp.used_size() - released);
        self.abi.mbuf_sz -= released;
    }
    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_alloc::raw::OwnedBinaryRef>,
    ) {
        let head = if writable {
            &mut self.abi.wrt_bins
        } else {
            &mut self.abi.off_heap.first
        };
        OffHeapHeader::from_ptr(bin_ref).set_next(*head);
        *head = bin_ref as usize;
        if let Some(owner) = owner {
            std::mem::forget(owner);
        }
        self.abi.off_heap.overhead = self.abi.off_heap.overhead.saturating_add(overhead_words);
    }
    fn update_writable_binary_overhead(
        &mut self,
        source: Term,
        old_size_bits: usize,
        new_size_bits: usize,
    ) {
        let bin_ref = crate::bits::writable_bin_ref_address(source).unwrap_or(0);
        self.update_writable_binary_overhead_at(source, bin_ref, old_size_bits, new_size_bits);
    }
    #[inline(always)]
    fn update_writable_binary_overhead_at(
        &mut self,
        _source: Term,
        bin_ref: usize,
        old_size_bits: usize,
        new_size_bits: usize,
    ) {
        // Port of erl_bits.c:1660-1670 (`update_wb_overhead`), OTP-29.1.1.
        let increase = if new_size_bits > old_size_bits {
            (new_size_bits.div_ceil(8) / 8 - old_size_bits.div_ceil(8) / 8) as u64
        } else {
            0
        };
        let old_start = self.abi.old_heap as usize;
        let old_end = self.abi.old_htop as usize;
        let old_generation = bin_ref >= old_start && bin_ref < old_end;
        if old_generation {
            self.abi.bin_old_vheap = self.abi.bin_old_vheap.wrapping_add(increase);
        } else {
            self.abi.off_heap.overhead = self.abi.off_heap.overhead.wrapping_add(increase);
        }
    }
    fn supports_writable_binary(&self) -> bool {
        true
    }
    fn link_node(&mut self, thing: *mut u64, node: Node) {
        link_node_thing(&mut self.abi.off_heap.first, thing, node);
    }
    fn link_magic_ref(&mut self, thing: *mut u64, owner: crate::MagicBin) {
        let off = &mut self.abi.off_heap;
        link_magic_thing(&mut off.first, &mut off.overhead, thing, owner);
    }
    fn supports_magic(&self) -> bool {
        true
    }
}
