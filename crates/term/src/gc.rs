//! Port of `erts/emulator/beam/erl_gc.c` (`garbage_collect`, `minor_collection`, `do_minor`), OTP-29.1.1.
//! Per-process copying collection with a young heap and an old heap.
//!
//! The high-water mark is the young heap top after collection. At the next
//! minor collection, reachable objects below it move to the old heap, together with the
//! young objects only they reach (do_minor sweeps the tenured area last). A full
//! sweep copies both heaps into a new young heap. Stack frame pointers into the
//! current stack block are rebased; code pointers and CATCH words remain intact.

use crate::hamt::{boxed_object_words, boxed_term_range};
use crate::message::{erts_foreach_sig_privqs, erts_heap_altact_from_mut, erts_msg_mut};
use crate::raw::heap_frag::{HeapFrag, MbufList};
use crate::raw::heap_words::{heap_alloc, heap_free, heap_realloc, move_stack};
use crate::raw::{copy_words, load, store};
use crate::{
    ARITY, ErtsFrameLayout, ErtsSignalPrivQueues, FUN, HEAP_BITS, HeapAlloc, MAP, MagicBin, Node,
    ProcessHeap, RECORD, RefcBinary, SUB_BITS, StackWord, Term, WritableBinary, erts_frame_layout,
    s_reserved,
};
use arinsal_alloc::typed::ErtsAlcType;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

mod raw;
pub use raw::GcRootRange;

/// The process root descriptors walked by garbage collection.
// Port of erts/emulator/beam/erl_gc.c:112-119 (`Roots` / `Rootset`), OTP-29.1.1.
pub struct GcRootSet<'a> {
    inline: [Option<GcRootRange<'a>>; 32],
    inline_len: usize,
    overflow: Vec<GcRootRange<'a>>,
}

impl<'a> GcRootSet<'a> {
    /// Uses the same 32-entry inline descriptor array as erts' default rootset.
    pub fn new() -> Self {
        Self {
            inline: std::array::from_fn(|_| None),
            inline_len: 0,
            overflow: Vec::new(),
        }
    }

    /// Adds a mutable term range without copying its values.
    pub fn push(&mut self, terms: &'a mut [Term]) {
        self.push_range(GcRootRange::from_slice(terms));
    }

    /// Adds the saved or caller-owned object vector to this rootset.
    pub fn push_range(&mut self, range: GcRootRange<'a>) {
        if let Some(slot) = self.inline.get_mut(self.inline_len) {
            *slot = Some(range);
            self.inline_len += 1;
        } else {
            self.overflow.push(range);
        }
    }

    /// Adds a single mutable term slot.
    pub fn push_term(&mut self, term: &'a mut Term) {
        self.push(std::slice::from_mut(term));
    }

    /// Each descriptor as one root area (`Roots`), for `setup_rootset`.
    // Port of erts/emulator/beam/erl_gc.c:2616-2789 (setup_rootset: `objv`), OTP-29.1.1.
    #[inline(always)]
    fn for_each_area_mut(
        &mut self,
        def_arg_reg: &mut [Term; 6],
        mut area: impl FnMut(&mut [Term]),
    ) {
        for descriptor in self.inline[..self.inline_len]
            .iter_mut()
            .flatten()
            .chain(&mut self.overflow)
        {
            area(descriptor.terms_mut(def_arg_reg));
        }
    }

    // Port of erts/emulator/beam/erl_gc.c:1679-1720 (root ranges in do_minor), OTP-29.1.1.
    #[inline(always)]
    fn for_each_mut(&mut self, def_arg_reg: &mut [Term; 6], mut visit: impl FnMut(&mut Term)) {
        for descriptor in self.inline[..self.inline_len]
            .iter_mut()
            .flatten()
            .chain(&mut self.overflow)
        {
            for term in descriptor.terms_mut(def_arg_reg) {
                visit(term);
            }
        }
    }

    #[cfg(debug_assertions)]
    fn verify_after_collection(&self, heap: &ProcessHeap) {
        for descriptor in self.inline[..self.inline_len]
            .iter()
            .flatten()
            .chain(&self.overflow)
        {
            for term in descriptor.terms(&heap.abi.def_arg_reg) {
                crate::validate::verify_roots_after_collection(
                    heap,
                    std::slice::from_ref(term),
                    &[],
                );
            }
        }
    }
}

impl Default for GcRootSet<'_> {
    fn default() -> Self {
        Self::new()
    }
}

/// `erts_system_monitor_long_gc`: the collector reads the clock only while this is set.
// Port of erts/emulator/beam/erl_gc.c:803, OTP-29.1.1.
#[allow(non_upper_case_globals)]
pub static erts_system_monitor_long_gc: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

#[inline]
fn gc_clock_active() -> bool {
    erts_system_monitor_long_gc.load(Ordering::Relaxed) != 0
}

/// Location and sizes of an abandoned young heap.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AbandonedHeap {
    pub(crate) start: usize,
    pub(crate) used: usize,
    high_water: usize,
}

/// Counters for one collection. The caller may add them to process totals.
#[derive(Clone, Copy, Debug, Default)]
pub struct GcStats {
    /// Number of collections.
    pub collections: u64,
    /// Number of minor collections.
    pub minor_collections: u64,
    /// Number of full sweeps.
    pub major_collections: u64,
    /// Words copied into the young heap.
    pub words_copied: u64,
    /// Words promoted into the old heap.
    pub words_promoted: u64,
    /// Words reclaimed from the collected young generation, or both generations on a full sweep.
    pub words_reclaimed: u64,
    /// Time spent in collection, in nanoseconds.
    pub nanoseconds: u64,
    /// Reductions erts charges the process for the collection (`gc_cost`).
    pub reductions: u32,
}

/// Reductions charged for a collection that moved `moved_live_words` live words and, when the
/// young heap was resized, `resize_moved_words` more.
// Port of erts/emulator/beam/erl_gc.c, gc_cost, OTP-29.1.1.
pub fn gc_cost(moved_live_words: usize, resize_moved_words: usize) -> u32 {
    let reds = moved_live_words / 10 + resize_moved_words / 100;
    u32::try_from(reds.clamp(1, i32::MAX as usize)).unwrap_or(i32::MAX as u32)
}

/// Heap allocator that places every object in the process's message-buffer fragments.
pub struct FragmentAlloc<'a>(&'a mut ProcessHeap);

impl<'a> FragmentAlloc<'a> {
    /// Allocate objects into detached fragments owned by `heap` until its next collection.
    pub fn new(heap: &'a mut ProcessHeap) -> Self {
        Self(heap)
    }
}

impl HeapAlloc for FragmentAlloc<'_> {
    fn hrelease(&mut self, endp: *mut u64, ptr: *mut u64) {
        self.0.hrelease(endp, ptr);
    }
    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        Some(self.0.gc_fragment(words))
    }
    fn retain_binary(&mut self, binary: Arc<RefcBinary>) {
        HeapAlloc::retain_binary(self.0, binary);
    }
    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_alloc::raw::OwnedBinaryRef>,
    ) {
        HeapAlloc::link_bin_ref(self.0, bin_ref, writable, overhead_words, owner)
    }
    fn retain_writable_binary(&mut self, binary: Arc<WritableBinary>) {
        HeapAlloc::retain_writable_binary(self.0, binary)
    }
    fn retain_writable_binary_with_apparent_size(
        &mut self,
        binary: Arc<WritableBinary>,
        apparent_size_bits: usize,
    ) {
        HeapAlloc::retain_writable_binary_with_apparent_size(self.0, binary, apparent_size_bits)
    }
    fn update_writable_binary_overhead(
        &mut self,
        source: Term,
        old_size_bits: usize,
        new_size_bits: usize,
    ) {
        HeapAlloc::update_writable_binary_overhead(self.0, source, old_size_bits, new_size_bits)
    }
    fn supports_writable_binary(&self) -> bool {
        true
    }
    fn link_node(&mut self, thing: *mut u64, node: Node) {
        HeapAlloc::link_node(self.0, thing, node);
    }
    fn link_magic_ref(&mut self, thing: *mut u64, owner: MagicBin) {
        HeapAlloc::link_magic_ref(self.0, thing, owner)
    }
    fn supports_magic(&self) -> bool {
        true
    }
}

/// A half-open byte-address range: erts `ErtsInArea(ptr, start, size)`.
#[derive(Clone, Copy)]
struct Area {
    start: usize,
    end: usize,
}

impl Area {
    const EMPTY: Self = Self { start: 0, end: 0 };

    #[inline(always)]
    fn contains(self, address: usize) -> bool {
        address.wrapping_sub(self.start) < self.end.wrapping_sub(self.start)
    }
}

/// A destination heap top (`n_htop` or `old_htop` of do_minor) and its end, as addresses.
#[derive(Clone, Copy)]
struct HeapTop {
    at: usize,
    end: usize,
}

// Port of erts/emulator/beam/erl_gc.h:42-61 (move_cons), OTP-29.1.1.
#[inline(always)]
fn move_cons(source: usize, car: u64, top: &mut HeapTop) -> u64 {
    let destination = top.at;
    debug_assert!(destination <= top.end && top.end - destination >= 16);
    // Load cdr before writing destination: erts declares both pointers `ERTS_RESTRICT`,
    // allowing the compiler to pair the two stores into one 128-bit write.
    let cdr = load(source + 8);
    store(destination, car);
    store(destination + 8, cdr);
    // `make_list(htop) = (Uint)htop + TAG_PRIMARY_LIST` (erl_term.h:219).
    let moved = destination.wrapping_add(1) as u64;
    store(source, crate::THE_NON_VALUE);
    store(source + 8, moved);
    top.at += 16;
    moved
}

// Port of erts/emulator/beam/erl_gc.h:63-95 (move_boxed), OTP-29.1.1.
#[inline(always)]
fn move_boxed(source: usize, header: u64, top: &mut HeapTop) -> (u64, usize) {
    let words = crate::raw::boxed_words(header, source);
    let destination = top.at;
    debug_assert!(destination <= top.end && (top.end - destination) / 8 >= words);
    // `make_boxed(htop) = (Uint)htop + TAG_PRIMARY_BOXED` (erl_term.h:199).
    let moved = destination.wrapping_add(2) as u64;
    store(destination, header);
    store(source, moved);
    // `while (nelts--) *htop++ = *ptr++;`: objects are a few words, copied inline.
    let mut at = 8;
    while at != words * 8 {
        store(destination + at, load(source + at));
        at += 8;
    }
    top.at += words * 8;
    (moved, words)
}

// Port of erts/emulator/beam/erl_term.h:310-313 (thing_arityval), OTP-29.1.1.
#[inline(always)]
fn thing_arityval(header: u64) -> usize {
    match header & 63 {
        MAP => ((header >> 8) & 255) as usize,
        FUN => 1,
        _ => (header >> 6) as usize,
    }
}

// Port of erts/emulator/beam/erl_bits.h:522-539 (erl_sub_bits_update_moved), OTP-29.1.1.
#[inline(always)]
fn sub_bits_update_moved(sub_bits: usize, orig: u64) {
    let ptr = (orig & !7) as usize;
    if load(ptr) & 63 == HEAP_BITS {
        store(sub_bits + 8, (ptr + 16) as u64 | (load(sub_bits + 8) & 3));
    }
}

/// Release the reference every node of an off-heap list holds: a refc Binary behind a BinRef,
/// the owner of a magic reference or the node of an external thing.
// Port of erts/emulator/beam/erl_binary.h (`erts_bin_release`), OTP-29.1.1.
pub(crate) fn release_off_heap_chain(mut head: usize) {
    while head != 0 {
        let ptr = head as *const u64;
        let next = crate::heap::load(ptr.wrapping_add(2)) as usize;
        release_off_heap_node(head);
        head = next;
    }
}

/// Release one off-heap list node that has not been forwarded.
pub(crate) fn release_off_heap_node(node: usize) {
    let word = crate::heap::load((node as *const u64).wrapping_add(1));
    match crate::heap::off_heap_node_kind(node) {
        crate::heap::OffHeapKind::Magic => drop(MagicBin::thing_owner(word, false)),
        crate::heap::OffHeapKind::Node => {
            // An unforwarded external thing's list entry owns its node reference
            // (erts_cleanup_offheap: erts_deref_node_entry).
            drop(Node::from_raw(word))
        }
        crate::heap::OffHeapKind::BinRef => release_binary_ref(node),
    }
}

fn release_binary_ref(bin_ref: usize) {
    let ptr = bin_ref as *const u64;
    let header = crate::heap::load(ptr.wrapping_add(1)) as *const u64;
    let capacity = crate::heap::load(header.wrapping_add(3)) as usize;
    // SAFETY: callers own the live heap or fragment containing this BinRef; its val field
    // names the refcounted Binary kept by that BinRef.
    let view =
        unsafe { arinsal_alloc::raw::BinaryView::from_header(header, 4 + capacity.div_ceil(8)) };
    arinsal_alloc::typed::BinaryBlock::release_view(view)
        .expect("live BinRef has allocator metadata");
}

/// What a collection copies out of: the blocks and tops a process heap held when the collection
/// began, held until evacuation and the stack copy finish. The process receives the new
/// heap after deallocating this generation, as in `do_minor` and `major_collection`.
struct FromSpace {
    heap: *mut u64,
    hend: *mut u64,
    #[cfg(debug_assertions)]
    htop: *mut u64,
    stop: *mut u64,
    /// `p->mbuf` when the collection began.
    mbuf: MbufList,
    /// `p->abandoned_heap` when the collection began.
    abandoned_heap: *mut u64,
}

impl FromSpace {
    /// Free the collected generations after their objects have moved.
    // Port of erts/emulator/beam/erl_gc.c (do_minor, major_collection), OTP-29.1.1.
    fn release(self, heap: &mut ProcessHeap) {
        let Self {
            heap: young_heap,
            mbuf,
            abandoned_heap,
            ..
        } = self;
        deallocate_young_generation(
            young_heap,
            abandoned_heap,
            mbuf,
            &mut heap.abi.msg_frag,
            &mut heap.abi.mbuf_sz,
        );
    }
}

/// Free young heap fragments, saved messages, then the original young heap.
// Port of erts/emulator/beam/erl_gc.c:2100-2148 (erts_deallocate_young_generation), OTP-29.1.1.
pub(crate) fn deallocate_young_generation(
    young_heap: *mut u64,
    abandoned_heap: *mut u64,
    mut mbuf: MbufList,
    msg_frag: &mut Option<std::ptr::NonNull<u8>>,
    mbuf_sz: &mut usize,
) {
    let original_heap = if abandoned_heap.is_null() {
        young_heap
    } else {
        let fragment = HeapFrag::from_mem(young_heap);
        debug_assert!(!fragment.has_off_heap());
        mbuf.push(fragment);
        abandoned_heap
    };
    drop(mbuf);
    if msg_frag.is_some() {
        crate::message::erts_cleanup_messages(msg_frag);
    }
    *mbuf_sz = 0;
    heap_free(ErtsAlcType::HEAP, original_heap);
}

