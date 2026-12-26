//! Port of erts/emulator/beam/erl_message.c and erl_message.h (ErtsHeapFactory), OTP-29.1.1.
use crate::erl_vm_h::allocation_oom;
use crate::raw::{OffHeapHeader, Uninit};
use crate::{HeapAlloc, HeapBlockBuilder, HeapWithOffHeap, Node, ProcessHeap, Term, TermBuilder};

use super::ErlOffHeap;
pub use super::raw::HeapFactory;
use super::raw::HeapFactoryMode;

/// A block taken from a heap in one `HAlloc` whose unused tail is handed back on drop: the
/// `hp`/`hp_end` of an `ErtsHeapFactory`.
///
/// Port of the `HAlloc(worst case)` / `HRelease(hp_end, hp)` idiom used by BIFs such as
/// erts/emulator/beam/erl_map.c:3636-4130 (erts_internal_map_next_3), OTP-29.1.1: one block
/// (one heap fragment when the heap is full) instead of one allocation per term. An
/// allocation past the block replaces it as erl_message.c (`erts_reserve_heap__`) does, so the
/// block is always the newest one of its allocator and can be `HRelease`d.
pub struct HeapReservation<'a, H: HeapAlloc + ?Sized> {
    heap: &'a mut H,
    start: *mut u64,
    cur: *mut u64,
    end: *mut u64,
    mode: ReservationMode,
}

// `FACTORY_HALLOC` / `FACTORY_STATIC` of `ErtsHeapFactory.mode` in erl_message.h, OTP-29.1.1.
#[derive(Clone, Copy, Eq, PartialEq)]
enum ReservationMode {
    Halloc,
    Static,
}

/// Allocation state of a [`ProcessHeap`] taken before a builder runs, to undo a failed build.
// Port of the saved fields of erts/emulator/beam/erl_message.h (ErtsHeapFactory), OTP-29.1.1.
#[derive(Clone, Copy, Debug)]
pub struct HeapFactoryMark {
    htop: usize,
    /// `heap_frags_saved`: `p->mbuf` as an address.
    heap_frags_saved: usize,
    /// `heap_frags_saved_used`.
    heap_frags_saved_used: usize,
    off_heap_first: usize,
    overhead: u64,
}

impl<'a, H: HeapAlloc + ?Sized> HeapReservation<'a, H> {
    /// Reserve `words` words from `heap`.
    #[inline(always)]
    pub fn new(heap: &'a mut H, words: usize) -> Self {
        Self::with_extra(heap, words, 0)
    }
    /// Reserve `words` words from `heap`, leaving `extra` spare words in a new heap fragment.
    ///
    /// Port of `erts_produce_heap(hfact, words, extra)` in erts/emulator/beam/erl_message.h
    /// and its `erts_reserve_heap__` in erl_message.c (`HAllocX`), OTP-29.1.1: the block lands
    /// on the young heap when it fits and otherwise whole in one heap fragment sized
    /// `words + extra`.
    #[inline(always)]
    pub fn with_extra(heap: &'a mut H, words: usize, extra: usize) -> Self {
        let cur = heap.alloc_halloc_with_extra(words, extra);
        let end = cur.wrapping_add(words);
        Self {
            heap,
            start: cur,
            cur,
            end,
            mode: ReservationMode::Halloc,
        }
    }

    /// Reserve a block in a heap fragment and return unused words when closed.
    // Port of erts/emulator/beam/erl_vm.h (HeapFragOnlyAlloc and HRelease), OTP-29.1.1.
    #[inline]
    pub fn fragment_only(heap: &'a mut H, words: usize) -> Self {
        let cur = heap
            .alloc_fragment_only(words)
            .unwrap_or_else(|| allocation_oom(words, 0));
        Self {
            heap,
            start: cur,
            cur,
            end: cur.wrapping_add(words),
            mode: ReservationMode::Halloc,
        }
    }

