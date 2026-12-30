//! Merge machinery for HAMTs: the node cursor, collision-node merge and the merge stack frame.
//!
//! Port of erts/emulator/beam/erl_map.c (`hashmap_merge`, `merge_collision_node`), OTP-29.1.1.

#[cfg(target_arch = "aarch64")]
use super::HashmapMergeFrame;
use super::{boxed, read_word};
use arinsal_term::raw::pstack::PStack;
use arinsal_term::raw::term_from_bits;
use arinsal_term::{Header, HeapAlloc, Term};
#[cfg(not(target_arch = "aarch64"))]
use std::mem::MaybeUninit;

/// Cursor over HAMT child words, matching the advancing `Eterm*` cursors in
/// `hashmap_merge`.
// Port of erts/emulator/beam/erl_map.c:1615-1804 (hashmap_merge), OTP-29.1.1.
#[derive(Clone, Copy)]
pub(crate) struct HamtCursor {
    pub(super) at: *const Term,
}

// SAFETY: once a stack can be saved, its cursors point only into process-owned, non-moving HAMT
// nodes. A trapped merge disables GC until it resumes or is destroyed.
unsafe impl Send for HamtCursor {}

// SAFETY: shared cursors only read immutable map words; cursor advancement requires `&mut self`.
unsafe impl Sync for HamtCursor {}

impl HamtCursor {
    /// Root source word. Recurse opens both heads before the stack can be saved.
    #[inline(always)]
    pub(crate) fn from_root(word: &Term) -> Self {
        Self {
            at: std::ptr::from_ref(word),
        }
    }

    /// The cursor, in a load that the compiler does not join with that of a neighbour.
    #[inline(always)]
    pub(super) fn load(&self) -> Self {
        // SAFETY: the reference is to an initialized cursor.
        unsafe { std::ptr::from_ref(self).read_volatile() }
    }

    /// Read the boxed header and put the cursor on the first child word.
    // Port of erts/emulator/beam/erl_map.c:1640-1662 (hashmap_merge), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn open_node(&mut self, node: Term) -> Header {
        // SAFETY: recurse distinguishes leaves before opening a live boxed HAMT node.
        let header = unsafe { node.raw_ptr() };
        self.at = header.wrapping_add(1).cast();
        Header::from_bits(read_word(header, 0))
    }

    /// Read the current child without a per-step slice bounds check.
    #[inline(always)]
    pub(crate) fn current(self) -> Term {
        // SAFETY: the source points to a root argument or a child slot in a live HAMT node.
        // The process heap does not move those nodes until the merge completes.
        unsafe { self.at.read() }
    }

    /// Read and advance one child, as `*srcA++` / `*srcB++` do in erts.
    #[inline(always)]
    pub(crate) fn next(&mut self) -> Term {
        let value = self.current();
        self.at = self.at.wrapping_add(1);
        value
    }

    /// Advance over the paired child after a recursive merge.
    #[inline(always)]
    pub(crate) fn advance(&mut self) {
        self.at = self.at.wrapping_add(1);
    }
}

