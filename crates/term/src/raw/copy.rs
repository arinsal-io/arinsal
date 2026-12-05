//! Port of erts/emulator/beam/copy.c, OTP-29.1.1.
use crate::heap::{ErlOffHeap, link_magic_thing, link_node_thing, load, store};
use crate::literal::LiteralAreas;
use crate::ops::{LiteralSkip, size_object_inner, size_object_with_prior};
use crate::{
    ARITY, BIN_REF, EXTERNAL_PID, EXTERNAL_PORT, EXTERNAL_REF, FUN, FunRef, HEAP_BITS, HeapAlloc,
    MAP, Node, RECORD, REF, SUB_BITS, Term, TermError, size_object,
};
use std::collections::{HashMap, VecDeque};
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::sync::Arc;

/// The destination heap cursor and off-heap list of a caller-reserved copy.
pub struct BlockHeap<'h> {
    top: *mut u64,
    end: *mut u64,
    off_heap: ErlOffHeap,
    words: PhantomData<&'h mut [MaybeUninit<u64>]>,
}

impl<'h> BlockHeap<'h> {
    /// Use the fresh trailing words of an unpublished allocation.
    pub fn over_uninit(words: &'h mut [MaybeUninit<u64>]) -> Self {
        Self::new(words.as_mut_ptr().cast(), words.len())
    }

    fn new(top: *mut u64, size: usize) -> Self {
        Self {
            top,
            end: top.wrapping_add(size),
            off_heap: ErlOffHeap::default(),
            words: PhantomData,
        }
    }

    /// The words remaining before the end of the reserved allocation.
    fn remaining_words(&self) -> usize {
        (self.end as usize - self.top as usize) / std::mem::size_of::<u64>()
    }

    /// Transfer the off-heap list head to the enclosing allocation.
    pub fn into_off_heap(mut self) -> usize {
        std::mem::take(&mut self.off_heap.first)
    }

    /// Transfer the off-heap header after filling an already sized allocation.
    pub fn into_off_heap_header(mut self) -> ErlOffHeap {
        debug_assert_eq!(self.top, self.end);
        std::mem::take(&mut self.off_heap)
    }

    /// Write the tuple header and copy each sized field in order after the tuple.
    ///
    /// # Safety
    /// Each field is live and its size matches `size_object`. The tuple and all fields fit
    /// in the destination, and the field iterator yields exactly `arity` entries.
    // Port of erts/emulator/beam/erl_db_util.c (db_store_term), OTP-29.1.1.
    pub unsafe fn copy_ets_tuple(
        &mut self,
        arity: usize,
        fields: impl Iterator<Item = (Term, usize)>,
    ) -> Result<(), TermError> {
        let mut top = self.top;
        store(top, ((arity as u64) << 6) | ARITY);
        top = top.wrapping_add(1);
        let mut hpp = top.wrapping_add(arity);
        for (element, size) in fields {
            // SAFETY: the caller provided live fields and their reserved copy space.
            let copied = unsafe { copy_ets_element_into(element, size, &mut hpp, self) }?;
            store(top, copied.0);
            top = top.wrapping_add(1);
        }
        debug_assert_eq!(hpp, self.end);
        self.top = hpp;
        Ok(())
    }
}

impl Drop for BlockHeap<'_> {
    fn drop(&mut self) {
        crate::gc::release_off_heap_chain(self.off_heap.first);
    }
}

impl HeapAlloc for BlockHeap<'_> {
    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        if words > self.remaining_words() {
            return None;
        }
        let top = self.top;
        self.top = top.wrapping_add(words);
        Some(top)
    }

    fn retain_binary(&mut self, binary: Arc<crate::RefcBinary>) {
        drop(binary);
    }

    fn supports_writable_binary(&self) -> bool {
        true
    }

    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        _writable: bool,
        overhead_words: u64,
        owner: Option<crate::OwnedBinaryRef>,
    ) {
        store(bin_ref.wrapping_add(2), self.off_heap.first as u64);
        self.off_heap.first = bin_ref as usize;
        if let Some(owner) = owner {
            owner.transfer_to_bin_ref(bin_ref);
        }
        self.off_heap.overhead += overhead_words;
    }

    fn link_node(&mut self, thing: *mut u64, node: Node) {
        link_node_thing(&mut self.off_heap.first, thing, node);
    }

    fn link_magic_ref(&mut self, thing: *mut u64, owner: crate::MagicBin) {
        link_magic_thing(
            &mut self.off_heap.first,
            &mut self.off_heap.overhead,
            thing,
            owner,
        );
    }

    fn supports_magic(&self) -> bool {
        true
    }
}

/// Release the counted references held by the entries in a copied object's off-heap list.
///
/// # Safety
/// All list entries are live and the caller owns the chain.
// Port of erts/emulator/beam/erl_message.c (erts_cleanup_offheap_list), OTP-29.1.1.
#[inline(never)]
pub unsafe fn cleanup_off_heap(head: usize) {
    crate::gc::release_off_heap_chain(head);
}

// Port of erts/emulator/beam/erl_db_util.h (erts_align_offheap), OTP-29.1.1.
fn align_offheap(head: usize, temporary: &mut [u64; 3]) -> usize {
    if head.is_multiple_of(align_of::<u64>()) {
        return head;
    }
    // SAFETY: the compressed row keeps a complete unaligned BinRef or ErtsMRefThing live.
    *temporary = unsafe { (head as *const [u64; 3]).read_unaligned() };
    temporary.as_ptr() as usize
}

/// Release a compressed DbTerm's off-heap chain, including unaligned list entries.
///
/// # Safety
/// The caller owns the live compressed row and the list entries it links.
// Port of erts/emulator/beam/erl_db_util.c (db_cleanup_offheap_comp), OTP-29.1.1.
pub unsafe fn cleanup_off_heap_comp(mut head: usize) {
    while head != 0 {
        let mut temporary = [0; 3];
        let aligned = align_offheap(head, &mut temporary);
        head = load((aligned as *const u64).wrapping_add(2)) as usize;
        crate::gc::release_off_heap_node(aligned);
    }
}

/// Visit each BinRef in a live, potentially unaligned compressed DbTerm list.
///
/// # Safety
/// The row and every list entry must stay live for the traversal.
// Port of erts/emulator/beam/erl_db_util.h (erts_align_offheap), OTP-29.1.1.
pub unsafe fn for_each_off_heap_binary_comp(
    mut head: usize,
    mut visit: impl FnMut(usize, usize, usize),
) {
    while head != 0 {
        let mut temporary = [0; 3];
        let aligned = align_offheap(head, &mut temporary);
        visit_off_heap_binary(aligned, &mut visit);
        head = load((aligned as *const u64).wrapping_add(2)) as usize;
    }
}

/// Visit the binary allocation, capacity and reference count of each BinRef in chain order.
///
/// # Safety
/// All entries and the referenced binaries must stay live for the traversal.
// Port of erts/emulator/beam/erl_db_util.c (db_foreach_offheap), OTP-29.1.1.
pub unsafe fn for_each_off_heap_binary(
    mut head: usize,
    mut visit: impl FnMut(usize, usize, usize),
) {
    while head != 0 {
        visit_off_heap_binary(head, &mut visit);
        head = load((head as *const u64).wrapping_add(2)) as usize;
    }
}