    /// Take words from the preallocated factory block.
    // Port of erts/emulator/beam/erl_message.c (erts_factory_proc_prealloc_init), OTP-29.1.1.
    #[inline(always)]
    pub fn take(&mut self, words: usize) -> Uninit<'_> {
        let hp = self.bump(words).expect("preallocated heap factory space");
        Uninit::from_allocation(self, hp, words)
    }
    /// A static factory over the caller's `[hp, end)` block: nothing is allocated.
    ///
    /// Port of `erts_factory_static_init` in erts/emulator/beam/erl_message.c, OTP-29.1.1.
    #[inline(always)]
    pub fn static_init(heap: &'a mut H, hp: *mut u64, end: *mut u64) -> Self {
        Self {
            heap,
            start: hp,
            cur: hp,
            end,
            mode: ReservationMode::Static,
        }
    }
    /// Close a static factory and return its cursor; the block stays the caller's.
    ///
    /// Port of `erts_factory_close` for `FACTORY_STATIC` in erts/emulator/beam/erl_message.c,
    /// OTP-29.1.1: no `HRelease`, no filler.
    #[inline(always)]
    pub fn close_static(self) -> *mut u64 {
        let cur = self.cur;
        std::mem::forget(self);
        cur
    }
    /// Cursor (`HEAP_TOP` after the `HAlloc` of this block).
    #[inline]
    pub fn cursor(&self) -> *mut u64 {
        self.cur
    }
    /// Exclusive end of the block.
    #[inline]
    pub fn limit(&self) -> *mut u64 {
        self.end
    }
    /// Advance the cursor after a direct fill. `[cur, limit)` is released on drop.
    ///
    /// `cur` must be word-aligned and lie in `[cursor, limit]`.
    #[inline]
    pub fn set_cursor(&mut self, cur: *mut u64) {
        self.cur = cur;
    }
    /// Release the unused tail at the end of a completed heap build.
    // Port of erts/emulator/beam/erl_vm.h:164-173 (HRelease), OTP-29.1.1.
    #[inline(always)]
    pub fn finish(mut self) {
        self.release_tail();
        std::mem::forget(self);
    }
    /// Give back the unused tail and reserve a fresh block of `words` words.
    // Port of erts/emulator/beam/erl_map.c (erts_internal_map_next_3: `HRelease` then
    // `HAlloc` for a collision node), OTP-29.1.1.
    pub fn regrow(&mut self, words: usize) {
        self.release_tail();
        let cur = self.heap.alloc_halloc(words);
        self.start = cur;
        self.end = cur.wrapping_add(words);
        self.cur = cur;
    }
    // Port of erts/emulator/beam/erl_message.c (erts_factory_close): `HRelease` for
    // FACTORY_HALLOC, nothing for FACTORY_STATIC, OTP-29.1.1.
    #[inline(always)]
    fn release_tail(&mut self) {
        if self.mode == ReservationMode::Halloc {
            self.heap.hrelease(self.end, self.cur);
            self.end = self.cur;
        }
    }
    /// Take `words` from the block, `None` when it has no room.
    #[inline(always)]
    fn bump(&mut self, words: usize) -> Option<*mut u64> {
        (words <= (self.end.addr() - self.cur.addr()) / std::mem::size_of::<u64>()).then(|| {
            let ptr = self.cur;
            self.cur = ptr.wrapping_add(words);
            ptr
        })
    }
    /// The overflow arm: release the unused tail of the block, then `HAllocX` the next one.
    // Port of erts/emulator/beam/erl_message.c (erts_reserve_heap__, FACTORY_HALLOC; a
    // FACTORY_STATIC factory aborts), OTP-29.1.1.
    #[cold]
    #[inline(never)]
    fn reserve_heap(&mut self, words: usize, extra: usize) -> *mut u64 {
        if self.mode == ReservationMode::Static {
            panic!("Invalid factory mode: a static factory cannot grow");
        }
        self.release_tail();
        let start = self.heap.alloc_halloc_with_extra(words, extra);
        self.start = start;
        self.end = start.wrapping_add(words);
        self.cur = self.end;
        start
    }
}

/// The exact word block and off-heap list being filled by `erts_produce_heap`.
pub struct HeapFactoryBuilder<'a> {
    heap: &'a mut ProcessHeap,
    off_heap: Option<crate::message::FragmentMut<'a>>,
    cur: *mut u64,
    end: *mut u64,
}