struct Copier<'a> {
    from: &'a mut FromSpace,
    major: bool,
    /// The young heap being evacuated: `HEAP_START(p)..HEAP_TOP(p)`.
    #[cfg(debug_assertions)]
    young: Area,
    /// do_minor's `mature`/`mature_size`: objects that a minor collection tenures.
    mature: Area,
    /// do_minor's `oh`/`oh_size`: the old heap a minor collection leaves in place.
    old: Area,
    /// `erts_literals_start`/`erts_literals_size`, read once for the collection.
    literals: Area,
    n_htop: HeapTop,
    old_htop: HeapTop,
    /// To-space still lives in the collector's locals while the heap is swept.
    #[cfg(debug_assertions)]
    n_heap: usize,
    #[cfg(debug_assertions)]
    old_heap_end: usize,
    #[cfg(debug_assertions)]
    old_heap_used: Area,
    /// Sorted owned fragment ranges, kept only to check the erts rule in debug builds.
    #[cfg(debug_assertions)]
    fragment_ranges: Vec<(usize, usize)>,
}

impl Copier<'_> {
    /// Heap fragments and the abandoned heap are young. Literals and pointers to
    /// the old generation stay in place.
    // Port of erts/emulator/beam/erl_gc.h:97 (ErtsInYoungGen), OTP-29.1.1.
    #[inline]
    fn in_young_gen(&self, address: usize) -> bool {
        let young = !self.literals.contains(address) & !self.old.contains(address);
        #[cfg(debug_assertions)]
        if young && !self.young.contains(address) {
            self.check_owned(address);
        }
        young
    }

    /// Evacuate the object `gval` points to, or follow its forwarding pointer. With
    /// `INTO_OLD` every young object goes to the old heap: the second sweep of do_minor
    /// over the tenured area.
    // Port of erts/emulator/beam/erl_gc.c:1688-1717 (do_minor root loop) and
    // erl_gc.h:42-94 (MOVE_CONS, MOVE_BOXED, move_cons, move_boxed), OTP-29.1.1.
    #[inline(always)]
    fn evacuate<const MATURE: bool, const INTO_OLD: bool>(
        &self,
        gval: u64,
        n_htop: &mut HeapTop,
        old_htop: &mut HeapTop,
    ) -> Option<u64> {
        match gval & 3 {
            1 => self.evacuate_list::<MATURE, INTO_OLD>(gval, n_htop, old_htop),
            2 => self.evacuate_boxed::<MATURE, INTO_OLD>(gval, n_htop, old_htop),
            _ => None,
        }
    }

    // Port of erts/emulator/beam/erl_gc.c:1701-1711 (do_minor, TAG_PRIMARY_LIST), OTP-29.1.1.
    #[inline(always)]
    fn evacuate_list<const MATURE: bool, const INTO_OLD: bool>(
        &self,
        gval: u64,
        n_htop: &mut HeapTop,
        old_htop: &mut HeapTop,
    ) -> Option<u64> {
        let address = (gval - 1) as usize;
        let car = load(address);
        if car == crate::THE_NON_VALUE {
            Some(load(address + 8))
        } else if MATURE && self.mature.contains(address) {
            Some(move_cons(address, car, old_htop))
        } else if self.in_young_gen(address) {
            let top = if INTO_OLD { old_htop } else { n_htop };
            Some(move_cons(address, car, top))
        } else {
            None
        }
    }

    // Port of erts/emulator/beam/erl_gc.c:1688-1699 (do_minor, TAG_PRIMARY_BOXED), OTP-29.1.1.
    #[inline(always)]
    fn evacuate_boxed<const MATURE: bool, const INTO_OLD: bool>(
        &self,
        gval: u64,
        n_htop: &mut HeapTop,
        old_htop: &mut HeapTop,
    ) -> Option<u64> {
        let address = (gval - 2) as usize;
        let header = load(address);
        if header & 3 != 0 {
            Some(header)
        } else if MATURE && self.mature.contains(address) {
            Some(move_boxed(address, header, old_htop).0)
        } else if self.in_young_gen(address) {
            let top = if INTO_OLD { old_htop } else { n_htop };
            Some(move_boxed(address, header, top).0)
        } else {
            None
        }
    }

    /// Move every object of the area `start..start + words` (a heap fragment) to `n_htop` in
    /// address order and leave move markers behind.
    // Port of erts/emulator/beam/erl_gc.c:2459 (`move_one_area`), OTP-29.1.1.
    fn move_one_area(mut n_htop: HeapTop, start: usize, words: usize) -> HeapTop {
        let mut at = start;
        let end = start + words * 8;
        // The area is a live fragment holding complete objects (`used_size`); the destination
        // was sized for all fragment words before the copy and does not overlap it.
        while at != end {
            debug_assert!(at < end);
            let val = load(at);
            if val & 3 == 0 {
                let (_, object_words) = move_boxed(at, val, &mut n_htop);
                at += object_words * 8;
            } else {
                move_cons(at, val, &mut n_htop);
                at += 16;
            }
        }
        n_htop
    }

    /// Sweep the objects copied to `n_htop` (or, with `INTO_OLD`, to `old_htop`) from
    /// `n_hp` until the scan catches up with the top.
    // Port of erts/emulator/beam/erl_gc.c:1728-1813 (do_minor sweep) and
    // erl_gc.c:2281 (sweep), OTP-29.1.1.
    fn sweep<const MATURE: bool, const INTO_OLD: bool>(&mut self, mut n_hp: usize) {
        let mut n_htop = self.n_htop;
        let mut old_htop = self.old_htop;
        while n_hp != if INTO_OLD { old_htop.at } else { n_htop.at } {
            debug_assert!(n_hp < if INTO_OLD { old_htop.at } else { n_htop.at });
            let gval = load(n_hp);
            // Split primary_tag(gval) on bit 0 then bit 1: direct branches (no jump table)
            // matching erts's switch lowering, with IMMED1 (0b11) and LIST (0b01) on bit 0 = 1.
            if gval & 1 != 0 {
                if gval & 2 == 0 {
                    let address = (gval - 1) as usize;
                    let car = load(address);
                    if car == crate::THE_NON_VALUE {
                        store(n_hp, load(address + 8));
                    } else if MATURE && self.mature.contains(address) {
                        store(n_hp, move_cons(address, car, &mut old_htop));
                    } else if self.in_young_gen(address) {
                        let top = if INTO_OLD { &mut old_htop } else { &mut n_htop };
                        store(n_hp, move_cons(address, car, top));
                    }
                    #[cfg(debug_assertions)]
                    self.verify_swept_term(Term(load(n_hp)));
                }
            } else if gval & 2 != 0 {
                let address = (gval - 2) as usize;
                let header = load(address);
                if header & 3 != 0 {
                    store(n_hp, header);
                } else if MATURE && self.mature.contains(address) {
                    store(n_hp, move_boxed(address, header, &mut old_htop).0);
                } else if self.in_young_gen(address) {
                    let top = if INTO_OLD { &mut old_htop } else { &mut n_htop };
                    store(n_hp, move_boxed(address, header, top).0);
                }
                #[cfg(debug_assertions)]
                self.verify_swept_term(Term(load(n_hp)));
            } else if gval & (63 & !crate::SHARED_SUBTAG) != ARITY && gval & 63 != RECORD {
                if gval == (4 << 6) | SUB_BITS {
                    let orig = load(n_hp + 32);
                    if let Some(moved) =
                        self.evacuate_boxed::<MATURE, INTO_OLD>(orig, &mut n_htop, &mut old_htop)
                    {
                        store(n_hp + 32, moved);
                        sub_bits_update_moved(n_hp, moved);
                    }
                    #[cfg(debug_assertions)]
                    self.verify_swept_term(Term(load(n_hp + 32)));
                }
                n_hp += thing_arityval(gval) * 8;
            }
            n_hp += 8;
        }
        self.n_htop = n_htop;
        self.old_htop = old_htop;
    }

    #[cfg(debug_assertions)]
    fn verify_swept_term(&self, term: Term) {
        let young = self.n_heap..self.n_htop.end;
        let old = if self.major {
            0..0
        } else {
            self.old.start..self.old_heap_end
        };
        crate::validate::verify_copied_term_after_collection(term, young, old);
    }

    /// Debug check of the erts invariant behind the ownership rule: a moved pointer that is
    /// outside the young heap lies in a heap fragment, the abandoned heap or the old heap.
    #[cfg(debug_assertions)]
    fn check_owned(&self, address: usize) {
        let index = self
            .fragment_ranges
            .partition_point(|&(_, end)| end <= address);
        let in_fragment = self
            .fragment_ranges
            .get(index)
            .is_some_and(|&(start, end)| start <= address && address < end);
        let in_old = self.old_heap_used.contains(address);
        assert!(
            in_fragment || (self.major && in_old),
            "collection found a pointer {address:#x} outside the process heap and literals"
        );
    }

    /// Sweep `p->off_heap.first`, then `p->wrt_bins`, in place in the process. A writable
    /// binary loses its active-writer mark or is shrunk; an emasculated one (its writer
    /// pinned it, `intern.flags == 0`) moves onto the refc list. `MSO(p).overhead` becomes
    /// the young overhead counted here and `bin_vheap_sz` is resized from it; a full sweep
    /// also resets `bin_old_vheap` and resizes `bin_old_vheap_sz` from the overhead before it.
    // Port of erts/emulator/beam/erl_gc.c:2996-3289 (sweep_off_heap), OTP-29.1.1.
    fn sweep_off_heap(&mut self, to: &mut ProcessHeap) {
        use crate::bits::{BINARY_FLAG_ACTIVE_WRITER, BINARY_FLAG_WRITABLE};
        use crate::heap::{load, store};
        let mut bin_vheap = 0u64;
        let oheap = if self.major {
            Area::EMPTY
        } else {
            Area {
                start: to.abi.old_heap as usize,
                end: to.abi.old_hend as usize,
            }
        };
        // `MSO(p).first` and `p->wrt_bins` are list slots like every `next` word, so the
        // walk links through `prev` as erts does; both heads are only accessed through these.
        let first = (&raw mut to.abi.off_heap.first).cast::<u64>();
        let mut prev = first;
        let mut ptr = load(first) as usize;
        // The first part of the list resides on the (old) new heap: keep if moved, else deref.
        while ptr != 0 {
            let thing = load(ptr as *const u64);
            if thing & 3 == 2 {
                debug_assert!(!oheap.contains(ptr));
                ptr = (thing & !3) as usize;
                store(prev, ptr as u64);
                let overhead = off_heap_node_overhead_words(ptr);
                if oheap.contains(ptr) {
                    to.abi.bin_old_vheap += overhead;
                } else {
                    bin_vheap += overhead;
                }
                prev = (ptr as *mut u64).wrapping_add(2);
                ptr = load(prev) as usize;
            } else if oheap.contains(ptr) {
                // The rest of the list resides on the old heap and needs no attention
                // during a minor gc.
                break;
            } else {
                release_off_heap_node(ptr);
                ptr = load((ptr as *const u64).wrapping_add(2)) as usize;
                store(prev, ptr as u64);
            }
        }
        let mut insert_old_here = prev;

        // Writable binaries may reside on the old heap, so the whole wrt_bins list is
        // traversed even during a minor gc.
        let mut shrink_nactive = 0usize;
        let mut shrink_ncandidates = 0usize;
        let mut shrink_unresolved_end = 0usize;
        let wrt_bins = (&raw mut to.abi.wrt_bins).cast::<u64>();
        let mut prev = wrt_bins;
        let mut br = load(wrt_bins) as usize;
        while br != 0 {
            let refc_binary = load((br as *const u64).wrapping_add(1)) as *mut u64;
            let thing = load(br as *const u64);
            let on_old_heap;
            if thing & 3 == 2 {
                debug_assert!(!oheap.contains(br));
                br = (thing & !3) as usize;
                store(prev, br as u64);
                let overhead = off_heap_node_overhead_words(br);
                on_old_heap = oheap.contains(br);
                if on_old_heap {
                    to.abi.bin_old_vheap += overhead;
                } else {
                    bin_vheap += overhead;
                }
            } else {
                on_old_heap = oheap.contains(br);
                if !on_old_heap {
                    release_off_heap_node(br);
                    br = load((br as *const u64).wrapping_add(2)) as usize;
                    store(prev, br as u64);
                    continue;
                }
            }
            let flags = load(refc_binary);
            if flags != 0 {
                debug_assert!(flags & BINARY_FLAG_WRITABLE != 0);
                // With one or more active writers, every writable binary without one shrinks
                // to its apparent size; with none, all shrink but keep a margin that depends
                // on their number. Candidates before the first active writer or before more
                // than ERTS_INACT_WR_PB_LEAVE_LIMIT candidates are resolved after the walk.
                if flags & BINARY_FLAG_ACTIVE_WRITER != 0 {
                    store(refc_binary, flags & !BINARY_FLAG_ACTIVE_WRITER);
                    shrink_nactive += 1;
                    if shrink_unresolved_end == 0 {
                        shrink_unresolved_end = br;
                    }
                } else {
                    let orig_size = load(refc_binary.wrapping_add(3)) as usize;
                    let used_size = load(refc_binary.wrapping_add(1)) as usize;
                    // Allocators are 8-byte aligned: shrinking by less has no real effect.
                    if orig_size - used_size >= 8 {
                        if shrink_unresolved_end != 0 {
                            shrink_writable_binary(br, 0);
                        } else {
                            if shrink_ncandidates >= ERTS_INACT_WR_PB_LEAVE_LIMIT {
                                shrink_unresolved_end = br;
                                shrink_writable_binary(br, 0);
                            }
                            shrink_ncandidates += 1;
                        }
                    }
                }
                prev = (br as *mut u64).wrapping_add(2);
                br = load(prev) as usize;
            } else {
                // Emasculated: move to the regular off-heap list.
                let next = load((br as *const u64).wrapping_add(2));
                let br_next = (br as *mut u64).wrapping_add(2);
                if on_old_heap {
                    store(br_next, load(insert_old_here));
                    store(insert_old_here, br as u64);
                } else {
                    store(br_next, load(first));
                    store(first, br as u64);
                    if insert_old_here == first {
                        insert_old_here = br_next;
                    }
                }
                br = next as usize;
                store(prev, next);
            }
        }

        // Unresolved shrink candidates left at the head of wrt_bins.
        if shrink_ncandidates != 0 {
            let leave_unused = if shrink_nactive != 0 {
                0
            } else if shrink_ncandidates <= ERTS_INACT_WR_PB_LEAVE_MUCH_LIMIT {
                ERTS_INACT_WR_PB_LEAVE_MUCH_PERCENTAGE
            } else if shrink_ncandidates <= ERTS_INACT_WR_PB_LEAVE_LIMIT {
                ERTS_INACT_WR_PB_LEAVE_PERCENTAGE
            } else {
                0
            };
            let mut br = load(wrt_bins) as usize;
            while br != shrink_unresolved_end {
                shrink_writable_binary(br, leave_unused);
                br = load((br as *const u64).wrapping_add(2)) as usize;
            }
        }

        if self.major {
            to.abi.bin_old_vheap = 0;
            to.abi.bin_old_vheap_sz = next_vheap_size(
                to.abi.off_heap.overhead,
                to.abi.bin_old_vheap_sz,
                to.abi.min_vheap_size,
            );
        }
        to.abi.bin_vheap_sz =
            next_vheap_size(bin_vheap, to.abi.bin_vheap_sz, to.abi.min_vheap_size);
        to.abi.off_heap.overhead = bin_vheap;
    }
}