fn visit_off_heap_binary(head: usize, visit: &mut impl FnMut(usize, usize, usize)) {
    if crate::heap::off_heap_node_is_bin_ref(head) {
        let binary = load((head as *const u64).wrapping_add(1)) as *const u64;
        let capacity = load(binary.wrapping_add(3)) as usize;
        // SAFETY: this chain owns the Binary and the length comes from its header.
        let binary = unsafe {
            arinsal_alloc::raw::BinaryView::from_header(binary, 4 + capacity.div_ceil(8))
        };
        let refs = binary.load(2, std::sync::atomic::Ordering::Relaxed);
        visit(
            binary.header_ptr() as usize,
            capacity,
            refs.expect("live Binary") as usize,
        );
    }
}

#[inline]
fn immediate_head(term: Term) -> Option<(Term, Term)> {
    if term.0 & 3 == 1 {
        let cell = (term.0 & !7) as *const u64;
        let head = Term(load(cell));
        if head.is_immed() {
            return Some((head, Term(load(cell.wrapping_add(1)))));
        }
    }
    None
}

const COPY_QUEUE_INLINE: usize = 16;

/// The frame-local FIFO used by `copy_shared_perform_x`.
struct CopyQueue {
    inline: [u64; COPY_QUEUE_INLINE],
    front: usize,
    len: usize,
    overflow: Option<VecDeque<u64>>,
}

impl CopyQueue {
    #[inline(always)]
    fn new() -> Self {
        Self {
            inline: [0; COPY_QUEUE_INLINE],
            front: 0,
            len: 0,
            overflow: None,
        }
    }

    #[inline(always)]
    fn push(&mut self, word: u64) {
        if let Some(overflow) = &mut self.overflow {
            overflow.push_back(word);
        } else if self.len < COPY_QUEUE_INLINE {
            let index = (self.front + self.len) % COPY_QUEUE_INLINE;
            self.inline[index] = word;
            self.len += 1;
        } else {
            let mut overflow = VecDeque::with_capacity(COPY_QUEUE_INLINE * 2);
            for offset in 0..self.len {
                overflow.push_back(self.inline[(self.front + offset) % COPY_QUEUE_INLINE]);
            }
            overflow.push_back(word);
            self.front = 0;
            self.len = 0;
            self.overflow = Some(overflow);
        }
    }

    #[inline(always)]
    fn pop(&mut self) -> Option<u64> {
        if let Some(overflow) = &mut self.overflow {
            return overflow.pop_front();
        }
        if self.len == 0 {
            return None;
        }
        let word = self.inline[self.front];
        self.front = (self.front + 1) % COPY_QUEUE_INLINE;
        self.len -= 1;
        Some(word)
    }
}

/// Copy an Erlang term after sizing its entire reachable object graph.
/// Sharing of ordinary heap objects is deliberately not retained, as in erts.
pub fn copy_term<H: HeapAlloc + ?Sized>(root: Term, dst: &mut H) -> Result<Term, TermError> {
    // Port of erts/emulator/beam/copy.c:52 (`copy_object_x`): immediates are not sized.
    if root.is_immed() {
        return Ok(root);
    }
    let size = size_object(root);
    copy_struct_alloc(root, size, dst, None)
}

/// Copy a valid live term into an erts-style HAlloc destination.
///
/// Port of `copy_object_x` in erts/emulator/beam/copy.c, OTP-29.1.1. Signal payloads are
/// runtime-owned valid terms and their exact size is computed before the copy; malformed
/// object layouts are an invariant violation, not a signal-handler failure.
pub fn copy_term_infallible<H: HeapAlloc + ?Sized>(root: Term, dst: &mut H) -> Term {
    copy_term(root, dst).expect("a live term has a valid copy layout")
}

/// `NC_HEAP_SIZE(nc)`: heap words `store_nc` needs for a node container (pid, port or reference);
/// an immediate (`IS_CONST`) needs none.
// Port of erts/emulator/beam/global.h (NC_HEAP_SIZE), OTP-29.1.1.
#[inline]
pub fn nc_heap_size(nc: Term) -> usize {
    if nc.is_immed() {
        return 0;
    }
    // SAFETY: a boxed node container points at its live thing header.
    let header = unsafe { *nc.raw_ptr() };
    (header >> 6) as usize + 1
}

/// `STORE_NC(&hp, ohp, nc)`: the node container copied thing-wise into `dst`, linking an
/// external thing's node or a magic reference's binary into the off-heap list; no object graph
/// is walked, as no node container has children.
// Port of erts/emulator/beam/utils.c (store_external_or_ref_) and global.h (STORE_NC),
// OTP-29.1.1.
pub fn store_nc<H: HeapAlloc + ?Sized>(nc: Term, dst: &mut H) -> Term {
    if nc.is_immed() {
        return nc;
    }
    // SAFETY: a boxed node container points at its live thing, `words` long.
    let (objp, hdr, word1) = unsafe {
        let objp = nc.raw_ptr();
        (objp, *objp, *objp.add(1))
    };
    let words = (hdr >> 6) as usize + 1;
    let thing = dst.alloc_halloc(words);
    let htop = thing;
    let mut res = 0u64;
    match hdr & 63 {
        EXTERNAL_PID | EXTERNAL_PORT | EXTERNAL_REF => {
            let _ = copy_off_heap_thing(objp, hdr, &mut res, htop, dst, false);
        }
        REF if crate::is_magic_ref_thing_with_hdr(hdr, word1) => {
            let owner = crate::MagicBin::thing_owner(word1, true);
            let _ = copy_off_heap_thing(objp, hdr, &mut res, htop, dst, true);
            dst.link_magic_ref(thing, owner);
        }
        _ => {
            // SAFETY: `thing` has `words` free words and does not overlap the source.
            unsafe { std::ptr::copy_nonoverlapping(objp, thing, words) };
            res = Term::from_ptr(thing, 2).0;
        }
    }
    Term(res)
}

/// `copy_struct` into `dst` using a size already returned by [`crate::size_object`] for `root`.
/// Port of erts/emulator/beam/copy.c:647 (`copy_struct_x`), OTP-29.1.1.
pub fn copy_struct<H: HeapAlloc + ?Sized>(
    root: Term,
    dst: &mut H,
    size: usize,
) -> Result<Term, TermError> {
    if root.is_immed() || size == 0 {
        return Ok(root);
    }
    copy_struct_alloc(root, size, dst, None)
}

/// Copy one ETS tuple element into its sized destination block.
///
/// Port of `copy_ets_element` in erts/emulator/beam/erl_db_util.c:3521, OTP-29.1.1.
pub fn copy_ets_element<H: HeapAlloc + ?Sized>(
    root: Term,
    dst: &mut H,
    size: usize,
) -> Result<Term, TermError> {
    if size == 0 {
        return Ok(root);
    }
    let mut hpp = dst.alloc_halloc(size);
    // SAFETY: hpp points to the reservation for the live, previously sized term.
    unsafe { copy_ets_element_into(root, size, &mut hpp, dst) }
}