impl HeapFactoryBuilder<'_> {
    /// The live process heap after the factory produced the current block.
    pub fn process_heap(&self) -> &ProcessHeap {
        self.heap
    }
}

impl Default for HeapFactory {
    fn default() -> Self {
        Self::CLOSED
    }
}

impl HeapFactory {
    /// `erts_factory_dummy_init`: a closed factory that produces nothing, the state of
    /// `B2TContext.u.dc.factory` before `B2TDecodeInit`.
    // Port of erts/emulator/beam/erl_message.c (erts_factory_dummy_init), OTP-29.1.1.
    pub const fn dummy_init() -> Self {
        Self::CLOSED
    }

    /// `erts_factory_proc_init(&factory, p)`: keep the young-heap tail as the factory's
    /// `hp`/`hp_end` block, then move `p->htop` to `HEAP_LIMIT(p)` until close.
    // Port of erts/emulator/beam/erl_message.c (`erts_factory_proc_init`), OTP-29.1.1.
    pub fn proc_init(heap: &mut ProcessHeap) -> Self {
        let mark = heap.factory_mark();
        let start = heap.abi.htop;
        let end = if start.is_null() {
            start
        } else {
            heap.heap_limit()
        };
        let factory = Self::halloc(heap, mark, start, start, end);
        if !start.is_null() {
            heap.abi.htop = end;
        }
        factory
    }

    /// `erts_factory_proc_prealloc_init(&factory, p, size)`: save the allocation state and
    /// `HAlloc` `size` words (a heap fragment when the young heap is full).
    pub fn proc_prealloc_init(heap: &mut ProcessHeap, size: usize) -> Self {
        let mark = heap.factory_mark();
        let original_htop = heap.abi.htop;
        let start = heap.alloc_halloc(size);
        Self::halloc(heap, mark, original_htop, start, start.wrapping_add(size))
    }

    // Port of erts/emulator/beam/erl_message.c (erts_factory_proc_init and
    // erts_factory_proc_prealloc_init), OTP-29.1.1.
    pub(super) fn halloc(
        heap: &mut ProcessHeap,
        mark: HeapFactoryMark,
        original_htop: *mut u64,
        hp_start: *mut u64,
        hp_end: *mut u64,
    ) -> Self {
        Self {
            mode: HeapFactoryMode::Halloc,
            p: std::ptr::from_mut(heap),
            hp_start,
            original_htop,
            hp: hp_start,
            hp_end,
            heap_frags_saved: mark.heap_frags_saved as *mut _,
            heap_frags_saved_used: mark.heap_frags_saved_used,
            off_heap: &mut heap.abi.off_heap,
            off_heap_saved: ErlOffHeap {
                first: mark.off_heap_first,
                overhead: mark.overhead,
            },
            ..Self::CLOSED
        }
    }

    /// `erts_produce_heap(hfact, words, extra)` and its `erts_reserve_heap__` overflow arm.
    /// The factory advances its single `hp` cursor before the caller fills the returned block.
    // Port of erts/emulator/beam/erl_message.h:164-173 and erl_message.c:1376-1387,
    // OTP-29.1.1.
    pub fn produce<R>(
        &mut self,
        heap: &mut ProcessHeap,
        words: usize,
        extra: usize,
        build: impl FnOnce(&mut TermBuilder<'_, HeapFactoryBuilder<'_>>) -> R,
    ) -> R {
        let (start, off_heap) = match self.mode {
            HeapFactoryMode::Message | HeapFactoryMode::HeapFrags => {
                let (start, off_heap) = self.produce_message(words, extra);
                (start, Some(off_heap))
            }
            HeapFactoryMode::Halloc => (self.produce_halloc(heap, words, extra), None),
            // The builder links off-heap objects to the process or to a message fragment.
            HeapFactoryMode::Static | HeapFactoryMode::Tmp | HeapFactoryMode::Closed => {
                panic!(
                    "Invalid factory mode {} for a process build",
                    self.mode as i32
                )
            }
        };
        let mut allocator = HeapFactoryBuilder {
            heap,
            off_heap,
            cur: start,
            end: start.wrapping_add(words),
        };
        let mut builder = TermBuilder::new(&mut allocator);
        build(&mut builder)
    }