// Port of erts/emulator/beam/erl_gc.c:48-51 (ERTS_INACT_WR_PB_LEAVE_*), OTP-29.1.1.
const ERTS_INACT_WR_PB_LEAVE_MUCH_LIMIT: usize = 1;
const ERTS_INACT_WR_PB_LEAVE_MUCH_PERCENTAGE: usize = 20;
const ERTS_INACT_WR_PB_LEAVE_LIMIT: usize = 10;
const ERTS_INACT_WR_PB_LEAVE_PERCENTAGE: usize = 10;

/// Shrink the writable binary of the BinRef `br` to its apparent size plus
/// `leave_unused` percent; `br->val` names the reallocated binary.
// Port of erts/emulator/beam/erl_gc.c (shrink_writable_binary), OTP-29.1.1.
fn shrink_writable_binary(br: usize, leave_unused: usize) {
    let val = (br as *mut u64).wrapping_add(1);
    let binary = crate::heap::load(val) as *const u64;
    let orig_size = crate::heap::load(binary.wrapping_add(3)) as usize;
    let mut new_size = crate::heap::load(binary.wrapping_add(1)) as usize;
    debug_assert!(orig_size >= new_size);
    new_size += (new_size * leave_unused) / 100;
    // Allocators are 8-byte aligned: shrinking by less than 8 bytes has no real effect.
    if new_size + 8 < orig_size {
        // SAFETY: the collected process holds the only reference to its writable Binary,
        // whose header names `orig_size` payload bytes.
        let view = unsafe {
            arinsal_alloc::raw::BinaryView::from_header(binary, 4 + orig_size.div_ceil(8))
        };
        let mut allocation = arinsal_alloc::typed::BinaryBlock::borrow_from_view(view)
            .expect("live writable Binary has allocator metadata");
        allocation.realloc(new_size);
        crate::heap::store(val, allocation.header_ptr() as u64);
    }
}

/// The virtual binary heap words an off-heap list node of the new heap charges: `orig_size`
/// of its binary or magic binary in words, nothing for an external thing.
// Port of erts/emulator/beam/erl_gc.c (sweep_off_heap: `overhead / sizeof(Eterm)`), OTP-29.1.1.
fn off_heap_node_overhead_words(node: usize) -> u64 {
    let word = crate::heap::load((node as *const u64).wrapping_add(1));
    match crate::heap::off_heap_node_kind(node) {
        crate::heap::OffHeapKind::Node => 0,
        crate::heap::OffHeapKind::Magic => {
            // SAFETY: the list entry owns the counted reference the thing's pointer word names.
            let owner = std::mem::ManuallyDrop::new(MagicBin::thing_owner(word, false));
            owner.orig_size() as u64 / 8
        }
        // A refc BinRef's word one is its live Binary header; word three is orig_size.
        crate::heap::OffHeapKind::BinRef => {
            crate::heap::load((word as *const u64).wrapping_add(3)) / 8
        }
    }
}

impl ProcessHeap {
    /// Move the retiring literal interval into the old generation after a major collection.
    // Port of erts/emulator/beam/erl_gc.c (erts_garbage_collect_literals), OTP-29.1.1.
    pub fn garbage_collect_literals(
        &mut self,
        literal_area: &crate::ErtsLiteralArea,
        old_words: usize,
        roots: &mut GcRootSet<'_>,
    ) {
        assert!(self.abi.old_heap.is_null());
        self.init_old_heap(old_words);

        let literal_words = literal_area.used_words();
        let (old_start, old_end) = literal_area.range();
        let mut temporary = arinsal_alloc::typed::AllocBlock::new(ErtsAlcType::TMP, literal_words)
            .expect("temporary literal GC area");
        let temp = temporary.as_mut_ptr();
        let new_start = temp as usize;
        let range = MoveRange {
            old_start,
            old_end,
            new_start,
        };
        let source = Area {
            start: new_start,
            end: new_start + old_end - old_start,
        };
        copy_words(old_start, new_start, literal_words);
        offset_heap(temp, literal_words, range);

        offset_heap(self.abi.heap, self.used_words(), range);
        let stack = self.abi.stop as usize;
        let stack_end = self.abi.hend as usize;
        for slot in (stack..stack_end).step_by(size_of::<u64>()) {
            if let Some(word) = offset_word(load(slot), range) {
                store(slot, word);
            }
        }
        let mut offset_root = |term: &mut Term| {
            if let Some(word) = offset_word(term.word(), range) {
                *term = Term(word);
            }
        };
        roots.for_each_mut(&mut self.abi.def_arg_reg, &mut offset_root);
        offset_rootset_fields(&mut self.abi, &mut offset_root);
        offset_mqueue(&self.abi.sig_qs, range);
        offset_off_heap_head(&mut self.abi.off_heap.first, range);
        let mut literal_off_heap = literal_area.off_heap();
        offset_off_heap_head(&mut literal_off_heap, range);

        let old_heap = self.abi.old_heap as usize;
        let mut top = HeapTop {
            at: old_heap,
            end: self.abi.old_hend as usize,
        };
        // erl_gc.c:1256 (erts_garbage_collect_literals: `setup_rootset(p, p->arg_reg,
        // p->arity, &rootset)`).
        setup_rootset(
            &mut self.abi,
            roots,
            &mut GcRootSet::new(),
            |area: &mut [Term]| {
                for term in area {
                    if let Some(word) = evacuate_literal(term.word(), source, &mut top) {
                        *term = Term(word);
                    }
                }
            },
        );

        sweep_literals(
            self.abi.heap as usize,
            Some(self.abi.htop as usize),
            source,
            &mut top,
        );
        sweep_literals(old_heap, None, source, &mut top);
        self.abi.old_htop = top.at as *mut u64;

        if literal_off_heap != 0 {
            let mut last = 0;
            let mut node = self.abi.off_heap.first;
            while node != 0 {
                last = node;
                node = load(node + 16) as usize;
            }
            while literal_off_heap != 0 {
                let header = load(literal_off_heap);
                if header & 3 != 0 {
                    let moved = (header & !7) as usize;
                    retain_literal_off_heap_node(moved);
                    if last == 0 {
                        self.abi.off_heap.first = moved;
                    } else {
                        store(last + 16, moved as u64);
                    }
                    last = moved;
                }
                literal_off_heap = load(literal_off_heap + 16) as usize;
            }
            if last != 0 {
                store(last + 16, 0);
            }
        }
    }

    /// Maximum stack, heap, and process fragment words in the CLA slice estimate.
    // Port of erts/emulator/beam/beam_bif_load.c:976 (`erts_check_copy_literals_gc_need_max_reds`), OTP-29.1.1.
    pub fn literal_scan_words(&self) -> usize {
        let abandoned = if self.has_abandoned_heap() {
            self.abi.heap_sz
        } else {
            0
        };
        self.stack_words()
            .saturating_add(self.htop_index())
            .saturating_add(abandoned)
            .saturating_add(self.old_used_words())
            .saturating_add(self.abi.mbuf_sz)
    }

    /// Scan the stack range used by `erts_check_copy_literals_gc_need`.
    // Port of erts/emulator/beam/beam_bif_load.c:1033-1034, OTP-29.1.1.
    pub fn copy_literal_stack_reference(
        &self,
        is_area_pointer: impl FnMut(Term) -> bool,
    ) -> (bool, usize) {
        let words = self.stack_words();
        (
            Self::any_heap_reference_words(self.abi.heap, self.stop_index(), words, false, &mut {
                is_area_pointer
            }),
            words,
        )
    }

    /// Scan the new heap range used by `erts_check_copy_literals_gc_need`.
    // Port of erts/emulator/beam/beam_bif_load.c:1036-1037, OTP-29.1.1.
    pub fn copy_literal_young_heap_reference(
        &self,
        is_area_pointer: impl FnMut(Term) -> bool,
    ) -> (bool, usize) {
        let words = self.htop_index();
        (
            Self::any_heap_reference_words(self.abi.heap, 0, words, true, &mut { is_area_pointer }),
            words,
        )
    }

    /// Scan an abandoned heap allocation, including its heap filler, as erts does.
    // Port of erts/emulator/beam/beam_bif_load.c:1039-1044, OTP-29.1.1.
    pub fn copy_literal_abandoned_heap_reference(
        &self,
        is_area_pointer: impl FnMut(Term) -> bool,
    ) -> (bool, usize) {
        if !self.has_abandoned_heap() {
            return (false, 0);
        }
        let words = self.abi.heap_sz;
        (
            Self::any_heap_reference_words(self.abi.abandoned_heap, 0, words, true, &mut {
                is_area_pointer
            }),
            words,
        )
    }

    /// Scan the old heap range used by `erts_check_copy_literals_gc_need`.
    // Port of erts/emulator/beam/beam_bif_load.c:1045-1046, OTP-29.1.1.
    pub fn copy_literal_old_heap_reference(
        &self,
        is_area_pointer: impl FnMut(Term) -> bool,
    ) -> (bool, usize) {
        let words = self.old_used_words();
        (
            Self::any_heap_reference_words(self.abi.old_heap, 0, words, true, &mut {
                is_area_pointer
            }),
            words,
        )
    }

    /// Scan the `mbuf` fragments in their list order.
    // Port of erts/emulator/beam/beam_bif_load.c:1055-1068, OTP-29.1.1.
    pub fn copy_literal_heap_fragments_reference(
        &self,
        mut is_area_pointer: impl FnMut(Term) -> bool,
    ) -> (bool, usize) {
        let mut scanned = 0_usize;
        for (start, words) in self.mbufs() {
            scanned = scanned.saturating_add(words);
            if Self::any_heap_reference_words(
                start as *const u64,
                0,
                words,
                true,
                &mut is_area_pointer,
            ) {
                return (true, scanned);
            }
        }
        (false, scanned)
    }

    /// Return whether initialized process storage contains a direct pointer into an area.
    /// Port of erts/emulator/beam/beam_bif_load.c:1240 (`any_heap_refs`), OTP-29.1.1.
    pub fn has_heap_reference(&self, mut is_area_pointer: impl FnMut(Term) -> bool) -> bool {
        let young = Self::any_heap_reference_words(
            self.abi.heap,
            0,
            self.htop_index(),
            true,
            &mut is_area_pointer,
        );
        if young {
            return true;
        }
        let stack = Self::any_heap_reference_words(
            self.abi.heap,
            self.stop_index(),
            self.stack_words(),
            false,
            &mut is_area_pointer,
        );
        if stack {
            return true;
        }
        if Self::any_heap_reference_words(
            self.abi.old_heap,
            0,
            self.old_used_words(),
            true,
            &mut is_area_pointer,
        ) {
            return true;
        }
        self.heap_frag_areas().any(|(start, used)| {
            Self::any_heap_reference_words(start as *const u64, 0, used, true, &mut is_area_pointer)
        })
    }

    /// [`ProcessHeap::has_heap_reference`] of a block of heap objects.
    pub fn words_have_heap_reference(
        words: &[u64],
        mut is_area_pointer: impl FnMut(Term) -> bool,
    ) -> bool {
        Self::any_heap_reference_words(words.as_ptr(), 0, words.len(), true, &mut is_area_pointer)
    }

    fn any_heap_reference_words(
        base: *const u64,
        start: usize,
        words: usize,
        heap_objects: bool,
        is_area_pointer: &mut impl FnMut(Term) -> bool,
    ) -> bool {
        let end = start.saturating_add(words);
        let mut index = start;
        while index < end {
            // SAFETY: Heap ranges contain complete initialized objects; stack
            // ranges contain initialized term or continuation words.
            let (word, sub_bits_orig, object_words) = unsafe {
                let word = *base.add(index);
                if heap_objects && word & 3 == 0 {
                    let kind = word & 63;
                    if kind == SUB_BITS {
                        (
                            word,
                            Some(*base.add(index + 4)),
                            Some(boxed_object_words(word, base.add(index))),
                        )
                    } else if kind != ARITY && kind != RECORD {
                        (word, None, Some(boxed_object_words(word, base.add(index))))
                    } else {
                        (word, None, None)
                    }
                } else {
                    (word, None, None)
                }
            };
            if word & 3 == 1 || word & 3 == 2 {
                let term = Term(word);
                if is_area_pointer(term) {
                    return true;
                }
            }
            if sub_bits_orig.is_some_and(|orig| is_area_pointer(Term(orig))) {
                return true;
            }
            if let Some(object_words) = object_words {
                index += object_words;
                continue;
            }
            index += 1;
        }
        false
    }

    /// Overwrite `words` unused words at `ptr` with one filler object, so a linear scan of the
    /// heap steps over them. The range must lie in this heap's young area or a fragment.
    // Port of erts/emulator/beam/erl_term.h (erts_write_heap_filler), OTP-29.1.1.
    pub fn write_filler(&mut self, ptr: *mut u64, words: usize) {
        if words == 0 {
            return;
        }
        let first = ptr as usize;
        let last = first + (words - 1) * 8;
        let in_young = first >= self.abi.heap as usize && last < self.abi.hend as usize;
        let in_fragment = self
            .heap_frag_areas()
            .any(|(start, used)| first >= start && last < start + used * 8);
        assert!(in_young || in_fragment, "filler outside the heap");
        crate::heap::store(ptr, ((words as u64 - 1) << 6) | crate::POS_BIG);
    }

    /// Whether a pointer belongs to this process's initialized heap storage.
    pub fn owns_term(&self, term: Term) -> bool {
        if !term.is_pointer() {
            return false;
        }
        let address = (term.bits() & !7) as usize;
        self.in_young_or_old_heap(address) || self.in_heap_frag_area(address)
    }

    fn in_young_or_old_heap(&self, address: usize) -> bool {
        (self.abi.heap as usize <= address && address < self.abi.htop as usize)
            || (self.abi.old_heap as usize <= address && address < self.abi.old_htop as usize)
    }

    /// Allocate a heap fragment and return its pointer after it enters the owner list.
    pub fn gc_fragment(&mut self, words: usize) -> *mut u64 {
        self.heap_fragment(words)
    }

    /// Total words in the contiguous young heap and stack allocation.
    pub fn capacity_words(&self) -> usize {
        (self.abi.hend as usize - self.abi.heap as usize) / size_of::<u64>()
    }

    /// Young heap capacity in words, for `process_info(heap_size)`.
    // erts `HEAP_SIZE(p)` keeps the size of an abandoned heap until the delayed collection.
    pub fn heap_size_words(&self) -> usize {
        self.abi.heap_sz
    }

    /// Young heap, old heap, and fragment capacity in words.
    pub fn total_heap_size_words(&self) -> usize {
        self.heap_size_words() + self.old_heap_words() + self.abi.mbuf_sz
    }

    /// Words allocated on the active heap since the high-water mark (`p->htop - p->high_water`).
    pub fn words_since_high_water(&self) -> usize {
        self.htop_index().saturating_sub(self.high_water_index())
    }