/// `copy_struct(obj, sz, &hp, off_heap)`: copy `root` into the `size` words at `*hpp` and advance
/// the cursor past them.
///
/// # Safety
/// `*hpp` must address `size` writable words not aliasing the live source, and `size` must be
/// `size_object(root)`.
// Port of erts/emulator/beam/copy.c (copy_struct), OTP-29.1.1.
#[inline]
pub unsafe fn copy_struct_at<H: HeapAlloc + ?Sized>(
    root: Term,
    size: usize,
    hpp: &mut *mut u64,
    off_heap: &mut H,
) -> Result<Term, TermError> {
    copy_struct_x(root, hpp, size, off_heap, None)
}

/// Copy a sized ETS field at the destination cursor, keeping its root at the front.
///
/// # Safety
/// The live source must remain independent of and valid throughout the copy. The cursor
/// must have space for `size_object(root)` words and the caller must supply that size.
// Port of erts/emulator/beam/erl_db_util.c (copy_ets_element), OTP-29.1.1.
#[inline]
pub unsafe fn copy_ets_element_into<H: HeapAlloc + ?Sized>(
    root: Term,
    size: usize,
    hpp: &mut *mut u64,
    off_heap: &mut H,
) -> Result<Term, TermError> {
    if size == 0 {
        return Ok(root);
    }
    let start = *hpp;
    let copy = if let Some((head, tail)) = immediate_head(root) {
        crate::heap::store(start, head.0);
        *hpp = start.wrapping_add(2);
        let tail = copy_struct_x(tail, hpp, size - 2, off_heap, None)?;
        crate::heap::store(start.wrapping_add(1), tail.0);
        Term::from_ptr(start, 1)
    } else {
        copy_struct_x(root, hpp, size, off_heap, None)?
    };
    debug_assert_eq!(copy.0 & !7, start as u64);
    Ok(copy)
}

/// Whether `block` is a self-contained heap block that [`copy_shallow`] can copy word by word:
/// `root` is its first word and every term pointer stays inside it (or is the empty tuple
/// literal). Off-heap things (BinRefs, external and magic things) are allowed: the copy links
/// their owners into the destination.
// Port of the block contract of erts/emulator/beam/copy.c (copy_shallow_x), OTP-29.1.1: a term
// "guaranteed to be contained in a single heap block", here checked once when the block is made.
pub fn shallow_copyable(root: Term, block: &[u64]) -> bool {
    let base = block.as_ptr() as u64;
    if block.is_empty() || root.0 & 3 != 2 && root.0 & 3 != 1 || root.0 & !7 != base {
        return false;
    }
    let empty = crate::global_empty_tuple().0;
    let inside = |word: u64| {
        let target = word & !7;
        word == empty || (target >= base && (target - base) < (block.len() as u64) * 8)
    };
    let mut i = 0;
    while i < block.len() {
        let word = block[i];
        match word & 3 {
            3 => i += 1,
            1 | 2 => {
                if !inside(word) {
                    return false;
                }
                i += 1;
            }
            _ => {
                let kind = word & 63;
                if kind == ARITY || kind == RECORD {
                    i += 1;
                    continue;
                }
                let thing = matches!(
                    kind,
                    crate::POS_BIG
                        | crate::NEG_BIG
                        | crate::FLOAT
                        | HEAP_BITS
                        | MAP
                        | FUN
                        | REF
                        | BIN_REF
                        | EXTERNAL_PID
                        | EXTERNAL_PORT
                        | EXTERNAL_REF
                );
                let skip = copy_scan_skip(word);
                if i + skip > block.len() {
                    return false;
                }
                if kind == SUB_BITS {
                    // The sub-bitstring's original names a BinRef of this block.
                    if skip != 5 || block[i + 4] & 3 != 2 || !inside(block[i + 4]) {
                        return false;
                    }
                } else if !thing {
                    return false;
                }
                i += skip;
            }
        }
    }
    i == block.len()
}

/// Copy the heap block `block` (see [`shallow_copyable`]) word by word into `dst`, offsetting
/// every pointer to its new location and linking off-heap owners into `dst`; returns the copy
/// of `root`.
// Port of erts/emulator/beam/copy.c (copy_shallow_x, copy_shallow_obj_x), OTP-29.1.1, as used by
// erl_db_util.h (db_copy_object_from_ets).
pub fn copy_shallow<H: HeapAlloc + ?Sized>(
    root: Term,
    block: &[u64],
    dst: &mut H,
) -> Result<Term, TermError> {
    let mut hpp = dst.alloc_halloc(block.len());
    crate::raw::copy_shallow_x(root, block, &mut hpp, dst)
}

/// Copy a nonempty tuple whose elements are all immediates in one pass, without sizing it first.
/// `None` for any other term, which the caller copies with [`copy_struct`]. The copy occupies
/// the tuple's arity plus one words.
// Port of erts/emulator/beam/copy.c (copy_struct_x, the const-tuple case: a tuple with only
// immediate elements needs no scan), OTP-29.1.1.
pub fn copy_flat_tuple<H: HeapAlloc + ?Sized>(root: Term, dst: &mut H) -> Option<Term> {
    // SAFETY: the caller holds `root`'s heap live for this call, like every `Term` accessor.
    let tuple = unsafe { root.tuple_ref() }?;
    let elements = tuple.elements;
    if elements.is_empty() || elements.iter().any(|&word| word & 3 != 3) {
        return None;
    }
    let words = elements.len() + 1;
    let base = dst.alloc_halloc(words);
    // SAFETY: `alloc` returned `words` writable words that do not alias the source tuple.
    let out = unsafe { std::slice::from_raw_parts_mut(base, words) };
    out[0] = ((elements.len() as u64) << 6) | ARITY;
    out[1..].copy_from_slice(elements);
    Some(Term::from_ptr(base, 2))
}

/// Copy a term, keeping references to literals outside the collector's purge area.
/// `literals` must be the snapshot used to size the destination.
/// Port of erts/emulator/beam/copy.c:647 (copy_struct_x with a litopt), OTP-29.1.1.
pub fn copy_term_litopt<H: HeapAlloc + ?Sized>(
    root: Term,
    dst: &mut H,
    literals: &LiteralAreas,
) -> Result<Term, TermError> {
    if root.is_immed() {
        return Ok(root);
    }
    let size = crate::size_object_litopt(root, literals);
    copy_struct_alloc(root, size, dst, Some(literals))
}

/// Copy a valid live term while retaining literals outside the purge area.
///
/// Port of `copy_struct_x` in erts/emulator/beam/copy.c, OTP-29.1.1.
pub fn copy_term_litopt_infallible<H: HeapAlloc + ?Sized>(
    root: Term,
    dst: &mut H,
    literals: &LiteralAreas,
) -> Term {
    copy_term_litopt(root, dst, literals)
        .expect("a live literal-aware term has a valid copy layout")
}

/// `copy_struct` into `dst` using a size already returned by [`crate::size_object_litopt`]
/// for the same `literals` snapshot. Does not walk the term to size it again.
/// Port of erts/emulator/beam/copy.c:647 (`copy_struct_x`), OTP-29.1.1.
pub fn copy_struct_litopt<H: HeapAlloc + ?Sized>(
    root: Term,
    dst: &mut H,
    size: usize,
    literals: &LiteralAreas,
) -> Result<Term, TermError> {
    if root.is_immed() || size == 0 {
        return Ok(root);
    }
    copy_struct_alloc(root, size, dst, Some(literals))
}