    /// `hp = erts_produce_heap(factory, 3, xtra)` and `TUPLE2(hp, a, b)`.
    // Port of erts/emulator/beam/io.c (port_sig_call and erts_port_call: the `{ok, Term}`
    // reply), OTP-29.1.1.
    #[inline]
    pub fn produce_tuple2(&mut self, xtra: usize, a: Term, b: Term) -> Term {
        let hp = self.produce_heap(3, xtra);
        Uninit::from_allocation(self, hp, 3).tuple2_at(a, b)
    }

    // Port of `erts_produce_heap` for HAMT nodes in erl_map.c:857-1158, OTP-29.1.1.
    #[inline]
    pub(crate) fn produce_boxed_words(
        &mut self,
        heap: &mut ProcessHeap,
        words: usize,
        extra: usize,
    ) -> HeapBlockBuilder {
        let start = self.produce_halloc(heap, words, extra);
        HeapBlockBuilder::from_words(start, words)
    }

    #[inline(always)]
    fn produce_halloc(&mut self, heap: &mut ProcessHeap, words: usize, extra: usize) -> *mut u64 {
        debug_assert_eq!(self.p, std::ptr::from_mut(heap));
        self.produce_heap(words, extra)
    }

    /// `erts_produce_heap(factory, need, xtra)`: `need` words at `hp`, through
    /// `erts_reserve_heap__` when the block is full.
    // Port of erts/emulator/beam/erl_message.h (erts_produce_heap), OTP-29.1.1: the fast path
    // is inline, the overflow arm is the out-of-line `erts_reserve_heap__`.
    #[inline(always)]
    pub fn produce_heap(&mut self, need: usize, xtra: usize) -> *mut u64 {
        debug_assert!(self.mode != HeapFactoryMode::Closed);
        if need > (self.hp_end.addr() - self.hp.addr()) / size_of::<u64>() {
            self.reserve_heap__(need, xtra);
        }
        let res = self.hp;
        self.hp = res.wrapping_add(need);
        res
    }

    /// `erts_reserve_heap(factory, need)`: make `need` words available at `hp` without
    /// advancing it.
    // Port of erts/emulator/beam/erl_message.c (erts_reserve_heap), OTP-29.1.1.
    #[inline]
    pub fn reserve_heap(&mut self, need: usize) -> *mut u64 {
        debug_assert!(self.mode != HeapFactoryMode::Closed);
        if need > (self.hp_end.addr() - self.hp.addr()) / size_of::<u64>() {
            self.reserve_heap__(need, 200);
        }
        self.hp
    }

    /// `factory->hp`: a decoder reads it into its local `hp` on entry.
    // Port of erts/emulator/beam/external.c (dec_term: `hp = factory->hp`), OTP-29.1.1.
    #[inline(always)]
    pub fn cursor(&self) -> *mut u64 {
        self.hp
    }

    /// `factory->hp = hp`: store the decoder's local `hp` back at yield, before the map fixup
    /// and on exit. `hp` must lie in `[factory->hp, factory->hp_end]`.
    // Port of erts/emulator/beam/external.c (dec_term: `factory->hp = hp`), OTP-29.1.1.
    #[inline(always)]
    pub fn set_cursor(&mut self, hp: *mut u64) {
        debug_assert!(hp.addr() >= self.hp.addr() && hp.addr() <= self.hp_end.addr());
        self.hp = hp;
    }

    /// The `HeapFactoryMark` `erts_factory_undo` restores a `FACTORY_HALLOC` factory to.
    pub(super) fn undo_mark(&self, heap: &ProcessHeap) -> HeapFactoryMark {
        HeapFactoryMark {
            htop: self.original_htop.addr().wrapping_sub(heap.abi.heap.addr()) >> 3,
            heap_frags_saved: self.heap_frags_saved as usize,
            heap_frags_saved_used: self.heap_frags_saved_used,
            off_heap_first: self.off_heap_saved.first,
            overhead: self.off_heap_saved.overhead,
        }
    }
}

