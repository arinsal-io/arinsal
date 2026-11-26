//! Port of `erts/emulator/beam/erl_gc.c` (`garbage_collect`, `minor_collection`, `do_minor`), OTP-29.1.1.
//! Per-process copying collection with a young heap and an old heap.
//!
//! The high-water mark is the young heap top after collection. At the next
//! minor collection, reachable objects below it move to the old heap, together with the
//! young objects only they reach (do_minor sweeps the tenured area last). A full
//! sweep copies both heaps into a new young heap. Stack frame pointers into the
//! current stack block are rebased; code pointers and CATCH words remain intact.

use crate::VecHeap;
use crate::bits::writable_gc_visit;
use crate::hamt::{boxed_object_words, boxed_term_range};
use crate::{
    ARITY, FUN, HEAP_BITS, HeapAlloc, MAP, MagicBin, Node, ProcessHeap, RECORD, RefcBinary,
    S_RESERVED, SUB_BITS, StackWord, Term, WritableBinary,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// The process root descriptors walked by garbage collection.
// Port of erts/emulator/beam/erl_gc.c:112-119 (`Roots` / `Rootset`), OTP-29.1.1.
pub struct GcRootSet<'a> {
    inline: [Option<&'a mut [Term]>; 32],
    inline_len: usize,
    overflow: Vec<&'a mut [Term]>,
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
        if let Some(slot) = self.inline.get_mut(self.inline_len) {
            *slot = Some(terms);
            self.inline_len += 1;
        } else {
            self.overflow.push(terms);
        }
    }

    /// Adds a single mutable term slot.
    pub fn push_term(&mut self, term: &'a mut Term) {
        self.push(std::slice::from_mut(term));
    }

    // Port of erts/emulator/beam/erl_gc.c:1679-1720 (root ranges in do_minor), OTP-29.1.1.
    #[inline(always)]
    pub fn for_each_mut(&mut self, mut visit: impl FnMut(&mut Term)) {
        for descriptor in &mut self.inline[..self.inline_len] {
            if let Some(range) = descriptor.as_deref_mut() {
                for term in range {
                    visit(term);
                }
            }
        }
        for range in &mut self.overflow {
            for term in range.iter_mut() {
                visit(term);
            }
        }
    }

    #[inline(always)]
    fn evacuate<const INTO_OLD: bool>(
        &mut self,
        copier: &mut Copier<'_>,
        n_htop: &mut HeapTop,
        old_htop: &mut HeapTop,
    ) {
        for descriptor in &mut self.inline[..self.inline_len] {
            if let Some(range) = descriptor.as_deref_mut() {
                for root in range {
                    root.0 = copier.evacuate::<INTO_OLD>(root.0, n_htop, old_htop);
                }
            }
        }
        for range in &mut self.overflow {
            for root in range.iter_mut() {
                root.0 = copier.evacuate::<INTO_OLD>(root.0, n_htop, old_htop);
            }
        }
    }
}

impl Default for GcRootSet<'_> {
    fn default() -> Self {
        Self::new()
    }
}

/// The private message queue of a process as the collector walks it (`sig_qs`).
// Port of erts/emulator/beam/erl_gc.c (young_gen_usage, setup_rootset, offset_mqueue,
// move_msgs_to_heap) and erl_proc_sig_queue.c (erts_proc_sig_move_msgs_to_heap), OTP-29.1.1.
pub trait GcMessageQueue {
    /// Words of the data still attached to queued messages (`young_gen_usage` with
    /// `FS_ON_HEAP_MSGQ`).
    fn attached_words(&self) -> usize;
    /// Visit the term slots of each queued message whose data is on the process heap
    /// (`!mp->data.attached`): roots in `setup_rootset`, offset by `offset_mqueue`.
    fn for_each_heap_root(&mut self, visit: &mut dyn FnMut(&mut Term));
    /// Copy the attached data of each queued message onto `heap` and free it
    /// (`erts_proc_sig_move_msgs_to_heap`), with [`ProcessHeap::move_message_heap`] and
    /// [`ProcessHeap::move_node_fragment`].
    fn move_msgs_to_heap(&mut self, heap: &mut ProcessHeap);
}

/// A process without queued messages.
impl GcMessageQueue for () {
    fn attached_words(&self) -> usize {
        0
    }
    fn for_each_heap_root(&mut self, _visit: &mut dyn FnMut(&mut Term)) {}
    fn move_msgs_to_heap(&mut self, _heap: &mut ProcessHeap) {}
}

/// Messages as `(term, seq_trace token, attached data)`: the data is `None` once on the heap.
impl GcMessageQueue for &mut [(Term, Term, Option<crate::message::MessageHeap>)] {
    fn attached_words(&self) -> usize {
        self.iter()
            .filter_map(|(_, _, heap)| heap.as_ref())
            .map(crate::message::MessageHeap::message_data_size)
            .fold(0usize, usize::saturating_add)
    }
    fn for_each_heap_root(&mut self, visit: &mut dyn FnMut(&mut Term)) {
        for (term, token, heap) in self.iter_mut() {
            if heap.is_none() {
                visit(term);
                visit(token);
            }
        }
    }
    fn move_msgs_to_heap(&mut self, heap: &mut ProcessHeap) {
        for (term, token, data) in self.iter_mut() {
            if let Some(data) = data.take() {
                let mut refs = [*term, *token];
                heap.move_message_heap(data, &mut refs);
                [*term, *token] = refs;
            }
        }
    }
}

/// `erts_system_monitor_long_gc`: the collector reads the clock only while this is set.
// Port of erts/emulator/beam/erl_gc.c:803, OTP-29.1.1.
static GC_CLOCK_LONG: AtomicBool = AtomicBool::new(false);

/// Enable the monotonic clock around collections while `long_gc` monitoring is on.
pub fn set_gc_clock_for_long_gc(enabled: bool) {
    GC_CLOCK_LONG.store(enabled, Ordering::Relaxed);
}

#[inline]
fn gc_clock_active() -> bool {
    GC_CLOCK_LONG.load(Ordering::Relaxed)
}

/// Location and sizes of an abandoned young heap.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AbandonedHeap {
    start: usize,
    used: usize,
    high_water: usize,
    block_words: usize,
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

fn binref_chain_nodes(mut link: usize) -> Vec<usize> {
    let mut nodes = Vec::new();
    while link != 0 {
        nodes.push(link);
        link = crate::heap::load((link as *const u64).wrapping_add(2)) as usize;
    }
    nodes
}