/// Copy a valid live term into an HAlloc destination using a previously computed size.
///
/// A live message term and its `size_object_litopt` result describe the same graph, so the
/// `copy_struct_x` layout checks cannot fail. HAlloc itself is infallible in erts.
// Port of erts/emulator/beam/copy.c:647 (`copy_struct_x`), OTP-29.1.1.
#[inline]
pub fn copy_struct_litopt_infallible<H: HeapAlloc + ?Sized>(
    root: Term,
    dst: &mut H,
    size: usize,
    literals: &LiteralAreas,
) -> Term {
    copy_struct_litopt(root, dst, size, literals)
        .expect("a live message term has a valid literal-aware copy layout")
}

/// `erts_debug:copy_shared/2`: preserve sharing and keep literal references
/// unless `copy_literals` is set or they lie in the purge area.
/// Port of erts/emulator/beam/copy.c:1111 (copy_shared_calculate) and
/// copy.c:1382 (copy_shared_perform_x), OTP-29.1.1.
pub fn copy_shared<H: HeapAlloc + ?Sized>(
    root: Term,
    dst: &mut H,
    copy_literals: bool,
    literals: &LiteralAreas,
) -> Result<Term, TermError> {
    let skip = if copy_literals {
        LiteralSkip::None
    } else {
        LiteralSkip::Kept(*literals)
    };
    let size = size_object_inner(root, true, Default::default(), skip, Some(literals));
    copy_term_body(
        root,
        dst,
        true,
        size,
        &mut SharedCopyCache::default(),
        skip,
        Some(literals),
    )
}

/// Copy a term while retaining aliases among its heap objects.
/// Port of erts/emulator/beam/copy.c:1111 (copy_shared_calculate), OTP-29.1.1.
pub fn copy_term_preserving_sharing<H: HeapAlloc + ?Sized>(
    root: Term,
    dst: &mut H,
) -> Result<Term, TermError> {
    copy_term_preserving_sharing_with_cache(root, dst, &mut SharedCopyCache::default())
}

/// Cache aliases across roots copied in one literal-area collection.
#[derive(Default)]
pub struct SharedCopyCache {
    copied: HashMap<u64, Term>,
}

/// Copy one root while reusing aliases established by earlier roots.
/// Port of erts/emulator/beam/copy.c:1382 (copy_shared_perform_x), OTP-29.1.1.
pub fn copy_term_preserving_sharing_with_cache<H: HeapAlloc + ?Sized>(
    root: Term,
    dst: &mut H,
    cache: &mut SharedCopyCache,
) -> Result<Term, TermError> {
    let size = size_object_with_prior(
        root,
        true,
        &mut Default::default(),
        Some(&cache.copied),
        LiteralSkip::None,
        None,
    );
    copy_term_body(root, dst, true, size, cache, LiteralSkip::None, None)
}

fn copy_struct_alloc<H: HeapAlloc + ?Sized>(
    root: Term,
    size: usize,
    dst: &mut H,
    litopt: Option<&LiteralAreas>,
) -> Result<Term, TermError> {
    if root.is_immed() || size == 0 {
        return Ok(root);
    }
    let mut hpp = dst.alloc_halloc(size);
    copy_struct_x(root, &mut hpp, size, dst, litopt)
}

/// Cheney copy into one pre-sized heap block. Constant cons cells and leaf
/// objects grow down from the end; objects with children grow up from the start.
/// Port of erts/emulator/beam/copy.c:647 (`copy_struct_x`), OTP-29.1.1.
fn copy_struct_x<H: HeapAlloc + ?Sized>(
    root: Term,
    hpp: &mut *mut u64,
    size: usize,
    dst: &mut H,
    litopt: Option<&LiteralAreas>,
) -> Result<Term, TermError> {
    if root.is_immed() || size == 0 {
        return Ok(root);
    }
    let layout = copy_struct_into_layout::<H, true>(root, *hpp, size, dst, litopt)?;
    *hpp = hpp.wrapping_add(size);
    Ok(layout.root)
}

struct CopyLayout {
    root: Term,
    front_words: usize,
    back_words: usize,
}

fn copy_struct_into_partial<H: HeapAlloc + ?Sized>(
    root: Term,
    base: *mut u64,
    available: usize,
    dst: &mut H,
    litopt: Option<&LiteralAreas>,
) -> Result<CopyLayout, TermError> {
    copy_struct_into_layout::<H, false>(root, base, available, dst, litopt)
}

#[inline(always)]
fn is_kept_literal(
    address: usize,
    literal_start: usize,
    literal_size: usize,
    litopt: Option<&LiteralAreas>,
) -> bool {
    let Some(areas) = litopt else {
        return false;
    };
    if address.wrapping_sub(literal_start) >= literal_size {
        return false;
    }
    std::hint::cold_path();
    !areas.in_purge_area(address)
}