/// `ErtsHeapFactory` as the allocator of a term builder: every word comes from
/// `erts_produce_heap`, every off-heap object goes to `factory->off_heap`.
// Port of erts/emulator/beam/erl_message.h (erts_produce_heap) and its users in external.c
// (dec_term) and erl_map.c (erts_hashmap_from_array), OTP-29.1.1.
impl HeapAlloc for HeapFactory {
    #[inline(always)]
    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        Some(self.produce_heap(words, 0))
    }

    #[inline(always)]
    fn alloc_with_extra(&mut self, words: usize, extra: usize) -> Option<*mut u64> {
        Some(self.produce_heap(words, extra))
    }

    #[inline(always)]
    fn alloc_halloc(&mut self, words: usize) -> *mut u64 {
        self.produce_heap(words, 0)
    }

    #[inline(always)]
    fn alloc_halloc_with_extra(&mut self, words: usize, extra: usize) -> *mut u64 {
        self.produce_heap(words, extra)
    }

    // `HRelease` inside the current block, the newest allocation.
    #[inline(always)]
    fn hrelease(&mut self, endp: *mut u64, ptr: *mut u64) {
        if ptr != endp {
            debug_assert_eq!(self.hp, endp);
            self.hp = ptr;
        }
    }

    // Port of erts/emulator/beam/external.c (dec_term, BINARY_EXT: `ERTS_BR_OVERHEAD` and
    // `factory->off_heap->first = (struct erl_off_heap_header*)br`), OTP-29.1.1.
    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        _writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_alloc::raw::OwnedBinaryRef>,
    ) {
        let ohp = self.off_heap_list();
        OffHeapHeader::from_ptr(bin_ref).set_next(ohp.first);
        ohp.first = bin_ref.addr();
        if let Some(owner) = owner {
            std::mem::forget(owner);
        }
        ohp.overhead = ohp.overhead.saturating_add(overhead_words);
    }

    fn link_node(&mut self, thing: *mut u64, node: Node) {
        crate::heap::link_node_thing(&mut self.off_heap_list().first, thing, node);
    }

    fn link_magic_ref(&mut self, thing: *mut u64, owner: crate::MagicBin) {
        crate::heap::link_magic_thing(&mut self.off_heap_list().first, thing, owner);
    }

    fn add_bin_vheap(&mut self, words: u64) {
        let ohp = self.off_heap_list();
        ohp.overhead = ohp.overhead.saturating_add(words);
    }

    fn supports_magic(&self) -> bool {
        true
    }
}

/// Unlink and release the off-heap entries added in front of `saved.first`, then restore
/// the list's head and overhead.
// Port of erts/emulator/beam/erl_message.c (erts_factory_undo, FACTORY_HALLOC and
// FACTORY_STATIC: "Cleanup off-heap"), OTP-29.1.1.
pub(super) fn undo_off_heap(ohp: &mut ErlOffHeap, saved: ErlOffHeap) {
    let first = ohp.first;
    if first == saved.first {
        return;
    }
    let mut prev = first;
    loop {
        let next = OffHeapHeader::at(prev).next();
        if next == saved.first {
            break;
        }
        prev = next;
    }
    OffHeapHeader::at(prev).set_next(0);
    crate::gc::release_off_heap_chain(first);
    ohp.first = saved.first;
    ohp.overhead = saved.overhead;
}