    /// Whether a delayed collection left a young heap behind (erts `p->abandoned_heap != NULL`).
    pub fn has_abandoned_heap(&self) -> bool {
        !self.abi.abandoned_heap.is_null()
    }

    /// The young heap a delayed collection abandoned, if any (erts `p->abandoned_heap`).
    // Port of erts/emulator/beam/erl_gc.c (get_orig_heap), OTP-29.1.1.
    pub(crate) fn abandoned_heap(&self) -> Option<AbandonedHeap> {
        if !self.has_abandoned_heap() {
            return None;
        }
        let start = self.abi.abandoned_heap as usize;
        let used = if self.has_flag(crate::pflags::F_ABANDONED_HEAP_USE) {
            load(start + (self.abi.heap_sz - 1) * size_of::<u64>()) as usize
        } else {
            self.abi.heap_sz
        };
        let high_water = (load(self.abi.hend as usize) as usize - start) / size_of::<u64>();
        Some(AbandonedHeap {
            start,
            used,
            high_water,
        })
    }

    /// Words below the high-water mark that the next minor collection promotes.
    // Port of erts/emulator/beam/erl_gc.c:1446-1458 (minor_collection mature_size with
    // get_orig_heap), OTP-29.1.1.
    fn mature_words(&self) -> usize {
        self.abandoned_heap()
            .map_or(self.high_water_index(), |abandoned| abandoned.high_water)
    }

    /// Words the young generation uses: heap, fragments and an abandoned heap.
    // Port of erts/emulator/beam/erl_gc.c:606-644 (young_gen_usage), OTP-29.1.1.
    pub fn young_gen_usage(&self) -> usize {
        let abandoned = self.abandoned_heap().map_or(0, |abandoned| abandoned.used);
        self.htop_index()
            .saturating_add(self.abi.mbuf_sz)
            .saturating_add(abandoned)
    }

    /// Satisfy `need` words without collecting: the young heap is abandoned and a fresh
    /// heap fragment with the stack copied into it becomes the young heap. Objects stay
    /// where they are until the next collection.
    // Port of erts/emulator/beam/erl_gc.c:500-582 (delay_garbage_collection), OTP-29.1.1.
    pub fn delay_collection(&mut self, need: usize) {
        // erl_gc.c:497 (ERTS_DELAY_GC_EXTRA_FREE).
        const DELAY_GC_EXTRA_FREE: usize = 40;
        if need == 0 {
            return;
        }
        let stack = self.stack_words();
        let words = stack + need + DELAY_GC_EXTRA_FREE + s_reserved();
        // erl_gc.c:532: `hfrag = new_message_buffer(hsz + 1)`, `p->heap = &hfrag->mem[0]`.
        let next = HeapFrag::new_message_buffer(words + 1, words + 1);
        let next_heap = next.mem();
        let next_stop = next_heap.wrapping_add(words - stack);
        let next_hend = next_heap.wrapping_add(words);
        let orig_heap = self.abi.heap;
        let orig_hend = self.abi.hend;
        let orig_htop = self.abi.htop;
        let stack_move = MoveRange {
            old_start: self.abi.stop as usize,
            old_end: orig_hend as usize,
            new_start: next_stop as usize,
        };
        // Port of erl_gc.c:520,1581-1636 (copy_erlang_stack): frame pointers move with the stack.
        if erts_frame_layout() == ErtsFrameLayout::Ra {
            copy_words(self.abi.stop as usize, next_stop as usize, stack);
        } else {
            for i in 0..stack {
                let slot_addr = stack_move.old_start + i * 8;
                let val = load(slot_addr);
                let val = if crate::is_cp(val)
                    && slot_addr < val as usize
                    && (val as usize) < stack_move.old_end
                {
                    rebase_address(val as usize, stack_move) as u64
                } else {
                    val
                };
                store(stack_move.new_start + i * 8, val);
            }
            self.abi.frame_pointer = offset_frame_pointer(self.abi.frame_pointer, stack_move);
        }
        let already_abandoned = self.has_abandoned_heap();
        let saved_high_water = if already_abandoned {
            load(orig_hend as usize)
        } else {
            self.abi.high_water as u64
        };
        store(next_hend as usize, saved_high_water);
        self.abi.heap = next_heap;
        self.abi.htop = next_heap;
        self.abi.hend = next_hend;
        self.abi.stop = next_stop;
        let used = (orig_htop as usize - orig_heap as usize) / size_of::<u64>();
        if already_abandoned {
            // Port of erl_gc.c:546-558: the active heap already is a fragment; it joins
            // the mbuf list.
            let hfrag = HeapFrag::from_mem(orig_heap);
            debug_assert!(!hfrag.has_off_heap());
            hfrag.set_used_size(used);
            self.abi.mbuf_sz += used;
            self.abi.mbuf.push(hfrag);
        } else {
            let hole = (orig_hend as usize - orig_htop as usize) / size_of::<u64>();
            if hole > 0 {
                store(
                    orig_htop as usize,
                    ((hole as u64 - 1) << 6) | crate::POS_BIG,
                );
                if hole > 1 {
                    store(orig_hend.wrapping_sub(1) as usize, used as u64);
                    self.set_flag(crate::pflags::F_ABANDONED_HEAP_USE, true);
                }
            }
            self.abi.abandoned_heap = orig_heap;
        }
        // Port of erl_gc.c:578-581: the high-water mark points into the current heap.
        self.abi.high_water = next_heap;
    }

    /// Old generation capacity in words.
    pub fn old_heap_words(&self) -> usize {
        (self.abi.old_hend as usize - self.abi.old_heap as usize) / size_of::<u64>()
    }

    // Port of erts/emulator/beam/erl_gc.c:1471-1478 (minor_collection), OTP-29.1.1.
    fn init_old_heap(&mut self, words: usize) {
        let base = heap_alloc(ErtsAlcType::OLD_HEAP, words);
        self.abi.old_heap = base;
        self.abi.old_htop = base;
        self.abi.old_hend = base.wrapping_add(words);
    }

    /// Number of heap fragments attached to this heap.
    pub fn fragment_count(&self) -> usize {
        self.abi.mbuf.iter().count() + usize::from(self.has_abandoned_heap())
    }

    /// Words held in heap fragments.
    pub fn fragment_words(&self) -> usize {
        self.abi.mbuf_sz
    }

    /// Allocated and block sizes behind `process_info(garbage_collection_info)`.
    // Port of erts/emulator/beam/erl_gc.c:3650-3728 (erts_process_gc_info), OTP-29.1.1.
    pub fn gc_info_words(&self) -> GcInfoWords {
        let abandoned = self.abandoned_heap();
        GcInfoWords {
            old_heap_block_size: self.old_heap_words(),
            heap_block_size: self.heap_size_words(),
            // MBUF_SIZE(p) already includes the words of adopted message fragments.
            mbuf_size: self.abi.mbuf_sz,
            recent_size: abandoned
                .map_or(self.high_water_index(), |abandoned| abandoned.high_water),
            stack_size: self.stack_words(),
            old_heap_size: self.old_used_words(),
            heap_size: abandoned.map_or(self.htop_index(), |abandoned| abandoned.used),
        }
    }

    /// Number of allocated words in the old generation.
    pub fn old_used_words(&self) -> usize {
        (self.abi.old_htop as usize - self.abi.old_heap as usize) / size_of::<u64>()
    }

    /// Capacity of the old heap block.
    pub fn old_heap_block_size(&self) -> usize {
        self.old_heap_words()
    }

    /// Words allocated in the young heap at the last collection.
    pub fn recent_words(&self) -> usize {
        self.high_water_index()
    }

    /// Minimum young heap size configured for this process.
    pub fn min_heap_size_words(&self) -> usize {
        self.abi.min_heap_size
    }

    /// Number of minor collections since the latest full sweep.
    pub fn minor_gcs(&self) -> u16 {
        self.abi.gen_gcs
    }

    /// Minor collections allowed before a full sweep.
    pub fn fullsweep_after(&self) -> u16 {
        self.abi.max_gen_gcs
    }

    /// Whether the next collection is a full sweep.
    // Port of erts/emulator/beam/erl_gc.c:694 and 831 (`F_NEED_FULLSWEEP ||
    // GEN_GCS >= MAX_GEN_GCS`), OTP-29.1.1.
    pub fn collection_is_major(&self) -> bool {
        self.has_flag(crate::pflags::F_NEED_FULLSWEEP) || self.abi.gen_gcs >= self.abi.max_gen_gcs
    }

    /// Whether a collection that starts as minor cannot be one and continues as a full sweep.
    /// Port of erts/emulator/beam/erl_gc.c:1461-1488 and 1540 (`minor_collection` returning -1
    /// when the old heap has no room for the mature region or `bin_old_vheap` reached
    /// `bin_old_vheap_sz`), OTP-29.1.1. erts traces the failed minor attempt before the major one.
    pub fn minor_falls_back_to_major(&self) -> bool {
        if self.collection_is_major() {
            return false;
        }
        self.minor_attempt_fails(self.mature_words())
    }

    /// The `minor_collection` old-heap checks for a mature region of `mature` words.
    #[inline]
    fn minor_attempt_fails(&self, mature: usize) -> bool {
        (self.abi.old_heap.is_null() && mature == 0)
            || (!self.abi.old_heap.is_null()
                && (mature > self.old_heap_words().saturating_sub(self.old_used_words())
                    || self.abi.bin_old_vheap_sz <= self.abi.bin_old_vheap))
    }

    /// Whether heap fragments exceed the free young-generation area.
    /// Port of erl_gc.h:132-139 (`ERTS_IS_GC_DESIRED`), OTP-29.1.1.
    #[inline(always)]
    pub fn gc_desired(&self) -> bool {
        self.bif_free_words() < self.abi.mbuf_sz
    }

    /// Whether a term points into the old generation.
    pub fn old_generation_contains(&self, term: Term) -> bool {
        if !term.is_pointer() {
            return false;
        }
        let address = (term.0 & !7) as usize;
        self.abi.old_heap as usize <= address && address < self.abi.old_htop as usize
    }

    /// Check that every old-generation term field avoids the young heap and fragments.
    pub fn old_generation_is_closed(&self) -> bool {
        let young_start = self.abi.heap as usize;
        let young_end = self.abi.htop as usize;
        let mut index = 0;
        while index < self.old_used_words() {
            let ptr = self.abi.old_heap.wrapping_add(index).cast_const();
            // SAFETY: All copied objects have complete initialized layouts.
            let first = unsafe { *ptr };
            let (first_child, words) = if first & 3 != 0 {
                (0, 1)
            } else {
                // SAFETY: A header begins a complete boxed object.
                unsafe {
                    let words = boxed_object_words(first, ptr);
                    let first_child = if first & 63 == MAP {
                        if (first >> 6) & 3 == 1 { 1 } else { 2 }
                    } else {
                        boxed_term_range(first, ptr).start
                    };
                    (first_child, words)
                }
            };
            for offset in first_child..words {
                // SAFETY: The range selects initialized tagged term fields.
                let word = unsafe { *ptr.add(offset) };
                if word & 3 == 1 || word & 3 == 2 {
                    let address = (word & !7) as usize;
                    if address >= young_start && address < young_end
                        || self.in_heap_frag_area(address)
                    {
                        return false;
                    }
                }
            }
            index += words;
        }
        true
    }

    /// Set the number of minor collections permitted before a full sweep.
    pub fn set_fullsweep_after(&mut self, count: u16) {
        self.abi.max_gen_gcs = count;
    }

    /// Set the minimum young heap capacity in words.
    pub fn set_min_heap_size(&mut self, words: usize) {
        // Port of erl_gc.c:345-349 (`next_heap_size`) and bif.c:2120-2129
        // (`min_heap_size`), OTP-29.1.1.
        self.abi.min_heap_size = erts_next_heap_size(words, 0);
    }

    /// Number of live stack words.
    pub fn stack_words(&self) -> usize {
        (self.abi.hend as usize - self.abi.stop as usize) / size_of::<u64>()
    }

    /// The live stack words in stack order, as raw words.
    #[inline]
    pub fn stack_raw_words(&self) -> &[u64] {
        crate::raw::heap_words::stack_words(self)
    }

