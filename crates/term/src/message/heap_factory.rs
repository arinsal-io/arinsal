//! Port of erts/emulator/beam/erl_message.c and erl_message.h (ErtsHeapFactory), OTP-29.1.1.
use crate::erl_vm_h::allocation_oom;
use crate::raw::{OffHeapHeader, Uninit};
use crate::{HeapAlloc, HeapBlockBuilder, Node, ProcessHeap, Term, TermBuilder};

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

/// A suspended heap reservation whose owning process heap remains live across a BIF trap.
///
/// Resume this value only with the same live allocator. `ProcessHeap` allocations stay at a
/// stable address while GC is disabled for the trapped BIF.
pub struct HeapReservationState {
    start: usize,
    cur: usize,
    end: usize,
    allocator: usize,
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
    /// Reattach a reservation suspended by [`Self::suspend`].
    pub fn resume(heap: &'a mut H, state: HeapReservationState) -> Self {
        assert_eq!(heap.allocator_identity(), state.allocator);
        Self {
            heap,
            start: state.start as *mut u64,
            cur: state.cur as *mut u64,
            end: state.end as *mut u64,
            mode: ReservationMode::Halloc,
        }
    }
    /// Suspend this reservation without returning its unused words.
    pub fn suspend(self) -> HeapReservationState {
        debug_assert!(self.mode == ReservationMode::Halloc);
        let state = HeapReservationState {
            start: self.start as usize,
            cur: self.cur as usize,
            end: self.end as usize,
            allocator: self.heap.allocator_identity(),
        };
        std::mem::forget(self);
        state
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

/// `ErtsHeapFactory` of a process in `FACTORY_HALLOC` mode: the saved allocation state plus the
/// block `erts_factory_proc_prealloc_init` took, kept between the slices of a trapping BIF.
///
/// Port of erts/emulator/beam/erl_message.c (`erts_factory_proc_prealloc_init`,
/// `erts_factory_close`, `erts_factory_undo`) and the `hp`/`hp_end` fields of `ErtsHeapFactory`
/// in erl_message.h, OTP-29.1.1. The process heap stays live and GC disabled while it is
/// parked, as for the BIF argument roots erts holds across a trap.
pub struct HeapFactory {
    mode: HeapFactoryMode,
}

// ErtsHeapFactory.mode in erl_message.h, OTP-29.1.1.
enum HeapFactoryMode {
    Halloc {
        mark: HeapFactoryMark,
        block: Option<HeapReservationState>,
    },
    Message(crate::message::MessageHeapFactory),
    Closed,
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

impl HeapFactory {
    /// `erts_factory_proc_init(&factory, p)`: keep the young-heap tail as the factory's
    /// `hp`/`hp_end` block, then move `p->htop` to `HEAP_LIMIT(p)` until close.
    // Port of erts/emulator/beam/erl_message.c (`erts_factory_proc_init`), OTP-29.1.1.
    pub fn proc_init(heap: &mut ProcessHeap) -> Self {
        let mark = heap.factory_mark();
        let start = heap.abi.htop as usize;
        let end = heap.heap_limit() as usize;
        let allocator = heap.allocator_identity();
        if start != 0 {
            heap.abi.htop = end as *mut u64;
        }
        Self {
            mode: HeapFactoryMode::Halloc {
                mark,
                block: Some(HeapReservationState {
                    start,
                    cur: start,
                    end,
                    allocator,
                }),
            },
        }
    }

    /// Initialize a message factory with its standalone buffer and that buffer's off-heap list.
    // Port of erts/emulator/beam/erl_message.c (`erts_factory_selfcontained_message_init`) and
    // erl_proc_sig_queue.c (`handle_process_info`, `new_message_buffer`), OTP-29.1.1.
    pub fn selfcontained_message_init(reserve: usize) -> Self {
        Self {
            mode: HeapFactoryMode::Message(crate::message::MessageHeapFactory::new(reserve)),
        }
    }

    /// Close a message factory and shrink a single fragment, rebasing the result if it moved.
    // Port of erts/emulator/beam/erl_message.c (erts_factory_trim_and_close), OTP-29.1.1.
    pub fn trim_and_close(self, root: &mut Term) -> crate::message::NodeFragment {
        let HeapFactoryMode::Message(factory) = self.mode else {
            panic!("expected a message heap factory");
        };
        factory.trim_and_close(root)
    }

    /// `erts_factory_proc_prealloc_init(&factory, p, size)`: save the allocation state and
    /// `HAlloc` `size` words (a heap fragment when the young heap is full).
    pub fn proc_prealloc_init(heap: &mut ProcessHeap, size: usize) -> Self {
        let mark = heap.factory_mark();
        let block = HeapReservation::new(heap, size).suspend();
        Self {
            mode: HeapFactoryMode::Halloc {
                mark,
                block: Some(block),
            },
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
        let (start, off_heap) = match &mut self.mode {
            HeapFactoryMode::Message(factory) => {
                let (start, off_heap) = factory.produce(words, extra);
                (start, Some(off_heap))
            }
            HeapFactoryMode::Halloc { block, .. } => {
                (Self::produce_halloc(block, heap, words, extra), None)
            }
            HeapFactoryMode::Closed => panic!("factory is closed"),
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

    /// Produce the three words of a `TUPLE2` at the factory cursor.
    // Port of erts/emulator/beam/erl_bif_info.c:2332-2333 (process_info_aux), OTP-29.1.1.
    #[inline]
    pub fn produce_tuple2(
        &mut self,
        heap: &mut ProcessHeap,
        extra: usize,
        key: Term,
        value: Term,
    ) -> Term {
        let destination = match &mut self.mode {
            HeapFactoryMode::Message(factory) => {
                let start = factory.produce(3, extra).0;
                Uninit::from_allocation(factory, start, 3)
            }
            HeapFactoryMode::Halloc { block, .. } => {
                let start = Self::produce_halloc(block, heap, 3, extra);
                Uninit::from_allocation(heap, start, 3)
            }
            HeapFactoryMode::Closed => panic!("factory is closed"),
        };
        destination.tuple2_at(key, value)
    }

    // Port of `erts_produce_heap` for HAMT nodes in erl_map.c:857-1158, OTP-29.1.1.
    #[inline]
    pub(crate) fn produce_boxed_words(
        &mut self,
        heap: &mut ProcessHeap,
        words: usize,
        extra: usize,
    ) -> HeapBlockBuilder {
        let start = Self::produce_halloc(self.halloc_block(), heap, words, extra);
        HeapBlockBuilder::from_words(start, words)
    }

    // Port of erts/emulator/beam/erl_message.h (erts_produce_heap), OTP-29.1.1: the fast path
    // is inline, the overflow arm is the out-of-line `erts_reserve_heap__`.
    #[inline(always)]
    fn produce_halloc(
        slot: &mut Option<HeapReservationState>,
        heap: &mut ProcessHeap,
        words: usize,
        extra: usize,
    ) -> *mut u64 {
        let block = slot.as_mut().expect("factory block is parked");
        // erts keeps `factory->p`; here the heap is passed in, so the pairing is an ASSERT.
        debug_assert_eq!(block.allocator, heap.allocator_identity());
        let available = (block.end - block.cur) / std::mem::size_of::<u64>();
        if words <= available {
            let start = block.cur;
            block.cur += words * std::mem::size_of::<u64>();
            return start as *mut u64;
        }
        Self::reserve_heap(slot, heap, words, extra)
    }

    // Port of erts/emulator/beam/erl_message.c (erts_reserve_heap__, FACTORY_HALLOC), OTP-29.1.1.
    #[cold]
    #[inline(never)]
    fn reserve_heap(
        slot: &mut Option<HeapReservationState>,
        heap: &mut ProcessHeap,
        words: usize,
        extra: usize,
    ) -> *mut u64 {
        let block = slot.as_mut().expect("factory block is parked");
        // erts returns the unused factory tail before HAllocX, allowing the allocation to
        // use the young heap again before it falls back to a heap fragment.
        heap.hrelease(block.end as *mut u64, block.cur as *mut u64);
        let start = heap.alloc_halloc_with_extra(words, extra) as usize;
        let end = start + words * std::mem::size_of::<u64>();
        *slot = Some(HeapReservationState {
            start,
            cur: end,
            end,
            allocator: heap.allocator_identity(),
        });
        start as *mut u64
    }

    fn halloc_block(&mut self) -> &mut Option<HeapReservationState> {
        let HeapFactoryMode::Halloc { block, .. } = &mut self.mode else {
            panic!("expected a process heap factory");
        };
        block
    }

    /// Take the `hp`/`hp_end` block out of the factory to produce heap from it.
    ///
    /// # Panics
    /// When the block is already taken or was closed.
    pub fn open<'a>(&mut self, heap: &'a mut ProcessHeap) -> HeapReservation<'a, ProcessHeap> {
        HeapReservation::resume(
            heap,
            self.halloc_block().take().expect("factory block is parked"),
        )
    }

    /// Park the block after a slice that has not finished (`ctx->u.dc.factory` stays).
    pub fn park(&mut self, block: HeapReservation<'_, ProcessHeap>) {
        let slot = self.halloc_block();
        assert!(slot.is_none(), "factory block is already parked");
        *slot = Some(block.suspend());
    }

    /// `erts_factory_close`: `HRelease(p, hp_end, hp)` on a parked block.
    pub fn close(&mut self, heap: &mut ProcessHeap) {
        let mode = std::mem::replace(&mut self.mode, HeapFactoryMode::Closed);
        if let HeapFactoryMode::Halloc {
            block: Some(block), ..
        } = mode
        {
            heap.hrelease(block.end as *mut u64, block.cur as *mut u64);
        }
    }

    /// `erts_factory_undo`: drop the off-heap entries and fragments allocated since
    /// `proc_prealloc_init` and restore the heap top. The unused `hp`/`hp_end` tail is not
    /// released first: the rollback of `HEAP_TOP` discards it, and the words between the
    /// block cursor and the decoder's `hp` may still hold off-heap headers the undo unlinks.
    // Port of erts/emulator/beam/erl_message.c (erts_factory_undo), OTP-29.1.1.
    pub fn undo(&mut self, heap: &mut ProcessHeap) {
        let HeapFactoryMode::Halloc { mark, .. } =
            std::mem::replace(&mut self.mode, HeapFactoryMode::Closed)
        else {
            panic!("expected a process heap factory");
        };
        heap.factory_undo(mark);
    }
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
        // Cleanup off-heap: cut the chain at the saved head and release the new entries.
        let first = self.abi.off_heap.first;
        if first != mark.off_heap_first {
            let mut prev = first;
            loop {
                let next = OffHeapHeader::at(prev).next();
                if next == mark.off_heap_first {
                    break;
                }
                prev = next;
            }
            OffHeapHeader::at(prev).set_next(0);
            crate::gc::release_off_heap_chain(first);
            self.abi.off_heap.first = mark.off_heap_first;
            self.abi.off_heap.overhead = mark.overhead;
        }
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