impl HeapAlloc for HeapFactoryBuilder<'_> {
    fn allocator_identity(&self) -> usize {
        self.off_heap.as_ref().map_or_else(
            || self.heap.allocator_identity(),
            HeapAlloc::allocator_identity,
        )
    }

    #[inline]
    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        if words <= (self.end as usize - self.cur as usize) / 8 {
            let start = self.cur;
            self.cur = start.wrapping_add(words);
            Some(start)
        } else {
            None
        }
    }

    #[inline]
    fn alloc_with_extra(&mut self, words: usize, _extra_words: usize) -> Option<*mut u64> {
        self.alloc(words)
    }

    #[inline]
    fn alloc_fragment_only(&mut self, words: usize) -> Option<*mut u64> {
        self.alloc(words)
    }

    fn words_left(&self) -> Option<usize> {
        Some((self.end as usize - self.cur as usize) / 8)
    }

    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_alloc::raw::OwnedBinaryRef>,
    ) {
        match &mut self.off_heap {
            Some(fragment) => fragment.link_bin_ref(bin_ref, writable, overhead_words, owner),
            None => self
                .heap
                .link_bin_ref(bin_ref, writable, overhead_words, owner),
        }
    }

    fn add_bin_vheap(&mut self, words: u64) {
        match &mut self.off_heap {
            Some(fragment) => fragment.add_bin_vheap(words),
            None => self.heap.add_bin_vheap(words),
        }
    }

    fn update_writable_binary_overhead(
        &mut self,
        source: Term,
        old_size_bits: usize,
        new_size_bits: usize,
    ) {
        match &mut self.off_heap {
            Some(fragment) => {
                fragment.update_writable_binary_overhead(source, old_size_bits, new_size_bits)
            }
            None => self
                .heap
                .update_writable_binary_overhead(source, old_size_bits, new_size_bits),
        }
    }

    fn update_writable_binary_overhead_at(
        &mut self,
        source: Term,
        bin_ref: usize,
        old_size_bits: usize,
        new_size_bits: usize,
    ) {
        match &mut self.off_heap {
            Some(fragment) => fragment.update_writable_binary_overhead_at(
                source,
                bin_ref,
                old_size_bits,
                new_size_bits,
            ),
            None => self.heap.update_writable_binary_overhead_at(
                source,
                bin_ref,
                old_size_bits,
                new_size_bits,
            ),
        }
    }

    fn supports_writable_binary(&self) -> bool {
        true
    }

    fn link_node(&mut self, thing: *mut u64, node: Node) {
        match &mut self.off_heap {
            Some(fragment) => fragment.link_node(thing, node),
            None => self.heap.link_node(thing, node),
        }
    }

    // Port of erts/emulator/beam/erl_bif_info.c (erts_process_info, ERTS_PI_IX_MONITORED_BY),
    // OTP-29.1.1. The resource reference belongs to the factory's destination off-heap list.
    fn link_magic_ref(&mut self, thing: *mut u64, owner: crate::MagicBin) {
        match &mut self.off_heap {
            Some(fragment) => fragment.link_magic_ref(thing, owner),
            None => self.heap.link_magic_ref(thing, owner),
        }
    }

    fn supports_magic(&self) -> bool {
        true
    }

    fn hrelease(&mut self, endp: *mut u64, ptr: *mut u64) {
        if ptr != endp {
            debug_assert_eq!(self.cur, endp);
            self.cur = ptr;
        }
    }
}