    /// Iterate over live stack words in stack order without an indexed bounds check per word.
    #[inline]
    pub fn stack_terms(&self) -> impl ExactSizeIterator<Item = Term> + '_ {
        self.stack_raw_words().iter().copied().map(Term)
    }

    /// Make the next collection sweep both generations (`FLAGS(p) |= F_NEED_FULLSWEEP`).
    // Port of erts/emulator/beam/erl_gc.c:844, 1027, 1164 and bif.c:4081, OTP-29.1.1.
    pub fn request_full_sweep(&mut self) {
        self.set_flag(crate::pflags::F_NEED_FULLSWEEP, true);
    }

    /// Read a stack word relative to the current stack pointer.
    #[inline]
    pub fn stack_get(&self, index: usize) -> Option<Term> {
        (index < self.stack_words()).then(|| Term(load(self.abi.stop.wrapping_add(index) as usize)))
    }

    /// Replace a live stack word.
    pub fn stack_set(&mut self, index: usize, value: Term) -> bool {
        if index < self.stack_words() {
            store(self.abi.stop.wrapping_add(index) as usize, value.0);
            true
        } else {
            false
        }
    }

    /// Discard words from the top of the stack.
    pub fn release_stack(&mut self, words: usize) -> bool {
        if words > self.stack_words() {
            return false;
        }
        self.set_stop_index(self.stop_index() + (words));
        true
    }

    /// Copy reachable objects and rewrite X, stack, and extra roots.
    /// Literal and shared allocations retain their addresses.
    pub fn collect(&mut self, roots: &mut [Term], extra: &mut [Term], min_free: usize) -> GcStats {
        self.collect_live_hf_end(
            GcRootRange::from_slice(roots),
            extra,
            min_free,
            crate::raw::heap_frag::INVALID_HFRAG_PTR,
        )
    }

    /// [`ProcessHeap::collect`] with the `live_hf_end` of a BIF epilogue collection.
    // Port of erts/emulator/beam/erl_gc.c:759 (garbage_collect's `live_hf_end` argument),
    // OTP-29.1.1.
    pub fn collect_live_hf_end(
        &mut self,
        roots: GcRootRange<'_>,
        extra: &mut [Term],
        min_free: usize,
        live_hf_end: usize,
    ) -> GcStats {
        let mut root_slots = GcRootSet::new();
        root_slots.push_range(roots);
        let mut extra_slots = GcRootSet::new();
        extra_slots.push(extra);
        let ygen_usage = self.young_gen_usage();
        self.collect_with_root_slots(
            &mut root_slots,
            &mut extra_slots,
            min_free,
            (live_hf_end, ygen_usage),
        )
    }

    /// Collect using roots that remain in their owning structures while they are rewritten.
    /// The private signal queues (`sig_qs`) are roots as erl_gc.c setup_rootset makes them;
    /// with `FS_ON_HEAP_MSGQ` their attached data moves onto the heap after the copy
    /// (erl_gc.c:1500-1501, 1947-1948). The last argument
    /// is `(live_hf_end, ygen_usage)`, two arguments of `garbage_collect`: `live_hf_end` is
    /// `ERTS_INVALID_HFRAG_PTR` unless a BIF epilogue collects, and `ygen_usage` is
    /// `young_gen_usage` (with the attached data of an on-heap message queue) as
    /// `garbage_collect` took it when it started, before any `trace_gc`.
    pub fn collect_with_root_slots<'a>(
        &mut self,
        roots: &mut GcRootSet<'a>,
        extra: &mut GcRootSet<'a>,
        min_free: usize,
        gc_args: (usize, usize),
    ) -> GcStats {
        let move_msgs = self.abi.sig_qs.flags & ErtsSignalPrivQueues::FS_ON_HEAP_MSGQ != 0;
        self.collect_roots(roots, extra, min_free, move_msgs, gc_args)
    }

    /// [`ProcessHeap::collect_with_root_slots`]; `move_msgs` is false for hibernation, which
    /// collects without `move_msgs_to_heap` (erl_gc.c garbage_collect_hibernate).
    fn collect_roots<'a>(
        &mut self,
        roots: &mut GcRootSet<'a>,
        extra: &mut GcRootSet<'a>,
        min_free: usize,
        move_msgs: bool,
        (live_hf_end, ygen_usage): (usize, usize),
    ) -> GcStats {
        crate::validate::check_heap_bits_if_active(self, "before collection");
        // Port of erl_gc.c:803-804: the clock is read only for long_gc monitoring.
        // Microstate accounting uses the same sample (`ERTS_MSACC_IS_ENABLED`).
        let start = gc_clock_active().then(Instant::now);
        // Port of erl_gc.c:418-476 (`erts_gc_after_bif_call_lhf`): the fragments the BIF just
        // allocated are known live.
        let live_hf_end = self.gc_live_hf_end(live_hf_end);
        let abandoned = self.abandoned_heap();
        let abandoned_mature = abandoned.map_or((0, 0), |abandoned| {
            (abandoned.start, abandoned.start + abandoned.high_water * 8)
        });
        let mature_words =
            abandoned.map_or(self.high_water_index(), |abandoned| abandoned.high_water);
        #[cfg(debug_assertions)]
        let fragment_ranges = {
            let mut ranges = self
                .heap_frag_areas()
                .map(|(start, used)| (start, start + used * 8))
                .collect::<Vec<_>>();
            crate::message::saved_message_fragments(self.abi.msg_frag, |words| {
                let start = words.as_ptr() as usize;
                ranges.push((start, start + std::mem::size_of_val(words)));
                false
            });
            ranges.sort_unstable_by_key(|&(start, _)| start);
            ranges
        };
        let major = self.collection_is_major() || self.minor_attempt_fails(mature_words);
        let stack = self.stack_words();
        let source_words = ygen_usage;
        // Port of erl_gc.c:642 (`young_gen_usage` heap top) and erl_gc.c:1875
        // (`major_collection` adds the old heap). Usage is an upper bound on
        // survivors: a copying collector cannot move more words than are allocated.
        let size_before = if major {
            source_words.saturating_add(self.old_used_words())
        } else {
            source_words
        };
        // Port of erl_gc.c:1492 (`minor_collection`) and erl_gc.c:1879
        // (`major_collection`). erts sizes to-space from the larger of live
        // usage and the requested allocation, then adjusts after copying.
        // Minor GC adds S_RESERVED to `need` before sizing; major GC adds it
        // directly to the live-data total.
        // Port of erl_gc.c:1492-1493 and 1879, OTP-29.1.1.
        let reserved = s_reserved();
        let new_sz = stack.saturating_add(if major {
            size_before.saturating_add(reserved)
        } else {
            size_before.max(min_free.saturating_add(reserved))
        });
        let mut capacity = next_heap_size(new_sz, 0, self.abi.min_heap_size);
        if major && self.has_flag(crate::pflags::F_HEAP_GROW) && capacity == self.heap_size_words()
        {
            capacity = next_heap_size(capacity, 1, self.abi.min_heap_size);
        }
        if !major && self.abi.old_heap.is_null() && mature_words > 0 {
            // Port of erl_gc.c:1471 (`erts_next_heap_size(size_before, 1)`):
            // reserve one additional table step beyond the rounded young usage.
            let old_capacity = erts_next_heap_size(source_words, 1);
            self.init_old_heap(old_capacity);
        }
        let to_heap = heap_alloc(ErtsAlcType::HEAP, capacity);
        let to_stop = to_heap.wrapping_add(capacity - stack);
        let mut from = FromSpace {
            heap: self.abi.heap,
            hend: self.abi.hend,
            #[cfg(debug_assertions)]
            htop: self.abi.htop,
            stop: self.abi.stop,
            mbuf: self.abi.mbuf.take(),
            abandoned_heap: self.abi.abandoned_heap,
        };
        if major {
            // Port of erts/emulator/beam/erl_gc.c:1908 (major_collection:
            // `FLAGS(p) &= ~(F_HEAP_GROW|F_NEED_FULLSWEEP)`), OTP-29.1.1.
            self.set_flag(
                crate::pflags::F_HEAP_GROW | crate::pflags::F_NEED_FULLSWEEP,
                false,
            );
        }
        self.abi.gen_gcs = if major { 0 } else { self.abi.gen_gcs + 1 };
        self.set_gc_enabled(true);
        // Port of erts/emulator/beam/erl_gc.c:934 and 1100 (`FLAGS(p) &= ~F_FORCE_GC`),
        // OTP-29.1.1.
        self.set_force_gc(false);
        let stack_move = MoveRange {
            old_start: from.stop as usize,
            old_end: from.hend as usize,
            new_start: to_stop as usize,
        };
        let young_start = from.heap as usize;
        #[cfg(debug_assertions)]
        let young = Area {
            start: young_start,
            end: from.htop as usize,
        };
        // Port of erts/emulator/beam/erl_gc.c:1402-1427 (minor_collection): the mature
        // area is below the high-water mark of the abandoned heap if there is one, else
        // of the young heap. A full sweep tenures nothing and moves the old heap too.
        let (mature, old) = if major {
            (Area::EMPTY, Area::EMPTY)
        } else {
            let mature = if abandoned.is_some() {
                Area {
                    start: abandoned_mature.0,
                    end: abandoned_mature.1,
                }
            } else {
                Area {
                    start: young_start,
                    end: young_start + mature_words * 8,
                }
            };
            (
                mature,
                Area {
                    start: self.abi.old_heap as usize,
                    end: self.abi.old_htop as usize,
                },
            )
        };
        let n_heap = to_heap as usize;
        let (tenured_from, old_end) = if major {
            (0, 0)
        } else {
            (self.abi.old_htop as usize, self.abi.old_hend as usize)
        };
        let mut copier = Copier {
            n_htop: HeapTop {
                at: n_heap,
                end: to_stop as usize,
            },
            old_htop: HeapTop {
                at: tenured_from,
                end: old_end,
            },
            from: &mut from,
            major,
            #[cfg(debug_assertions)]
            n_heap,
            #[cfg(debug_assertions)]
            old_heap_end: self.abi.old_hend as usize,
            #[cfg(debug_assertions)]
            old_heap_used: Area {
                start: self.abi.old_heap as usize,
                end: self.abi.old_htop as usize,
            },
            #[cfg(debug_assertions)]
            young,
            mature,
            old,
            literals: {
                let (start, end) = crate::literal::literal_area();
                Area { start, end }
            },
            #[cfg(debug_assertions)]
            fragment_ranges,
        };
        let mut n_htop = copier.n_htop;
        let mut old_htop = copier.old_htop;
        if let Some(live_hf_end) = live_hf_end {
            // Port of erl_gc.c:1672-1675 and 2489 (`collect_live_heap_frags`): fragments that are
            // completely live move into the new heap by a linear walk, garbage included,
            // before any root is looked at.
            let mut qb = copier.from.mbuf.as_ptr();
            while qb != live_hf_end {
                let frag = crate::raw::heap_frag::HeapFrag::from_ptr(qb)
                    .expect("live_hf_end is on the mbuf list");
                n_htop = Copier::move_one_area(n_htop, frag.mem() as usize, frag.used_size());
                qb = frag.next();
            }
        }
        // Port of erts/emulator/beam/erl_gc.c:1661-1720 (do_minor: `setup_rootset` and the
        // root loop), OTP-29.1.1.
        setup_rootset(&mut self.abi, roots, extra, |area: &mut [Term]| {
            for term in area {
                if let Some(moved) =
                    copier.evacuate::<true, false>(term.0, &mut n_htop, &mut old_htop)
                {
                    term.0 = moved;
                }
            }
        });
        copier.n_htop = n_htop;
        copier.old_htop = old_htop;
        // Port of erts/emulator/beam/erl_gc.c:1728-1823 (do_minor), OTP-29.1.1: sweep the
        // new heap, then the tenured objects, whose young referents are tenured as well.
        if mature_words == 0 || major {
            copier.sweep::<false, false>(n_heap);
        } else {
            copier.sweep::<true, false>(n_heap);
        }
        if tenured_from < copier.old_htop.at {
            copier.sweep::<false, true>(tenured_from);
        }
        let to_htop = copier.n_htop.at as *mut u64;
        if !major {
            self.abi.old_htop = copier.old_htop.at as *mut u64;
            self.abi.high_water = to_htop;
        }
        // Port of erl_gc.c:1812 (`do_minor`) and :2047 (`full_sweep_heaps`):
        // `if (MSO(p).first || p->wrt_bins) sweep_off_heap(p, ...)`.
        if self.abi.off_heap.first != 0 || self.abi.wrt_bins != 0 {
            copier.sweep_off_heap(self);
        }
        if major {
            // Port of erl_gc.c:2051-2057 (full_sweep_heaps): old space can be returned
            // as soon as the sweep rewrites its references, before copying the stack.
            heap_free(ErtsAlcType::OLD_HEAP, self.take_old_heap());
        }
        // Port of erts/emulator/beam/erl_gc.c:1576-1637 (copy_erlang_stack), OTP-29.1.1.
        // Roots already point to their destinations. Only stack frame pointers need rebasing.
        if erts_frame_layout() == ErtsFrameLayout::Ra {
            copy_words(self.abi.stop as usize, to_stop as usize, stack);
        } else {
            for i in 0..stack {
                let slot_addr = stack_move.old_start + i * 8;
                let val = load(slot_addr);
                let val = if crate::is_cp(val)
                    && slot_addr < val as usize
                    && (val as usize) < stack_move.old_end
                {
                    rebase_address(val as usize, stack_move) as u64
                } else {
                    val
                };
                store(stack_move.new_start + i * 8, val);
            }
            self.abi.frame_pointer = offset_frame_pointer(self.abi.frame_pointer, stack_move);
        }
        self.abi.stop = to_stop;
        let promoted = ((copier.old_htop.at - tenured_from) / 8) as u64;
        drop(copier);
        self.abi.abandoned_heap = std::ptr::null_mut();
        self.set_flag(crate::pflags::F_ABANDONED_HEAP_USE, false);
        from.release(self);
        self.set_young_heap(to_heap, capacity);
        self.abi.htop = to_htop;
        if major {
            self.abi.high_water = to_htop;
        }
        // Port of erts/emulator/beam/erl_gc.c:203-217 (move_msgs_to_heap) as called at
        // erl_gc.c:1500-1501 and 1947-1948, OTP-29.1.1: after the copy, before the resize.
        if move_msgs {
            let pre_overhead = self.abi.off_heap.overhead;
            self.erts_proc_sig_move_msgs_to_heap();
            let post_overhead = self.abi.off_heap.overhead;
            if pre_overhead != post_overhead {
                self.abi.bin_vheap_sz = next_vheap_size(
                    post_overhead,
                    self.abi.bin_vheap_sz,
                    self.abi.min_vheap_size,
                );
            }
        }
        // erts resize_new_heap offsets the on-heap queue with the rest of the root set.
        let adjusted = self.adjust_young_heap(major, min_free, roots, extra);
        // erl_gc.c:1506/1952: `size_after` includes the moved message data.
        let copied = (self.htop_index() + self.abi.mbuf_sz) as u64;
        #[cfg(debug_assertions)]
        {
            self.verify_stack_words();
        }
        // Verify all roots after collection so stale pointers fail where they enter.
        #[cfg(debug_assertions)]
        roots.verify_after_collection(self);
        #[cfg(debug_assertions)]
        extra.verify_after_collection(self);
        let stats = GcStats {
            collections: 1,
            minor_collections: u64::from(!major),
            major_collections: u64::from(major),
            words_copied: copied,
            words_promoted: promoted,
            words_reclaimed: size_before.saturating_sub((copied + promoted) as usize) as u64,
            nanoseconds: start.map_or(0, |start| start.elapsed().as_nanos() as u64),
            // Port of erl_gc.c (`minor_collection`, `major_collection`) `gc_cost(size_after,
            // adjust_size)`, OTP-29.1.1: a minor collection counts what it tenured as well,
            // and a resized heap adds its used words.
            reductions: gc_cost(
                copied as usize + if major { 0 } else { promoted as usize },
                if adjusted { copied as usize } else { 0 },
            ),
        };
        crate::validate::check_heap_bits_if_active(self, "after collection");
        stats
    }

    /// Return the heap-size checks OTP performs before this collection can proceed.
    ///
    /// The first value is the minor-collection check. The optional second value is
    /// the major-collection check when the minor collection would fall back.
    // Port of erts/emulator/beam/erl_gc.c:1441-1455 (`minor_collection`) and
    // erts/emulator/beam/erl_gc.c:1875-1904 (`major_collection`), OTP-29.1.1.
    /// `ygen_usage` is what `garbage_collect` took from `young_gen_usage` when it started.
    pub fn max_heap_collection_checks(
        &self,
        min_free: usize,
        ygen_usage: usize,
    ) -> (MaxHeapCollectionCheck, Option<MaxHeapCollectionCheck>) {
        let source_words = ygen_usage;
        let young_free = self.stop_index().saturating_sub(self.htop_index());
        if self.collection_is_major() {
            return (self.major_max_heap_check(source_words), None);
        }

        let mature_words = self.mature_words();
        let extra_old_heap_size = if self.abi.old_heap.is_null() && mature_words != 0 {
            erts_next_heap_size(source_words, 1)
        } else {
            0
        };
        let old_heap_capacity = if self.abi.old_heap.is_null() {
            extra_old_heap_size
        } else {
            self.old_heap_words()
        };
        let need = min_free + s_reserved();
        let young_capacity = next_heap_size(
            young_free + source_words.max(need),
            0,
            self.abi.min_heap_size,
        );
        let minor = MaxHeapCollectionCheck {
            total_heap_size: source_words + young_free + old_heap_capacity + young_capacity,
            extra_heap_size: young_capacity,
            extra_old_heap_size,
        };
        let major_size = self
            .minor_falls_back_to_major()
            .then(|| self.major_max_heap_check(source_words));
        (minor, major_size)
    }

    fn major_max_heap_check(&self, source_words: usize) -> MaxHeapCollectionCheck {
        let size_before = source_words + self.old_used_words();
        let capacity = next_heap_size(
            self.stack_words() + size_before + s_reserved(),
            0,
            self.abi.min_heap_size,
        );
        let capacity =
            if capacity == self.heap_size_words() && self.has_flag(crate::pflags::F_HEAP_GROW) {
                next_heap_size(capacity, 1, self.abi.min_heap_size)
            } else {
                capacity
            };
        MaxHeapCollectionCheck {
            total_heap_size: size_before
                + self.old_heap_words().saturating_sub(self.old_used_words())
                + self.stop_index().saturating_sub(self.htop_index())
                + capacity,
            extra_heap_size: capacity,
            extra_old_heap_size: 0,
        }
    }

    /// Full sweep that leaves the young heap exactly as large as the live data,
    /// the stack, and `S_RESERVED`, with no old heap.
    // Port of erts/emulator/beam/erl_gc.c:1004 (garbage_collect_hibernate), OTP-29.1.1.
    pub fn collect_hibernate(&mut self, roots: &mut [Term], extra: &mut [Term]) -> GcStats {
        let mut root_slots = GcRootSet::new();
        root_slots.push(roots);
        let mut extra_slots = GcRootSet::new();
        extra_slots.push(extra);
        let ygen_usage = self.young_gen_usage();
        self.collect_hibernate_root_slots(&mut root_slots, &mut extra_slots, ygen_usage)
    }

    /// Hibernate after collecting roots in their owning structures.
    pub fn collect_hibernate_root_slots<'a>(
        &mut self,
        roots: &mut GcRootSet<'a>,
        extra: &mut GcRootSet<'a>,
        ygen_usage: usize,
    ) -> GcStats {
        self.request_full_sweep();
        let mut stats = self.collect_roots(
            roots,
            extra,
            0,
            false,
            (crate::raw::heap_frag::INVALID_HFRAG_PTR, ygen_usage),
        );
        let exact = self
            .htop_index()
            .saturating_add(s_reserved())
            .saturating_add(self.stack_words());
        if exact != self.capacity_words() {
            self.relocate_young(exact, roots, extra);
        }
        self.set_flag(crate::pflags::F_HEAP_GROW, false);
        // Port of erts/emulator/beam/erl_gc.c:1065,1125 (garbage_collect_hibernate:
        // `return gc_cost(final_size, final_size)`), OTP-29.1.1.
        stats.reductions = gc_cost(exact, exact);
        stats
    }

    /// Apply the post-copy heap policy used by erts.
    fn adjust_young_heap<'a>(
        &mut self,
        major: bool,
        min_free: usize,
        roots: &mut GcRootSet<'a>,
        extra: &mut GcRootSet<'a>,
    ) -> bool {
        let stack = self.stack_words();
        let need_after = self
            .htop_index()
            .saturating_add(min_free)
            .saturating_add(stack)
            .saturating_add(s_reserved());
        let capacity = self.capacity_words();
        let old_len = self.old_heap_words();
        let wanted = if major {
            self.set_flag(crate::pflags::F_HEAP_GROW, false);
            if need_after > capacity {
                // Port of erl_gc.c:2073 (`adjust_after_fullsweep`).
                Some(next_heap_size(need_after, 0, self.abi.min_heap_size))
            } else if need_after.saturating_mul(4) > capacity.saturating_mul(3) {
                // Port of erl_gc.c:2076 (`adjust_after_fullsweep`): defer growth.
                self.set_flag(crate::pflags::F_HEAP_GROW, true);
                None
            } else if need_after.saturating_mul(4) < capacity
                && capacity > self.abi.min_heap_size.max(233)
            {
                // Port of erl_gc.c:2081 (`adjust_after_fullsweep`).
                Some(next_heap_size(
                    need_after.saturating_mul(2),
                    0,
                    self.abi.min_heap_size,
                ))
            } else {
                None
            }
        } else if need_after > capacity {
            // Port of erl_gc.c:1552 (`grow_new_heap`).
            Some(next_heap_size(need_after, 0, self.abi.min_heap_size))
        } else if capacity > 3000
            && need_after.saturating_mul(4) < capacity
            && (capacity > 8000 || capacity > old_len)
        {
            // Port of erl_gc.c:1527 (`minor_collection`): retain roughly 3x
            // post-GC need and at least one eighth of the old heap if needed.
            let mut wanted = need_after.saturating_mul(3);
            if wanted.saturating_mul(9) < old_len {
                wanted = wanted.max(old_len / 8);
            }
            let minimum = wanted.max(self.abi.min_heap_size);
            let minimum = next_heap_size(minimum, 0, self.abi.min_heap_size);
            (minimum < capacity).then_some(minimum)
        } else {
            None
        };
        if let Some(wanted) = wanted
            && wanted != capacity
        {
            self.relocate_young(wanted, roots, extra);
            return true;
        }
        false
    }

    /// `erts_proc_sig_move_msgs_to_heap`: copy the `data.heap_frag` of each internal message
    /// in the private queues onto the heap. Undecoded distribution messages and combined
    /// messages stay as they are.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:8851-8889 (move_msg_to_heap,
    // erts_proc_sig_move_msgs_to_heap), OTP-29.1.1.
    fn erts_proc_sig_move_msgs_to_heap(&mut self) {
        let qs = self.abi.sig_qs;
        erts_foreach_sig_privqs(&qs, |mp| {
            let Some((from, message)) = erts_msg_mut(mp) else {
                return;
            };
            if message.is_external() || message.data.is_none() || message.combined() {
                return;
            }
            let bp = message
                .take_heap_frag()
                .expect("an attached internal message's data is data.heap_frag");
            let mut refs = [message.term, message.token, *from];
            self.move_message_heap(crate::message::MessageHeap::Node(bp), &mut refs);
            [message.term, message.token, *from] = refs;
        });
    }

    /// Copy the attached data of a queued message onto the heap top, rebase `refs` (the
    /// message term and its seq_trace token) and adopt its off-heap objects; the data is
    /// freed. The collection sized the heap to hold it.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:8851-8880 (move_msg_to_heap) and
    // erl_gc.c:2514-2611 (erts_copy_one_frag), OTP-29.1.1.
    pub fn move_message_heap(&mut self, data: crate::message::MessageHeap, refs: &mut [Term]) {
        let mut fragment = data.into_fragment();
        if fragment.has_next() {
            self.move_multi_message_fragments(&mut fragment, refs);
        } else {
            self.move_node_fragment(fragment.fragment_mut(), refs);
        }
    }

    /// [`ProcessHeap::move_message_heap`] for data in the inline fragment of a queued node:
    /// the words are copied out and the fragment is left empty in its node.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:8851-8880 (move_msg_to_heap) and
    // erl_gc.c:2514-2611 (erts_copy_one_frag), OTP-29.1.1.
    pub fn move_node_fragment(
        &mut self,
        mut fragment: crate::message::FragmentMut<'_>,
        refs: &mut [Term],
    ) {
        self.abi.off_heap.overhead += fragment.owners_mut().overhead;
        self.copy_one_frag(fragment.words(), refs);
        fragment.take_data();
    }

    /// Move every fragment in `data.heap_frag` to the young heap and follow the forwarding
    /// words that `move_boxed` and `move_cons` leave in the source.
    // Port of erts/emulator/beam/copy.c:2049-2110 (`erts_move_multi_frags`, `move_one_frag`) and
    // erl_gc.h:39-119 (`move_cons`, `move_boxed`, `follow_moved`), OTP-29.1.1.
    fn move_multi_message_fragments(
        &mut self,
        fragment: &mut crate::message::NodeFragment,
        refs: &mut [Term],
    ) {
        let words = fragment.len();
        if self.htop_index() + words > self.stop_index() {
            crate::erl_init::erts_exit(
                crate::erl_init::ExitMode::Abort,
                "erl_gc.c: Overrun stack and heap",
            );
        }
        let at = self.htop_index();
        let destination = self.abi.htop;
        let mut top = HeapTop {
            at: destination as usize,
            end: destination as usize + words * size_of::<u64>(),
        };
        fragment.for_each_fragment_mut(|source| {
            move_one_frag(
                source.as_ptr() as usize,
                source.used(),
                &mut top,
                &mut self.abi.off_heap.first,
            );
            self.abi.off_heap.overhead += source.take_data().overhead;
        });
        debug_assert_eq!(top.at, top.end);
        self.set_htop_index(at + words);

        follow_moved_objects(destination, words);
        for term in refs {
            *term = follow_moved_term(*term);
        }
    }

    /// Copy `block` onto the heap top and offset its pointers and `refs` by the distance.
    // Port of erts/emulator/beam/erl_gc.c:2514-2611 (erts_copy_one_frag), OTP-29.1.1.
    fn copy_one_frag(&mut self, block: &[u64], refs: &mut [Term]) {
        let words = block.len();
        // The collection sized the heap for the queue (`young_gen_usage`); a block past the
        // stack is erl_gc.c `OverRunCheck`.
        if self.htop_index() + words > self.stop_index() {
            crate::erl_init::erts_exit(
                crate::erl_init::ExitMode::Abort,
                "erl_gc.c: Overrun stack and heap",
            );
        }
        let at = self.htop_index();
        let base = self.abi.htop;
        let range = MoveRange {
            old_start: block.as_ptr() as usize,
            old_end: block.as_ptr() as usize + words * 8,
            new_start: base as usize,
        };
        let mut i = 0;
        while i < words {
            let val = block[i];
            let hp = base.wrapping_add(i) as usize;
            store(hp, offset_word(val, range).unwrap_or(val));
            i += 1;
            if val & 3 != 0 || matches!(val & 63, ARITY | RECORD) {
                continue;
            }
            let mut raw = thing_arityval(val);
            if val & 63 == SUB_BITS {
                raw -= 1; // The final word (orig) is a term slot.
            }
            copy_words(block.as_ptr().wrapping_add(i) as usize, hp + 8, raw);
            i += raw;
            if message_off_heap_header(val, hp) {
                self.link_moved_message_owner(hp);
            }
        }
        self.set_htop_index(at + words);
        for term in refs {
            term.0 = offset_word(term.0, range).unwrap_or(term.0);
        }
    }

    fn link_moved_message_owner(&mut self, address: usize) {
        store(address + 16, self.abi.off_heap.first as u64);
        self.abi.off_heap.first = address;
    }

    /// Resize the young heap with `ERTS_HEAP_REALLOC`. When the block stays put, only
    /// the stack (which moved within the block) is adjusted; a moved block rebases
    /// every young pointer, the way `resize_new_heap` does.
    // Port of erts/emulator/beam/erl_gc.c:2794 (`resize_new_heap`), OTP-29.1.1.
    fn relocate_young<'a>(
        &mut self,
        new_words: usize,
        roots: &mut GcRootSet<'a>,
        extra: &mut GcRootSet<'a>,
    ) {
        let stack = self.stack_words();
        let htop_index = self.htop_index();
        let high_water_index = self.high_water_index();
        debug_assert!(new_words >= htop_index.saturating_add(stack));
        debug_assert!(!self.has_abandoned_heap());
        let prev_len = self.abi.heap_sz;
        if new_words == prev_len {
            return;
        }
        let prev_heap = self.abi.heap as usize;
        let prev_stop = self.stop_index();
        let prev_stack = prev_heap + prev_stop * 8;
        let prev_stack_end = prev_heap + prev_len * 8;
        // Shrinking discards the tail, so the stack has to sit inside the kept prefix first.
        if new_words < prev_len {
            let new_stop = new_words - stack;
            move_stack(self.abi.stop, self.abi.heap.wrapping_add(new_stop), stack);
        }
        let base = heap_realloc(self.abi.heap, prev_len, new_words);
        self.set_young_heap(base, new_words);
        self.set_high_water_index(high_water_index);
        let new_heap = base as usize;
        // The block may have moved: the cursors are addresses, so set them again from indexes.
        self.set_htop_index(htop_index);
        let new_stop = new_words - stack;
        if new_words > prev_len {
            // Realloc leaves the stack at its old index (or copies it there). Slide it to the end.
            let old_index = prev_len - stack;
            move_stack(
                base.wrapping_add(old_index),
                base.wrapping_add(new_stop),
                stack,
            );
        }
        self.set_stop_index(new_stop);
        let new_stack = new_heap + new_stop * 8;
        let heap_move = MoveRange {
            old_start: prev_heap,
            old_end: prev_stack_end,
            new_start: new_heap,
        };
        let stack_move = MoveRange {
            old_start: prev_stack,
            old_end: prev_stack_end,
            new_start: new_stack,
        };
        if new_heap != prev_heap {
            offset_heap(base, htop_index, heap_move);
            let def_arg_reg = &mut self.abi.def_arg_reg;
            let offset = |term: &mut Term| {
                term.0 = offset_word(term.0, heap_move).unwrap_or(term.0);
            };
            roots.for_each_mut(def_arg_reg, offset);
            extra.for_each_mut(def_arg_reg, offset);
            offset_rootset_fields(&mut self.abi, offset);
            offset_mqueue(&self.abi.sig_qs, heap_move);
        }
        // Port of erl_gc.c:2840-2842 (resize_new_heap) and :3368 (offset_stack):
        // frame_pointer and on-stack frame pointers move with the stack under FP_RA.
        if erts_frame_layout() == ErtsFrameLayout::FpRa {
            self.abi.frame_pointer = offset_frame_pointer(self.abi.frame_pointer, stack_move);
        }
        offset_stack_slots(self.abi.stop, stack, heap_move, stack_move);
        if new_heap != prev_heap {
            offset_off_heap_head(&mut self.abi.off_heap.first, heap_move);
            offset_off_heap_head(&mut self.abi.wrt_bins, heap_move);
        }
        #[cfg(debug_assertions)]
        {
            self.verify_stack_words();
        }
    }

    #[cfg(debug_assertions)]
    fn verify_stack_words(&self) {
        let stack_start = self.abi.stop as usize;
        let stack_end = self.abi.hend as usize;
        if erts_frame_layout() == ErtsFrameLayout::FpRa {
            // Port of erts/emulator/beam/erl_gc.c:3876 (erts_validate_stack), OTP-29.1.1:
            // under FP_RA, `frame_pointer` heads a strictly ascending chain of on-stack frame
            // pointers ending at NULL.
            let mut fp = self.abi.frame_pointer as usize;
            while fp != 0 {
                assert!(
                    fp >= stack_start && fp < stack_end && crate::is_cp(fp as u64),
                    "frame pointer {fp:#x} outside live stack [{stack_start:#x}, {stack_end:#x})"
                );
                let next_fp = load(fp) as usize;
                assert!(
                    next_fp == 0 || (next_fp > fp && next_fp < stack_end),
                    "saved frame pointer {next_fp:#x} at {fp:#x} breaks FP_RA chain"
                );
                fp = next_fp;
            }
            return;
        }
        let stack_range = MoveRange {
            old_start: stack_start,
            old_end: stack_end,
            new_start: stack_start,
        };
        for index in 0..self.stack_words() {
            let word = self
                .stack_get(index)
                .expect("live stack word is present")
                .tagged_word();
            match classify_stack_word(word, stack_range) {
                StackWord::Term(_) => {}
                StackWord::FramePtr(address) => {
                    panic!("frame pointer {address:#x} found on the live stack")
                }
            }
        }
    }
}