/// Merge exactly ordered leaves after all hash bits have been used.
// Port of erts/emulator/beam/erl_map.c:1510-1555 (merge_collision_node), OTP-29.1.1.
#[inline(never)]
pub(crate) fn merge_collision_node<H: HeapAlloc + ?Sized>(
    mut src_a: HamtCursor,
    mut sz_a: usize,
    mut src_b: HamtCursor,
    mut sz_b: usize,
    map_size: &mut usize,
    heap: &mut H,
) -> Term {
    debug_assert!(sz_a >= 1 && sz_b >= 1);
    let mut arity = sz_a + sz_b;
    let node = heap.alloc_halloc(1 + arity);
    let mut hp = node.wrapping_add(1);
    let end = hp.wrapping_add(arity);
    while sz_a != 0 && sz_b != 0 {
        let a = src_a.current();
        let b = src_b.current();
        // SAFETY: the left collision cursor points to a live list leaf.
        let pair_a = unsafe { a.raw_ptr() };
        let key_a = term_from_bits(read_word(pair_a, 0));
        // SAFETY: the right collision cursor points to a live list leaf.
        let pair_b = unsafe { b.raw_ptr() };
        let key_b = term_from_bits(read_word(pair_b, 0));
        let order = arinsal_term::cmp_exact(key_a, key_b);
        if order < 0 {
            // SAFETY: the reservation includes every left and right leaf.
            unsafe { hp.write(a.tagged_word()) };
            src_a.advance();
            sz_a -= 1;
        } else {
            // SAFETY: the reservation includes every left and right leaf.
            unsafe { hp.write(b.tagged_word()) };
            src_b.advance();
            sz_b -= 1;
            if order == 0 {
                src_a.advance();
                sz_a -= 1;
                arity -= 1;
                *map_size -= 1;
            }
        }
        hp = hp.wrapping_add(1);
    }
    debug_assert!(arity >= 2);
    for _ in 0..sz_a {
        // SAFETY: the remaining left leaves fit in the reserved tuple tail.
        unsafe { hp.write(src_a.next().tagged_word()) };
        hp = hp.wrapping_add(1);
    }
    for _ in 0..sz_b {
        // SAFETY: the remaining right leaves fit in the reserved tuple tail.
        unsafe { hp.write(src_b.next().tagged_word()) };
        hp = hp.wrapping_add(1);
    }
    heap.hrelease(end, hp);
    // SAFETY: releasing the unused tail leaves the reserved arity word intact.
    unsafe { node.write((arity as u64) << 6) };
    boxed(node)
}

/// One level of the parallel HAMT walk, initialized in the order of the merge labels.
// Port of erts/emulator/beam/erl_map.c:1467-1476 (HashmapMergePStackType), OTP-29.1.1.
#[cfg(not(target_arch = "aarch64"))]
#[derive(Clone, Copy)]
#[repr(C)]
pub(crate) struct HashmapMergeFrame {
    nodes: [MaybeUninit<Term>; 2],
    pub(crate) src_a: HamtCursor,
    pub(crate) src_b: HamtCursor,
    pub(crate) abm: MaybeUninit<u32>,
    pub(crate) bbm: MaybeUninit<u32>,
    pub(crate) rbm: MaybeUninit<u32>,
    /// `&1`: unique A content in this node, `&2`: unique B content.
    pub(crate) mix: i32,
    ix: MaybeUninit<i32>,
    children: [MaybeUninit<u64>; 16],
}

/// `PSTACK_TOP` after a `PSTACK_POP` in `merge_nodes`.
// Port of erts/emulator/beam/erl_map.c (hashmap_merge, `sp = PSTACK_POP(s)`), OTP-29.1.1.
#[inline(always)]
pub(crate) fn top_frame<'s, const N: usize>(
    stack: &'s mut PStack<'_, HashmapMergeFrame, N>,
) -> &'s mut HashmapMergeFrame {
    // SAFETY: the merge pops only while `ctx.lvl > 0`, so the parent frame pushed at the bit
    // clash is still on the stack; restore leaves the saved stack's top frame in place.
    unsafe { stack.top_unchecked() }
}

#[cfg(not(target_arch = "aarch64"))]
impl HashmapMergeFrame {
    /// Both cursors, one word at a time. `next` stores one of the two; joined into one vector
    /// load they would have to wait for that store to leave the store buffer (`alloc_node`).
    #[inline(always)]
    pub(crate) fn sources(&self) -> [HamtCursor; 2] {
        [&self.src_a, &self.src_b].map(HamtCursor::load)
    }

    /// Advance both cursors over the child pair a recursive merge has finished.
    #[inline(always)]
    pub(crate) fn advance_sources(&mut self) {
        let [mut src_a, mut src_b] = self.sources();
        src_a.advance();
        src_b.advance();
        self.src_a = src_a;
        self.src_b = src_b;
    }

    /// Initialize the three fields set by `PSTACK_PUSH` at a bit clash.
    #[inline(always)]
    pub(crate) fn new(src_a: HamtCursor, src_b: HamtCursor) -> Self {
        Self {
            nodes: [MaybeUninit::uninit(); 2],
            src_a,
            src_b,
            abm: MaybeUninit::uninit(),
            bbm: MaybeUninit::uninit(),
            rbm: MaybeUninit::uninit(),
            mix: 0,
            ix: MaybeUninit::uninit(),
            children: [MaybeUninit::uninit(); 16],
        }
    }

