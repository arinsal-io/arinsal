//! Port of `erts/emulator/beam/erl_gc.c` (`garbage_collect`, `minor_collection`, `do_minor`), OTP-29.1.1.
//! Per-process copying collection with a young heap and an old heap.
//!
//! The high-water mark is the young heap top after collection. At the next
//! minor collection, reachable objects below it move to the old heap, together with the
//! young objects only they reach (do_minor sweeps the tenured area last). A full
//! sweep copies both heaps into a new young heap. Stack frame pointers into the
//! current stack block are rebased; code pointers and CATCH words remain intact.

use crate::message::{erts_foreach_sig_privqs, erts_heap_altact_from_mut, erts_msg_mut};
use crate::raw::cons_run::{BLOCK, CellAreas, move_run};
use crate::raw::heap_frag::{ErlHeapFragment, HeapFrag, MbufList};
use crate::raw::heap_words::{heap_alloc, heap_free, heap_realloc, move_stack};
use crate::raw::{OffHeapHeader, OffHeapSlot, copy_words};
use crate::{
    ARITY, ErtsFrameLayout, ErtsSignalPrivQueues, FLOAT, HEAP_BITS, Header, HeapAlloc, MagicBin,
    NEG_BIG, Node, POS_BIG, ProcessHeap, RECORD, SUB_BITS, StackWord, Term, erts_frame_layout,
    s_reserved,
};
use arinsal_alloc::typed::ErtsAlcType;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Instant;

#[allow(unsafe_code)]
mod raw;
pub use raw::GcRootRange;
use raw::{
    HeapAddr, HeapTop, Rootset, SweptBinary, move_boxed, move_cons, offset_stack_slots,
    release_binary_ref, shrink_writable_binary,
};

/// Node-wide minimum heap size configured by `erl_start` and `system_flag/2`.
// Port of erts/emulator/beam/erl_init.c (H_MIN_SIZE), OTP-29.1.1.
pub static H_MIN_SIZE: AtomicI32 = AtomicI32::new(233);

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
    /// Whether the collection resized the young heap, which moves its words once more.
    pub resized: bool,
    /// Words reclaimed from the collected young generation, or both generations on a full sweep.
    pub words_reclaimed: u64,
    /// Time spent in collection, in nanoseconds.
    pub nanoseconds: u64,
    /// Reductions erts charges the process for the collection (`gc_cost`).
    pub reductions: i32,
}

/// What `garbage_collect` passes on to the minor and the major collection.
#[derive(Clone, Copy)]
pub struct GcArgs {
    /// The heap fragments in front of this one are live.
    pub live_hf_end: usize,
    /// The words of the young generation, an upper bound.
    pub ygen_usage: usize,
    /// The words of the binaries in [`Incoming`], zero otherwise.
    pub incoming_binaries: u64,
}

/// What a BIF is about to copy to the heap of a process that collects before the copy. The heaps are
/// sized and limited as if it were there already (docs/runtime/ets-collect-first.md).
#[derive(Clone, Copy, Default)]
pub struct Incoming {
    /// The words of the terms.
    pub words: usize,
    /// The words of the binaries that the terms refer to. They are in the overhead of the process
    /// during the collection.
    pub binaries: u64,
}

impl GcStats {
    /// The reductions of a collection that has also moved `incoming` words, which in OTP are in a
    /// heap fragment and which the caller copies to the heap after the collection. A minor
    /// collection counts what it tenured as well, and a resized heap adds its used words.
    // Port of erts/emulator/beam/erl_gc.c (`minor_collection`, `major_collection`)
    // `gc_cost(size_after, adjust_size)`, OTP-29.1.1.
    pub fn cost(&self, incoming: usize) -> i32 {
        let used = self.words_copied + incoming as u64;
        gc_cost(
            used + self.words_promoted,
            if self.resized { used } else { 0 },
        )
    }
}