// Port of erts/emulator/beam/erl_gc.c (erts_garbage_collect_literals, root loop), OTP-29.1.1.
fn evacuate_literal(word: u64, source: Area, top: &mut HeapTop) -> Option<u64> {
    let address = (word & !7) as usize;
    match word & 3 {
        1 => {
            let car = load(address);
            if car == crate::THE_NON_VALUE {
                Some(load(address + 8))
            } else {
                source
                    .contains(address)
                    .then(|| move_cons(address, car, top))
            }
        }
        2 => {
            let header = load(address);
            if header & 3 != 0 {
                Some(header)
            } else {
                source
                    .contains(address)
                    .then(|| move_boxed(address, header, top).0)
            }
        }
        _ => None,
    }
}

// Port of erts/emulator/beam/erl_gc.c (sweep_literals_to_old_heap, sweep_literal_area), OTP-29.1.1.
fn sweep_literals(mut slot: usize, heap_end: Option<usize>, source: Area, top: &mut HeapTop) {
    while slot < heap_end.unwrap_or(top.at) {
        let word = load(slot);
        match word & 3 {
            1 | 2 => {
                if let Some(moved) = evacuate_literal(word, source, top) {
                    store(slot, moved);
                }
            }
            0 if !matches!(word & 63, ARITY | RECORD) => {
                if word == (4 << 6) | SUB_BITS
                    && let Some(moved) = evacuate_literal(load(slot + 32), source, top)
                {
                    store(slot + 32, moved);
                    sub_bits_update_moved(slot, moved);
                }
                slot += thing_arityval(word) * size_of::<u64>();
            }
            _ => {}
        }
        slot += size_of::<u64>();
    }
}