    /// Store the input nodes at the `recurse` label.
    #[inline(always)]
    pub(crate) fn set_nodes(&mut self, node_a: Term, node_b: Term) {
        self.nodes = [MaybeUninit::new(node_a), MaybeUninit::new(node_b)];
    }

    /// Input nodes already read by `recurse`.
    #[inline(always)]
    pub(crate) fn nodes(&self) -> [Term; 2] {
        // SAFETY: root setup or the recurse label initialized both nodes.
        unsafe { self.nodes.map(|node| node.assume_init()) }
    }

    /// The input nodes' bitmaps.
    #[inline(always)]
    pub(crate) fn bitmaps(&self) -> (u32, u32) {
        // SAFETY: recurse initialized the left bitmap before merging children.
        let abm = unsafe { self.abm.assume_init() };
        // SAFETY: recurse initialized the right bitmap before merging children.
        let bbm = unsafe { self.bbm.assume_init() };
        (abm, bbm)
    }

    /// Start building the output node from the union of its input bitmaps.
    #[inline(always)]
    pub(crate) fn start_children(&mut self) {
        let (abm, bbm) = self.bitmaps();
        self.ix.write(0);
        self.rbm.write(abm | bbm);
    }

    /// Bitmap of children the merge has yet to visit.
    #[inline(always)]
    pub(crate) fn pending(&self) -> u32 {
        // SAFETY: merge_nodes initialized rbm before this frame began accepting children.
        unsafe { self.rbm.assume_init() }
    }

    /// Store one child selected by the frame's pending bitmap.
    #[inline(always)]
    pub(crate) fn append_child(&mut self, value: u64) {
        // SAFETY: start_children initialized ix before the first append.
        let ix = unsafe { self.ix.assume_init_mut() };
        // SAFETY: each append consumes a bit from the at most sixteen-bit child union.
        unsafe {
            self.children
                .as_mut_ptr()
                .wrapping_add(*ix as usize)
                .write(std::mem::MaybeUninit::new(value));
        }
        *ix += 1;
    }

    /// Allocate the mixed node and copy the initialized child words once.
    // Port of erts/emulator/beam/erl_map.c:1779-1794 (hashmap_merge), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn alloc_node<H: HeapAlloc + ?Sized>(
        &self,
        level: usize,
        size: usize,
        heap: &mut H,
    ) -> Term {
        use crate::merge::{HALLOC_EXTRA, HEAD_ARRAY, HEAD_BITMAP, NODE_BITMAP};

        let (abm, bbm) = self.bitmaps();
        #[expect(
            clippy::cast_possible_truncation,
            reason = "erl_map.h MAKE_MAP_HEADER casts the Uint32 abm | bbm union to Uint16"
        )]
        let bitmap = (abm | bbm) as u16;
        // SAFETY: start_children initialized ix before the merge appended the children.
        let count = unsafe { self.ix.assume_init() } as usize;
        debug_assert_eq!(count, bitmap.count_ones() as usize);
        let (node, children) = if level == 0 {
            let node = heap.alloc_halloc_with_extra(2 + count, HALLOC_EXTRA);
            let header_type = if count == 16 { HEAD_ARRAY } else { HEAD_BITMAP };
            // SAFETY: HAllocX reserved the head's header and size before its children.
            unsafe { node.write(crate::header(header_type, bitmap)) };
            // SAFETY: the head's size word is the second word of that reservation.
            unsafe { node.wrapping_add(1).write(size as u64) };
            (node, node.wrapping_add(2))
        } else {
            let node = heap.alloc_halloc_with_extra(1 + count, HALLOC_EXTRA);
            // SAFETY: HAllocX reserved the bitmap header before its children.
            unsafe { node.write(crate::header(NODE_BITMAP, bitmap)) };
            (node, node.wrapping_add(1))
        };
        // `append_child` has just stored these words one by one. A vector load over several of
        // them waits until all have left the store buffer; a word load is served from it. The
        // volatile read keeps the compiler from joining the loop into the memcpy of erts.
        let from = self.children.as_ptr().cast::<u64>();
        for index in 0..count {
            // SAFETY: the first count children are initialized.
            let child = unsafe { from.wrapping_add(index).read_volatile() };
            // SAFETY: the output has count slots, disjoint from the frame.
            unsafe { children.wrapping_add(index).write(child) };
        }
        boxed(node)
    }
}