/// Reductions charged for a collection that moved `moved_live_words` live words and, when the
/// young heap was resized, `resize_moved_words` more.
// Port of erts/emulator/beam/erl_gc.c, gc_cost, OTP-29.1.1.
pub fn gc_cost(moved_live_words: u64, resize_moved_words: u64) -> i32 {
    let reds = moved_live_words / 10 + resize_moved_words / 100;
    i32::try_from(reds.max(1)).unwrap_or(i32::MAX)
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
    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_alloc::raw::OwnedBinaryRef>,
    ) {
        HeapAlloc::link_bin_ref(self.0, bin_ref, writable, overhead_words, owner)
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
    fn add_bin_vheap(&mut self, words: u64) {
        HeapAlloc::add_bin_vheap(self.0, words)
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

    fn is_empty(self) -> bool {
        self.start == self.end
    }

    #[inline(always)]
    fn contains(self, address: usize) -> bool {
        address.wrapping_sub(self.start) < self.end.wrapping_sub(self.start)
    }
}

// Port of erts/emulator/beam/erl_bits.h:522-539 (erl_sub_bits_update_moved), OTP-29.1.1.
#[inline(always)]
fn sub_bits_update_moved(sub_bits: HeapAddr, orig: u64) {
    let bits = HeapAddr::from_addr(usize::try_from(orig & !7).unwrap());
    if bits.read() & 63 == HEAP_BITS {
        let base_flags = sub_bits.add(1);
        base_flags.write(bits.add(2).addr() as u64 | (base_flags.read() & 3));
    }
}

/// Release the reference every node of an off-heap list holds: a refc Binary behind a BinRef,
/// the owner of a magic reference or the node of an external thing.
// Port of erts/emulator/beam/erl_binary.h (`erts_bin_release`), OTP-29.1.1.
pub(crate) fn release_off_heap_chain(mut head: usize) {
    while head != 0 {
        let next = OffHeapHeader::at(head).next();
        release_off_heap_node(head);
        head = next;
    }
}

/// Release one off-heap list node that has not been forwarded.
pub(crate) fn release_off_heap_node(node: usize) {
    let header = OffHeapHeader::at(node);
    match crate::heap::off_heap_node_kind(node) {
        crate::heap::OffHeapKind::Magic => drop(MagicBin::thing_owner(header.opaque(), false)),
        crate::heap::OffHeapKind::Node => {
            // An unforwarded external thing's list entry owns its node reference
            // (erts_cleanup_offheap: erts_deref_node_entry).
            drop(Node::from_raw(header.external_node()))
        }
        crate::heap::OffHeapKind::BinRef => release_binary_ref(node),
    }
}

/// The young generation a collection copies out of, freed once the objects and the stack have
/// moved, as in `do_minor` and `major_collection`.
struct FromSpace {
    heap: *mut u64,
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

/// Of the cells the sweep copies right behind their references, every eighth goes to
/// [`Copier::move_cells`]: a long list gets there soon, and short lists rarely pay for the call.
const CELLS_BEHIND: u32 = 8;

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
    /// From-space whose cells all move to the top being swept, for [`Copier::move_cells`]: the
    /// young heap outside `mature` with the old heap of a full sweep, and for the sweep of the
    /// tenured area the whole young heap. Lists in heap fragments move cell by cell: what a BIF
    /// left in one, the collection after the BIF moves as a whole (`live_hf_end`).
    cells: [CellAreas; 2],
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
        orig: HeapAddr,
        n_htop: &mut HeapTop,
        old_htop: &mut HeapTop,
    ) {
        match gval & 3 {
            1 => {
                self.evacuate_list::<MATURE, INTO_OLD>(gval, orig, n_htop, old_htop);
            }
            2 => {
                self.evacuate_boxed::<MATURE, INTO_OLD>(gval, orig, n_htop, old_htop);
            }
            _ => {}
        }
    }

    /// Evacuate a cell. Returns whether it went to the swept space, right behind `orig`.
    // Port of erts/emulator/beam/erl_gc.c:1701-1711 (do_minor, TAG_PRIMARY_LIST), OTP-29.1.1.
    #[inline(always)]
    fn evacuate_list<const MATURE: bool, const INTO_OLD: bool>(
        &self,
        gval: u64,
        orig: HeapAddr,
        n_htop: &mut HeapTop,
        old_htop: &mut HeapTop,
    ) -> bool {
        let address = usize::try_from(gval - 1).unwrap();
        let source = HeapAddr::from_addr(address);
        let car = source.read();
        if car == crate::THE_NON_VALUE {
            orig.write(source.add(1).read());
        } else if MATURE && self.mature.contains(address) {
            move_cons(source, car, old_htop, orig);
        } else if self.in_young_gen(address) {
            let top = if INTO_OLD { old_htop } else { n_htop };
            move_cons(source, car, top, orig);
            return top.at.addr() == orig.add(3).addr();
        }
        false
    }

    // Port of erts/emulator/beam/erl_gc.c:1688-1699 (do_minor, TAG_PRIMARY_BOXED), OTP-29.1.1.
    #[inline(always)]
    fn evacuate_boxed<const MATURE: bool, const INTO_OLD: bool>(
        &self,
        gval: u64,
        orig: HeapAddr,
        n_htop: &mut HeapTop,
        old_htop: &mut HeapTop,
    ) -> bool {
        let address = usize::try_from(gval - 2).unwrap();
        let source = HeapAddr::from_addr(address);
        let header = source.read();
        if header & 3 != 0 {
            orig.write(header);
        } else if MATURE && self.mature.contains(address) {
            move_boxed(source, Header::from_bits(header), old_htop, orig);
        } else if self.in_young_gen(address) {
            let top = if INTO_OLD { old_htop } else { n_htop };
            move_boxed(source, Header::from_bits(header), top, orig);
        } else {
            return false;
        }
        true
    }

    /// Move the objects of `area` (a heap fragment) in address order to `n_htop`, up to the first
    /// one that refers to something outside of the area. The whole area is going to be moved as it
    /// lies, so references within it are set to the new place at once, and the sweep has nothing
    /// to do with these objects. Move markers are left behind. Returns the first object not moved.
    // Speed deviation from erts/emulator/beam/erl_gc.c (move_one_area), which leaves all
    // references to the sweep.
    fn move_closed_objects(n_htop: &mut HeapTop, area: Area) -> HeapAddr {
        let mut at = HeapAddr::from_addr(area.start);
        let distance = n_htop.at.addr().wrapping_sub(area.start) as u64;
        // The word in the new place, or `None` for a reference to something outside.
        let moved = |word: u64| {
            if word & 3 == 3 {
                Some(word)
            } else {
                area.contains(usize::try_from(word).unwrap())
                    .then(|| word.wrapping_add(distance))
            }
        };
        let mut dummy_ref = 0;
        let orig = HeapAddr::from_ptr(&mut dummy_ref);
        while at.addr() != area.end {
            debug_assert!(at.addr() < area.end);
            let val = at.read();
            if val & 3 != 0 {
                let (Some(car), Some(cdr)) = (moved(val), moved(at.add(1).read())) else {
                    break;
                };
                let to = n_htop.at;
                move_cons(at, car, n_htop, orig);
                to.add(1).write(cdr);
                at = at.add(2);
                continue;
            }
            let header = Header::from_bits(val);
            match val & 63 {
                ARITY => {
                    // Nothing is taken back when an element refers to something outside: the tuple
                    // has not moved then, and its place is written again.
                    let to = n_htop.at;
                    let words = 1 + header.header_arity();
                    debug_assert!(to.add(words).addr() <= n_htop.end.addr());
                    for i in 1..words {
                        let Some(element) = moved(at.add(i).read()) else {
                            return at;
                        };
                        to.add(i).write(element);
                    }
                    to.write(val);
                    at.write(to.addr() as u64 + 2);
                    n_htop.at = to.add(words);
                    at = at.add(words);
                }
                FLOAT | HEAP_BITS | POS_BIG | NEG_BIG => at = move_boxed(at, header, n_htop, orig),
                _ => break,
            }
        }
        at
    }

    /// Move every object of the area `at..end` (a heap fragment) to `n_htop` in address order and
    /// leave move markers behind.
    // Port of erts/emulator/beam/erl_gc.c:2459 (`move_one_area`), OTP-29.1.1.
    fn move_one_area(mut n_htop: HeapTop, mut at: HeapAddr, end: usize) -> HeapTop {
        let mut dummy_ref = 0;
        let orig = HeapAddr::from_ptr(&mut dummy_ref);
        // The area is a live fragment holding complete objects (`used_size`); the destination
        // was sized for all fragment words before the copy and does not overlap it.
        while at.addr() != end {
            debug_assert!(at.addr() < end);
            let val = at.read();
            if val & 3 == 0 {
                at = move_boxed(at, Header::from_bits(val), &mut n_htop, orig);
            } else {
                move_cons(at, val, &mut n_htop, orig);
                at = at.add(2);
            }
        }
        n_htop
    }

    /// Move the fragments of `mbuf` in front of `live_hf_end`, which are completely live, to
    /// `n_htop` by a linear walk, garbage included. Also returns the first moved object the sweep
    /// has to look at.
    // Port of erts/emulator/beam/erl_gc.c:2489 (`collect_live_heap_frags`), OTP-29.1.1.
    fn collect_live_heap_frags(
        mbuf: &MbufList,
        live_hf_end: *mut ErlHeapFragment,
        mut n_htop: HeapTop,
    ) -> (HeapTop, HeapAddr) {
        let mut unswept = n_htop.at;
        let mut qb = mbuf.as_ptr();
        while qb != live_hf_end {
            let frag = HeapFrag::from_ptr(qb).expect("live_hf_end is on the mbuf list");
            let mut start = HeapAddr::from_ptr(frag.mem());
            let end = start.add(frag.used_size()).addr();
            if unswept.addr() == n_htop.at.addr() {
                let area = Area {
                    start: start.addr(),
                    end,
                };
                start = Self::move_closed_objects(&mut n_htop, area);
                unswept = n_htop.at;
            }
            n_htop = Self::move_one_area(n_htop, start, end);
            qb = frag.next();
        }
        (n_htop, unswept)
    }

    /// The objects in front of `unswept`, which the sweep leaves out, refer to nothing but the
    /// fragments moved to `start..top`.
    #[cfg(debug_assertions)]
    fn check_closed(start: HeapAddr, unswept: HeapAddr, top: HeapAddr) {
        let moved = Area {
            start: start.addr(),
            end: top.addr(),
        };
        let mut at = start;
        while at.addr() < unswept.addr() {
            let word = at.read();
            match word & 3 {
                0 if word & 63 != ARITY => at = at.add(Header::from_bits(word).header_arity()),
                1 | 2 => assert!(
                    moved.contains(usize::try_from(word).unwrap()),
                    "unswept reference {word:#x} at {:#x}, moved to {:#x}..{:#x}",
                    at.addr(),
                    moved.start,
                    moved.end,
                ),
                _ => {}
            }
            at = at.add(1);
        }
        assert_eq!(at.addr(), unswept.addr());
    }

    /// Sweep the objects copied to `n_htop` (or, with `INTO_OLD`, to `old_htop`) from
    /// `n_hp` until the scan catches up with the top.
    // Port of erts/emulator/beam/erl_gc.c:1728-1813 (do_minor sweep) and
    // erl_gc.c:2281 (sweep), OTP-29.1.1. Inlined where the areas are known to be empty in a full
    // sweep, so that the loop does not test them.
    #[inline(always)]
    fn sweep<const MATURE: bool, const INTO_OLD: bool>(&mut self, start: usize) {
        let mut n_htop = self.n_htop;
        let mut old_htop = self.old_htop;
        let mut n_hp = HeapAddr::from_addr(start);
        let mut cells_behind = 0u32;
        while n_hp.addr()
            != if INTO_OLD {
                old_htop.at.addr()
            } else {
                n_htop.at.addr()
            }
        {
            debug_assert!(
                n_hp.addr()
                    < if INTO_OLD {
                        old_htop.at.addr()
                    } else {
                        n_htop.at.addr()
                    }
            );
            let gval = n_hp.read();
            // Split primary_tag(gval) on bit 0 then bit 1: direct branches (no jump table)
            // matching erts's switch lowering, with IMMED1 (0b11) and LIST (0b01) on bit 0 = 1.
            if gval & 1 != 0 {
                if gval & 2 == 0 {
                    let behind = self.evacuate_list::<MATURE, INTO_OLD>(
                        gval,
                        n_hp,
                        &mut n_htop,
                        &mut old_htop,
                    );
                    #[cfg(debug_assertions)]
                    self.verify_swept_term(Term(n_hp.read()));
                    if behind {
                        // In a longer list whose heads need no scan every cell gets here.
                        cells_behind += 1;
                        if cells_behind.is_multiple_of(CELLS_BEHIND) && n_hp.add(1).read() & 3 == 3
                        {
                            let top = if INTO_OLD { old_htop } else { n_htop };
                            let (at, end) = self.move_cells::<MATURE, INTO_OLD>(n_hp.add(2), top);
                            if INTO_OLD {
                                old_htop.at = end;
                            } else {
                                n_htop.at = end;
                            }
                            n_hp = at;
                            continue;
                        }
                    }
                }
            } else if gval & 2 != 0 {
                self.evacuate_boxed::<MATURE, INTO_OLD>(gval, n_hp, &mut n_htop, &mut old_htop);
                #[cfg(debug_assertions)]
                self.verify_swept_term(Term(n_hp.read()));
            } else if gval & (63 & !crate::SHARED_SUBTAG) != ARITY && gval & 63 != RECORD {
                if gval == (4 << 6) | SUB_BITS {
                    let orig = n_hp.add(4);
                    if self.evacuate_boxed::<MATURE, INTO_OLD>(
                        orig.read(),
                        orig,
                        &mut n_htop,
                        &mut old_htop,
                    ) {
                        sub_bits_update_moved(n_hp, orig.read());
                    }
                    #[cfg(debug_assertions)]
                    self.verify_swept_term(Term(orig.read()));
                }
                n_hp = n_hp.add(Header::from_bits(gval).header_arity());
            }
            n_hp = n_hp.add(1);
        }
        self.n_htop = n_htop;
        self.old_htop = old_htop;
    }

    /// Move cells of the list whose reference `at` is the last word below `top`. The first cell
    /// goes right behind it, so while heads need no scan the sweep would copy the following
    /// cells there one after another; they are moved in one loop instead, whole blocks at a time
    /// when they are adjacent. Object order and forwarding cells are those of the cell-by-cell
    /// sweep, which goes on at the returned word with the returned top: at the head of the last
    /// cell when it needs a scan, else at the reference to the first term not moved.
    // Speed deviation from erts/emulator/beam/erl_gc.c (do_minor and sweep), which returns to
    // the scan pointer after every cell. A call by value: the sweep keeps its own few variables
    // in registers.
    #[inline(never)]
    fn move_cells<const MATURE: bool, const INTO_OLD: bool>(
        &self,
        mut at: HeapAddr,
        mut top: HeapTop,
    ) -> (HeapAddr, HeapAddr) {
        // Cells left before the next look for a block: a failed one means the run breaks within it.
        let mut singles = 1;
        let mut gval = at.read();
        while gval & 3 == 1 {
            let address = usize::try_from(gval - 1).unwrap();
            let source = HeapAddr::from_addr(address);
            let car = source.read();
            if car == crate::THE_NON_VALUE
                || MATURE && self.mature.contains(address)
                || !self.in_young_gen(address)
            {
                break;
            }
            let cell = top.at;
            move_cons(source, car, &mut top, at);
            if car & 3 != 3 {
                return (cell, top.at);
            }
            at = cell.add(1);
            let mut next = at.read();
            singles -= 1;
            if singles == 0 {
                singles = BLOCK;
                if next & 3 == 1 {
                    let cells = &self.cells[usize::from(INTO_OLD)];
                    let (list, end) = move_run(cells, gval, next, top.at.addr() as u64);
                    let end = HeapAddr::from_ptr(end as *mut u64);
                    if end.addr() != top.at.addr() {
                        at.write(top.at.addr() as u64 + 1);
                        top.at = end;
                        debug_assert!(end.addr() <= top.end.addr());
                        at = HeapAddr::from_addr(end.addr() - 8);
                        at.write(list);
                        next = list;
                    }
                }
            }
            gval = next;
        }
        (at, top.at)
    }

    #[cfg(debug_assertions)]
    fn verify_swept_term(&self, term: Term) {
        let young = self.n_heap..self.n_htop.end.addr();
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
    /// `incoming_binaries` words of the overhead are not on the lists yet and are live.
    // Port of erts/emulator/beam/erl_gc.c:2996-3289 (sweep_off_heap), OTP-29.1.1.
    fn sweep_off_heap(&mut self, to: &mut ProcessHeap, incoming_binaries: u64) {
        use crate::bits::{BINARY_FLAG_ACTIVE_WRITER, BINARY_FLAG_WRITABLE};
        let mut bin_vheap = incoming_binaries;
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
        let first = OffHeapSlot::head(&mut to.abi.off_heap.first);
        let mut prev = first;
        let mut ptr = first.get();
        // The first part of the list resides on the (old) new heap: keep if moved, else deref.
        while ptr != 0 {
            let thing = OffHeapHeader::at(ptr).thing_word();
            if thing & 3 == 2 {
                debug_assert!(!oheap.contains(ptr));
                ptr = usize::try_from(thing & !3).unwrap();
                prev.set(ptr);
                let overhead = off_heap_node_overhead_words(ptr);
                if oheap.contains(ptr) {
                    to.abi.bin_old_vheap += overhead;
                } else {
                    bin_vheap += overhead;
                }
                prev = OffHeapHeader::at(ptr).next_slot();
                ptr = prev.get();
            } else if oheap.contains(ptr) {
                // The rest of the list resides on the old heap and needs no attention
                // during a minor gc.
                break;
            } else {
                release_off_heap_node(ptr);
                ptr = OffHeapHeader::at(ptr).next();
                prev.set(ptr);
            }
        }
        let mut insert_old_here = prev;

        // Writable binaries may reside on the old heap, so the whole wrt_bins list is
        // traversed even during a minor gc.
        let mut shrink_nactive = 0usize;
        let mut shrink_ncandidates = 0usize;
        let mut shrink_unresolved_end = 0usize;
        let wrt_bins = OffHeapSlot::head(&mut to.abi.wrt_bins);
        let mut prev = wrt_bins;
        let mut br = wrt_bins.get();
        while br != 0 {
            let from_ref = OffHeapHeader::at(br);
            let refc_binary = SweptBinary::from_ref(from_ref);
            let thing = from_ref.thing_word();
            let on_old_heap;
            if thing & 3 == 2 {
                debug_assert!(!oheap.contains(br));
                br = usize::try_from(thing & !3).unwrap();
                prev.set(br);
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
                    br = from_ref.next();
                    prev.set(br);
                    continue;
                }
            }
            let flags = refc_binary.flags();
            if flags != 0 {
                debug_assert!(flags & BINARY_FLAG_WRITABLE != 0);
                // With one or more active writers, every writable binary without one shrinks
                // to its apparent size; with none, all shrink but keep a margin that depends
                // on their number. Candidates before the first active writer or before more
                // than ERTS_INACT_WR_PB_LEAVE_LIMIT candidates are resolved after the walk.
                if flags & BINARY_FLAG_ACTIVE_WRITER != 0 {
                    refc_binary.clear_active_writer(flags);
                    shrink_nactive += 1;
                    if shrink_unresolved_end == 0 {
                        shrink_unresolved_end = br;
                    }
                } else {
                    // Allocators are 8-byte aligned: shrinking by less has no real effect.
                    if refc_binary.can_shrink() {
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
                prev = OffHeapHeader::at(br).next_slot();
                br = prev.get();
            } else {
                // Emasculated: move to the regular off-heap list.
                let br_next = OffHeapHeader::at(br).next_slot();
                let next = br_next.get();
                if on_old_heap {
                    br_next.set(insert_old_here.get());
                    insert_old_here.set(br);
                } else {
                    br_next.set(first.get());
                    first.set(br);
                    if insert_old_here == first {
                        insert_old_here = br_next;
                    }
                }
                br = next;
                prev.set(next);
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
            let mut br = wrt_bins.get();
            while br != shrink_unresolved_end {
                shrink_writable_binary(br, leave_unused);
                br = OffHeapHeader::at(br).next();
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

/// The virtual binary heap words an off-heap list node of the new heap charges: `orig_size`
/// of its binary or magic binary in words, nothing for an external thing.
// Port of erts/emulator/beam/erl_gc.c (sweep_off_heap: `overhead / sizeof(Eterm)`), OTP-29.1.1.
fn off_heap_node_overhead_words(node: usize) -> u64 {
    let header = OffHeapHeader::at(node);
    match crate::heap::off_heap_node_kind(node) {
        crate::heap::OffHeapKind::Node => 0,
        crate::heap::OffHeapKind::Magic => {
            // SAFETY: the list entry owns the counted reference the thing's pointer word names.
            let owner = std::mem::ManuallyDrop::new(MagicBin::thing_owner(header.opaque(), false));
            owner.orig_size() as u64 / 8
        }
        // A refc BinRef's word one is its live Binary header; word three is orig_size.
        crate::heap::OffHeapKind::BinRef => header.bin_ref_capacity() / 8,
    }
}

impl ProcessHeap {
    /// Move the retiring literal interval into the old generation after a major collection.
    // Port of erts/emulator/beam/erl_gc.c (erts_garbage_collect_literals), OTP-29.1.1.
    pub fn garbage_collect_literals(
        &mut self,
        literal_area: &crate::ErtsLiteralArea,
        old_words: usize,
        mut objv: GcRootRange<'_>,
    ) {
        assert!(self.abi.old_heap.is_null());
        self.init_old_heap(old_words);
        self.abi.uniq_map = 0;

        let literal_words = literal_area.used_words();
        let (old_start, old_end) = literal_area.range();
        let mut temporary = arinsal_alloc::typed::AllocBlock::new(ErtsAlcType::TMP, literal_words);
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
        for term in crate::raw::heap_words::stack_terms_mut(&mut self.abi) {
            if let Some(word) = offset_word(term.word(), range) {
                *term = Term(word);
            }
        }
        let mut offset_root = |term: &mut Term| {
            if let Some(word) = offset_word(term.word(), range) {
                *term = Term(word);
            }
        };
        for term in objv.terms_mut(&mut self.abi.def_arg_reg) {
            offset_root(term);
        }
        offset_rootset_fields(&mut self.abi, &mut offset_root);
        offset_mqueue(&self.abi.sig_qs, range);
        offset_off_heap_head(&mut self.abi.off_heap.first, range);
        let mut literal_off_heap = literal_area.off_heap();
        offset_off_heap_head(&mut literal_off_heap, range);

        let old_heap = self.abi.old_heap as usize;
        let mut top = HeapTop {
            at: HeapAddr::from_ptr(self.abi.old_heap),
            end: HeapAddr::from_ptr(self.abi.old_hend),
        };
        // erl_gc.c:1256 (erts_garbage_collect_literals: `setup_rootset(p, p->arg_reg,
        // p->arity, &rootset)`).
        let mut rootset = setup_rootset(&mut self.abi, std::slice::from_mut(&mut objv));
        rootset.walk(|term| {
            evacuate_literal(
                term.word(),
                HeapAddr::from_ptr(&mut term.0),
                source,
                &mut top,
            );
        });
        drop(rootset);

        sweep_literals(
            self.abi.heap as usize,
            Some(self.abi.htop as usize),
            source,
            &mut top,
        );
        sweep_literals(old_heap, None, source, &mut top);
        self.abi.old_htop = top.at.as_ptr();

        if literal_off_heap != 0 {
            let mut last = 0;
            let mut node = self.abi.off_heap.first;
            while node != 0 {
                last = node;
                node = OffHeapHeader::at(node).next();
            }
            while literal_off_heap != 0 {
                let literal = OffHeapHeader::at(literal_off_heap);
                let header = literal.thing_word();
                if header & 3 != 0 {
                    let moved = usize::try_from(header & !7).unwrap();
                    retain_literal_off_heap_node(moved);
                    if last == 0 {
                        self.abi.off_heap.first = moved;
                    } else {
                        OffHeapHeader::at(last).set_next(moved);
                    }
                    last = moved;
                }
                literal_off_heap = literal.next();
            }
            if last != 0 {
                OffHeapHeader::at(last).set_next(0);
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
            let object = HeapAddr::from_ptr(base.cast_mut()).add(index);
            let word = object.read();
            if word & 3 == 1 || word & 3 == 2 {
                let term = Term(word);
                if is_area_pointer(term) {
                    return true;
                }
            }
            // Port of beam_bif_load.c (any_heap_refs): thing_arityval skips only the raw
            // prefix. The following words of a map or fun can themselves reference literals.
            if heap_objects
                && word & 3 == 0
                && word & (63 & !crate::SHARED_SUBTAG) != ARITY
                && word & 63 != RECORD
            {
                if word == (4 << 6) | SUB_BITS && is_area_pointer(Term(object.add(4).read())) {
                    return true;
                }
                index += Header::from_bits(word).header_arity();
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
        crate::raw::write_heap_filler(ptr, words);
    }

    /// Whether a pointer belongs to this process's initialized heap storage.
    pub fn owns_term(&self, term: Term) -> bool {
        if !term.is_pointer() {
            return false;
        }
        let address = usize::try_from(term.bits() & !7).unwrap();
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
        let heap = HeapAddr::from_ptr(self.abi.abandoned_heap);
        let start = heap.addr();
        let used = if self.has_flag(crate::pflags::F_ABANDONED_HEAP_USE) {
            usize::try_from(heap.add(self.abi.heap_sz - 1).read()).unwrap()
        } else {
            self.abi.heap_sz
        };
        let high_water = usize::try_from(HeapAddr::from_ptr(self.abi.hend).read()).unwrap();
        let high_water = (high_water - start) / size_of::<u64>();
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
        let next_hend = next_heap.wrapping_add(words);
        let orig_heap = self.abi.heap;
        let orig_hend = self.abi.hend;
        let orig_htop = self.abi.htop;
        self.copy_erlang_stack(next_hend.wrapping_sub(stack));
        let already_abandoned = self.has_abandoned_heap();
        let saved_high_water = if already_abandoned {
            HeapAddr::from_ptr(orig_hend).read()
        } else {
            self.abi.high_water as u64
        };
        HeapAddr::from_ptr(next_hend).write(saved_high_water);
        self.abi.heap = next_heap;
        self.abi.htop = next_heap;
        self.abi.hend = next_hend;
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
                crate::raw::write_heap_filler(orig_htop, hole);
                if hole > 1 {
                    HeapAddr::from_ptr(orig_hend.wrapping_sub(1)).write(used as u64);
                    self.set_flag(crate::pflags::F_ABANDONED_HEAP_USE, true);
                }
            }
            self.abi.abandoned_heap = orig_heap;
        }
        // Port of erl_gc.c:578-581: the high-water mark points into the current heap.
        self.abi.high_water = next_heap;
        self.abi.uniq_map = 0;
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
        let address = usize::try_from(term.0 & !7).unwrap();
        self.abi.old_heap as usize <= address && address < self.abi.old_htop as usize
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
        (index < self.stack_words())
            .then(|| Term(HeapAddr::from_ptr(self.abi.stop).add(index).read()))
    }

    /// Replace a live stack word.
    pub fn stack_set(&mut self, index: usize, value: Term) -> bool {
        if index < self.stack_words() {
            HeapAddr::from_ptr(self.abi.stop)
                .add(index)
                .write(value.word());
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
        let ygen_usage = self.young_gen_usage();
        self.collect_with_root_slots(
            &mut [roots, GcRootRange::from_slice(extra)],
            min_free,
            GcArgs {
                live_hf_end,
                ygen_usage,
                incoming_binaries: 0,
            },
        )
    }

    /// Collect using roots that remain in their owning structures while they are rewritten.
    /// The private signal queues (`sig_qs`) are roots as erl_gc.c setup_rootset makes them;
    /// with `FS_ON_HEAP_MSGQ` their attached data moves onto the heap after the copy
    /// (erl_gc.c:1500-1501, 1947-1948). `gc_args` has arguments of `garbage_collect`: `live_hf_end` is
    /// `ERTS_INVALID_HFRAG_PTR` unless a BIF epilogue collects, and `ygen_usage` is
    /// `young_gen_usage` (with the attached data of an on-heap message queue) as
    /// `garbage_collect` took it when it started, before any `trace_gc`.
    ///
    /// The collection type is chosen as `garbage_collect` chooses it, without its scheduler
    /// parts (dirty delay, tracing): a minor collection unless a full sweep is due, and a major
    /// one when the minor collection finds no room.
    // Port of erts/emulator/beam/erl_gc.c:827-860 (garbage_collect), OTP-29.1.1.
    pub fn collect_with_root_slots(
        &mut self,
        objv: &mut [GcRootRange<'_>],
        min_free: usize,
        gc_args: GcArgs,
    ) -> GcStats {
        if !self.collection_is_major() {
            if let Some(stats) = self.minor_collection(objv, min_free, gc_args) {
                return stats;
            }
            self.request_full_sweep();
        }
        self.major_collection(objv, min_free, gc_args)
    }

    /// `minor_collection`: allocates the old heap if there is none and the young heap has a
    /// mature region, then tenures the mature region into it. Returns `None` (erts `-1`) when
    /// the old heap has no room for the mature region or its binary vheap is full: the caller
    /// continues with a major collection. The max heap size check stays with the caller.
    /// `gc_args` is as for [`ProcessHeap::collect_with_root_slots`].
    // Port of erts/emulator/beam/erl_gc.c:1398-1577 (minor_collection), OTP-29.1.1.
    pub fn minor_collection(
        &mut self,
        objv: &mut [GcRootRange<'_>],
        need: usize,
        gc_args: GcArgs,
    ) -> Option<GcStats> {
        let mature_size = self.mature_words();
        // erl_gc.c:1461-1477: `erts_next_heap_size(size_before, 1)`, one table step beyond the
        // young usage, which reduces the number of full sweeps.
        if self.abi.old_heap.is_null() && mature_size != 0 {
            self.init_old_heap(erts_next_heap_size(gc_args.ygen_usage, 1));
        }
        // erl_gc.c:1483-1485.
        if !self.abi.old_heap.is_null()
            && mature_size <= self.old_heap_words() - self.old_used_words()
            && self.abi.bin_old_vheap_sz > self.abi.bin_old_vheap
        {
            let move_msgs = self.abi.sig_qs.flags & ErtsSignalPrivQueues::FS_ON_HEAP_MSGQ != 0;
            return Some(self.collect_roots(objv, need, move_msgs, gc_args, false));
        }
        None
    }

    /// `major_collection`: a full sweep that copies the young and old generations into a new
    /// young heap. The max heap size check stays with the caller.
    // Port of erts/emulator/beam/erl_gc.c:1855-1990 (major_collection), OTP-29.1.1.
    pub fn major_collection(
        &mut self,
        objv: &mut [GcRootRange<'_>],
        need: usize,
        gc_args: GcArgs,
    ) -> GcStats {
        let move_msgs = self.abi.sig_qs.flags & ErtsSignalPrivQueues::FS_ON_HEAP_MSGQ != 0;
        self.collect_roots(objv, need, move_msgs, gc_args, true)
    }

    /// The objects a minor collection tenures: those below the high-water mark of the abandoned
    /// heap if there is one, else of the young heap.
    // Port of erts/emulator/beam/erl_gc.c:1402-1427 (minor_collection), OTP-29.1.1.
    fn mature_area(&self) -> Area {
        let (start, words) = self
            .abandoned_heap()
            .map_or((self.abi.heap as usize, self.high_water_index()), |heap| {
                (heap.start, heap.high_water)
            });
        Area {
            start,
            end: start + words * size_of::<u64>(),
        }
    }

    /// The used part of the old heap.
    fn old_area(&self) -> Area {
        Area {
            start: self.abi.old_heap as usize,
            end: self.abi.old_htop as usize,
        }
    }

    /// The owned fragment areas in address order while `mbuf` is collected, for
    /// [`Copier::check_owned`].
    #[cfg(debug_assertions)]
    fn fragment_ranges(&self, mbuf: &MbufList) -> Vec<(usize, usize)> {
        let mut ranges = mbuf
            .iter()
            .map(|bp| (bp.mem() as usize, bp.used_size()))
            .chain(self.abandoned_heap().map(|heap| (heap.start, heap.used)))
            .map(|(start, used)| (start, start + used * size_of::<u64>()))
            .collect::<Vec<_>>();
        crate::message::saved_message_fragments(self.abi.msg_frag, |words| {
            let start = words.as_ptr() as usize;
            ranges.push((start, start + std::mem::size_of_val(words)));
            false
        });
        ranges.sort_unstable_by_key(|&(start, _)| start);
        ranges
    }

    /// Words of the heap a collection copies to: `size_before` words may survive, and a minor
    /// collection leaves room for `need` more. The heap is adjusted after the copy.
    // Port of erts/emulator/beam/erl_gc.c:1492-1493 (minor_collection) and 1879-1890
    // (major_collection), OTP-29.1.1.
    fn new_heap_size(&self, size_before: usize, need: usize, major: bool) -> usize {
        let reserved = s_reserved();
        let new_sz = self.stack_words().saturating_add(if major {
            size_before.saturating_add(reserved)
        } else {
            size_before.max(need.saturating_add(reserved))
        });
        let size = next_heap_size(new_sz, 0, self.abi.min_heap_size);
        if major && self.has_flag(crate::pflags::F_HEAP_GROW) && size == self.heap_size_words() {
            next_heap_size(size, 1, self.abi.min_heap_size)
        } else {
            size
        }
    }

    /// Copy the stack, whose roots already point to their destinations, to `to_stop`. Only
    /// frame pointers need rebasing.
    // Port of erts/emulator/beam/erl_gc.c:1576-1637 (copy_erlang_stack), OTP-29.1.1.
    fn copy_erlang_stack(&mut self, to_stop: *mut u64) {
        let stack = self.stack_words();
        if erts_frame_layout() == ErtsFrameLayout::Ra {
            copy_words(self.abi.stop as usize, to_stop as usize, stack);
        } else {
            let stack_move = MoveRange {
                old_start: self.abi.stop as usize,
                old_end: self.abi.hend as usize,
                new_start: to_stop as usize,
            };
            for i in 0..stack {
                let slot = HeapAddr::from_ptr(self.abi.stop).add(i);
                let val = slot.read();
                let address = usize::try_from(val).unwrap();
                let is_frame_pointer =
                    crate::is_cp(val) && slot.addr() < address && address < stack_move.old_end;
                HeapAddr::from_ptr(to_stop)
                    .add(i)
                    .write(if is_frame_pointer {
                        rebase_address(address, stack_move) as u64
                    } else {
                        val
                    });
            }
            self.abi
                .set_frame_pointer(offset_frame_pointer(self.abi.frame_pointer(), stack_move));
        }
        self.abi.stop = to_stop;
    }

    /// Move message data to the heap after the copy and before the resize, and size the binary
    /// virtual heap for the binaries it brings.
    // Port of erts/emulator/beam/erl_gc.c:203-217 (move_msgs_to_heap), OTP-29.1.1.
    fn move_msgs_to_heap(&mut self) {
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

    /// Copy the live objects and the stack of `from` to `to`, or to the old heap those a minor
    /// collection tenures. Returns the new heap top and the words tenured. One copy of the code
    /// for each kind of collection, as in erts.
    // Port of erts/emulator/beam/erl_gc.c:1638-1850 (do_minor) and 1963-2065 (full_sweep_heaps),
    // OTP-29.1.1.
    fn copy_live_data<const MAJOR: bool>(
        &mut self,
        from: &mut FromSpace,
        to: HeapTop,
        objv: &mut [GcRootRange<'_>],
        live_hf_end: Option<*mut ErlHeapFragment>,
        incoming_binaries: u64,
    ) -> (*mut u64, usize) {
        let (mature, old) = if MAJOR {
            (Area::EMPTY, Area::EMPTY)
        } else {
            (self.mature_area(), self.old_area())
        };
        let young_start = from.heap as usize;
        #[cfg(debug_assertions)]
        let young = Area {
            start: young_start,
            end: self.abi.htop as usize,
        };
        #[cfg(debug_assertions)]
        let fragment_ranges = self.fragment_ranges(&from.mbuf);
        #[cfg(debug_assertions)]
        let n_heap = to.at.addr();
        let (tenured_from, old_end) = if MAJOR {
            (0, 0)
        } else {
            (self.abi.old_htop as usize, self.abi.old_hend as usize)
        };
        let young_end = self.abi.htop as u64;
        let from_old = if MAJOR {
            (self.abi.old_heap as u64, self.abi.old_htop as u64)
        } else {
            (0, 0)
        };
        let young_from = if mature.start == young_start {
            mature.end
        } else {
            young_start
        };
        let mut copier = Copier {
            cells: [
                CellAreas::from_space((young_from as u64, young_end), from_old),
                CellAreas::from_space((young_start as u64, young_end), (0, 0)),
            ],
            n_htop: to,
            old_htop: HeapTop {
                at: HeapAddr::from_addr(tenured_from),
                end: HeapAddr::from_addr(old_end),
            },
            from,
            major: MAJOR,
            #[cfg(debug_assertions)]
            n_heap,
            #[cfg(debug_assertions)]
            old_heap_end: self.abi.old_hend as usize,
            #[cfg(debug_assertions)]
            old_heap_used: self.old_area(),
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
        let mut rootset = setup_rootset(&mut self.abi, objv);
        let mut unswept = n_htop.at;
        if let Some(live_hf_end) = live_hf_end {
            // Port of erl_gc.c:1672-1675, before any root is looked at.
            (n_htop, unswept) =
                Copier::collect_live_heap_frags(&copier.from.mbuf, live_hf_end, n_htop);
            #[cfg(debug_assertions)]
            Copier::check_closed(copier.n_htop.at, unswept, n_htop.at);
        }
        // Port of erts/emulator/beam/erl_gc.c:1661-1720 (do_minor: `setup_rootset` and the
        // root loop), OTP-29.1.1.
        rootset.walk(|term| {
            copier.evacuate::<true, false>(
                term.0,
                HeapAddr::from_ptr(&mut term.0),
                &mut n_htop,
                &mut old_htop,
            );
        });
        drop(rootset);
        copier.n_htop = n_htop;
        copier.old_htop = old_htop;
        // Port of erts/emulator/beam/erl_gc.c:1728-1823 (do_minor), OTP-29.1.1: sweep the
        // new heap, then the tenured objects, whose young referents are tenured as well.
        if mature.is_empty() {
            copier.sweep::<false, false>(unswept.addr());
        } else {
            copier.sweep::<true, false>(unswept.addr());
        }
        if tenured_from < copier.old_htop.at.addr() {
            copier.sweep::<false, true>(tenured_from);
        }
        let to_htop = copier.n_htop.at.as_ptr();
        if !MAJOR {
            self.abi.old_htop = copier.old_htop.at.as_ptr();
            self.abi.high_water = to_htop;
        }
        // Port of erl_gc.c:1812 (`do_minor`) and :2047 (`full_sweep_heaps`):
        // `if (MSO(p).first || p->wrt_bins) sweep_off_heap(p, ...)`. Incoming binaries would be on
        // the first list.
        if self.abi.off_heap.first != 0 || self.abi.wrt_bins != 0 || incoming_binaries != 0 {
            copier.sweep_off_heap(self, incoming_binaries);
        }
        if MAJOR {
            // Port of erl_gc.c:2051-2057 (full_sweep_heaps): old space can be returned
            // as soon as the sweep rewrites its references, before copying the stack.
            heap_free(ErtsAlcType::OLD_HEAP, self.take_old_heap());
        }
        self.copy_erlang_stack(to.end.as_ptr());
        let promoted = (copier.old_htop.at.addr() - tenured_from) / 8;
        (to_htop, promoted)
    }

    /// The copy of [`ProcessHeap::minor_collection`] (`major == false`) and
    /// [`ProcessHeap::major_collection`]; `move_msgs` is false for hibernation, which collects
    /// without `move_msgs_to_heap` (erl_gc.c garbage_collect_hibernate).
    fn collect_roots(
        &mut self,
        objv: &mut [GcRootRange<'_>],
        min_free: usize,
        move_msgs: bool,
        GcArgs {
            live_hf_end,
            ygen_usage,
            incoming_binaries,
        }: GcArgs,
        major: bool,
    ) -> GcStats {
        crate::validate::check_heap_bits_if_active(self, "before collection");
        // Port of erl_gc.c:803-804: the clock is read only for long_gc monitoring.
        // Microstate accounting uses the same sample (`ERTS_MSACC_IS_ENABLED`).
        let start = gc_clock_active().then(Instant::now);
        // Port of erl_gc.c:418-476 (`erts_gc_after_bif_call_lhf`): the fragments the BIF just
        // allocated are known live.
        let live_hf_end = self.gc_live_hf_end(live_hf_end);
        // Port of erl_gc.c:642 (`young_gen_usage` heap top) and erl_gc.c:1875
        // (`major_collection` adds the old heap). Usage is an upper bound on
        // survivors: a copying collector cannot move more words than are allocated.
        let size_before = if major {
            ygen_usage.saturating_add(self.old_used_words())
        } else {
            ygen_usage
        };
        let capacity = self.new_heap_size(size_before, min_free, major);
        let to_heap = heap_alloc(ErtsAlcType::HEAP, capacity);
        let mut from = FromSpace {
            heap: self.abi.heap,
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
        let to = HeapTop {
            at: HeapAddr::from_ptr(to_heap),
            end: HeapAddr::from_ptr(to_heap.wrapping_add(capacity - self.stack_words())),
        };
        let (to_htop, promoted) = if major {
            self.copy_live_data::<true>(&mut from, to, objv, live_hf_end, incoming_binaries)
        } else {
            self.copy_live_data::<false>(&mut from, to, objv, live_hf_end, incoming_binaries)
        };
        self.abi.abandoned_heap = std::ptr::null_mut();
        self.set_flag(crate::pflags::F_ABANDONED_HEAP_USE, false);
        from.release(self);
        self.set_young_heap(to_heap, capacity);
        self.abi.htop = to_htop;
        if major {
            self.abi.high_water = to_htop;
        }
        // Beyond erts (map token): every collection moves the token block.
        self.abi.uniq_map = 0;
        // Port of erl_gc.c:1500-1501 and 1947-1948.
        if move_msgs {
            self.move_msgs_to_heap();
        }
        // erts resize_new_heap offsets the on-heap queue with the rest of the root set.
        let adjusted = self.adjust_young_heap(major, min_free, objv);
        // erl_gc.c:1506/1952: `size_after` includes the moved message data.
        let copied = self.htop_index() + self.abi.mbuf_sz;
        #[cfg(debug_assertions)]
        {
            self.verify_stack_words();
        }
        // Verify all roots after collection so stale pointers fail where they enter.
        #[cfg(debug_assertions)]
        for range in objv {
            crate::validate::verify_roots_after_collection(
                self,
                range.terms(&self.abi.def_arg_reg),
                &[],
            );
        }
        let mut stats = GcStats {
            collections: 1,
            minor_collections: u64::from(!major),
            major_collections: u64::from(major),
            words_copied: copied as u64,
            words_promoted: promoted as u64,
            resized: adjusted,
            words_reclaimed: size_before.saturating_sub(copied + promoted) as u64,
            nanoseconds: start.map_or(0, |start| {
                u64::try_from(start.elapsed().as_nanos()).unwrap()
            }),
            reductions: 0,
        };
        stats.reductions = stats.cost(0);
        crate::validate::check_heap_bits_if_active(self, "after collection");
        stats
    }

    /// The max heap size check `minor_collection` makes before it collects: the heap size the
    /// process would have with a new old heap (if it gets one) and a new young heap.
    /// `ygen_usage` is what `garbage_collect` took from `young_gen_usage` when it started.
    // Port of erts/emulator/beam/erl_gc.c:1433-1458 (minor_collection), OTP-29.1.1.
    pub fn minor_max_heap_check(&self, need: usize, ygen_usage: usize) -> MaxHeapCollectionCheck {
        let size_before = ygen_usage;
        // `HEAP_END(p) - HEAP_TOP(p)`: the stack and the free gap size the new young heap,
        // but the minor total does not count them.
        let stack_size = self.capacity_words() - self.htop_index();
        let mature_size = self.mature_words();
        let mut heap_size = size_before;
        let extra_old_heap_size = if self.abi.old_heap.is_null() && mature_size != 0 {
            erts_next_heap_size(size_before, 1)
        } else {
            0
        };
        heap_size += if self.abi.old_heap.is_null() {
            extra_old_heap_size
        } else {
            self.old_heap_words()
        };
        let extra_heap_size = next_heap_size(
            stack_size + size_before.max(need + s_reserved()),
            0,
            self.abi.min_heap_size,
        );
        MaxHeapCollectionCheck {
            total_heap_size: heap_size + extra_heap_size,
            extra_heap_size,
            extra_old_heap_size,
        }
    }

    /// The max heap size check `major_collection` makes before it collects.
    // Port of erts/emulator/beam/erl_gc.c:1875-1904 (major_collection), OTP-29.1.1.
    pub fn major_max_heap_check(&self, ygen_usage: usize) -> MaxHeapCollectionCheck {
        let size_before = ygen_usage + self.old_used_words();
        let new_sz = next_heap_size(
            self.stack_words() + size_before + s_reserved(),
            0,
            self.abi.min_heap_size,
        );
        let new_sz =
            if new_sz == self.heap_size_words() && self.has_flag(crate::pflags::F_HEAP_GROW) {
                next_heap_size(new_sz, 1, self.abi.min_heap_size)
            } else {
                new_sz
            };
        MaxHeapCollectionCheck {
            // Unused old heap, stack and unused young heap (`HEAP_END - HEAP_TOP`), new heap.
            total_heap_size: size_before
                + (self.old_heap_words() - self.old_used_words())
                + (self.capacity_words() - self.htop_index())
                + new_sz,
            extra_heap_size: new_sz,
            extra_old_heap_size: 0,
        }
    }

    /// Full sweep that leaves the young heap exactly as large as the live data,
    /// the stack, and `S_RESERVED`, with no old heap.
    // Port of erts/emulator/beam/erl_gc.c:1004 (garbage_collect_hibernate), OTP-29.1.1.
    pub fn collect_hibernate(&mut self, roots: &mut [Term], extra: &mut [Term]) -> GcStats {
        let ygen_usage = self.young_gen_usage();
        self.collect_hibernate_root_slots(
            &mut [
                GcRootRange::from_slice(roots),
                GcRootRange::from_slice(extra),
            ],
            ygen_usage,
        )
    }

    /// Hibernate after collecting roots in their owning structures.
    pub fn collect_hibernate_root_slots(
        &mut self,
        objv: &mut [GcRootRange<'_>],
        ygen_usage: usize,
    ) -> GcStats {
        self.request_full_sweep();
        let mut stats = self.collect_roots(
            objv,
            0,
            false,
            GcArgs {
                live_hf_end: crate::raw::heap_frag::INVALID_HFRAG_PTR,
                ygen_usage,
                incoming_binaries: 0,
            },
            true,
        );
        let exact = self
            .htop_index()
            .saturating_add(s_reserved())
            .saturating_add(self.stack_words());
        if exact != self.capacity_words() {
            self.relocate_young(exact, objv);
        }
        self.set_flag(crate::pflags::F_HEAP_GROW, false);
        // Port of erts/emulator/beam/erl_gc.c:1065,1125 (garbage_collect_hibernate:
        // `return gc_cost(final_size, final_size)`), OTP-29.1.1.
        stats.reductions = gc_cost(exact as u64, exact as u64);
        stats
    }

    /// Apply the post-copy heap policy used by erts.
    fn adjust_young_heap(
        &mut self,
        major: bool,
        min_free: usize,
        objv: &mut [GcRootRange<'_>],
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
                && capacity > H_MIN_SIZE.load(Ordering::Relaxed) as usize
            {
                // Port of erl_gc.c:2081 (`adjust_after_fullsweep`).
                let wanted = need_after.saturating_mul(2);
                let minimum = self.abi.min_heap_size;
                let size = if wanted < minimum {
                    minimum
                } else {
                    next_heap_size(wanted, 0, minimum)
                };
                (size < capacity).then_some(size)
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
            self.relocate_young(wanted, objv);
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
        let qs = &self.abi.sig_qs;
        erts_foreach_sig_privqs([qs.first, qs.cont], |mp| {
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
            at: HeapAddr::from_ptr(destination),
            end: HeapAddr::from_ptr(destination.wrapping_add(words)),
        };
        fragment.for_each_fragment_mut(|source| {
            move_one_frag(
                HeapAddr::from_ptr(source.as_ptr()),
                source.used(),
                &mut top,
                &mut self.abi.off_heap.first,
            );
            self.abi.off_heap.overhead += source.take_data().overhead;
        });
        debug_assert_eq!(top.at.addr(), top.end.addr());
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
            let hp = HeapAddr::from_ptr(base).add(i);
            hp.write(offset_word(val, range).unwrap_or(val));
            i += 1;
            if val & 3 != 0 || matches!(val & 63, ARITY | RECORD) {
                continue;
            }
            let header = Header::from_bits(val);
            let mut raw = header.header_arity();
            if header.thing_subtag() == SUB_BITS {
                raw -= 1; // The final word (orig) is a term slot.
            }
            copy_words(
                block.as_ptr().wrapping_add(i) as usize,
                hp.add(1).addr(),
                raw,
            );
            i += raw;
            if message_off_heap_header(val, hp) {
                self.link_moved_message_owner(hp.addr());
            }
        }
        self.set_htop_index(at + words);
        for term in refs {
            term.0 = offset_word(term.0, range).unwrap_or(term.0);
        }
    }

    fn link_moved_message_owner(&mut self, address: usize) {
        OffHeapHeader::at(address).set_next(self.abi.off_heap.first);
        self.abi.off_heap.first = address;
    }

    /// Resize the young heap with `ERTS_HEAP_REALLOC`. When the block stays put, only
    /// the stack (which moved within the block) is adjusted; a moved block rebases
    /// every young pointer, the way `resize_new_heap` does.
    // Port of erts/emulator/beam/erl_gc.c:2794 (`resize_new_heap`), OTP-29.1.1.
    fn relocate_young(&mut self, new_words: usize, objv: &mut [GcRootRange<'_>]) {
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
        let base = heap_realloc(self.abi.heap, new_words);
        self.set_young_heap(base, new_words);
        // Beyond erts (map token): the block may have moved with the heap.
        self.abi.uniq_map = 0;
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
            for range in objv {
                for term in range.terms_mut(def_arg_reg) {
                    offset(term);
                }
            }
            offset_rootset_fields(&mut self.abi, offset);
            offset_mqueue(&self.abi.sig_qs, heap_move);
        }
        // Port of erl_gc.c:2840-2842 (resize_new_heap) and :3368 (offset_stack):
        // frame_pointer and on-stack frame pointers move with the stack under FP_RA.
        if erts_frame_layout() == ErtsFrameLayout::FpRa {
            self.abi
                .set_frame_pointer(offset_frame_pointer(self.abi.frame_pointer(), stack_move));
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
            let mut fp = self.abi.frame_pointer() as usize;
            while fp != 0 {
                assert!(
                    fp >= stack_start && fp < stack_end && crate::is_cp(fp as u64),
                    "frame pointer {fp:#x} outside live stack [{stack_start:#x}, {stack_end:#x})"
                );
                let next_fp = usize::try_from(HeapAddr::from_addr(fp).read()).unwrap();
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
fn evacuate_literal(word: u64, orig: HeapAddr, source: Area, top: &mut HeapTop) -> bool {
    let address = usize::try_from(word & !7).unwrap();
    let object = HeapAddr::from_addr(address);
    match word & 3 {
        1 => {
            let car = object.read();
            if car == crate::THE_NON_VALUE {
                orig.write(object.add(1).read());
            } else if source.contains(address) {
                move_cons(object, car, top, orig);
            } else {
                return false;
            }
        }
        2 => {
            let header = object.read();
            if header & 3 != 0 {
                orig.write(header);
            } else if source.contains(address) {
                move_boxed(object, Header::from_bits(header), top, orig);
            } else {
                return false;
            }
        }
        _ => return false,
    }
    true
}

// Port of erts/emulator/beam/erl_gc.c (sweep_literals_to_old_heap, sweep_literal_area), OTP-29.1.1.
fn sweep_literals(start: usize, heap_end: Option<usize>, source: Area, top: &mut HeapTop) {
    let mut slot = HeapAddr::from_addr(start);
    while slot.addr() < heap_end.unwrap_or(top.at.addr()) {
        let word = slot.read();
        match word & 3 {
            1 | 2 => {
                evacuate_literal(word, slot, source, top);
            }
            0 if !matches!(word & 63, ARITY | RECORD) => {
                if word == (4 << 6) | SUB_BITS {
                    let orig = slot.add(4);
                    if evacuate_literal(orig.read(), orig, source, top) {
                        sub_bits_update_moved(slot, orig.read());
                    }
                }
                slot = slot.add(Header::from_bits(word).header_arity());
            }
            _ => {}
        }
        slot = slot.add(1);
    }
}

// Port of erts/emulator/beam/erl_gc.c (erts_garbage_collect_literals, MSO sweep), OTP-29.1.1.
fn retain_literal_off_heap_node(node: usize) {
    let header = OffHeapHeader::at(node);
    match crate::heap::off_heap_node_kind(node) {
        crate::heap::OffHeapKind::BinRef => raw::retain_literal_bin_ref(node),
        crate::heap::OffHeapKind::Magic => {
            MagicBin::into_raw(MagicBin::thing_owner(header.opaque(), true));
        }
        crate::heap::OffHeapKind::Node => {
            Node::ref_raw(header.external_node()).into_raw();
        }
    }
}

/// Resolve one tagged pointer after a source fragment object was moved.
// Port of erts/emulator/beam/erl_gc.h:101-119 (`follow_moved`), OTP-29.1.1.
fn follow_moved_term(term: Term) -> Term {
    let word = term.word();
    let pointer = HeapAddr::from_addr(usize::try_from(word & !7).unwrap());
    match word & 3 {
        1 if pointer.read() == Term::NON_VALUE.word() => Term(pointer.add(1).read()),
        2 => {
            let first = pointer.read();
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
        let slot = HeapAddr::from_ptr(base).add(index);
        let word = slot.read();
        match word & 3 {
            1 | 2 => {
                let moved = follow_moved_term(Term(word));
                if moved.word() != word {
                    slot.write(moved.word());
                }
                index += 1;
            }
            3 => index += 1,
            _ => {
                let header = Header::from_bits(word);
                index += match header.thing_subtag() {
                    ARITY | RECORD => 1,
                    SUB_BITS => {
                        let orig = slot.add(4);
                        let moved = follow_moved_term(Term(orig.read())).word();
                        if moved != orig.read() {
                            orig.write(moved);
                            sub_bits_update_moved(slot, moved);
                        }
                        1 + header.header_arity()
                    }
                    _ => 1 + header.header_arity(),
                }
            }
        }
    }
}

// Port of erts/emulator/beam/erl_gc.c (erts_copy_one_frag) and copy.c (move_one_frag),
// OTP-29.1.1. The list is rebuilt from the copied headers in heap order.
fn message_off_heap_header(header: u64, object: HeapAddr) -> bool {
    match header & 63 {
        crate::REF => crate::is_magic_ref_thing_with_hdr(header, object.add(1).read()),
        crate::BIN_REF | crate::EXTERNAL_PID | crate::EXTERNAL_PORT | crate::EXTERNAL_REF => true,
        _ => false,
    }
}

// Port of erts/emulator/beam/copy.c (move_one_frag), OTP-29.1.1.
fn move_one_frag(mut source: HeapAddr, words: usize, top: &mut HeapTop, off_heap: &mut usize) {
    let end = source.add(words).addr();
    let mut dummy_ref = 0;
    let orig = HeapAddr::from_ptr(&mut dummy_ref);
    while source.addr() < end {
        let header = source.read();
        if header & 3 == 0 {
            let dest = top.at;
            source = move_boxed(source, Header::from_bits(header), top, orig);
            if message_off_heap_header(header, dest) {
                OffHeapHeader::from_ptr(dest.as_ptr()).set_next(*off_heap);
                *off_heap = dest.addr();
            }
        } else {
            move_cons(source, header, top, orig);
            source = source.add(2);
        }
    }
    debug_assert_eq!(source.addr(), end);
}

/// The `(offs, low, high)` arguments of `erts_offset_heap` / `erts_offset_off_heap`
/// (erl_gc.h): the words at `[old_start, old_end)` moved to `new_start`.
#[derive(Clone, Copy)]
pub struct MoveRange {
    /// `low`: the first byte of the old area.
    pub old_start: usize,
    /// `high`: the end of the old area.
    pub old_end: usize,
    /// `low + offs`: where the area starts now.
    pub new_start: usize,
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
    let mut top = HeapTop {
        at: HeapAddr::from_addr(start),
        end: HeapAddr::from_addr(end),
    };
    let mut destination_off_heap = 0;
    for (source, words) in fragments {
        move_one_frag(
            HeapAddr::from_addr(source),
            words,
            &mut top,
            &mut destination_off_heap,
        );
    }
    *off_heap = 0;
    area.set_off_heap(destination_off_heap);
    debug_assert_eq!(top.at.addr(), end);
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
    owners: &mut crate::ErlOffHeap,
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

/// `erts_offset_off_heap` (erl_gc.h): rebase the head of an off-heap list that points into
/// the moved area; the heap scan of [`offset_heap`] offsets the links inside it.
// Port of erts/emulator/beam/erl_gc.c:407 (erts_offset_off_heap) and
// erl_gc.c:3433 (offset_off_heap), OTP-29.1.1.
pub fn offset_off_heap_head(head: &mut usize, range: MoveRange) {
    if *head >= range.old_start && *head < range.old_end {
        *head = rebase_address(*head, range);
    }
}

/// Gather the ranges of roots before the collector installs forwarding markers.
// Port of erts/emulator/beam/erl_gc.c:2616-2789 (setup_rootset) and 1679-1720 (do_minor's
// root loop), OTP-29.1.1.
fn setup_rootset(abi: &mut crate::NativeAbi, objv: &mut [GcRootRange<'_>]) -> Rootset {
    let mut rootset = Rootset::new();
    // `roots[n].v = p->stop; roots[n].sz = STACK_START(p) - p->stop`.
    rootset.push(crate::raw::heap_words::stack_terms_mut(abi));
    if let Some(dictionary) = abi.dictionary.get_mut() {
        rootset.push(dictionary.buckets_mut());
    }
    for range in objv {
        let terms = range.terms_mut(&mut abi.def_arg_reg);
        if !terms.is_empty() {
            rootset.push(terms);
        }
    }
    for term in [
        &mut abi.seq_trace_token,
        &mut abi.group_leader,
        &mut abi.parent,
        &mut abi.exc.fvalue,
        &mut abi.ftrace,
    ] {
        if !term.is_immed() {
            rootset.push(std::slice::from_mut(term));
        }
    }
    if let Some(refs) = raw::recv_marker_refs(abi.sig_qs.recv_mrk_blk) {
        rootset.push(refs);
    }
    // If a NIF or BIF has saved arguments, they need to be added.
    if let Some(argv) =
        crate::erl_nfunc_sched::erts_setup_nfunc_rootset(crate::erl_process_psd::erts_psd_get_mut(
            &mut abi.psd,
            crate::erl_process_psd::ERTS_PSD_NFUNC_TRAP_WRAPPER,
        ))
    {
        rootset.push(argv);
    }
    setup_rootset_mqueue(&abi.sig_qs, &mut rootset);
    rootset
}

/// The process fields of `offset_rootset`; the caller offsets the stack, `objv`, the signal
/// queues and the off-heap list itself.
// Port of erts/emulator/beam/erl_gc.c:3500-3540 (offset_rootset), OTP-29.1.1.
fn offset_rootset_fields(abi: &mut crate::NativeAbi, mut offset: impl FnMut(&mut Term)) {
    if let Some(dictionary) = abi.dictionary.get_mut() {
        dictionary.buckets_mut().iter_mut().for_each(&mut offset);
    }
    offset(&mut abi.exc.fvalue);
    offset(&mut abi.ftrace);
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
fn setup_rootset_mqueue(qs: &ErtsSignalPrivQueues, rootset: &mut Rootset) {
    if !mqueue_in_rootset(qs) {
        return;
    }
    rootset.reserve_for_signals(qs.erts_proc_sig_privqs_len(-1, -1) as usize);
    for (first, middle) in [(qs.first, false), (qs.cont, true)] {
        let mut next = first.map(std::ptr::NonNull::cast);
        while let Some(mp) = next {
            if let Some((_, message)) = erts_msg_mut(mp) {
                if !message.is_external() && message.data.is_none() {
                    rootset.push(crate::message::ErtsMessageRef::gc_refs(mp.cast()));
                }
            } else if middle && let Some(from) = erts_heap_altact_from_mut(mp) {
                rootset.push(std::slice::from_mut(from));
            }
            next = crate::message::erts_msg_next(mp);
        }
    }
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
    erts_foreach_sig_privqs([qs.first, qs.cont], |mp| {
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
    let address = usize::try_from(word & !7).unwrap();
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
    let address = usize::try_from(word).unwrap();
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

/// `erts_offset_heap` (erl_gc.h): rewrite term pointers and intrusive off-heap links in the
/// `words` words at `base` that moved by `range`.
// Port of erts/emulator/beam/erl_gc.c:3297 (`offset_heap`), OTP-29.1.1.
pub fn offset_heap(base: *mut u64, mut words: usize, range: MoveRange) {
    let offs = range.new_start.wrapping_sub(range.old_start).cast_signed();
    let area = Area {
        start: range.old_start,
        end: range.old_end,
    };
    let mut hp = HeapAddr::from_ptr(base);
    while words != 0 {
        words -= 1;
        let val = hp.read();
        match val & 3 {
            3 => {}
            0 => {
                if val & (63 & !crate::SHARED_SUBTAG) != ARITY && val & 63 != RECORD {
                    let arity = Header::from_bits(val).header_arity();
                    if message_off_heap_header(val, hp) {
                        let node = OffHeapHeader::from_ptr(hp.as_ptr());
                        let next = node.next();
                        if area.contains(next) {
                            node.set_next(next.wrapping_add_signed(offs));
                        }
                    } else if val & 63 == SUB_BITS {
                        let orig = hp.add(4).read();
                        if area.contains(usize::try_from(orig & !7).unwrap()) {
                            let moved = orig.wrapping_add_signed(offs as i64);
                            hp.add(4).write(moved);
                            sub_bits_update_moved(hp, moved);
                        }
                    }
                    words -= arity;
                    hp = hp.add(arity);
                }
            }
            _ => {
                if area.contains(usize::try_from(val & !7).unwrap()) {
                    hp.write(val.wrapping_add_signed(offs as i64));
                }
            }
        }
        hp = hp.add(1);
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
            // do_next_vheap_size assigns the floating-point product to Uint64, dropping its fraction.
            #[expect(
                clippy::cast_possible_truncation,
                reason = "erl_gc.c do_next_vheap_size assigns the product to Uint64"
            )]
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