// Port of erts/emulator/beam/erl_gc.c (erts_garbage_collect_literals, MSO sweep), OTP-29.1.1.
fn retain_literal_off_heap_node(node: usize) {
    let owner = load(node + size_of::<u64>());
    match crate::heap::off_heap_node_kind(node) {
        crate::heap::OffHeapKind::BinRef => raw::retain_literal_bin_ref(node),
        crate::heap::OffHeapKind::Magic => {
            MagicBin::into_raw(MagicBin::thing_owner(owner, true));
        }
        crate::heap::OffHeapKind::Node => {
            Node::ref_raw(owner).into_raw();
        }
    }
}

/// Resolve one tagged pointer after a source fragment object was moved.
// Port of erts/emulator/beam/erl_gc.h:101-119 (`follow_moved`), OTP-29.1.1.
fn follow_moved_term(term: Term) -> Term {
    let word = term.word();
    let pointer = (word & !7) as usize;
    match word & 3 {
        1 if crate::raw::load(pointer) == Term::NON_VALUE.word() => {
            Term(crate::raw::load(pointer + 8))
        }
        2 => {
            let first = crate::raw::load(pointer);
            if first & 3 != 0 { Term(first) } else { term }
        }
        _ => term,
    }
}

/// Resolve pointers in copied words after every source fragment has forwarding words.
// Port of erts/emulator/beam/copy.c:2057-2110 (`erts_move_multi_frags`), OTP-29.1.1.
fn follow_moved_objects(base: *mut u64, words: usize) {
    let mut index = 0usize;
    while index < words {
        let slot = base.wrapping_add(index);
        let word = crate::raw::load(slot as usize);
        match word & 3 {
            1 | 2 => {
                let moved = follow_moved_term(Term(word));
                if moved.word() != word {
                    crate::raw::store(slot as usize, moved.word());
                }
                index += 1;
            }
            3 => index += 1,
            _ => {
                index += match word & 63 {
                    ARITY | RECORD => 1,
                    SUB_BITS => {
                        let orig = slot as usize + 32;
                        let moved = follow_moved_term(Term(load(orig))).word();
                        if moved != load(orig) {
                            store(orig, moved);
                            sub_bits_update_moved(slot as usize, moved);
                        }
                        1 + thing_arityval(word)
                    }
                    _ => 1 + thing_arityval(word),
                }
            }
        }
    }
}

// Port of erts/emulator/beam/erl_gc.c (erts_copy_one_frag) and copy.c (move_one_frag),
// OTP-29.1.1. The list is rebuilt from the copied headers in heap order.
fn message_off_heap_header(header: u64, address: usize) -> bool {
    match header & 63 {
        crate::REF => crate::is_magic_ref_thing_with_hdr(header, load(address + 8)),
        crate::BIN_REF | crate::EXTERNAL_PID | crate::EXTERNAL_PORT | crate::EXTERNAL_REF => true,
        _ => false,
    }
}

// Port of erts/emulator/beam/copy.c (move_one_frag), OTP-29.1.1.
fn move_one_frag(mut source: usize, words: usize, top: &mut HeapTop, off_heap: &mut usize) {
    let end = source + words * size_of::<u64>();
    while source < end {
        let header = load(source);
        if header & 3 == 0 {
            let dest = top.at;
            let (_, words) = move_boxed(source, header, top);
            if message_off_heap_header(header, dest) {
                store(dest + 16, *off_heap as u64);
                *off_heap = dest;
            }
            source += words * size_of::<u64>();
        } else {
            move_cons(source, header, top);
            source += 2 * size_of::<u64>();
        }
    }
    debug_assert_eq!(source, end);
}

#[derive(Clone, Copy)]
struct MoveRange {
    old_start: usize,
    old_end: usize,
    new_start: usize,
}

// Port of erts/emulator/beam/beam_file.c (beamfile_move_literals) and erl_gc.c
// (erts_copy_one_frag), OTP-29.1.1. The loader's fragments can contain references
// to earlier fragments, so offset the complete destination for each source interval.
pub(crate) fn move_literals<'a>(
    words: usize,
    fragments: impl Iterator<Item = (usize, usize)>,
    off_heap: &mut usize,
    roots: impl Iterator<Item = &'a mut Term>,
) -> crate::LiteralAreaOwner {
    let mut area = crate::LiteralAreaOwner::new(words);
    let (start, end) = area.range();
    let mut top = HeapTop { at: start, end };
    let mut destination_off_heap = 0;
    for (source, words) in fragments {
        move_one_frag(source, words, &mut top, &mut destination_off_heap);
    }
    *off_heap = 0;
    area.set_off_heap(destination_off_heap);
    debug_assert_eq!(top.at, end);
    follow_moved_objects(start as *mut u64, words);
    for root in roots {
        *root = follow_moved_term(*root);
    }
    area
}

/// Rebase a resized message fragment and the root that points into it.
// Port of erts/emulator/beam/erl_message.c (erts_resize_message_buffer), OTP-29.1.1.
pub(crate) fn offset_message_fragment(
    base: *mut u64,
    words: usize,
    old_start: usize,
    owners: &mut crate::heap::ErlOffHeap,
    root: &mut Term,
) {
    let new_start = base as usize;
    if new_start != old_start {
        let old_end = old_start + words * std::mem::size_of::<u64>();
        let range = MoveRange {
            old_start,
            old_end,
            new_start,
        };
        offset_off_heap_head(&mut owners.first, range);
        offset_heap(base, words, range);
        if let Some(word) = offset_word(root.word(), range) {
            *root = Term(word);
        }
    }
}

// Port of erts/emulator/beam/erl_gc.c:407 (erts_offset_off_heap) and
// erl_gc.c:3433 (offset_off_heap), OTP-29.1.1. The heap scan offsets the intrusive links.
fn offset_off_heap_head(head: &mut usize, range: MoveRange) {
    if *head >= range.old_start && *head < range.old_end {
        *head = rebase_address(*head, range);
    }
}

/// `setup_rootset(p, objv, nobj, &rootset)`: each root area of the process (`Roots`: the
/// vector `v` of `sz` words), in erts order, is passed to `area`, which rewrites its words in
/// place. The caller's word loop runs inside one area, as erts' `while (g_sz--)` inside the
/// loop over `rootset.roots`. `objv` is the caller's root array; `extra` holds the further
/// caller-owned roots that follow it.
// Port of erts/emulator/beam/erl_gc.c:2616-2789 (setup_rootset) and 1679-1720 (do_minor's
// root loop), OTP-29.1.1.
fn setup_rootset<'a>(
    abi: &mut crate::NativeAbi,
    objv: &mut GcRootSet<'a>,
    extra: &mut GcRootSet<'a>,
    mut area: impl FnMut(&mut [Term]),
) {
    // `roots[n].v = p->stop; roots[n].sz = STACK_START(p) - p->stop`.
    area(crate::raw::heap_words::stack_terms_mut(abi));
    if let Some(dictionary) = abi.dictionary.get_mut() {
        area(dictionary.buckets_mut());
    }
    objv.for_each_area_mut(&mut abi.def_arg_reg, &mut area);
    extra.for_each_area_mut(&mut abi.def_arg_reg, &mut area);
    for term in [
        &mut abi.seq_trace_token,
        &mut abi.group_leader,
        &mut abi.parent,
    ] {
        if term.is_pointer() {
            area(std::slice::from_mut(term));
        }
    }
    // fvalue holds the EXIT reason of a terminating process; raise/3 stores the stacktrace in
    // ftrace.
    for word in [&mut abi.exc.fvalue, &mut abi.ftrace] {
        let mut term = Term(*word);
        if term.is_pointer() {
            area(std::slice::from_mut(&mut term));
            *word = term.0;
        }
    }
    if let Some(refs) = raw::recv_marker_refs(abi.sig_qs.recv_mrk_blk) {
        area(refs);
    }
    // If a NIF or BIF has saved arguments, they need to be added.
    if let Some(argv) =
        crate::erl_nfunc_sched::erts_setup_nfunc_rootset(crate::erl_process_psd::erts_psd_get_mut(
            &mut abi.psd,
            crate::erl_process_psd::ERTS_PSD_NFUNC_TRAP_WRAPPER,
        ))
    {
        area(argv);
    }
    setup_rootset_mqueue(&abi.sig_qs, area);
}

/// The process fields of `offset_rootset`; the caller offsets the stack, `objv`, the signal
/// queues and the off-heap list itself.
// Port of erts/emulator/beam/erl_gc.c:3500-3540 (offset_rootset), OTP-29.1.1.
fn offset_rootset_fields(abi: &mut crate::NativeAbi, mut offset: impl FnMut(&mut Term)) {
    if let Some(dictionary) = abi.dictionary.get_mut() {
        dictionary.buckets_mut().iter_mut().for_each(&mut offset);
    }
    for word in [&mut abi.exc.fvalue, &mut abi.ftrace] {
        let mut term = Term(*word);
        offset(&mut term);
        *word = term.0;
    }
    offset(&mut abi.seq_trace_token);
    offset(&mut abi.group_leader);
    offset(&mut abi.parent);
    if let Some(refs) = raw::recv_marker_refs(abi.sig_qs.recv_mrk_blk) {
        refs.iter_mut().for_each(&mut offset);
    }
    if let Some(argv) =
        crate::erl_nfunc_sched::erts_setup_nfunc_rootset(crate::erl_process_psd::erts_psd_get_mut(
            &mut abi.psd,
            crate::erl_process_psd::ERTS_PSD_NFUNC_TRAP_WRAPPER,
        ))
    {
        argv.iter_mut().for_each(&mut offset);
    }
}

/// Whether the signal queues are part of the root set: the queue is not (yet) off heap.
// Port of erts/emulator/beam/erl_gc.c:2709-2710 and 3495 (setup_rootset, offset_mqueue),
// OTP-29.1.1.
#[inline(always)]
fn mqueue_in_rootset(qs: &ErtsSignalPrivQueues) -> bool {
    qs.flags
        & (ErtsSignalPrivQueues::FS_OFF_HEAP_MSGQ | ErtsSignalPrivQueues::FS_OFF_HEAP_MSGQ_CHNG)
        != ErtsSignalPrivQueues::FS_OFF_HEAP_MSGQ
}

/// The signal-queue roots of `setup_rootset`: `mp->m` of each internal message whose data is
/// not attached, and `&mp->m[2]` (`ERL_MESSAGE_FROM`, the info tuple) of a heap alternative-
/// action signal in the middle queue.
// Port of erts/emulator/beam/erl_gc.c:2709-2776 (setup_rootset), OTP-29.1.1.
fn setup_rootset_mqueue(qs: &ErtsSignalPrivQueues, mut area: impl FnMut(&mut [Term])) {
    if !mqueue_in_rootset(qs) {
        return;
    }
    erts_foreach_sig_privqs(qs, |mp| {
        if let Some((from, message)) = erts_msg_mut(mp) {
            // ERTS_SIG_IS_INTERNAL_MSG(mp) && !mp->data.attached
            if !message.is_external() && message.data.is_none() {
                area(std::slice::from_mut(&mut message.term));
                area(std::slice::from_mut(&mut message.token));
                area(std::slice::from_mut(from));
            }
        } else if let Some(from) = erts_heap_altact_from_mut(mp) {
            area(std::slice::from_mut(from));
        }
    });
}

/// Offset the pointers into the moved young heap held by the signal queues.
// Port of erts/emulator/beam/erl_gc.c:3454-3497 (offset_message, offset_mqueue), OTP-29.1.1.
fn offset_mqueue(qs: &ErtsSignalPrivQueues, range: MoveRange) {
    if !mqueue_in_rootset(qs) {
        return;
    }
    let offset = |term: &mut Term| {
        if let Some(moved) = offset_word(term.0, range) {
            term.0 = moved;
        }
    };
    erts_foreach_sig_privqs(qs, |mp| {
        if let Some((from, message)) = erts_msg_mut(mp) {
            if !message.is_external() {
                offset(&mut message.term);
                offset(&mut message.token);
            }
            offset(from);
        } else if let Some(from) = erts_heap_altact_from_mut(mp) {
            // The altact info tuple holds both the message and the token.
            offset(from);
        }
    });
}

// Port of erts/emulator/beam/erl_gc.c:3297 (`offset_heap`), OTP-29.1.1.
fn offset_word(word: u64, range: MoveRange) -> Option<u64> {
    let tag = word & 3;
    if tag != 1 && tag != 2 {
        return None;
    }
    let address = (word & !7) as usize;
    if address >= range.old_start && address < range.old_end {
        let updated = range.new_start + (address - range.old_start);
        Some((updated as u64) | (word & 7))
    } else {
        None
    }
}

// Port of erts/emulator/beam/erl_gc.c:3366-3400 (offset_stack), OTP-29.1.1.
#[inline]
fn classify_stack_word(word: u64, stack_range: MoveRange) -> StackWord {
    let address = word as usize;
    if crate::is_cp(word) && address >= stack_range.old_start && address < stack_range.old_end {
        return StackWord::FramePtr(address);
    }
    StackWord::Term(Term(word))
}

fn rebase_address(address: usize, range: MoveRange) -> usize {
    range.new_start + (address - range.old_start)
}

#[inline]
fn offset_frame_pointer(fp: *mut u64, stack_move: MoveRange) -> *mut u64 {
    if fp.is_null() {
        return fp;
    }
    let offset = stack_move.new_start.wrapping_sub(stack_move.old_start);
    (fp as usize).wrapping_add(offset) as *mut u64
}