fn copy_struct_into_layout<H: HeapAlloc + ?Sized, const REQUIRE_FULL: bool>(
    root: Term,
    base: *mut u64,
    size: usize,
    dst: &mut H,
    litopt: Option<&LiteralAreas>,
) -> Result<CopyLayout, TermError> {
    let (literal_start, literal_end) = litopt.map_or((0, 0), |_| crate::literal::literal_area());
    let literal_size = literal_end - literal_start;
    let hstart = base;
    let hsize = size * 8;
    let mut hp = base;
    let mut htop = base;
    // SAFETY: `base` addresses `size` reserved words; `hbot` is the end pointer.
    let mut hbot = base.wrapping_add(size);
    let mut res = 0u64;
    let mut const_tuple: *mut u64 = std::ptr::null_mut();
    if root.0 & 3 != 1 && root.0 & 3 != 2 {
        return Ok(CopyLayout {
            root,
            front_words: 0,
            back_words: 0,
        });
    }
    // The pending pointer to copy and the word that receives the copy (copy.c `obj`, `argp`).
    let mut argp: *mut u64 = &mut res;
    let mut obj = root;
    // SAFETY: `base` is `size` writable words that do not alias `root`. Every
    // source pointer is a live cons or boxed object. Off-heap owners are
    // retained on `dst` the way copy_struct links them into `off_heap`.
    unsafe {
        // Port of copy.c:676-1010 (copy_struct_x): `L_copy` handles one pointer, then the
        // scan of `hp..htop` finds the next uncopied pointer and jumps back (`goto L_copy`).
        'copy: loop {
            if obj.0 & 3 == 1 {
                // L_copy_list.
                let mut objp = (obj.0 - 1) as *const u64;
                if is_kept_literal(objp as usize, literal_start, literal_size, litopt) {
                    *argp = obj.0;
                } else {
                    'list: loop {
                        let tp = argp;
                        let elem = Term(*objp);
                        let tailp = if elem.is_immed() {
                            hbot = hbot.sub(2);
                            *hbot = elem.0;
                            hbot.add(1)
                        } else {
                            *htop = elem.0;
                            let tailp = htop.add(1);
                            htop = htop.add(2);
                            tailp
                        };
                        *tp = Term::from_ptr(tailp.sub(1), 1).0;
                        argp = tailp;
                        obj = Term(*objp.add(1));
                        if obj.0 & 3 != 1 {
                            match obj.0 & 3 {
                                2 => continue 'copy,
                                3 => {
                                    *argp = obj.0;
                                    break 'list;
                                }
                                _ => {
                                    debug_assert!(false, "copy_struct bad list tail {:#x}", obj.0);
                                    *argp = obj.0;
                                    break 'list;
                                }
                            }
                        }
                        objp = (obj.0 - 1) as *const u64;
                        if is_kept_literal(objp as usize, literal_start, literal_size, litopt) {
                            *argp = obj.0;
                            break 'list;
                        }
                    }
                }
            } else {
                // L_copy_boxed.
                let mut objp = (obj.0 - 2) as *const u64;
                if is_kept_literal(objp as usize, literal_start, literal_size, litopt) {
                    *argp = obj.0;
                } else {
                    let hdr = *objp;
                    // Debug-only: the sized block must hold this object (erts copy_struct
                    // asserts `htop <= hbot` on exit; here also before each object).
                    debug_assert!(
                        (hbot as usize).wrapping_sub(htop as usize) / 8
                            >= copy_object_words(objp, hdr),
                        "copy_struct overflow: root={:#x} size={size} src={:#x} hdr={hdr:#x} free={}",
                        root.0,
                        objp as usize,
                        (hbot as usize).wrapping_sub(htop as usize) / 8
                    );
                    match hdr & 63 {
                        ARITY => {
                            let n = (hdr >> 6) as usize;
                            if n == 0 {
                                *argp = crate::global_empty_tuple().0;
                            } else {
                                *argp = Term::from_ptr(htop, 2).0;
                                let tp = htop;
                                *htop = *objp;
                                htop = htop.add(1);
                                objp = objp.add(1);
                                let mut const_flag = true;
                                for _ in 0..n {
                                    let elem = Term(*objp);
                                    objp = objp.add(1);
                                    if !elem.is_immed() {
                                        const_flag = false;
                                    }
                                    *htop = elem.0;
                                    htop = htop.add(1);
                                }
                                if const_flag {
                                    const_tuple = tp;
                                }
                            }
                        }
                        RECORD => {
                            let n = (hdr >> 6) as usize;
                            *argp = Term::from_ptr(htop, 2).0;
                            let words = n + 1;
                            std::ptr::copy_nonoverlapping(objp, htop, words);
                            htop = htop.add(words);
                        }
                        SUB_BITS => {
                            hbot = copy_sub_bits(obj, objp, argp, hbot, dst)?;
                        }
                        FUN => {
                            let nfree = ((hdr >> 16) & 255) as usize;
                            let words = 2 + nfree;
                            let dst_fun = htop;
                            std::ptr::copy_nonoverlapping(objp, dst_fun, words);
                            htop = htop.add(words);
                            *argp = Term::from_ptr(dst_fun, 2).0;
                        }
                        EXTERNAL_PID | EXTERNAL_PORT | EXTERNAL_REF => {
                            htop = copy_off_heap_thing(objp, hdr, argp, htop, dst, false);
                        }
                        MAP => {
                            htop = copy_map(objp, hdr, argp, htop);
                        }
                        REF if crate::is_magic_ref_thing_with_hdr(hdr, *objp.add(1)) => {
                            let owner = crate::MagicBin::thing_owner(*objp.add(1), true);
                            let thing = htop;
                            htop = copy_off_heap_thing(objp, hdr, argp, htop, dst, true);
                            dst.link_magic_ref(thing, owner);
                        }
                        _ => {
                            let words = ((hdr >> 6) as usize) + 1;
                            hbot = hbot.sub(words);
                            std::ptr::copy_nonoverlapping(objp, hbot, words);
                            *argp = Term::from_ptr(hbot, 2).0;
                        }
                    }
                }
            }
            // The scan of the copied words for pointers not yet copied.
            loop {
                if hp == htop {
                    if REQUIRE_FULL {
                        debug_assert_eq!(
                            htop, hbot,
                            "copy_struct htop/hbot root={:#x} size={size}",
                            root.0
                        );
                    }
                    let end = base.wrapping_add(size);
                    return Ok(CopyLayout {
                        root: Term(res),
                        front_words: (htop as usize - base as usize) / 8,
                        back_words: (end as usize - hbot as usize) / 8,
                    });
                }
                let word = *hp;
                match word & 3 {
                    1 | 2 => {
                        let objp = Term(word).raw_ptr();
                        argp = hp;
                        hp = hp.add(1);
                        if !in_copy_area(objp, hstart, hsize) {
                            obj = Term(word);
                            continue 'copy;
                        }
                    }
                    0 => {
                        if header_is_thing(word) || hp == const_tuple {
                            hp = hp.add(copy_scan_skip(word));
                        } else {
                            hp = hp.add(1);
                        }
                    }
                    _ => hp = hp.add(1),
                }
            }
        }
    }
}

fn copy_map(objp: *const u64, hdr: u64, argp: *mut u64, htop: *mut u64) -> *mut u64 {
    // Port of copy.c:910-932. Flatmap words are header, size, keys, values.
    // HAMT heads copy the header then fall through to the node payload.
    let tp = htop;
    let map_type = (hdr >> 6) & 3;
    // SAFETY: the source map is live and `size_object_x` reserved these words.
    unsafe {
        match map_type {
            0 => {
                let words = (*objp.add(1) as usize) + 3;
                *argp = Term::from_ptr(tp, 2).0;
                std::ptr::copy_nonoverlapping(objp, tp, words);
                tp.add(words)
            }
            2 | 3 => {
                *tp = *objp;
                let n = 1 + ((hdr >> 16) as u16).count_ones() as usize;
                std::ptr::copy_nonoverlapping(objp.add(1), tp.add(1), n);
                *argp = Term::from_ptr(tp, 2).0;
                tp.add(1 + n)
            }
            1 => {
                let n = 1 + ((hdr >> 16) as u16).count_ones() as usize;
                std::ptr::copy_nonoverlapping(objp, tp, n);
                *argp = Term::from_ptr(tp, 2).0;
                tp.add(n)
            }
            _ => {
                debug_assert!(false, "copy_struct bad hashmap type {map_type}");
                htop
            }
        }
    }
}

#[cold]
#[inline(never)]
fn copy_off_heap_thing<H: HeapAlloc + ?Sized>(
    objp: *const u64,
    hdr: u64,
    argp: *mut u64,
    htop: *mut u64,
    dst: &mut H,
    magic_already_retained: bool,
) -> *mut u64 {
    // Port of copy.c:882-908 (`L_off_heap_node_container_common`).
    let words = ((hdr >> 6) as usize) + 1;
    let tp = htop;
    // SAFETY: the external or magic thing is live and the destination has `words` free.
    unsafe {
        std::ptr::copy_nonoverlapping(objp, tp, words);
        *argp = Term::from_ptr(tp, 2).0;
        if !magic_already_retained {
            let node = Node::ref_raw(*tp.add(1));
            // The copied `next` belongs to the source list; the link below rewrites it.
            *tp.add(2) = 0;
            dst.link_node(tp, node);
        }
        tp.add(words)
    }
}