impl<H: HeapAlloc + ?Sized> Drop for HeapReservation<'_, H> {
    #[inline(always)]
    fn drop(&mut self) {
        self.release_tail();
    }
}
impl<H: HeapAlloc + ?Sized> HeapAlloc for HeapReservation<'_, H> {
    fn allocator_identity(&self) -> usize {
        self.heap.allocator_identity()
    }
    #[inline(always)]
    fn alloc_halloc(&mut self, words: usize) -> *mut u64 {
        self.alloc_halloc_with_extra(words, 0)
    }
    #[inline(always)]
    fn alloc_halloc_with_extra(&mut self, words: usize, extra: usize) -> *mut u64 {
        match self.bump(words) {
            Some(ptr) => ptr,
            None => self.reserve_heap(words, extra),
        }
    }
    #[inline(always)]
    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        Some(self.alloc_halloc_with_extra(words, 0))
    }
    #[inline(always)]
    fn alloc_with_extra(&mut self, words: usize, extra: usize) -> Option<*mut u64> {
        Some(self.alloc_halloc_with_extra(words, extra))
    }
    // Port of erts/emulator/beam/erl_vm.h (HRelease): the newest block ends at the factory
    // cursor.
    #[inline(always)]
    fn hrelease(&mut self, endp: *mut u64, ptr: *mut u64) {
        if ptr != endp {
            debug_assert_eq!(self.cur, endp);
            self.cur = ptr;
        }
    }
    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_alloc::raw::OwnedBinaryRef>,
    ) {
        self.heap
            .link_bin_ref(bin_ref, writable, overhead_words, owner)
    }
    fn add_bin_vheap(&mut self, words: u64) {
        self.heap.add_bin_vheap(words)
    }
    fn update_writable_binary_overhead(
        &mut self,
        source: Term,
        old_size_bits: usize,
        new_size_bits: usize,
    ) {
        self.heap
            .update_writable_binary_overhead(source, old_size_bits, new_size_bits)
    }
    fn update_writable_binary_overhead_at(
        &mut self,
        source: Term,
        bin_ref: usize,
        old_size_bits: usize,
        new_size_bits: usize,
    ) {
        self.heap
            .update_writable_binary_overhead_at(source, bin_ref, old_size_bits, new_size_bits)
    }
    fn supports_writable_binary(&self) -> bool {
        self.heap.supports_writable_binary()
    }
    fn link_node(&mut self, thing: *mut u64, node: Node) {
        self.heap.link_node(thing, node)
    }
    // Port of erts/emulator/beam/external.c (dec_term, NEWER_REFERENCE_EXT), OTP-29.1.1.
    fn link_magic_ref(&mut self, thing: *mut u64, owner: crate::MagicBin) {
        self.heap.link_magic_ref(thing, owner)
    }
    fn supports_magic(&self) -> bool {
        self.heap.supports_magic()
    }
}

impl<H: HeapWithOffHeap + ?Sized> HeapWithOffHeap for HeapReservation<'_, H> {
    #[inline]
    fn off_heap(&mut self) -> &mut ErlOffHeap {
        self.heap.off_heap()
    }
}

impl ProcessHeap {
    /// Record the allocation state a failing builder can roll back to.
    // Port of erts/emulator/beam/erl_message.c (erts_factory_proc_init / erts_factory_proc_prealloc_init:
    // `original_htop`, `off_heap_saved`, `heap_frags_saved`, `heap_frags_saved_used`), OTP-29.1.1.
    pub fn factory_mark(&mut self) -> HeapFactoryMark {
        self.factory_mark_at(self.abi.htop)
    }

    // Port of erts/emulator/beam/erl_message.c:1254 (erts_factory_message_create:
    // original_htop = hp), OTP-29.1.1.
    pub(crate) fn factory_mark_at(&mut self, hp: *mut u64) -> HeapFactoryMark {
        let saved = self.abi.mbuf.head();
        HeapFactoryMark {
            htop: hp.addr().wrapping_sub(self.abi.heap.addr()) >> 3,
            heap_frags_saved: self.abi.mbuf.as_ptr() as usize,
            heap_frags_saved_used: saved.map_or(0, |bp| bp.used_size()),
            off_heap_first: self.abi.off_heap.first,
            overhead: self.abi.off_heap.overhead,
        }
    }

    /// Discard everything allocated since `mark`: off-heap entries, heap fragments and the heap top.
    // Port of erts/emulator/beam/erl_message.c:1543 (erts_factory_undo, FACTORY_HALLOC), OTP-29.1.1.
    pub fn factory_undo(&mut self, mark: HeapFactoryMark) {
        undo_off_heap(
            &mut self.abi.off_heap,
            ErlOffHeap {
                first: mark.off_heap_first,
                overhead: mark.overhead,
            },
        );
        // Free heap frags. erts leaves `mbuf_sz` as it is: the next collection resets it.
        self.abi
            .mbuf
            .free_until(mark.heap_frags_saved as *mut crate::raw::heap_frag::ErlHeapFragment);
        // Rollback heap top.
        self.set_htop_index(mark.htop);
        // Fix last heap frag.
        if let Some(saved) = self.abi.mbuf.head() {
            saved.set_used_size(mark.heap_frags_saved_used);
        }
    }
}