/// Rewrite term pointers and intrusive off-heap links in the moved heap.
// Port of erts/emulator/beam/erl_gc.c:3297 (`offset_heap`), OTP-29.1.1.
fn offset_heap(base: *mut u64, mut words: usize, range: MoveRange) {
    let offs = (range.new_start as u64).wrapping_sub(range.old_start as u64);
    let area = Area {
        start: range.old_start,
        end: range.old_end,
    };
    let mut hp = base as usize;
    while words != 0 {
        words -= 1;
        let val = load(hp);
        match val & 3 {
            3 => {}
            0 => {
                if val & (63 & !crate::SHARED_SUBTAG) != ARITY && val & 63 != RECORD {
                    let arity = thing_arityval(val);
                    if message_off_heap_header(val, hp) {
                        let next = load(hp + 16);
                        if area.contains(next as usize) {
                            store(hp + 16, next.wrapping_add(offs));
                        }
                    } else if val & 63 == SUB_BITS {
                        let orig = load(hp + 32);
                        if area.contains((orig & !7) as usize) {
                            let moved = orig.wrapping_add(offs);
                            store(hp + 32, moved);
                            sub_bits_update_moved(hp, moved);
                        }
                    }
                    words -= arity;
                    hp += arity * 8;
                }
            }
            _ => {
                if area.contains((val & !7) as usize) {
                    store(hp, val.wrapping_add(offs));
                }
            }
        }
        hp += 8;
    }
}

// Port of erts/emulator/beam/erl_gc.c:3368-3400 (offset_stack), OTP-29.1.1.
fn offset_stack_slots(base: *mut u64, count: usize, heap_move: MoveRange, stack_move: MoveRange) {
    let rebase_fp = erts_frame_layout() == ErtsFrameLayout::FpRa
        && stack_move.new_start != stack_move.old_start;
    for index in 0..count {
        // SAFETY: `index` is inside the copied stack or root image.
        unsafe {
            let slot = base.add(index);
            let value = *slot;
            *slot = if rebase_fp {
                match classify_stack_word(value, stack_move) {
                    StackWord::Term(term) => offset_word(term.0, heap_move).unwrap_or(term.0),
                    StackWord::FramePtr(address) => rebase_address(address, stack_move) as u64,
                }
            } else {
                offset_word(value, heap_move).unwrap_or(value)
            };
        }
    }
}

/// Port of erl_gc.c:177-186 (`MAX_HEAP_SIZES`), OTP-29.1.1.
const HEAP_SIZE_COUNT: usize = if usize::BITS == 64 { 154 } else { 59 };

// Port of erts/emulator/beam/erl_gc.c (erts_init_gc), OTP-29.1.1.
const fn make_heap_sizes() -> ([usize; HEAP_SIZE_COUNT], usize) {
    let mut sizes = [0usize; HEAP_SIZE_COUNT];
    sizes[0] = 12;
    sizes[1] = 38;
    let mut index = 2;
    while index < 23 {
        sizes[index] = sizes[index - 1] + sizes[index - 2] + 1;
        index += 1;
    }
    let max_heap_size = if usize::BITS < 64 {
        usize::MAX / 4
    } else {
        (1usize << 53) / 8
    };
    while index < HEAP_SIZE_COUNT {
        let previous = sizes[index - 1];
        let next = previous + previous / 5;
        sizes[index] = next;
        if next > max_heap_size {
            // The search can read beyond num_heap_sizes through mid[1].
            return (sizes, index - 1);
        }
        index += 1;
    }
    (sizes, index)
}

/// Port of erl_gc.c:265-291 (`heap_sizes[]`), OTP-29.1.1: the same capped static table.
const HEAP_SIZES_DATA: ([usize; HEAP_SIZE_COUNT], usize) = make_heap_sizes();
static HEAP_SIZES: [usize; HEAP_SIZE_COUNT] = HEAP_SIZES_DATA.0;

/// Heap sizes exposed by `erts_heap_sizes`, bounded by `num_heap_sizes`.
pub fn heap_sizes() -> &'static [usize] {
    &HEAP_SIZES[..HEAP_SIZES_DATA.1]
}

/// Words of the initial heap of a spawned process whose arguments and reserved words need
/// `heap_need`, with `min_heap` the process's minimum heap size.
///
/// Port of erts/emulator/beam/erl_process.c:12587-12591 (erl_create_process), OTP-29.1.1.
pub fn spawned_heap_words(heap_need: usize, min_heap: usize) -> usize {
    if heap_need < min_heap {
        min_heap
    } else {
        erts_next_heap_size(heap_need, 0)
    }
}

/// Rounds a requested size through the process heap size table; `offset == 1` returns the next
/// larger size. A size past the table ends the node, as erts does.
///
/// Port of erts/emulator/beam/erl_gc.c:311-338 (`erts_next_heap_size`), OTP-29.1.1.
pub fn erts_next_heap_size(size: usize, offset: usize) -> usize {
    let sizes = &HEAP_SIZES;
    if size < sizes[0] {
        return sizes[0];
    }
    let mut low = 0;
    let mut high = HEAP_SIZES_DATA.1;
    while low < high {
        let mid = low + (high - low) / 2;
        let index = if size < sizes[mid] {
            high = mid;
            continue;
        } else if size == sizes[mid] {
            mid + offset
        } else if mid + 1 < sizes.len() && size < sizes[mid + 1] {
            mid + offset + 1
        } else {
            low = mid + 1;
            continue;
        };
        debug_assert!(mid + offset < HEAP_SIZES_DATA.1);
        if let Some(&next) = sizes.get(index) {
            return next;
        }
        break;
    }
    crate::erl_init::erts_exit(
        crate::erl_init::ExitMode::Error,
        &format!("No next heap size found: {size}, offset {offset}"),
    )
}

/// Rounds a heap minimum and applies the caller's erts minimum-size floor.
pub fn normalize_heap_minimum(minimum: usize, floor: usize) -> usize {
    erts_next_heap_size(minimum.max(floor), 0)
}

/// `erts_next_heap_size` raised to the process's `min_heap_size`.
///
/// Port of erl_gc.c:345-350 (`next_heap_size`), OTP-29.1.1.
fn next_heap_size(minimum: usize, offset: usize, min_heap_size: usize) -> usize {
    erts_next_heap_size(minimum, offset).max(min_heap_size)
}

// Port of erts/emulator/beam/erl_gc.c:2915-2958 (do_next_vheap_size), OTP-29.1.1.
fn next_vheap_size(used: u64, current: u64, minimum: u64) -> u64 {
    let mut size = current;
    if used / 3 > size / 4 {
        loop {
            let grown = ((size as f64) * 1.618) as u64;
            if grown < size {
                break;
            }
            size = grown;
            if used / 3 <= size / 4 {
                break;
            }
        }
    } else if used < size / 4 {
        size >>= 1;
    }
    size.max(minimum)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heap_offset_rebases_young_off_heap_links_and_keeps_old_tail() {
        use similar_asserts::assert_eq;

        arinsal_alloc::typed::configure(1, 0).unwrap();
        crate::init_global_literals();
        let mut heap = ProcessHeap::with_words(64);
        let mut roots = [crate::TermBuilder::new(&mut heap).binary(&[1; 100])];
        heap.collect(&mut roots, &mut [], 0);
        heap.collect(&mut roots, &mut [], 0);
        let old_bin = heap.abi.off_heap.first;
        assert!(old_bin >= heap.abi.old_heap as usize && old_bin < heap.abi.old_htop as usize);
        crate::TermBuilder::new(&mut heap).binary(&[2; 100]);
        let first = heap.abi.off_heap.first;
        crate::TermBuilder::new(&mut heap).binary(&[3; 100]);
        let second = heap.abi.off_heap.first;

        let words = heap.htop_index();
        let mut moved = vec![0; words];
        let old_start = heap.abi.heap as usize;
        let range = MoveRange {
            old_start,
            old_end: old_start + words * size_of::<u64>(),
            new_start: moved.as_mut_ptr() as usize,
        };
        copy_words(old_start, range.new_start, words);
        offset_heap(moved.as_mut_ptr(), words, range);
        let mut head = second;
        offset_off_heap_head(&mut head, range);

        assert_eq!(head, rebase_address(second, range));
        assert_eq!(load(head + 16) as usize, rebase_address(first, range));
        assert_eq!(load(rebase_address(first, range) + 16) as usize, old_bin);
        assert_eq!(load(old_bin + 16), 0);
    }

    #[test]
    fn next_heap_size_matches_erts_table_bisection() {
        let sizes = heap_sizes();
        let mut probes: Vec<usize> = (1..5000).collect();
        for &size in sizes {
            probes.extend([size - 1, size, size + 1]);
        }
        probes.extend([usize::MAX / 2, 1 << 40]);
        for target in probes {
            let index = sizes.partition_point(|&size| size < target);
            let expected = sizes.get(index).copied();
            assert_eq!(
                // Past the table erts_next_heap_size ends the node.
                expected.map(|_| next_heap_size(target, 0, 0)),
                expected,
                "target {target}"
            );
            let expected_offset = if target < sizes[0] {
                Some(sizes[0])
            } else {
                index
                    .checked_add(1)
                    .and_then(|next| sizes.get(next).copied())
            };
            assert_eq!(
                expected_offset.map(|_| next_heap_size(target, 1, 0)),
                expected_offset,
                "offset target {target}"
            );
        }
    }

    #[test]
    fn literal_area_scan_finds_raw_heap_references() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut heap = ProcessHeap::with_words(16);
        let mut literals = ProcessHeap::with_words(16);
        assert!(heap.alloc(1).is_some());
        let literal = crate::TermBuilder::new(&mut literals)
            .tuple(&[Term::NIL])
            .unwrap();
        assert!(heap.debug_write_heap_word(0, literal.bits()));

        assert!(heap.has_heap_reference(|term| term == literal));
        assert!(!heap.has_heap_reference(|_| false));
    }

    #[test]
    fn moving_a_message_fragment_chain_rebases_cross_fragment_terms() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut older = crate::message::NodeFragment::new_message_buffer(8);
        let inner = {
            let mut fragment = older.fragment_mut();
            crate::TermBuilder::new(&mut fragment).binary(&[0x5a; 100])
        };
        let mut newer = crate::message::NodeFragment::new_message_buffer(8);
        let outer = {
            let mut fragment = newer.fragment_mut();
            crate::TermBuilder::new(&mut fragment)
                .tuple(&[inner])
                .unwrap()
        };
        older.prepend(newer);
        similar_asserts::assert_eq!(older.fragment_areas().count(), 2);
        let expected = crate::to_owned(outer).unwrap();

        let mut heap = ProcessHeap::with_words(64);
        let mut refs = [outer];
        heap.move_message_heap(crate::message::MessageHeap::Node(older), &mut refs);

        similar_asserts::assert_eq!(heap.off_heap_count(), 1);
        similar_asserts::assert_eq!(crate::to_owned(refs[0]).unwrap(), expected);
    }

    #[test]
    fn fragment_pressure_tracks_allocated_and_adopted_fragment_words() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut heap = ProcessHeap::with_words(128);
        heap.gc_fragment(64);
        assert_eq!(heap.fragment_words(), 64);
        assert!(!heap.gc_desired());
        heap.gc_fragment(65);
        assert_eq!(heap.fragment_words(), 129);
        assert!(heap.gc_desired());

        let mut message_heap = crate::message::MessageHeapBlock::with_words(32);
        let _ = message_heap.alloc(7).unwrap();
        heap.link_message_buffer(message_heap.into_fragment());
        assert_eq!(heap.fragment_words(), 136);

        let mut dirty_shadow = heap.dirty_shadow_view();
        assert_eq!(dirty_shadow.htop_index(), heap.htop_index());
        dirty_shadow.set_htop_index(heap.htop_index() + 9);
        dirty_shadow.gc_fragment(5);
        heap.flush_dirty_shadow(&mut dirty_shadow);
        assert_eq!(heap.used_words(), 9);
        assert_eq!(heap.fragment_words(), 141);
    }

    #[test]
    fn list_that_fits_the_heap_lands_entirely_on_it() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut heap = ProcessHeap::with_words(64);
        crate::TermBuilder::new(&mut heap).string_to_list("12345");
        assert_eq!(heap.fragment_words(), 0);
        assert_eq!(heap.used_words(), 10);
    }

    #[test]
    fn adopted_message_fragment_exposes_only_the_words_below_its_heap_top() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        // The message heap block is not cleared; words above its heap top are not objects, so a
        // literal-area scan must not walk them (heap fragment `used_size`).
        let mut message_heap = crate::message::MessageHeapBlock::with_words(256);
        crate::TermBuilder::new(&mut message_heap)
            .tuple(&[Term::NIL, Term::NIL])
            .unwrap();
        let mut heap = ProcessHeap::with_words(64);
        heap.link_message_buffer(message_heap.into_fragment());
        assert_eq!(heap.fragment_count(), 1);
        assert_eq!(heap.mbufs().next().unwrap().1, 3);
        assert_eq!(heap.message_data_size(), 3);
    }

    #[test]
    fn minor_collection_keeps_empty_off_heap_lists() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut heap = ProcessHeap::with_words(128);
        heap.init_old_heap(128);

        heap.collect(&mut [], &mut [], 0);

        assert!(!heap.collection_is_major());
        similar_asserts::assert_eq!((heap.abi.off_heap.first, heap.abi.wrt_bins), (0, 0));
        similar_asserts::assert_eq!(heap.abi.off_heap.overhead, 0);
    }

    #[test]
    fn old_heap_capacity_failure_stays_a_minor_attempt_until_minor_collection() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut heap = ProcessHeap::with_words(512);
        heap.init_old_heap(100);
        heap.abi.old_htop = heap.abi.old_heap.wrapping_add(25);
        heap.set_high_water_index(80);

        assert!(!heap.collection_is_major());
        assert!(heap.minor_falls_back_to_major());

        heap_free(ErtsAlcType::OLD_HEAP, heap.take_old_heap());
        heap.init_old_heap(128);
        heap.abi.old_htop = heap.abi.old_heap.wrapping_add(25);
        assert!(!heap.minor_falls_back_to_major());

        heap.request_full_sweep();
        assert!(heap.collection_is_major());
        assert!(!heap.minor_falls_back_to_major());
    }
}

/// Word counts reported by `process_info(Pid, garbage_collection_info)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GcInfoWords {
    /// Old-generation block size.
    pub old_heap_block_size: usize,
    /// Young heap block size.
    pub heap_block_size: usize,
    /// Words held in heap fragments.
    pub mbuf_size: usize,
    /// Words below the high-water mark.
    pub recent_size: usize,
    /// Live stack words.
    pub stack_size: usize,
    /// Used old-generation words.
    pub old_heap_size: usize,
    /// Used young-heap words.
    pub heap_size: usize,
}

/// Heap size and proposed block sizes at one max-heap-size check.
// Port of the arguments at erl_gc.c:1454-1455 and :1903-1904 (`reached_max_heap_size`), OTP-29.1.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaxHeapCollectionCheck {
    /// Current and proposed heap capacity counted by `has_reached_max_heap_size`.
    pub total_heap_size: usize,
    /// Proposed young heap capacity added to `heap_block_size` in GC info.
    pub extra_heap_size: usize,
    /// Proposed old heap capacity added to `old_heap_block_size` in GC info.
    pub extra_old_heap_size: usize,
}