#[cold]
#[inline(never)]
fn copy_sub_bits<H: HeapAlloc + ?Sized>(
    obj: Term,
    objp: *const u64,
    argp: *mut u64,
    mut hbot: *mut u64,
    dst: &mut H,
) -> Result<*mut u64, TermError> {
    // Port of copy.c:812-864. A BinRef is copied with its sub-bits; a match
    // context over a heap bitstring becomes a heap bitstring of that window.
    // SAFETY: `obj` is a live sub-bits. Word 4 is its original boxed term. The
    // destination tail has the words `size_object_x` reserved for this object,
    // and those words do not overlap the source.
    unsafe {
        let orig = Term(*objp.add(4));
        let underlying = orig.raw_ptr();
        let uhdr = *underlying;
        if uhdr & 63 == BIN_REF {
            crate::bits::writable_finalize(obj);
            let to_br = hbot.sub(3);
            let to_sb = to_br.sub(5);
            hbot = to_sb;
            std::ptr::copy_nonoverlapping(underlying, to_br, 3);
            std::ptr::copy_nonoverlapping(objp, to_sb, 5);
            *to_sb.add(4) = Term::from_ptr(to_br, 2).0;
            *argp = Term::from_ptr(to_sb, 2).0;
            let (ptr, flags, overhead, owner) =
                crate::bits::clone_binary_owner(Term::from_ptr(underlying.cast_mut(), 2))?;
            crate::bits::retain_cloned_binary_owner(dst, to_br, ptr, flags, overhead, owner);
            return Ok(hbot);
        }
        let start = *objp.add(2) as usize;
        let end = *objp.add(3) as usize;
        let bits = end.wrapping_sub(start);
        let words = heap_bits_words(bits);
        let to = hbot.sub(words);
        hbot = to;
        *to = (((words - 1) as u64) << 6) | HEAP_BITS;
        *to.add(1) = bits as u64;
        if words > 2 {
            let payload = (words - 2) * 8;
            std::ptr::write_bytes(to.add(2).cast::<u8>(), 0, payload);
            let base = (*objp.add(1) & !3) as *const u8;
            let src_len = start.saturating_add(bits).div_ceil(8);
            // The source window is the bitstring `size_object_x` measured, and
            // `payload` is the zeroed heap-bitstring reserved for it.
            let src = std::slice::from_raw_parts(base, src_len);
            let dst = std::slice::from_raw_parts_mut(to.add(2).cast::<u8>(), payload);
            copy_binary_to_buffer(dst, src, start, bits);
        }
        *argp = Term::from_ptr(to, 2).0;
    }
    Ok(hbot)
}

#[inline(always)]
pub(crate) fn copy_binary_to_buffer(dst: &mut [u8], src: &[u8], src_offset: usize, size: usize) {
    // Port of erts/emulator/beam/erl_bits.h:541 (`copy_binary_to_buffer`), OTP-29.1.1.
    // `src` / `dst` are the live windows the caller already bounded.
    if size == 0 {
        return;
    }
    if src_offset.is_multiple_of(8) && size.is_multiple_of(8) {
        let start = src_offset / 8;
        let nbytes = size / 8;
        dst[..nbytes].copy_from_slice(&src[start..start + nbytes]);
        return;
    }
    for i in 0..size {
        let src_bit = src_offset + i;
        let byte = src[src_bit / 8];
        let bit = (byte >> (7 - src_bit % 8)) & 1;
        dst[i / 8] |= bit << (7 - i % 8);
    }
}

#[inline]
fn in_copy_area(ptr: *const u64, start: *mut u64, nbytes: usize) -> bool {
    // Port of erl_alloc.h `ErtsInArea` as used by copy.c:712.
    (ptr as usize).wrapping_sub(start as usize) < nbytes
}

#[inline]
fn header_is_thing(hdr: u64) -> bool {
    // Port of erl_term.h:170-175. Tuples and records are transparent.
    !((hdr & 0x3b) == 0 || (hdr & 0x3f) == RECORD)
}

#[inline]
pub(crate) fn copy_scan_skip(hdr: u64) -> usize {
    // Port of erl_term.h:310 (`header_arity`) and copy.c:951-956, OTP-29.1.1.
    // Flatmaps store MAP_HEADER_FLATMAP, so the arity field is 1 and this skip
    // covers the header plus the raw size word. HAMT nodes store arity 0.
    let sub = hdr & 63;
    let arity = if sub == MAP {
        ((hdr >> 8) & 0xff) as usize
    } else if sub == FUN {
        1
    } else {
        (hdr >> 6) as usize
    };
    arity + 1
}

#[inline]
fn heap_bits_words(num_bits: usize) -> usize {
    let nbytes = num_bits.div_ceil(8);
    2 + nbytes.div_ceil(8)
}