fn rebase_binref_chains(
    heap: &mut ProcessHeap,
    nodes: &[usize],
    old_start: usize,
    old_end: usize,
    new_start: usize,
) {
    let rebase = |address: usize| {
        if address >= old_start && address < old_end {
            new_start + (address - old_start)
        } else {
            address
        }
    };
    heap.abi.off_heap.first = rebase(heap.abi.off_heap.first);
    let Some(owners) = heap.owners.as_mut() else {
        return;
    };
    owners.wrt_bins = rebase(owners.wrt_bins);
    for &old_node in nodes {
        let node = rebase(old_node) as *mut u64;
        let next = crate::heap::load(node.wrapping_add(2)) as usize;
        crate::heap::store(node.wrapping_add(2), rebase(next) as u64);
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
fn release_off_heap_node(node: usize) {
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
/// began. erts keeps these in locals of `garbage_collect` while `Process` itself points at the
/// to-space; the heap here is the to-space in place, so the from-space moves into this record
/// instead of into a second `ProcessHeap` built and dropped for every collection.
struct FromSpace {
    words: crate::heap::WordBlock,
    htop: usize,
    stop: usize,
    old_words: crate::heap::WordBlock,
    /// Only the debug ownership check reads it.
    #[cfg(debug_assertions)]
    old_htop: usize,
    owners: crate::heap::LazyOwners,
    /// `p->mbuf` when the collection began.
    mbuf: crate::raw::heap_frag::MbufList,
    /// `p->msg_frag` when the collection began.
    msg_frag: Vec<crate::heap::MsgFrag>,
    /// `p->abandoned_heap` when the collection began.
    abandoned_heap: crate::heap::WordBlock,
}

impl FromSpace {
    /// Frees the from-space blocks on the allocator index of the scheduler thread, in the order
    /// the fields of a `ProcessHeap` drop: token owners, heap fragments, young heap, old heap.
    ///
    /// Returns the `msg_frag` vector, emptied, so its buffer can serve the next collection
    /// instead of a malloc/free per GC.
    // Port of erts/emulator/beam/erl_gc.c:2100-2148 (erts_deallocate_young_generation:
    // free_message_buffer(c_p->mbuf), erts_cleanup_messages(c_p->msg_frag)), OTP-29.1.1.
    fn release(self, alloc_ix: u16) -> Vec<crate::heap::MsgFrag> {
        let Self {
            words,
            old_words,
            owners,
            mbuf,
            mut msg_frag,
            abandoned_heap,
            ..
        } = self;
        drop(owners);
        drop(mbuf);
        msg_frag.clear();
        if alloc_ix == crate::heap::NO_ALLOC_IX {
            drop(abandoned_heap);
            drop(words);
            drop(old_words);
        } else {
            let ix = usize::from(alloc_ix);
            abandoned_heap.release_at(ix);
            words.release_at(ix);
            old_words.release_at(ix);
        }
        msg_frag
    }
}

struct Copier<'a> {
    from: &'a mut FromSpace,
    to: &'a mut ProcessHeap,
    major: bool,
    /// The young heap being evacuated: `HEAP_START(p)..HEAP_TOP(p)`.
    young: Area,
    /// do_minor's `mature`/`mature_size`: objects that a minor collection tenures.
    mature: Area,
    /// do_minor's `oh`/`oh_size`: the old heap a minor collection leaves in place.
    old: Area,
    /// `erts_literals_start`/`erts_literals_size`, read once for the collection.
    literals: Area,
    n_htop: HeapTop,
    old_htop: HeapTop,
    /// Sorted owned fragment ranges, kept only to check the erts rule in debug builds.
    #[cfg(debug_assertions)]
    fragment_ranges: Vec<(usize, usize)>,
    sub_bits: Vec<Term>,
}

impl Copier<'_> {
    /// `ErtsInYoungGen` for a pointer outside the young heap block: heap fragments and
    /// the abandoned heap are young; literals (`erts_is_literal`: the literal area and the
    /// global empty tuple) and, in a minor collection, the old heap are not.
    // Port of erts/emulator/beam/erl_gc.h:97 (ErtsInYoungGen), OTP-29.1.1.
    #[inline]
    fn in_young_gen(&self, address: usize) -> bool {
        if self.young.contains(address) {
            return true;
        }
        if self.old.contains(address)
            || self.literals.contains(address)
            || address == (crate::global_empty_tuple().bits() & !7) as usize
        {
            return false;
        }
        #[cfg(debug_assertions)]
        self.check_owned(address);
        true
    }

    /// Evacuate the object `gval` points to, or follow its forwarding pointer. With
    /// `INTO_OLD` every young object goes to the old heap: the second sweep of do_minor
    /// over the tenured area.
    // Port of erts/emulator/beam/erl_gc.c:1688-1717 (do_minor root loop) and
    // erl_gc.h:42-94 (MOVE_CONS, MOVE_BOXED, move_cons, move_boxed), OTP-29.1.1.
    #[inline(always)]
    fn evacuate<const INTO_OLD: bool>(
        &mut self,
        gval: u64,
        n_htop: &mut HeapTop,
        old_htop: &mut HeapTop,
    ) -> u64 {
        let tag = gval & 3;
        if tag != 1 && tag != 2 {
            return gval;
        }
        let address = (gval & !7) as usize;
        // SAFETY: `gval` is a live list or boxed term of this process, so its first word
        // is readable (literal and old heap objects are never forwarded). Objects that
        // move are in owned, live from-space memory; the destination ranges were sized
        // before the copy and do not overlap the sources. The collector has exclusive
        // access to the process.
        unsafe {
            let ptr = address as *mut u64;
            let val = *ptr;
            if tag == 1 {
                // Port of erts/emulator/beam/erl_gc.h:42 (IS_MOVED_CONS): zero cannot be a
                // cons head, so a zero head marks a moved cell and the tail holds the new term.
                if val == 0 {
                    return *ptr.add(1);
                }
            } else if val & 3 == 2 {
                // IS_MOVED_BOXED: a header never has the boxed tag.
                return val;
            }
            let promote = if self.mature.contains(address) {
                true
            } else if self.in_young_gen(address) {
                INTO_OLD
            } else {
                return gval;
            };
            if tag == 1 {
                // `minor_collection` and `major_collection` size to-space from the
                // maximum source usage before the root scan. Like erts' move_cons, the
                // copy path relies on that bound instead of checking capacity per object.
                let destination = if promote {
                    debug_assert!(old_htop.at <= old_htop.end && old_htop.end - old_htop.at >= 16);
                    let destination = old_htop.at as *mut u64;
                    old_htop.at += 16;
                    destination
                } else {
                    debug_assert!(n_htop.at <= n_htop.end && n_htop.end - n_htop.at >= 16);
                    let destination = n_htop.at as *mut u64;
                    n_htop.at += 16;
                    destination
                };
                *destination = val;
                *destination.add(1) = *ptr.add(1);
                let moved = destination as u64 | 1;
                *ptr = 0;
                *ptr.add(1) = moved;
                return moved;
            }
            let words = if val & 63 == ARITY || val & 63 == RECORD {
                1 + (val >> 6) as usize
            } else {
                boxed_object_words(val, ptr)
            };
            // Port of erts/emulator/beam/erl_gc.h (move_boxed), OTP-29.1.1: the
            // collection sizing pass guarantees room for all reachable source words.
            let destination = if promote {
                debug_assert!(
                    old_htop.at <= old_htop.end && (old_htop.end - old_htop.at) / 8 >= words
                );
                let destination = old_htop.at as *mut u64;
                old_htop.at += words * 8;
                destination
            } else {
                debug_assert!(n_htop.at <= n_htop.end && (n_htop.end - n_htop.at) / 8 >= words);
                let destination = n_htop.at as *mut u64;
                n_htop.at += words * 8;
                destination
            };
            *destination = val;
            for i in 1..words {
                *destination.add(i) = *ptr.add(i);
            }
            let moved = destination as u64 | 2;
            *ptr = moved;
            // Binary references, magic references and external things move with their
            // counted reference: `sweep_off_heap` relinks the copy from the forwarded
            // original, as erts does.
            if val & 63 == SUB_BITS {
                self.sub_bits.push(Term(moved));
            }
            moved
        }
    }

    /// Move every object of the area `start..start + words` (a heap fragment) to `n_htop` in
    /// address order and leave move markers behind.
    // Port of erts/emulator/beam/erl_gc.c:2459 (`move_one_area`), OTP-29.1.1.
    fn move_one_area(&mut self, start: usize, words: usize, n_htop: &mut HeapTop) {
        use crate::raw::{copy_words, load, store};
        let mut at = start;
        let end = start + words * 8;
        // `n_htop` stays in a local while the area is moved, as move_one_area's own
        // `n_htop` parameter, and is written back once.
        let mut top = n_htop.at;
        // The area is a live fragment holding complete objects (`used_size`); the destination
        // was sized for all fragment words before the copy and does not overlap it.
        while at != end {
            let val = load(at);
            let destination = top;
            if val & 3 == 0 {
                let object_words = if val & 63 == ARITY || val & 63 == RECORD {
                    1 + (val >> 6) as usize
                } else {
                    crate::raw::boxed_words(val, at)
                };
                debug_assert!(n_htop.end - top >= object_words * 8);
                top += object_words * 8;
                store(destination, val);
                copy_words(at + 8, destination + 8, object_words - 1);
                let moved = destination as u64 | 2;
                store(at, moved);
                if val & 63 == SUB_BITS {
                    self.sub_bits.push(Term(moved));
                }
                at += object_words * 8;
            } else {
                debug_assert!(n_htop.end - top >= 16);
                top += 16;
                store(destination, val);
                store(destination + 8, load(at + 8));
                store(at, 0);
                store(at + 8, destination as u64 | 1);
                at += 16;
            }
        }
        n_htop.at = top;
    }

    /// Sweep the objects copied to `n_htop` (or, with `INTO_OLD`, to `old_htop`) from
    /// `n_hp` until the scan catches up with the top.
    // Port of erts/emulator/beam/erl_gc.c:1728-1813 (do_minor sweep) and
    // erl_gc.c:2281 (sweep), OTP-29.1.1.
    fn sweep<const INTO_OLD: bool>(&mut self, mut n_hp: usize) {
        // Keep the moving heap tops local while this linear scan runs, as sweep_new_heap
        // keeps n_htop in its local pointer and move_boxed/move_cons update it in place.
        let mut n_htop = self.n_htop;
        let mut old_htop = self.old_htop;
        loop {
            let scan_top = if INTO_OLD { old_htop.at } else { n_htop.at };
            if n_hp == scan_top {
                break;
            }
            debug_assert!(n_hp < scan_top);
            let ptr = n_hp as *mut u64;
            // SAFETY: `n_hp` is below the destination top, so it addresses an initialized
            // word of a completely copied object; this collector alone writes to it.
            unsafe {
                let gval = *ptr;
                // Port of erts' list and boxed cases in `do_minor`/`sweep`: dispatch the
                // common pointer tags directly, leaving the header-tagged object case below.
                if gval & 3 == 1 {
                    let target = (gval & !7) as usize as *mut u64;
                    let val = *target;
                    if val == 0 {
                        *ptr = *target.add(1);
                    } else {
                        let promote = if self.mature.contains(target as usize) {
                            Some(true)
                        } else if self.in_young_gen(target as usize) {
                            Some(INTO_OLD)
                        } else {
                            None
                        };
                        if let Some(promote) = promote {
                            let destination = if promote {
                                debug_assert!(
                                    old_htop.at <= old_htop.end && old_htop.end - old_htop.at >= 16
                                );
                                let destination = old_htop.at as *mut u64;
                                old_htop.at += 16;
                                destination
                            } else {
                                debug_assert!(
                                    n_htop.at <= n_htop.end && n_htop.end - n_htop.at >= 16
                                );
                                let destination = n_htop.at as *mut u64;
                                n_htop.at += 16;
                                destination
                            };
                            *destination = val;
                            *destination.add(1) = *target.add(1);
                            let moved = destination as u64 | 1;
                            *target = 0;
                            *target.add(1) = moved;
                            *ptr = moved;
                        }
                    }
                    #[cfg(debug_assertions)]
                    crate::validate::verify_copied_term_after_collection(self.to, Term(*ptr));
                    n_hp += 8;
                    continue;
                }
                if gval & 3 == 2 {
                    let target = (gval & !7) as usize as *mut u64;
                    let val = *target;
                    if val & 3 == 2 {
                        *ptr = val;
                    } else {
                        let promote = if self.mature.contains(target as usize) {
                            Some(true)
                        } else if self.in_young_gen(target as usize) {
                            Some(INTO_OLD)
                        } else {
                            None
                        };
                        if let Some(promote) = promote {
                            let words = if val & 63 == ARITY || val & 63 == RECORD {
                                1 + (val >> 6) as usize
                            } else {
                                boxed_object_words(val, target)
                            };
                            let destination = if promote {
                                debug_assert!(
                                    old_htop.at <= old_htop.end
                                        && (old_htop.end - old_htop.at) / 8 >= words
                                );
                                let destination = old_htop.at as *mut u64;
                                old_htop.at += words * 8;
                                destination
                            } else {
                                debug_assert!(
                                    n_htop.at <= n_htop.end
                                        && (n_htop.end - n_htop.at) / 8 >= words
                                );
                                let destination = n_htop.at as *mut u64;
                                n_htop.at += words * 8;
                                destination
                            };
                            *destination = val;
                            for index in 1..words {
                                *destination.add(index) = *target.add(index);
                            }
                            let moved = destination as u64 | 2;
                            *target = moved;
                            *ptr = moved;
                            if val & 63 == SUB_BITS {
                                self.sub_bits.push(Term(moved));
                            }
                        }
                    }
                    #[cfg(debug_assertions)]
                    crate::validate::verify_copied_term_after_collection(self.to, Term(*ptr));
                    n_hp += 8;
                    continue;
                }
                // Neither list nor boxed: the tag is TAG_PRIMARY_IMMED1 or the header tag, and
                // bit 0 tells them apart. Testing it, not `gval & 3 == 3`, keeps the dispatch
                // the compare chain of do_minor's switch instead of a jump table on the tag.
                if gval & 1 != 0 {
                    n_hp += 8;
                    continue;
                }
                let kind = gval & 63;
                let (start, words) = if kind == ARITY || kind == RECORD {
                    (1, 1 + (gval >> 6) as usize)
                } else if kind == FUN {
                    (2, 2 + ((gval >> 16) & 255) as usize)
                } else if kind == MAP {
                    // Port of erts/emulator/beam/erl_gc.c:2281 (`sweep`), OTP-29.1.1.
                    // The copied map node is scanned from its header layout in place.
                    let map_type = (gval >> 6) & 3;
                    let object_words = boxed_object_words(gval, ptr);
                    let first_child = if map_type == 1 { 1 } else { 2 };
                    for offset in first_child..object_words {
                        let slot = ptr.add(offset);
                        *slot = self.evacuate::<INTO_OLD>(*slot, &mut n_htop, &mut old_htop);
                        #[cfg(debug_assertions)]
                        crate::validate::verify_copied_term_after_collection(self.to, Term(*slot));
                    }
                    n_hp += object_words * 8;
                    continue;
                } else if kind == SUB_BITS {
                    // The orig field; the byte pointer is rebased in finish_bits.
                    (4, 5)
                } else {
                    // Things without term fields.
                    n_hp += boxed_object_words(gval, ptr) * 8;
                    continue;
                };
                for offset in start..words {
                    let slot = ptr.add(offset);
                    *slot = self.evacuate::<INTO_OLD>(*slot, &mut n_htop, &mut old_htop);
                    #[cfg(debug_assertions)]
                    crate::validate::verify_copied_term_after_collection(self.to, Term(*slot));
                }
                n_hp += words * 8;
            }
        }
        self.n_htop = n_htop;
        self.old_htop = old_htop;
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
        let old_start = self.from.old_words.as_ptr() as usize;
        let in_old = address >= old_start && address < old_start + self.from.old_htop * 8;
        assert!(
            in_fragment || (self.major && in_old),
            "collection found a pointer {address:#x} outside the process heap and literals"
        );
    }

    fn finish_bits(&mut self) {
        // Port of erts/emulator/beam/erl_gc.c:3149-3157 (wrt_bins traversal), OTP-29.1.1.
        // Visit every live writable BinRef, including entries that stayed in the old heap.
        if self.to.owners.is_allocated() {
            let mut writable = self.to.owners.wrt_bins as *mut u64;
            while !writable.is_null() {
                // SAFETY: sweep_off_heap linked only retained, complete BinRef objects here.
                unsafe {
                    let next = *writable.add(2) as *mut u64;
                    writable_gc_visit(Term::from_ptr(writable, 2));
                    writable = next;
                }
            }
        }
        // Port of erts/emulator/beam/erl_bits.h (erl_sub_bits_update_moved), OTP-29.1.1: only
        // a match context over a moved HeapBits gets a new base. A BinRef's Binary does not
        // move, and a volatile SUB_BITS follows `br->val` in ERTS_GET_BITSTRING.
        for &sub in &self.sub_bits {
            // SAFETY: Its orig field has been rewritten by the scan; the owner is live.
            unsafe {
                let ptr = sub.raw_ptr().cast_mut();
                let orig = Term(*ptr.add(4));
                if orig.header().map(|h| h & 63) == Some(HEAP_BITS) {
                    let base = orig.raw_ptr().add(2) as u64;
                    *ptr.add(1) = base | (*ptr.add(1) & 3);
                }
            }
        }
    }

    /// Walk one off-heap list of the abandoned heap and build the new list in source order:
    /// a forwarded thing is replaced by its copy, which carries the counted reference of the
    /// original; a thing in the old generation stays in place when a minor collection leaves
    /// it there; the rest is released. Returns the head of the new list.
    ///
    /// The refc list keeps young things before old ones, so a minor collection links the
    /// remaining tail at the first old thing without visiting it. The writable list is walked
    /// whole, because writable binaries may live on the old heap.
    // Port of erts/emulator/beam/erl_gc.c (sweep_off_heap), OTP-29.1.1.
    fn sweep_off_heap_list(
        &mut self,
        source_head: usize,
        writable: bool,
        old_block: Area,
    ) -> usize {
        let mut head = 0usize;
        let mut last = 0usize;
        let mut source = source_head;
        while source != 0 {
            let ptr = source as *const u64;
            let thing = crate::heap::load(ptr);
            let next = crate::heap::load(ptr.wrapping_add(2)) as usize;
            let keep = if thing & 3 == 2 {
                let copy = (thing & !3) as usize;
                let words = off_heap_node_overhead_words(copy);
                self.to.add_vheap(old_block.contains(copy), words);
                Some(copy)
            } else if !self.major && self.old.contains(source) {
                Some(source)
            } else {
                release_off_heap_node(source);
                None
            };
            if let Some(node) = keep {
                if last == 0 {
                    head = node;
                } else {
                    crate::heap::store((last as *mut u64).wrapping_add(2), node as u64);
                }
                last = node;
                if !writable && node == source {
                    // The rest of the list is on the old heap and needs no attention.
                    return head;
                }
            }
            source = next;
        }
        if last != 0 {
            crate::heap::store((last as *mut u64).wrapping_add(2), 0);
        }
        head
    }

    /// Sweep the refc list, then the separate writable list, before releasing from-space.
    // Port of erts/emulator/beam/erl_gc.c:2996-3289 (sweep_off_heap), OTP-29.1.1.
    fn sweep_off_heap(&mut self) {
        let (refc_head, writable_head) = (self.to.abi.off_heap.first, self.from.owners.wrt_bins);
        if refc_head == 0 && writable_head == 0 && !self.to.has_off_heap_state() {
            return;
        }
        let old_block = if self.major {
            Area::EMPTY
        } else {
            let start = self.to.old_words.as_ptr() as usize;
            Area {
                start,
                end: start + self.to.old_words.len() * 8,
            }
        };
        let refc = self.sweep_off_heap_list(refc_head, false, old_block);
        let writable = self.sweep_off_heap_list(writable_head, true, old_block);
        self.to.abi.off_heap.first = refc;
        if let Some(owners) = self.from.owners.as_mut() {
            owners.wrt_bins = 0;
        }
        self.to.owners.wrt_bins = writable;
        if self.to.has_off_heap_state() {
            self.to.abi.off_heap.overhead = self.to.bin_vheap;
        }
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
    /// Maximum stack, heap, and process fragment words in the CLA slice estimate.
    // Port of erts/emulator/beam/beam_bif_load.c:976 (`erts_check_copy_literals_gc_need_max_reds`), OTP-29.1.1.
    pub fn literal_scan_words(&self) -> usize {
        let abandoned = self.abandoned_heap().map_or(0, |heap| heap.block_words);
        let heap_fragments = self
            .mbufs()
            .map(|(_, used)| used)
            .chain(self.msg_frag.iter().map(crate::heap::MsgFrag::len))
            .fold(0_usize, usize::saturating_add);
        self.stack_words()
            .saturating_add(self.htop_index())
            .saturating_add(abandoned)
            .saturating_add(self.old_htop)
            .saturating_add(heap_fragments)
    }

    /// Scan the stack range used by `erts_check_copy_literals_gc_need`.
    // Port of erts/emulator/beam/beam_bif_load.c:1033-1034, OTP-29.1.1.
    pub fn copy_literal_stack_reference(
        &self,
        is_area_pointer: impl FnMut(Term) -> bool,
    ) -> (bool, usize) {
        let words = self.stack_words();
        (
            Self::any_heap_reference_words(
                self.words.as_ptr().cast::<u64>(),
                self.stop_index(),
                words,
                false,
                &mut { is_area_pointer },
            ),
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
            Self::any_heap_reference_words(
                self.words.as_ptr().cast::<u64>(),
                0,
                words,
                true,
                &mut { is_area_pointer },
            ),
            words,
        )
    }

    /// Scan an abandoned heap allocation, including its heap filler, as erts does.
    // Port of erts/emulator/beam/beam_bif_load.c:1039-1044, OTP-29.1.1.
    pub fn copy_literal_abandoned_heap_reference(
        &self,
        is_area_pointer: impl FnMut(Term) -> bool,
    ) -> (bool, usize) {
        let Some(abandoned) = self.abandoned_heap() else {
            return (false, 0);
        };
        let words = abandoned.block_words;
        (
            Self::any_heap_reference_words(abandoned.start as *const u64, 0, words, true, &mut {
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
        let words = self.old_htop;
        (
            Self::any_heap_reference_words(
                self.old_words.as_ptr().cast::<u64>(),
                0,
                words,
                true,
                &mut { is_area_pointer },
            ),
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

    /// Scan `msg_frag` heap fragments in their list order.
    // Port of erts/emulator/beam/beam_bif_load.c:1078-1094, OTP-29.1.1.
    pub fn copy_literal_message_fragments_reference(
        &self,
        mut is_area_pointer: impl FnMut(Term) -> bool,
    ) -> (bool, usize) {
        let mut scanned = 0_usize;
        for fragment in &self.msg_frag {
            for (start, words) in fragment.areas() {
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
        }
        (false, scanned)
    }

    /// Return whether initialized process storage contains a direct pointer into an area.
    /// Port of erts/emulator/beam/beam_bif_load.c:1240 (`any_heap_refs`), OTP-29.1.1.
    pub fn has_heap_reference(&self, mut is_area_pointer: impl FnMut(Term) -> bool) -> bool {
        let young = Self::any_heap_reference_words(
            self.words.as_ptr().cast::<u64>(),
            0,
            self.htop_index(),
            true,
            &mut is_area_pointer,
        );
        if young {
            return true;
        }
        let stack = Self::any_heap_reference_words(
            self.words.as_ptr().cast::<u64>(),
            self.stop_index(),
            self.words.len() - self.stop_index(),
            false,
            &mut is_area_pointer,
        );
        if stack {
            return true;
        }
        if Self::any_heap_reference_words(
            self.old_words.as_ptr().cast::<u64>(),
            0,
            self.old_htop,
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
    pub(crate) fn words_have_heap_reference(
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
        let young = self.words.as_ptr() as usize;
        let in_young = first >= young && last < young + self.words.len() * 8;
        let in_fragment = self
            .heap_frag_areas()
            .any(|(start, used)| first >= start && last < start + used * 8);
        assert!(
            in_young || in_fragment || self.detached,
            "filler outside the heap"
        );
        crate::heap::store(ptr, ((words as u64 - 1) << 6) | crate::POS_BIG);
    }

    /// Whether a pointer belongs to this process's initialized heap storage.
    pub fn owns_term(&self, term: Term) -> bool {
        if !term.is_pointer() {
            return false;
        }
        let address = (term.bits() & !7) as usize;
        self.words.contains_initialized(address, self.htop_index())
            || self.old_words.contains_initialized(address, self.old_htop)
            || self.in_heap_frag_area(address)
    }

    /// Like `owns_term`, but resolves fragment ownership through `index`, which
    /// is brought up to date first. Avoids a linear fragment scan per term when
    /// a root scan visits many terms of a heap with many fragments.
    pub fn owns_term_indexed(&self, term: Term, index: &mut FragmentIndex) -> bool {
        if !term.is_pointer() {
            return false;
        }
        let address = (term.bits() & !7) as usize;
        if self.words.contains_initialized(address, self.htop_index())
            || self.old_words.contains_initialized(address, self.old_htop)
        {
            return true;
        }
        index.sync(self);
        index
            .ranges
            .range(..=address)
            .next_back()
            .is_some_and(|(_, end)| address < *end)
    }

    /// Allocate a heap fragment and return its pointer after it enters the owner list.
    pub fn gc_fragment(&mut self, words: usize) -> *mut u64 {
        self.heap_fragment(words)
    }

    /// Send every allocation to a separate growable heap until [`ProcessHeap::end_detached`].
    ///
    /// Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_process_info), OTP-29.1.1: erts
    /// builds the answer to a signal request in the reply message's own heap fragment, so the
    /// target's young heap, fragments and off-heap lists never see it. Terms built meanwhile
    /// live only until `end_detached`.
    pub fn begin_detached(&mut self) {
        self.owners.detached = Some(Box::new(VecHeap::new()));
        self.detached = true;
        // `HAllocX` tests `!HEAP_START(p)` (erl_vm.h:157). Clearing `c_p->heap` sends the
        // fast path to `erts_heap_alloc` without loading an Arinsal-only flag.
        self.abi.heap = std::ptr::null_mut();
    }

    /// Whether allocations currently go to the detached heap.
    pub fn is_detached(&self) -> bool {
        self.detached
    }

    /// Drop the detached heap and everything built in it.
    pub fn end_detached(&mut self) {
        self.detached = false;
        self.owners.detached = None;
        self.refresh_native_heap_bounds();
    }

    /// Total words in the contiguous young heap and stack allocation.
    pub fn capacity_words(&self) -> usize {
        self.words.len()
    }

    /// Young heap capacity in words, for `process_info(heap_size)`.
    // erts `HEAP_SIZE(p)` keeps the size of an abandoned heap until the delayed collection.
    pub fn heap_size_words(&self) -> usize {
        self.abandoned_heap()
            .map_or(self.words.len(), |abandoned| abandoned.block_words)
    }

    /// Young heap, old heap, and fragment capacity in words.
    pub fn total_heap_size_words(&self) -> usize {
        self.heap_size_words() + self.old_words.len() + self.abi.mbuf_sz
    }

    /// Words allocated on the active heap since the high-water mark (`p->htop - p->high_water`).
    pub fn words_since_high_water(&self) -> usize {
        self.htop_index().saturating_sub(self.high_water_index())
    }

    /// Whether a delayed collection left a young heap behind (erts `p->abandoned_heap != NULL`).
    pub fn has_abandoned_heap(&self) -> bool {
        !self.abandoned_heap.is_empty()
    }

    /// The young heap a delayed collection abandoned, if any (erts `p->abandoned_heap`).
    pub(crate) fn abandoned_heap(&self) -> Option<AbandonedHeap> {
        if self.abandoned_heap.is_empty() {
            return None;
        }
        Some(AbandonedHeap {
            start: self.abandoned_heap.as_ptr() as usize,
            used: self.abandoned_used,
            high_water: self.abandoned_high_water,
            block_words: self.abandoned_heap.len(),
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
        let words = stack + need + DELAY_GC_EXTRA_FREE + S_RESERVED;
        // erl_gc.c:532: `hfrag = new_message_buffer(hsz + 1)`, `p->heap = &hfrag->mem[0]`.
        let mut next = crate::heap::WordBlock::in_heap_frag(words);
        let next_stop = words - stack;
        let stack_move = MoveRange {
            old_start: self.words.as_ptr() as usize + self.stop_index() * 8,
            old_end: self.words.as_ptr() as usize + self.words.len() * 8,
            new_start: next.as_ptr() as usize + next_stop * 8,
        };
        // Port of erl_gc.c:520 (copy_erlang_stack): frame pointers move with the stack.
        for (destination, &word) in next.words_mut()[next_stop..]
            .iter_mut()
            .zip(&self.words.words()[self.stop_index()..])
        {
            *destination = match classify_stack_word(word, stack_move) {
                StackWord::FramePtr(address) => rebase_address(address, stack_move) as u64,
                StackWord::Term(_) => word,
            };
        }
        // erl_gc.c:563-566: the hole above htop is one heap filler (erts_write_heap_filler), not
        // a clear of every word. A scan of the abandoned heap steps over it in O(1).
        let used = self.htop_index();
        let hole = self.words.len().saturating_sub(used);
        if hole > 0 {
            self.words.words_mut()[used] = ((hole as u64 - 1) << 6) | crate::POS_BIG;
        }
        // The mature boundary is an address in the block that is about to move out.
        let old_high_water = self.high_water_index();
        let abandoned = std::mem::replace(&mut self.words, next);
        self.refresh_native_heap_bounds();
        if self.has_abandoned_heap() {
            // Port of erl_gc.c:546-558: the active heap already is a fragment; it joins
            // the mbuf list.
            let hfrag = abandoned.into_heap_frag();
            debug_assert!(!hfrag.has_off_heap());
            hfrag.set_used_size(used);
            self.abi.mbuf_sz += used;
            self.abi.mbuf.push(hfrag);
        } else {
            self.abandoned_heap = abandoned;
            self.abandoned_used = used;
            self.abandoned_high_water = old_high_water;
        }
        self.set_htop_index(0);
        self.set_stop_index(next_stop);
        // Port of erl_gc.c:578-581: the high-water mark points into the current heap.
        self.set_high_water_index(0);
    }

    /// Old generation capacity in words.
    pub fn old_heap_words(&self) -> usize {
        self.old_words.len()
    }

    /// Number of heap fragments attached to this heap.
    pub fn fragment_count(&self) -> usize {
        self.abi.mbuf.iter().count() + self.msg_frag.len() + usize::from(self.has_abandoned_heap())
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
            old_heap_block_size: self.old_words.len(),
            heap_block_size: self.heap_size_words(),
            // `MBUF_SIZE(p)`, not the sum of the fragments: erts_nif_call_function frees the
            // fragments of a NIF call without giving back their words.
            mbuf_size: self.abi.mbuf_sz
                + self
                    .msg_frag
                    .iter()
                    .map(crate::heap::MsgFrag::len)
                    .sum::<usize>(),
            recent_size: abandoned
                .map_or(self.high_water_index(), |abandoned| abandoned.high_water),
            stack_size: self.words.len() - self.stop_index(),
            old_heap_size: self.old_htop,
            heap_size: abandoned.map_or(self.htop_index(), |abandoned| abandoned.used),
        }
    }

    /// Number of allocated words in the old generation.
    pub fn old_used_words(&self) -> usize {
        self.old_htop
    }

    /// Capacity of the old heap block.
    pub fn old_heap_block_size(&self) -> usize {
        self.old_words.len()
    }

    /// Words allocated in the young heap at the last collection.
    pub fn recent_words(&self) -> usize {
        self.high_water_index()
    }

    /// Minimum young heap size configured for this process.
    pub fn min_heap_size_words(&self) -> usize {
        self.min_heap_size as usize
    }

    /// Number of minor collections since the latest full sweep.
    pub fn minor_gcs(&self) -> u16 {
        self.minor_since_major
    }

    /// Minor collections allowed before a full sweep.
    pub fn fullsweep_after(&self) -> u16 {
        self.fullsweep_after
    }

    /// Whether the next collection is a full sweep.
    // Port of erts/emulator/beam/erl_gc.c:694 and 831 (`F_NEED_FULLSWEEP ||
    // GEN_GCS >= MAX_GEN_GCS`), OTP-29.1.1.
    pub fn collection_is_major(&self) -> bool {
        self.has_flag(crate::pflags::F_NEED_FULLSWEEP)
            || self.minor_since_major >= self.fullsweep_after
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
        (self.old_words.is_empty() && mature == 0)
            || (!self.old_words.is_empty()
                && (mature > self.old_words.len().saturating_sub(self.old_htop)
                    || self.owners.vheap_old_size() <= self.owners.vheap_old()))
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
        let start = self.old_words.as_ptr() as usize;
        address >= start && address < start + self.old_htop * 8
    }

    /// Check that every old-generation term field avoids the young heap and fragments.
    pub fn old_generation_is_closed(&self) -> bool {
        let young_start = self.words.as_ptr() as usize;
        let young_end = young_start + self.htop_index() * 8;
        let mut index = 0;
        while index < self.old_htop {
            // SAFETY: The scan index is inside the initialized old heap.
            let ptr = unsafe { self.old_words.as_ptr().add(index).cast::<u64>() };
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
        self.fullsweep_after = count;
    }

    /// Set the minimum young heap capacity in words.
    pub fn set_min_heap_size(&mut self, words: usize) {
        // Port of erl_gc.c:345-349 (`next_heap_size`) and bif.c:2120-2129
        // (`min_heap_size`), OTP-29.1.1.
        self.min_heap_size = u32::try_from(erts_next_heap_size(words, 0)).unwrap_or(u32::MAX);
    }

    /// Number of live stack words.
    pub fn stack_words(&self) -> usize {
        self.words.len() - self.stop_index()
    }

    /// The live stack words in stack order, as raw words.
    #[inline]
    pub fn stack_raw_words(&self) -> &[u64] {
        &self.words.words()[self.stop_index()..]
    }

    /// Iterate over live stack words in stack order without an indexed bounds check per word.
    #[inline]
    pub fn stack_terms(&self) -> impl ExactSizeIterator<Item = Term> + '_ {
        self.words.words()[self.stop_index()..]
            .iter()
            .copied()
            .map(Term)
    }

    /// Make the next collection sweep both generations (`FLAGS(p) |= F_NEED_FULLSWEEP`).
    // Port of erts/emulator/beam/erl_gc.c:844, 1027, 1164 and bif.c:4081, OTP-29.1.1.
    pub fn request_full_sweep(&mut self) {
        self.set_flag(crate::pflags::F_NEED_FULLSWEEP, true);
    }

    /// Read a stack word relative to the current stack pointer.
    #[inline]
    pub fn stack_get(&self, index: usize) -> Option<Term> {
        self.words.get(self.stop_index() + index).map(|word| {
            // SAFETY: A live stack slot is initialized before collection.
            let term = Term(unsafe { *word.get() });
            // g_asan
            #[cfg(any(feature = "validate-terms", debug_assertions))]
            crate::validate::check_if_active(self, term, "ProcessHeap::stack_get");
            term
        })
    }

    /// Replace a live stack word.
    pub fn stack_set(&mut self, index: usize, value: Term) -> bool {
        if let Some(word) = self.words.get(self.stop_index() + index) {
            // SAFETY: Exclusive process access permits writing this live slot.
            unsafe { *word.get() = value.0 };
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
            roots,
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
        roots: &mut [Term],
        extra: &mut [Term],
        min_free: usize,
        live_hf_end: usize,
    ) -> GcStats {
        let mut root_slots = GcRootSet::new();
        root_slots.push(roots);
        let mut extra_slots = GcRootSet::new();
        extra_slots.push(extra);
        let ygen_usage = self.young_gen_usage();
        self.collect_with_root_slots(
            &mut root_slots,
            &mut extra_slots,
            min_free,
            &mut (),
            false,
            (live_hf_end, ygen_usage),
        )
    }

    /// [`ProcessHeap::collect`] for a process with an on-heap message queue: `messages`
    /// holds the queued messages as `(term, seq_trace token, attached data)`. The attached
    /// data counts as young-generation usage, and after copying it moves onto the new heap;
    /// each moved entry's data becomes `None` and its term and token point into this heap.
    // Port of erts/emulator/beam/erl_gc.c:606-644 (young_gen_usage, FS_ON_HEAP_MSGQ) and
    // erl_gc.c:1500-1501, 1947-1948 (move_msgs_to_heap after do_minor/do_major), OTP-29.1.1.
    pub fn collect_with_messages(
        &mut self,
        roots: &mut [Term],
        extra: &mut [Term],
        min_free: usize,
        messages: &mut [(Term, Term, Option<crate::message::MessageHeap>)],
    ) -> GcStats {
        let mut root_slots = GcRootSet::new();
        root_slots.push(roots);
        let mut extra_slots = GcRootSet::new();
        extra_slots.push(extra);
        let mut messages = messages;
        let ygen_usage = self.young_gen_usage() + messages.attached_words();
        self.collect_with_root_slots(
            &mut root_slots,
            &mut extra_slots,
            min_free,
            &mut messages,
            true,
            (crate::raw::heap_frag::INVALID_HFRAG_PTR, ygen_usage),
        )
    }

    /// Collect using roots that remain in their owning structures while they are rewritten.
    /// `msgq` is the private message queue; `on_heap_msgq` is `FS_ON_HEAP_MSGQ`: its attached
    /// data counts as young usage and moves onto the heap after the copy. The last argument
    /// is `(live_hf_end, ygen_usage)`, two arguments of `garbage_collect`: `live_hf_end` is
    /// `ERTS_INVALID_HFRAG_PTR` unless a BIF epilogue collects, and `ygen_usage` is
    /// `young_gen_usage` (with the attached data of an on-heap message queue) as
    /// `garbage_collect` took it when it started, before any `trace_gc`.
    pub fn collect_with_root_slots<'a>(
        &mut self,
        roots: &mut GcRootSet<'a>,
        extra: &mut GcRootSet<'a>,
        min_free: usize,
        msgq: &mut dyn GcMessageQueue,
        on_heap_msgq: bool,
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
            ranges.sort_unstable_by_key(|&(start, _)| start);
            ranges
        };
        // `erl_gc.c:3285` sizes the old virtual heap from MSO(p).overhead before sweep_off_heap.
        let off_heap_overhead = self.abi.off_heap.overhead;
        let major = self.collection_is_major() || self.minor_attempt_fails(mature_words);
        let stack = self.stack_words();
        let source_words = ygen_usage;
        // Port of erl_gc.c:642 (`young_gen_usage` heap top) and erl_gc.c:1875
        // (`major_collection` adds the old heap). Usage is an upper bound on
        // survivors: a copying collector cannot move more words than are allocated.
        let size_before = if major {
            source_words.saturating_add(self.old_htop)
        } else {
            source_words
        };
        // Port of erl_gc.c:1492 (`minor_collection`) and erl_gc.c:1879
        // (`major_collection`). erts sizes to-space from the larger of live
        // usage and the requested allocation, then adjusts after copying.
        // Minor GC adds S_RESERVED to `need` before sizing; major GC adds it
        // directly to the live-data total.
        // Port of erl_gc.c:1492-1493 and 1879, OTP-29.1.1.
        let new_sz = stack.saturating_add(if major {
            size_before.saturating_add(S_RESERVED)
        } else {
            size_before.max(min_free.saturating_add(S_RESERVED))
        });
        let mut capacity = next_heap_size(new_sz, 0, self.min_heap_size as usize);
        if major && self.has_flag(crate::pflags::F_HEAP_GROW) && capacity == self.heap_size_words()
        {
            capacity = next_heap_size(capacity, 1, self.min_heap_size as usize);
        }
        // Match the embedded ERTS vheap state without materializing an empty owner
        // box when a previous collection left only default values behind.
        let old_vheap = self.owners.has_collection_state().then(|| {
            (
                self.owners.vheap_min(),
                self.owners.vheap_old_size(),
                if major { 0 } else { self.owners.vheap_old() },
            )
        });
        if !major && self.old_words.is_empty() && mature_words > 0 {
            // Port of erl_gc.c:1471 (`erts_next_heap_size(size_before, 1)`):
            // the first old heap is one step larger than the mature data.
            let old_capacity = next_heap_size(source_words, 1, 0);
            self.old_words =
                self.new_block(old_capacity, arinsal_alloc::typed::ErtsAlcType::OLD_HEAP);
        }
        let to_words = self.new_block(capacity, arinsal_alloc::typed::ErtsAlcType::HEAP);
        // The cursors are addresses in the block that is about to move out: read them first.
        let (from_htop, from_stop) = (self.htop_index(), self.stop_index());
        let mut from = FromSpace {
            words: std::mem::replace(&mut self.words, to_words),
            htop: from_htop,
            stop: from_stop,
            old_words: if major {
                std::mem::take(&mut self.old_words)
            } else {
                crate::heap::WordBlock::default()
            },
            #[cfg(debug_assertions)]
            old_htop: self.old_htop,
            owners: std::mem::take(&mut self.owners),
            mbuf: self.abi.mbuf.take(),
            msg_frag: std::mem::take(&mut self.msg_frag),
            abandoned_heap: std::mem::take(&mut self.abandoned_heap),
        };
        self.refresh_native_heap_bounds();
        self.set_htop_index(0);
        self.set_stop_index(capacity - stack);
        self.set_high_water_index(0);
        if major {
            self.old_htop = 0;
        }
        if major {
            // Port of erts/emulator/beam/erl_gc.c:1908 (major_collection:
            // `FLAGS(p) &= ~(F_HEAP_GROW|F_NEED_FULLSWEEP)`), OTP-29.1.1.
            self.set_flag(
                crate::pflags::F_HEAP_GROW | crate::pflags::F_NEED_FULLSWEEP,
                false,
            );
        }
        self.minor_since_major = if major {
            0
        } else {
            self.minor_since_major.saturating_add(1)
        };
        self.bin_vheap = 0;
        self.abi.mbuf_sz = 0;
        self.abandoned_used = 0;
        self.abandoned_high_water = 0;
        self.detached = false;
        self.set_gc_enabled(true);
        // Port of erts/emulator/beam/erl_gc.c:934 and 1100 (`FLAGS(p) &= ~F_FORCE_GC`),
        // OTP-29.1.1.
        self.set_force_gc(false);
        if let Some((min, old_size, old)) = old_vheap {
            self.owners.vheap.min = min;
            self.owners.vheap.old_size = old_size;
            self.owners.vheap.old = old;
        }
        let stack_move = MoveRange {
            old_start: from.words.as_ptr() as usize + from.stop * 8,
            old_end: from.words.as_ptr() as usize + from.words.len() * 8,
            new_start: self.words.as_ptr() as usize + self.stop_index() * 8,
        };
        let young_start = from.words.as_ptr() as usize;
        let young = Area {
            start: young_start,
            end: young_start + from.htop * 8,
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
            let old_start = self.old_words.as_ptr() as usize;
            (
                mature,
                Area {
                    start: old_start,
                    end: old_start + self.old_htop * 8,
                },
            )
        };
        let n_heap = self.words.as_ptr() as usize;
        let old_heap = self.old_words.as_ptr() as usize;
        let tenured_from = old_heap + self.old_htop * 8;
        let mut copier = Copier {
            n_htop: HeapTop {
                at: n_heap,
                end: n_heap + self.stop_index() * 8,
            },
            old_htop: HeapTop {
                at: tenured_from,
                end: old_heap + self.old_words.len() * 8,
            },
            from: &mut from,
            to: self,
            major,
            young,
            mature,
            old,
            literals: {
                let (start, end) = crate::literal::literal_area();
                Area { start, end }
            },
            #[cfg(debug_assertions)]
            fragment_ranges,
            sub_bits: Vec::new(),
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
                copier.move_one_area(frag.mem() as usize, frag.used_size(), &mut n_htop);
                qb = frag.next();
            }
        }
        roots.evacuate::<false>(&mut copier, &mut n_htop, &mut old_htop);
        extra.evacuate::<false>(&mut copier, &mut n_htop, &mut old_htop);
        msgq.for_each_heap_root(&mut |term| {
            term.0 = copier.evacuate::<false>(term.0, &mut n_htop, &mut old_htop);
        });
        // Port of erts/emulator/beam/erl_gc.c:1679-1720 (do_minor root loop over the stack)
        // and erl_gc.c:520 (copy_erlang_stack), OTP-29.1.1: words with the header tag are
        // continuation pointers or frame pointers; only frame pointers into the stack move.
        let source = copier.from.words.as_ptr() as usize + copier.from.stop * 8;
        let destination = copier.to.words.as_ptr() as usize + copier.to.stop_index() * 8;
        for i in 0..stack {
            // SAFETY: The live source and reserved destination stack slots are distinct
            // words of two live heap blocks, `stack` words each.
            unsafe {
                let raw = *((source + i * 8) as *const u64);
                *((destination + i * 8) as *mut u64) = if raw & 3 != 0 {
                    copier.evacuate::<false>(raw, &mut n_htop, &mut old_htop)
                } else if stack_move.old_start <= raw as usize
                    && (raw as usize) < stack_move.old_end
                {
                    rebase_address(raw as usize, stack_move) as u64
                } else {
                    raw
                };
            }
        }
        copier.n_htop = n_htop;
        copier.old_htop = old_htop;
        // Port of erts/emulator/beam/erl_gc.c:1728-1823 (do_minor), OTP-29.1.1: sweep the
        // new heap, then the tenured objects, whose young referents are tenured as well.
        copier.sweep::<false>(n_heap);
        copier.sweep::<true>(tenured_from);
        copier.to.set_htop_index((copier.n_htop.at - n_heap) / 8);
        copier.to.old_htop = (copier.old_htop.at - old_heap) / 8;
        copier.sweep_off_heap();
        copier.finish_bits();
        copier.to.set_high_water_index(copier.to.htop_index());
        let promoted = ((copier.old_htop.at - tenured_from) / 8) as u64;
        drop(copier);
        // The emptied `msg_frag` vector serves the next cycle instead of a malloc/free per GC.
        let spare = from.release(self.alloc_ix);
        if self.msg_frag.is_empty() && spare.capacity() != 0 {
            self.msg_frag = spare;
        }
        // Port of erts/emulator/beam/erl_gc.c:203-217 (move_msgs_to_heap) as called at
        // erl_gc.c:1500-1501 and 1947-1948, OTP-29.1.1: after the copy, before the resize.
        if on_heap_msgq {
            let pre_overhead = self.bin_vheap;
            msgq.move_msgs_to_heap(self);
            if pre_overhead != self.bin_vheap {
                self.abi.bin_vheap_sz = next_vheap_size(
                    self.bin_vheap,
                    self.abi.bin_vheap_sz,
                    self.owners.vheap_min(),
                );
            }
        }
        // erts resize_new_heap offsets the on-heap queue with the rest of the root set.
        let adjusted = self.adjust_young_heap(major, min_free, roots, extra, msgq);
        // erl_gc.c:1506/1952: `size_after` includes the moved message data.
        let copied = self.htop_index() as u64;
        #[cfg(debug_assertions)]
        {
            self.verify_stack_words();
        }
        // Verify all roots after collection so stale pointers fail where they enter.
        #[cfg(debug_assertions)]
        roots.for_each_mut(|root| {
            crate::validate::verify_roots_after_collection(self, std::slice::from_ref(&*root), &[])
        });
        #[cfg(debug_assertions)]
        extra.for_each_mut(|root| {
            crate::validate::verify_roots_after_collection(self, std::slice::from_ref(&*root), &[])
        });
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
        // Port of erts/emulator/beam/erl_gc.c:3284-3289 (sweep_off_heap), OTP-29.1.1.
        if major && self.has_off_heap_state() {
            self.owners.vheap.old = 0;
            self.owners.vheap.old_size = next_vheap_size(
                off_heap_overhead,
                self.owners.vheap_old_size(),
                self.owners.vheap_min(),
            );
        }
        self.abi.bin_vheap_sz = next_vheap_size(
            self.bin_vheap,
            self.abi.bin_vheap_sz,
            self.owners.vheap_min(),
        );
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
        let extra_old_heap_size = if self.old_words.is_empty() && mature_words != 0 {
            next_heap_size(source_words, 1, 0)
        } else {
            0
        };
        let old_heap_capacity = if self.old_words.is_empty() {
            extra_old_heap_size
        } else {
            self.old_words.len()
        };
        let need = min_free + S_RESERVED;
        let young_capacity = next_heap_size(
            young_free + source_words.max(need),
            0,
            self.min_heap_size as usize,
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
        let size_before = source_words + self.old_htop;
        let capacity = next_heap_size(
            self.stack_words() + size_before + S_RESERVED,
            0,
            self.min_heap_size as usize,
        );
        let capacity =
            if capacity == self.heap_size_words() && self.has_flag(crate::pflags::F_HEAP_GROW) {
                next_heap_size(capacity, 1, self.min_heap_size as usize)
            } else {
                capacity
            };
        MaxHeapCollectionCheck {
            total_heap_size: size_before
                + self.old_words.len().saturating_sub(self.old_htop)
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
        self.collect_hibernate_root_slots(&mut root_slots, &mut extra_slots, &mut (), ygen_usage)
    }

    /// Hibernate after collecting roots in their owning structures.
    pub fn collect_hibernate_root_slots<'a>(
        &mut self,
        roots: &mut GcRootSet<'a>,
        extra: &mut GcRootSet<'a>,
        msgq: &mut dyn GcMessageQueue,
        ygen_usage: usize,
    ) -> GcStats {
        self.request_full_sweep();
        let stats = self.collect_with_root_slots(
            roots,
            extra,
            0,
            msgq,
            false,
            (crate::raw::heap_frag::INVALID_HFRAG_PTR, ygen_usage),
        );
        let exact = self
            .htop_index()
            .saturating_add(S_RESERVED)
            .saturating_add(self.stack_words());
        if exact != self.words.len() {
            self.relocate_young(exact, roots, extra, msgq);
        }
        self.set_flag(crate::pflags::F_HEAP_GROW, false);
        stats
    }

    /// Apply the post-copy heap policy used by erts.
    fn adjust_young_heap<'a>(
        &mut self,
        major: bool,
        min_free: usize,
        roots: &mut GcRootSet<'a>,
        extra: &mut GcRootSet<'a>,
        msgq: &mut dyn GcMessageQueue,
    ) -> bool {
        let stack = self.stack_words();
        let need_after = self
            .htop_index()
            .saturating_add(min_free)
            .saturating_add(stack)
            .saturating_add(S_RESERVED);
        let capacity = self.words.len();
        let old_len = self.old_words.len();
        let wanted = if major {
            self.set_flag(crate::pflags::F_HEAP_GROW, false);
            if need_after > capacity {
                // Port of erl_gc.c:2073 (`adjust_after_fullsweep`).
                Some(next_heap_size(need_after, 0, self.min_heap_size as usize))
            } else if need_after.saturating_mul(4) > capacity.saturating_mul(3) {
                // Port of erl_gc.c:2076 (`adjust_after_fullsweep`): defer growth.
                self.set_flag(crate::pflags::F_HEAP_GROW, true);
                None
            } else if need_after.saturating_mul(4) < capacity
                && capacity > (self.min_heap_size as usize).max(233)
            {
                // Port of erl_gc.c:2081 (`adjust_after_fullsweep`).
                Some(next_heap_size(
                    need_after.saturating_mul(2),
                    0,
                    self.min_heap_size as usize,
                ))
            } else {
                None
            }
        } else if need_after > capacity {
            // Port of erl_gc.c:1552 (`grow_new_heap`).
            Some(next_heap_size(need_after, 0, self.min_heap_size as usize))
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
            let minimum = wanted.max(self.min_heap_size as usize);
            let minimum = next_heap_size(minimum, 0, self.min_heap_size as usize);
            (minimum < capacity).then_some(minimum)
        } else {
            None
        };
        if let Some(wanted) = wanted
            && wanted != capacity
        {
            self.relocate_young(wanted, roots, extra, msgq);
            return true;
        }
        false
    }

    /// Copy the attached data of a queued message onto the heap top, rebase `refs` (the
    /// message term and its seq_trace token) and adopt its off-heap objects; the data is
    /// freed. The collection sized the heap to hold it.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:8851-8880 (move_msg_to_heap) and
    // erl_gc.c:2514-2611 (erts_copy_one_frag), OTP-29.1.1.
    pub fn move_message_heap(&mut self, mut data: crate::message::MessageHeap, refs: &mut [Term]) {
        match &mut data {
            crate::message::MessageHeap::Heap(fragment) => {
                let range = self.copy_one_frag(fragment.words(), refs);
                rebase_binref_chains_to_range(&mut fragment.off_heap, range);
                self.absorb_off_heap(std::mem::take(&mut fragment.off_heap), fragment.bin_vheap);
            }
            crate::message::MessageHeap::Node(fragment) => {
                if fragment.has_next() {
                    self.move_multi_message_fragments(fragment, refs);
                } else {
                    self.move_node_fragment(fragment.fragment_mut(), refs);
                }
            }
        }
        // free_message_buffer
        drop(data);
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
        let range = self.copy_one_frag(fragment.words(), refs);
        rebase_binref_chains_to_range(fragment.owners_mut(), range);
        let (off_heap, bin_vheap) = fragment.take_data();
        self.absorb_off_heap(off_heap, bin_vheap);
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
        let destination = self
            .words
            .as_ptr()
            .cast::<u64>()
            .cast_mut()
            .wrapping_add(at);
        let mut copied = 0usize;
        fragment.for_each_fragment_mut(|source| {
            let source_base = source.as_ptr();
            let source_words = source.used();
            let mut offset = 0usize;
            while offset < source_words {
                let source_word = source_base.wrapping_add(offset);
                let header = crate::raw::load(source_word as usize);
                let boxed = header & 3 == 0;
                let object_words = if boxed {
                    crate::raw::boxed_object_words(header, source_word)
                } else {
                    2
                };
                assert!(
                    offset + object_words <= source_words,
                    "message fragment ends inside a heap object"
                );
                let target = destination.wrapping_add(copied + offset);
                crate::raw::copy_heap_words(source_word, target, object_words);
                let moved = Term::from_ptr(target, if boxed { 2 } else { 1 });
                if boxed {
                    crate::raw::store(source_word as usize, moved.word());
                } else {
                    crate::raw::store(source_word as usize, Term::NON_VALUE.word());
                    crate::raw::store(source_word.wrapping_add(1) as usize, moved.word());
                }
                offset += object_words;
            }
            copied += source_words;
        });
        debug_assert_eq!(copied, words);
        self.set_htop_index(at + words);

        for term in refs {
            *term = follow_moved_message_term(*term);
        }
        follow_moved_message_objects(destination, words);

        fragment.for_each_fragment_mut(|source| {
            let owners = source.owners_mut();
            rebase_moved_off_heap_chain(&mut owners.off_heap_first);
            rebase_moved_off_heap_chain(&mut owners.wrt_bins);
            let (off_heap, bin_vheap) = source.take_data();
            self.absorb_off_heap(off_heap, bin_vheap);
        });
    }

    /// Copy `block` onto the heap top and offset its pointers and `refs` by the distance.
    // Port of erts/emulator/beam/erl_gc.c:2514-2611 (erts_copy_one_frag), OTP-29.1.1.
    fn copy_one_frag(&mut self, block: &[u64], refs: &mut [Term]) -> MoveRange {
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
        self.words.words_mut()[at..at + words].copy_from_slice(block);
        let range = MoveRange {
            old_start: block.as_ptr() as usize,
            old_end: block.as_ptr() as usize + words * 8,
            new_start: self.words.as_ptr() as usize + at * 8,
        };
        self.set_htop_index(at + words);
        let base = self
            .words
            .as_ptr()
            .cast::<u64>()
            .cast_mut()
            .wrapping_add(at);
        offset_young_objects(base, words, range.old_start, range.old_end, range.new_start);
        for term in refs {
            term.0 = offset_word(term.0, range).unwrap_or(term.0);
        }
        range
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
        msgq: &mut dyn GcMessageQueue,
    ) {
        let stack = self.stack_words();
        let htop_index = self.htop_index();
        let high_water_index = self.high_water_index();
        debug_assert!(new_words >= htop_index.saturating_add(stack));
        let prev_len = self.words.len();
        if new_words == prev_len {
            return;
        }
        let prev_heap = self.words.as_ptr() as usize;
        let mut binref_nodes = binref_chain_nodes(self.abi.off_heap.first);
        if self.owners.wrt_bins != 0 {
            binref_nodes.extend(binref_chain_nodes(self.owners.wrt_bins));
        }
        let prev_stop = self.stop_index();
        let prev_stack = prev_heap + prev_stop * 8;
        let prev_stack_end = prev_heap + prev_len * 8;
        let heap_end = prev_heap + htop_index * 8;
        // Shrinking discards the tail, so the stack has to sit inside the kept prefix first.
        if new_words < prev_len {
            let new_stop = new_words - stack;
            self.words
                .words_mut()
                .copy_within(prev_stop..prev_len, new_stop);
        }
        self.words.realloc(new_words);
        self.refresh_native_heap_bounds();
        self.set_high_water_index(high_water_index);
        let new_heap = self.words.as_ptr() as usize;
        // The block may have moved: the cursors are addresses, so set them again from indexes.
        self.set_htop_index(htop_index);
        if new_heap != prev_heap {
            rebase_binref_chains(
                self,
                &binref_nodes,
                prev_heap,
                prev_heap.saturating_add(prev_len.saturating_mul(8)),
                new_heap,
            );
        }
        let new_stop = new_words - stack;
        if new_words > prev_len {
            // Realloc leaves the stack at its old index (or copies it there). Slide it to the end.
            let old_index = prev_len - stack;
            self.words
                .words_mut()
                .copy_within(old_index..old_index + stack, new_stop);
        }
        self.set_stop_index(new_stop);
        let new_stack = new_heap + new_stop * 8;
        let heap_move = MoveRange {
            old_start: prev_heap,
            old_end: heap_end,
            new_start: new_heap,
        };
        let stack_move = MoveRange {
            old_start: prev_stack,
            old_end: prev_stack_end,
            new_start: new_stack,
        };
        if new_heap != prev_heap {
            offset_young_objects(
                self.words.as_ptr().cast::<u64>().cast_mut(),
                htop_index,
                prev_heap,
                heap_end,
                new_heap,
            );
            roots.for_each_mut(|term| term.0 = offset_word(term.0, heap_move).unwrap_or(term.0));
            extra.for_each_mut(|term| term.0 = offset_word(term.0, heap_move).unwrap_or(term.0));
            // Port of erts/emulator/beam/erl_gc.c (offset_mqueue), OTP-29.1.1.
            msgq.for_each_heap_root(&mut |term| {
                term.0 = offset_word(term.0, heap_move).unwrap_or(term.0)
            });
        }
        // Port of erl_gc.c:3368 (`offset_stack`): `is_CP` words are skipped by
        // `offset_word`, while frame pointers inside the stack move with it.
        offset_stack_slots(
            self.words
                .as_ptr()
                .cast::<u64>()
                .cast_mut()
                .wrapping_add(new_stop),
            stack,
            heap_move,
            stack_move,
        );
        #[cfg(debug_assertions)]
        {
            self.verify_stack_words();
        }
    }

    #[cfg(debug_assertions)]
    fn verify_stack_words(&self) {
        let base = self.words.as_ptr() as usize;
        let stack_start = base + self.stop_index() * 8;
        let stack_end = base + self.words.len() * 8;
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

/// Resolve one tagged pointer after a source fragment object was moved.
// Port of erts/emulator/beam/erl_gc.h:101-119 (`follow_moved`), OTP-29.1.1.
fn follow_moved_message_term(term: Term) -> Term {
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
fn follow_moved_message_objects(base: *mut u64, words: usize) {
    let mut index = 0usize;
    while index < words {
        let slot = base.wrapping_add(index);
        let word = crate::raw::load(slot as usize);
        match word & 3 {
            1 | 2 => {
                let moved = follow_moved_message_term(Term(word));
                if moved.word() != word {
                    crate::raw::store(slot as usize, moved.word());
                }
                index += 1;
            }
            3 => index += 1,
            _ => {
                let object_words = crate::raw::boxed_object_words(word, slot);
                if word & 63 == crate::ARITY || word & 63 == crate::RECORD {
                    index += 1;
                } else {
                    index += object_words;
                }
            }
        }
    }
}

/// Rebase an off-heap chain whose objects were forwarded from a message fragment.
// Port of erts/emulator/beam/copy.c:2100-2110 (`erts_move_multi_frags`), OTP-29.1.1.
fn rebase_moved_off_heap_chain(head: &mut usize) {
    if *head == 0 {
        return;
    }
    let mut node = moved_off_heap_address(*head);
    *head = node;
    while node != 0 {
        let link = node + 2 * std::mem::size_of::<u64>();
        let next = moved_off_heap_address(crate::raw::load(link) as usize);
        crate::raw::store(link, next as u64);
        node = next;
    }
}

fn moved_off_heap_address(address: usize) -> usize {
    if address == 0 {
        return 0;
    }
    (follow_moved_message_term(Term(address as u64 | 2)).word() & !7) as usize
}

#[derive(Clone, Copy)]
struct MoveRange {
    old_start: usize,
    old_end: usize,
    new_start: usize,
}

/// Rebase a resized message fragment and the root that points into it.
// Port of erts/emulator/beam/erl_message.c (erts_resize_message_buffer), OTP-29.1.1.
pub(crate) fn offset_message_fragment(
    base: *mut u64,
    words: usize,
    old_start: usize,
    owners: &mut crate::heap::OffHeapLists,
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
        rebase_binref_chains_to_range(owners, range);
        offset_young_objects(base, words, old_start, old_end, new_start);
        if let Some(word) = offset_word(root.word(), range) {
            *root = Term(word);
        }
    }
}

// Port of erts/emulator/beam/erl_gc.c:2514-2611 (erts_copy_one_frag off-heap links),
// OTP-29.1.1: the copied chain is walked in the new heap, each link offset by the distance.
fn rebase_binref_chains_to_range(owners: &mut crate::heap::OffHeapLists, range: MoveRange) {
    for head in [&mut owners.off_heap_first, &mut owners.wrt_bins] {
        let rebase = |address: usize| {
            if address == 0 {
                return 0;
            }
            assert!(
                address >= range.old_start && address < range.old_end,
                "message BinRef chain points outside its copied heap fragment"
            );
            range.new_start + address - range.old_start
        };
        *head = rebase(*head);
        let mut node = *head;
        while node != 0 {
            let link = (node as *mut u64).wrapping_add(2);
            let next = rebase(crate::heap::load(link) as usize);
            crate::heap::store(link, next as u64);
            node = next;
        }
    }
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

/// Rewrite tagged pointers in the copied young heap. Raw payloads (bignums,
/// floats, binary bytes) stay byte-for-byte; only term slots move.
// Port of erts/emulator/beam/erl_gc.c:3297 (`offset_heap`), OTP-29.1.1.
fn offset_young_objects(
    base: *mut u64,
    htop: usize,
    old_start: usize,
    old_end: usize,
    new_start: usize,
) {
    // `offs` and `area_size` of offset_heap: a pointer moves when `ErtsInArea` (one unsigned
    // compare of `ptr - area`), and the moved word is `val + offs` (the offset is word aligned,
    // so the tag survives).
    let offs = (new_start as u64).wrapping_sub(old_start as u64);
    let area_size = old_end.wrapping_sub(old_start);
    let mut index = 0;
    while index < htop {
        // SAFETY: `index` stays below the initialized young top of `base`.
        let first = unsafe { *base.add(index) };
        let tag = first & 3;
        if tag != 0 {
            // TAG_PRIMARY_LIST and TAG_PRIMARY_BOXED; an immediate stays.
            if tag != 3 && ((first & !7) as usize).wrapping_sub(old_start) < area_size {
                crate::raw::store(base.wrapping_add(index) as usize, first.wrapping_add(offs));
            }
            index += 1;
            continue;
        }
        // SAFETY: A header begins a complete object that the collector just copied.
        // SAFETY: `index` starts a complete object in the copied heap.
        let (words, first_child, end_child) = unsafe {
            let words = boxed_object_words(first, base.add(index));
            if first & 63 == MAP {
                let first_child = if (first >> 6) & 3 == 1 { 1 } else { 2 };
                (words, first_child, words)
            } else {
                let range = boxed_term_range(first, base.add(index));
                (words, range.start, range.end)
            }
        };
        if first & 63 == SUB_BITS {
            // Word 1 is an absolute byte pointer with flag bits in the low pair.
            // finish_bits stored it before this move. Term slot 4 is handled below.
            // SAFETY: SUB_BITS objects occupy at least five words.
            unsafe {
                let slot = base.add(index + 1);
                let data = *slot;
                let address = (data & !3) as usize;
                if address >= old_start && address < old_end {
                    let updated = (new_start + (address - old_start)) as u64;
                    *slot = (updated & !3) | (data & 3);
                }
            }
        }
        for offset in first_child..end_child {
            // SAFETY: `range` selects initialized term fields of this object.
            unsafe {
                let slot = base.add(index + offset);
                if let Some(updated) = offset_word(
                    *slot,
                    MoveRange {
                        old_start,
                        old_end,
                        new_start,
                    },
                ) {
                    *slot = updated;
                }
            }
        }
        index += words;
    }
}

// Port of erts/emulator/beam/erl_gc.c:3368-3400 (offset_stack), OTP-29.1.1.
fn offset_stack_slots(base: *mut u64, count: usize, heap_move: MoveRange, stack_move: MoveRange) {
    for index in 0..count {
        // SAFETY: `index` is inside the copied stack or root image.
        unsafe {
            let slot = base.add(index);
            let value = *slot;
            *slot = match classify_stack_word(value, stack_move) {
                StackWord::Term(term) => offset_word(term.0, heap_move).unwrap_or(term.0),
                StackWord::FramePtr(address) => rebase_address(address, stack_move) as u64,
            };
        }
    }
}

/// Port of erl_gc.c:177-186 (`MAX_HEAP_SIZES`), OTP-29.1.1.
const HEAP_SIZE_COUNT: usize = if usize::BITS == 64 { 154 } else { 59 };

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
    let mut count = index;
    while index < HEAP_SIZE_COUNT {
        let previous = sizes[index - 1];
        let next = previous + previous / 5;
        if next <= previous || next > max_heap_size {
            break;
        }
        sizes[index] = next;
        count += 1;
        index += 1;
    }
    (sizes, count)
}

/// Port of erl_gc.c:265-291 (`heap_sizes[]`), OTP-29.1.1: the same capped static table.
const HEAP_SIZES_DATA: ([usize; HEAP_SIZE_COUNT], usize) = make_heap_sizes();
static HEAP_SIZES: [usize; HEAP_SIZE_COUNT] = HEAP_SIZES_DATA.0;

fn heap_sizes() -> &'static [usize] {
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
    let sizes = heap_sizes();
    if size < sizes[0] {
        return sizes[0];
    }
    let mut low = 0;
    let mut high = sizes.len();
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
        // erl_gc.c ASSERT(mid+offset-heap_sizes < num_heap_sizes): the table always has a
        // larger entry for a size the collector reached.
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
        let mut older = crate::message::NodeFragment::new_message_buffer(8);
        let inner = {
            let mut fragment = older.fragment_mut();
            crate::TermBuilder::new(&mut fragment)
                .tuple(&[Term::small(1).unwrap()])
                .unwrap()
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

        let mut heap = ProcessHeap::with_words(64);
        let mut refs = [outer];
        heap.move_message_heap(crate::message::MessageHeap::Node(older), &mut refs);

        similar_asserts::assert_eq!(
            crate::to_owned(refs[0]).unwrap(),
            arinsal_etf::OwnedTerm::tuple(vec![arinsal_etf::OwnedTerm::tuple(vec![
                arinsal_etf::OwnedTerm::Int(1),
            ])]),
        );
    }

    #[test]
    fn fragment_pressure_tracks_allocated_and_adopted_fragment_words() {
        let mut heap = ProcessHeap::with_words(128);
        heap.gc_fragment(64);
        assert_eq!(heap.fragment_words(), 64);
        assert!(!heap.gc_desired());
        heap.gc_fragment(65);
        assert_eq!(heap.fragment_words(), 129);
        assert!(heap.gc_desired());

        let mut message_heap = ProcessHeap::with_words(32);
        message_heap.gc_fragment(7);
        heap.adopt_message_fragment(message_heap).unwrap();
        assert_eq!(heap.fragment_words(), 136);

        let mut dirty_shadow = ProcessHeap::with_words(256);
        dirty_shadow.set_htop_index(9);
        dirty_shadow.gc_fragment(5);
        heap.adopt_message_fragment(dirty_shadow).unwrap();
        assert_eq!(heap.fragment_words(), 150);
    }

    #[test]
    fn list_that_fits_the_heap_lands_entirely_on_it() {
        let mut heap = ProcessHeap::with_words(64);
        crate::TermBuilder::new(&mut heap)
            .string_to_list("12345")
            .unwrap();
        assert_eq!(heap.fragment_words(), 0);
        assert_eq!(heap.used_words(), 10);
    }

    #[test]
    fn adopted_message_fragment_exposes_only_the_words_below_its_heap_top() {
        // The message heap block is not cleared; words above its heap top are not objects, so a
        // literal-area scan must not walk them (heap fragment `used_size`).
        let mut message_heap = ProcessHeap::with_words(256);
        message_heap.set_htop_index(3);
        let mut heap = ProcessHeap::with_words(64);
        heap.adopt_message_fragment(message_heap).unwrap();
        assert_eq!(heap.fragment_count(), 1);
        assert_eq!(heap.msg_frag[0].len(), 3);
        assert_eq!(heap.message_data_size(), 3);
    }

    #[test]
    fn minor_collection_preserves_empty_inline_owner_state() {
        let mut heap = ProcessHeap::with_words(128);
        heap.old_words = std::mem::take(&mut ProcessHeap::with_words(128).words);
        heap.owners.vheap.old = 0;

        heap.collect(&mut [], &mut [], 0);

        assert!(!heap.collection_is_major());
        similar_asserts::assert_eq!((heap.abi.off_heap.first, heap.owners.wrt_bins), (0, 0));
        similar_asserts::assert_eq!(heap.abi.off_heap.overhead, 0);
    }

    #[test]
    fn old_heap_capacity_failure_stays_a_minor_attempt_until_minor_collection() {
        let mut heap = ProcessHeap::with_words(512);
        heap.old_words = std::mem::take(&mut ProcessHeap::with_words(100).words);
        heap.old_htop = 25;
        heap.set_high_water_index(80);

        assert!(!heap.collection_is_major());
        assert!(heap.minor_falls_back_to_major());

        heap.old_words = std::mem::take(&mut ProcessHeap::with_words(128).words);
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

/// Address index over a heap's fragments for repeated ownership queries.
#[derive(Default)]
pub struct FragmentIndex {
    synced: usize,
    ranges: std::collections::BTreeMap<usize, usize>,
}

impl FragmentIndex {
    /// Fragments are only ever added between collections; a different count means a
    /// fragment was added or a collection ran, and the index is rebuilt. The newest `mbuf`
    /// fragment grows in place (`erts_heap_alloc`), so its range is refreshed every time.
    fn sync(&mut self, heap: &ProcessHeap) {
        let count = heap.heap_frag_areas().count();
        if count != self.synced {
            self.ranges.clear();
            for (start, used) in heap.heap_frag_areas() {
                self.ranges.insert(start, start.saturating_add(used * 8));
            }
            self.synced = count;
        } else if let Some((start, used)) = heap.mbufs().next() {
            self.ranges.insert(start, start.saturating_add(used * 8));
        }
    }
}