fn copy_term_body<H: HeapAlloc + ?Sized>(
    root: Term,
    dst: &mut H,
    preserve_sharing: bool,
    size: usize,
    cache: &mut SharedCopyCache,
    skip: LiteralSkip,
    unshared_literals: Option<&LiteralAreas>,
) -> Result<Term, TermError> {
    if size == 0 {
        return Ok(cache
            .copied
            .get(&(root.bits() & !7))
            .copied()
            .unwrap_or(root));
    }
    let base = dst.alloc_halloc(size);
    let mut hp = base;
    let mut hbot = base.wrapping_add(size);
    let mut hscan = base;
    let mut remaining = 0;
    let mut queue = CopyQueue::new();
    let mut root_word = Term::NON_VALUE.bits();
    let mut resp = &mut root_word as *mut u64;
    let mut source = root;

    loop {
        if source.is_immed() {
            crate::heap::store(resp, source.bits());
        } else {
            let source_address = source.bits() & !7;
            if source.bits() == crate::global_empty_tuple().0 || skip.skips(source_address) {
                crate::heap::store(resp, source.bits());
            } else if preserve_sharing
                && unshared_literals.is_some_and(|literals| literals.is_literal(source_address))
            {
                let available = (hbot as usize - hp as usize) / 8;
                let layout = copy_struct_into_partial(source, hp, available, dst, None)?;
                crate::heap::store(resp, layout.root.bits());
                hp = hp.wrapping_add(layout.front_words);
                hbot = hbot.wrapping_sub(layout.back_words);
            } else if preserve_sharing && let Some(copied) = cache.copied.get(&source_address) {
                crate::heap::store(resp, copied.bits());
            } else if source.bits() & 3 == 1 {
                // SAFETY: the list tag and live root guarantee a readable cons cell.
                let from = unsafe { source.raw_ptr() };
                let head = Term(crate::heap::load(from));
                let tail = Term(crate::heap::load(from.wrapping_add(1)));
                let to = hp;
                hp = hp.wrapping_add(2);
                crate::heap::store(resp, Term::from_ptr(to, 1).bits());
                crate::heap::store(to, Term::NON_VALUE.bits());
                if preserve_sharing {
                    cache.copied.insert(source_address, Term::from_ptr(to, 1));
                }
                enqueue_shared_child(head, to, skip, &mut queue);
                resp = to.wrapping_add(1);
                source = tail;
                continue;
            } else if source.bits() & 3 == 2 {
                crate::bits::writable_finalize(source);
                // SAFETY: the boxed tag and live root guarantee a readable boxed header.
                let from = unsafe { source.raw_ptr() };
                let header = crate::heap::load(from);
                // SAFETY: `source` is a live boxed term and its header describes its extent.
                let words = unsafe { crate::boxed_object_words(header, from) };
                let to = hp;

                match header & 63 {
                    ARITY | RECORD => {
                        copy_shared_words(from, to, words);
                        hp = hp.wrapping_add(words);
                        crate::heap::store(resp, Term::from_ptr(to, 2).bits());
                        if preserve_sharing {
                            cache.copied.insert(source_address, Term::from_ptr(to, 2));
                        }
                        for index in 1..words {
                            let child = Term(crate::heap::load(from.wrapping_add(index)));
                            enqueue_shared_child(child, to.wrapping_add(index), skip, &mut queue);
                        }
                    }
                    MAP => {
                        hp = copy_map(from, header, resp, hp);
                        if preserve_sharing {
                            cache
                                .copied
                                .insert(source_address, Term(crate::heap::load(resp)));
                        }
                        for index in crate::hamt::child_range(header, words) {
                            let child = Term(crate::heap::load(from.wrapping_add(index)));
                            enqueue_shared_child(child, to.wrapping_add(index), skip, &mut queue);
                        }
                    }
                    SUB_BITS => {
                        let original = Term(crate::heap::load(from.wrapping_add(4)));
                        // SAFETY: `SUB_BITS.orig` is a live boxed bitstring term.
                        let underlying = unsafe { original.raw_ptr() };
                        let underlying_header = crate::heap::load(underlying);
                        if underlying_header & 63 == BIN_REF {
                            copy_shared_words(from, to, words);
                            hp = hp.wrapping_add(words);
                            crate::heap::store(resp, Term::from_ptr(to, 2).bits());
                            crate::heap::store(to.wrapping_add(4), Term::NON_VALUE.bits());
                            if preserve_sharing {
                                cache.copied.insert(source_address, Term::from_ptr(to, 2));
                            }
                            queue.push(original.bits());
                        } else {
                            hbot = copy_sub_bits(source, from, resp, hbot, dst)?;
                            if preserve_sharing {
                                cache
                                    .copied
                                    .insert(source_address, Term(crate::heap::load(resp)));
                            }
                        }
                    }
                    FUN => {
                        copy_shared_words(from, to, words);
                        hp = hp.wrapping_add(words);
                        crate::heap::store(resp, Term::from_ptr(to, 2).bits());
                        if preserve_sharing {
                            cache.copied.insert(source_address, Term::from_ptr(to, 2));
                        }
                        // SAFETY: fun entries are live and the header bounds their environment.
                        if matches!(unsafe { source.fun_ref().unwrap() }, FunRef::Local { .. }) {
                            for index in 2..words {
                                let child = Term(crate::heap::load(from.wrapping_add(index)));
                                enqueue_shared_child(
                                    child,
                                    to.wrapping_add(index),
                                    skip,
                                    &mut queue,
                                );
                            }
                        }
                    }
                    EXTERNAL_PID | EXTERNAL_PORT | EXTERNAL_REF => {
                        hp = copy_off_heap_thing(from, header, resp, hp, dst, false);
                        if preserve_sharing {
                            cache
                                .copied
                                .insert(source_address, Term(crate::heap::load(resp)));
                        }
                    }
                    BIN_REF => {
                        copy_shared_words(from, to, words);
                        hp = hp.wrapping_add(words);
                        crate::heap::store(resp, Term::from_ptr(to, 2).bits());
                        if preserve_sharing {
                            cache.copied.insert(source_address, Term::from_ptr(to, 2));
                        }
                        // SAFETY: word two identifies the live binary owner retained by the copy.
                        unsafe {
                            let (ptr, flags, overhead, owner) =
                                crate::bits::clone_binary_owner(source)?;
                            crate::bits::retain_cloned_binary_owner(
                                dst, to, ptr, flags, overhead, owner,
                            );
                        }
                    }
                    REF if crate::is_magic_ref_thing_with_hdr(
                        header,
                        crate::heap::load(from.wrapping_add(1)),
                    ) =>
                    {
                        let owner = crate::MagicBin::thing_owner(
                            crate::heap::load(from.wrapping_add(1)),
                            true,
                        );
                        hp = copy_off_heap_thing(from, header, resp, hp, dst, true);
                        dst.link_magic_ref(to, owner);
                        if preserve_sharing {
                            cache
                                .copied
                                .insert(source_address, Term(crate::heap::load(resp)));
                        }
                    }
                    _ => {
                        copy_shared_words(from, to, words);
                        hp = hp.wrapping_add(words);
                        crate::heap::store(resp, Term::from_ptr(to, 2).bits());
                        if preserve_sharing {
                            cache.copied.insert(source_address, Term::from_ptr(to, 2));
                        }
                    }
                }
            } else {
                crate::heap::store(resp, source.bits());
            }
        }

        let Some(next) = queue.pop() else {
            break;
        };
        source = Term(next);
        resp = next_shared_placeholder(&mut hscan, hp, &mut remaining).ok_or(TermError::BadArg)?;
    }
    debug_assert_eq!(hp, hbot);
    Ok(Term(root_word))
}

#[inline(always)]
fn enqueue_shared_child(term: Term, slot: *mut u64, skip: LiteralSkip, queue: &mut CopyQueue) {
    if term.is_pointer() && !skip.skips(term.bits() & !7) {
        queue.push(term.bits());
        crate::heap::store(slot, Term::NON_VALUE.bits());
    } else {
        crate::heap::store(slot, term.bits());
    }
}

#[inline(always)]
fn copy_shared_words(from: *const u64, to: *mut u64, words: usize) {
    // SAFETY: the caller validated the live source extent and destination reservation.
    unsafe { std::ptr::copy_nonoverlapping(from, to, words) };
}

fn next_shared_placeholder(
    scan: &mut *mut u64,
    hp: *mut u64,
    remaining: &mut usize,
) -> Option<*mut u64> {
    while (*scan as usize) < hp as usize {
        let word = crate::heap::load(*scan);
        if *remaining > 0 {
            let slot = *scan;
            *scan = scan.wrapping_add(1);
            *remaining -= 1;
            if word == Term::NON_VALUE.bits() {
                return Some(slot);
            }
            continue;
        }
        if word == Term::NON_VALUE.bits() {
            let slot = *scan;
            *scan = scan.wrapping_add(1);
            return Some(slot);
        }
        if word & 3 != 0 {
            *scan = scan.wrapping_add(1);
            continue;
        }
        match word & 63 {
            ARITY | RECORD => {
                *remaining = (word >> 6) as usize;
                *scan = scan.wrapping_add(1);
            }
            FUN => {
                *remaining = ((word >> 16) & 255) as usize;
                *scan = scan.wrapping_add(2);
            }
            MAP => match (word >> 6) & 3 {
                0 => {
                    *remaining = crate::heap::load((*scan).wrapping_add(1)) as usize + 1;
                    *scan = scan.wrapping_add(2);
                }
                1..=3 => {
                    let bitmap_words = ((word >> 16) as u16).count_ones() as usize;
                    let map_arity = if (word >> 6) & 3 == 1 {
                        0
                    } else {
                        ((word >> 8) & 255) as usize
                    };
                    *remaining = bitmap_words;
                    *scan = scan.wrapping_add(1 + map_arity);
                }
                _ => return None,
            },
            SUB_BITS => {
                let original = (*scan).wrapping_add(4);
                if crate::heap::load(original) == Term::NON_VALUE.bits() {
                    *scan = original;
                    *remaining = 1;
                } else {
                    *scan = scan.wrapping_add(copy_scan_skip(word));
                }
            }
            _ => *scan = scan.wrapping_add(copy_scan_skip(word)),
        }
    }
    None
}

#[cfg(test)]
mod shallow_tests {
    use super::*;
    use crate::VecHeap;

    fn block_root(block: &[u64]) -> Term {
        Term::from_ptr(block.as_ptr().cast_mut(), 2)
    }

    #[test]
    fn rejects_blocks_that_are_not_self_contained() {
        // A tuple whose element points outside the block.
        let outside = 0x1000_0000_u64 | 2;
        let block = [1 << 6, outside];
        assert!(!shallow_copyable(block_root(&block), &block));
        // A tuple of one immediate is a block.
        let block = [1 << 6, Term::small(5).unwrap().0];
        assert!(shallow_copyable(block_root(&block), &block));
        // A thing cut off by the end of the block (float header, no payload).
        let block = [(1 << 6) | crate::FLOAT];
        assert!(!shallow_copyable(block_root(&block), &block));
        // A root that is not the first word.
        let block = [1 << 6, Term::small(5).unwrap().0];
        assert!(!shallow_copyable(
            Term::from_ptr(block.as_ptr().wrapping_add(1).cast_mut(), 2),
            &block
        ));
    }

    #[test]
    fn accepts_off_heap_things_and_rejects_foreign_originals() {
        let block = [crate::REF_THING_HEADER, 0, 0];
        assert!(shallow_copyable(block_root(&block), &block));
        let block = [(2 << 6) | BIN_REF, 0, 0];
        assert!(shallow_copyable(block_root(&block), &block));
        // A sub-bitstring whose original lies outside the block is not self-contained.
        let block = [(4 << 6) | SUB_BITS, 0, 0, 0, Term::small(1).unwrap().0];
        assert!(!shallow_copyable(block_root(&block), &block));
    }

    #[test]
    fn copies_internal_pointers_to_the_new_block() {
        // {1, [2]} laid out as tuple (3 words) followed by one cons cell.
        let mut block = [0_u64; 5];
        let cell = block.as_ptr().wrapping_add(3).cast_mut();
        block[0] = 2 << 6;
        block[1] = Term::small(1).unwrap().0;
        block[2] = Term::from_ptr(cell, 1).0;
        block[3] = Term::small(2).unwrap().0;
        block[4] = Term::NIL.0;
        let root = block_root(&block);
        assert!(shallow_copyable(root, &block));
        let mut dst = VecHeap::new();
        let copy = copy_shallow(root, &block, &mut dst).unwrap();
        assert_ne!(copy.0, root.0);
        assert_eq!(
            crate::to_owned(copy).unwrap(),
            crate::to_owned(root).unwrap()
        );
    }
}

#[cfg(test)]
mod flat_tuple_tests {
    use super::*;
    use crate::{TermBuilder, VecHeap};

    #[test]
    fn copies_tuples_of_immediates_only() {
        let mut source = VecHeap::new();
        let flat = TermBuilder::new(&mut source)
            .tuple(&[Term::small(1).unwrap(), Term::NIL])
            .unwrap();
        let mut dst = VecHeap::new();
        let copy = copy_flat_tuple(flat, &mut dst).expect("a flat tuple");
        assert_ne!(copy.0, flat.0);
        assert_eq!(
            crate::to_owned(copy).unwrap(),
            crate::to_owned(flat).unwrap()
        );
        let inner = TermBuilder::new(&mut source)
            .tuple(&[Term::small(2).unwrap()])
            .unwrap();
        let nested = TermBuilder::new(&mut source)
            .tuple(&[Term::small(1).unwrap(), inner])
            .unwrap();
        assert!(copy_flat_tuple(nested, &mut dst).is_none());
        let empty = TermBuilder::new(&mut source).tuple(&[]).unwrap();
        assert!(copy_flat_tuple(empty, &mut dst).is_none());
        assert!(copy_flat_tuple(Term::small(1).unwrap(), &mut dst).is_none());
    }
}

#[cfg(test)]
mod ets_element_tests {
    use super::*;
    use crate::{HeapAlloc, TermBuilder, VecHeap};

    #[test]
    fn immediate_head_list_starts_at_the_element_block() {
        let mut source = VecHeap::new();
        let tail = TermBuilder::new(&mut source)
            .tuple(&[Term::small(2).unwrap()])
            .unwrap();
        let root = TermBuilder::new(&mut source).cons(Term::small(1).unwrap(), tail);
        let size = crate::size_object(root);

        let mut destination = VecHeap::new();
        let first = destination.alloc(1).unwrap();
        let expected = (first.wrapping_add(1) as u64) | 1;
        let copied = copy_ets_element(root, &mut destination, size).unwrap();

        similar_asserts::assert_eq!(copied.tagged_word(), expected);
        similar_asserts::assert_eq!(
            crate::to_owned(copied).unwrap(),
            crate::to_owned(root).unwrap()
        );
    }

    #[test]
    fn immediate_tail_uses_only_the_reserved_cons_cell() {
        let mut source = VecHeap::new();
        let root = TermBuilder::new(&mut source).cons(Term::small(1).unwrap(), Term::NIL);
        let mut destination = VecHeap::new();
        let first = destination.alloc(1).unwrap();
        let expected = (first.wrapping_add(1) as u64) | 1;
        let copied = copy_ets_element(root, &mut destination, 2).unwrap();

        similar_asserts::assert_eq!(copied.tagged_word(), expected);
        similar_asserts::assert_eq!(destination.used_words(), 3);
    }
}

/// Destination words `copy_struct` needs for the boxed object at `objp` (debug checks only).
fn copy_object_words(objp: *const u64, hdr: u64) -> usize {
    match hdr & 63 {
        // The empty tuple is the shared literal: nothing is copied.
        ARITY if hdr >> 6 == 0 => 0,
        ARITY | RECORD => ((hdr >> 6) as usize) + 1,
        FUN => 2 + ((hdr >> 16) & 255) as usize,
        MAP => match (hdr >> 6) & 3 {
            // The flatmap header is live; its size word follows (read through the raw module).
            0 => crate::raw::load(objp as usize + 8) as usize + 3,
            1 => 1 + ((hdr >> 16) as u16).count_ones() as usize,
            _ => 2 + ((hdr >> 16) as u16).count_ones() as usize,
        },
        SUB_BITS => 5,
        _ => ((hdr >> 6) as usize) + 1,
    }
}
