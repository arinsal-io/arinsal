//! Port of erts/emulator/beam/copy.c, OTP-29.1.1.
use super::shared_words::{copy_shared_words, store_shared_word};
use super::{OffHeapHeader, load_at as load, store_at as store};
use crate::heap::{
    OffHeapKind, OffHeapThing, link_magic_thing, link_node_thing, off_heap_node_kind,
};
use crate::literal::LiteralAreas;
use crate::raw::DEF_WSTACK_SIZE;
use crate::raw::estack::{DEF_EQUEUE_SIZE, DEF_ESTACK_SIZE, ErtsEQueue, ErtsEStack, InfoArray};
use crate::{
    ARITY, BIN_REF, EXTERNAL_PID, EXTERNAL_PORT, EXTERNAL_REF, ErlOffHeap, FUN, HEAP_BITS,
    HeapAlloc, HeapWithOffHeap, MAP, Node, RECORD, REF, SUB_BITS, Term, size_object,
};
use std::marker::PhantomData;
use std::mem::{ManuallyDrop, MaybeUninit};

/// Take a count on the Binary behind a BinRef and return its header, flags and overhead.
///
/// # Safety
/// The source BinRef and its Binary must be live.
// Port of erts/emulator/beam/copy.c (copy_struct_x, BIN_REF case), OTP-29.1.1.
pub(super) unsafe fn clone_binary_owner(
    bin_ref: Term,
) -> (u64, u64, u64, arinsal_alloc::raw::OwnedBinaryRef) {
    // SAFETY: the caller keeps the source BinRef live for this read.
    let bin_ref = unsafe { bin_ref.raw_ptr() };
    let header = load(bin_ref.wrapping_add(1)) as *const u64;
    let flags = load(header);
    let capacity = load(header.wrapping_add(3));
    // SAFETY: the source BinRef keeps the Binary live while taking its count.
    let owner = unsafe { arinsal_alloc::raw::OwnedBinaryRef::inc_from_header(header) };
    (header as u64, flags, capacity / 8, owner)
}

/// Transfer the copied Binary's count to the destination BinRef chain.
///
/// # Safety
/// The caller must own the reserved BinRef and supply the pointer and count of the same Binary.
// Port of erts/emulator/beam/copy.c (copy_struct_x, BIN_REF case), OTP-29.1.1.
pub(super) unsafe fn retain_cloned_binary_owner<H: HeapAlloc + ?Sized>(
    heap: &mut H,
    bin_ref: *mut u64,
    ptr: u64,
    flags: u64,
    overhead_words: u64,
    owner: arinsal_alloc::raw::OwnedBinaryRef,
) {
    store(bin_ref.wrapping_add(1), ptr);
    let writable = flags & crate::bits::BINARY_FLAG_WRITABLE != 0;
    heap.link_bin_ref(bin_ref, writable, overhead_words, Some(owner));
}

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
    ) {
        let mut top = self.top;
        store(top, ((arity as u64) << 6) | ARITY);
        top = top.wrapping_add(1);
        let mut hpp = top.wrapping_add(arity);
        for (element, size) in fields {
            // SAFETY: the caller provided live fields and their reserved copy space.
            let copied = unsafe { copy_ets_element_into(element, size, &mut hpp, self) };
            store(top, copied.0);
            top = top.wrapping_add(1);
        }
        debug_assert_eq!(hpp, self.end);
        self.top = hpp;
    }
}

impl Drop for BlockHeap<'_> {
    fn drop(&mut self) {
        crate::gc::release_off_heap_chain(self.off_heap.first);
    }
}

// `tmp_offheap` of erl_db_util.c (db_alloc_tmp_uncompressed), OTP-29.1.1: the block's own list.
impl crate::HeapWithOffHeap for BlockHeap<'_> {
    fn off_heap(&mut self) -> &mut ErlOffHeap {
        &mut self.off_heap
    }
}

impl HeapAlloc for BlockHeap<'_> {
    fn hrelease(&mut self, endp: *mut u64, ptr: *mut u64) {
        if ptr != endp {
            debug_assert_eq!(self.top, endp);
            self.top = ptr;
        }
    }

    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        if words > self.remaining_words() {
            return None;
        }
        let top = self.top;
        self.top = top.wrapping_add(words);
        Some(top)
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
            std::mem::forget(owner);
        }
        self.off_heap.overhead += overhead_words;
    }

    fn link_node(&mut self, thing: *mut u64, node: Node) {
        link_node_thing(&mut self.off_heap.first, thing, node);
    }

    fn add_bin_vheap(&mut self, words: u64) {
        self.off_heap.overhead += words;
    }

    fn link_magic_ref(&mut self, thing: *mut u64, owner: crate::MagicBin) {
        link_magic_thing(&mut self.off_heap.first, thing, owner);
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

/// Visit each off-heap entry, including entries in a compressed ETS row. The caller blocks
/// thread progress so the list and the references it owns stay live during the walk.
// Port of erts/emulator/beam/erl_node_tables.c (insert_offheap), OTP-29.1.1.
pub fn erts_debug_foreach_off_heap(mut head: usize, mut visit: impl FnMut(OffHeapThing<'_>)) {
    while head != 0 {
        let mut temporary = [0; 3];
        let aligned = align_offheap(head, &mut temporary);
        let header = OffHeapHeader::at(aligned);
        match off_heap_node_kind(aligned) {
            OffHeapKind::Magic => {
                let owner = ManuallyDrop::new(crate::MagicBin::thing_owner(header.opaque(), false));
                visit(OffHeapThing::Magic(&owner));
            }
            OffHeapKind::Node => {
                let np = header.external_node();
                visit(OffHeapThing::External {
                    sysname: np.sysname(),
                    creation: np.creation(),
                });
            }
            OffHeapKind::BinRef => visit(OffHeapThing::BinRef),
        }
        head = header.next();
    }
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
        head = OffHeapHeader::at(aligned).next();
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
        head = OffHeapHeader::at(aligned).next();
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
        head = OffHeapHeader::at(head).next();
    }
}

fn visit_off_heap_binary(head: usize, visit: &mut impl FnMut(usize, usize, usize)) {
    if crate::heap::off_heap_node_is_bin_ref(head) {
        let header = OffHeapHeader::at(head);
        let binary = header.opaque() as *const u64;
        let capacity = usize::from_ne_bytes(header.bin_ref_capacity().to_ne_bytes());
        // SAFETY: this chain owns a reference to the Binary.
        let binary = unsafe { arinsal_alloc::raw::BinaryView::from_header(binary) };
        let refs = binary.load(2, std::sync::atomic::Ordering::Relaxed);
        visit(
            binary.header_ptr() as usize,
            capacity,
            usize::from_ne_bytes(refs.expect("live Binary").to_ne_bytes()),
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

/// Copy an Erlang term after sizing its entire reachable object graph.
/// Sharing of ordinary heap objects is deliberately not retained, as in erts.
///
/// Port of `copy_object_x` in erts/emulator/beam/copy.c, OTP-29.1.1, which has no failure
/// path: the exact size is computed first, a malformed object layout is an invariant violation.
pub fn copy_term<H: HeapAlloc + ?Sized>(root: Term, dst: &mut H) -> Term {
    copy_object_x(root, dst, 0)
}

/// Copy a term, with spare capacity when the copy needs a heap fragment.
// Port of erts/emulator/beam/copy.c:52 (copy_object_x), OTP-29.1.1.
#[inline]
pub fn copy_object_x<H: HeapAlloc + ?Sized>(root: Term, dst: &mut H, extra: usize) -> Term {
    if root.is_immed() {
        return root;
    }
    let size = size_object(root);
    if size == 0 {
        return root;
    }
    let mut hp = dst.alloc_halloc_with_extra(size, extra);
    copy_struct_x::<_, false>(root, &mut hp, size, dst, None)
}

/// `NC_HEAP_SIZE(nc)`: heap words `store_nc` needs for a node container (pid, port or reference);
/// an immediate (`IS_CONST`) needs none.
// Port of erts/emulator/beam/global.h (NC_HEAP_SIZE), OTP-29.1.1.
#[inline]
pub fn nc_heap_size(nc: Term) -> usize {
    if nc.is_immed() {
        return 0;
    }
    // SAFETY: a boxed node container points at its live thing.
    let thing = unsafe { nc.raw_ptr() };
    let header = load(thing);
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
    // SAFETY: the boxed node container points at its live thing for the duration of the copy.
    let objp = unsafe { nc.raw_ptr() };
    let hdr = load(objp);
    let word1 = load(objp.wrapping_add(1));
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
pub fn copy_struct<H: HeapAlloc + ?Sized>(root: Term, dst: &mut H, size: usize) -> Term {
    if root.is_immed() || size == 0 {
        return root;
    }
    copy_struct_alloc(root, size, dst, None)
}

/// Copy one ETS tuple element into its sized destination block.
///
/// Port of `copy_ets_element` in erts/emulator/beam/erl_db_util.c:3521, OTP-29.1.1.
pub fn copy_ets_element<H: HeapAlloc + ?Sized>(root: Term, dst: &mut H, size: usize) -> Term {
    if size == 0 {
        return root;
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
) -> Term {
    copy_struct_x::<_, false>(root, hpp, size, off_heap, None)
}

/// `copy_struct_litopt(obj, sz, &hp, off_heap, litopt)` at a reserved destination.
///
/// # Safety
/// `*hpp` must address `size` writable words independent of the live source. The size must
/// come from `size_object_litopt(root, literals)`.
// Port of erts/emulator/beam/copy.c:647 (copy_struct_x), OTP-29.1.1.
#[inline]
pub unsafe fn copy_struct_litopt_at<H: HeapAlloc + ?Sized>(
    root: Term,
    size: usize,
    hpp: &mut *mut u64,
    off_heap: &mut H,
    literals: &LiteralAreas,
) -> Term {
    copy_struct_x::<_, false>(root, hpp, size, off_heap, Some(literals))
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
) -> Term {
    copy_ets_element_x::<H, false>(root, size, hpp, off_heap)
}

/// [`copy_ets_element_into`] a table row that lookups without a lock may copy meanwhile
/// (docs/runtime/ets-lock-free-reads.md). Non-value for a term with off-heap things, which does
/// not go into such a row; some of its words may then be written.
///
/// # Safety
/// As for [`copy_ets_element_into`].
#[inline]
pub unsafe fn copy_ets_element_shared(root: Term, size: usize, hpp: &mut *mut u64) -> Term {
    copy_ets_element_x::<_, true>(root, size, hpp, &mut BlockHeap::over_uninit(&mut []))
}

#[inline(always)]
fn copy_ets_element_x<H: HeapAlloc + ?Sized, const SHARED: bool>(
    root: Term,
    size: usize,
    hpp: &mut *mut u64,
    off_heap: &mut H,
) -> Term {
    if size == 0 {
        return root;
    }
    let start = *hpp;
    let copy = if let Some((head, tail)) = immediate_head(root) {
        put::<SHARED>(start, head.0);
        *hpp = start.wrapping_add(2);
        let tail = copy_struct_x::<H, SHARED>(tail, hpp, size - 2, off_heap, None);
        if SHARED && tail.is_non_value() {
            return tail;
        }
        put::<SHARED>(start.wrapping_add(1), tail.0);
        Term::from_ptr(start, 1)
    } else {
        copy_struct_x::<H, SHARED>(root, hpp, size, off_heap, None)
    };
    debug_assert!(copy.0 & !7 == start as u64 || SHARED && copy.is_non_value());
    copy
}

/// Write a word of a copy; `SHARED` as in [`copy_ets_element_shared`].
#[inline(always)]
fn put<const SHARED: bool>(to: *mut u64, word: u64) {
    if SHARED {
        store_shared_word(to, word);
    } else {
        store(to, word);
    }
}

/// Write `words` words of a copy.
///
/// Contract: the words at `from` are live, and those at `to` are reserved for the copy.
#[inline(always)]
fn put_words<const SHARED: bool>(from: *const u64, to: *mut u64, words: usize) {
    if SHARED {
        copy_shared_words(from, to, words);
    } else {
        // SAFETY: a live source and its reserved destination are disjoint.
        unsafe { std::ptr::copy_nonoverlapping(from, to, words) };
    }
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
pub fn copy_shallow<H: HeapWithOffHeap + ?Sized>(root: Term, block: &[u64], dst: &mut H) -> Term {
    let mut hpp = dst.alloc_halloc(block.len());
    let copy = crate::raw::copy_shallow_x(block, &mut hpp, dst.off_heap());
    Term(
        root.0
            .wrapping_add((copy as u64).wrapping_sub(block.as_ptr() as u64)),
    )
}

/// Copy a nonempty tuple whose elements are all immediates in one pass, without sizing it first.
/// `None` for any other term, which the caller copies with [`copy_struct`]. The copy occupies
/// the tuple's arity plus one words.
// Port of erts/emulator/beam/copy.c (copy_struct_x, the const-tuple case: a tuple with only
// immediate elements needs no scan), OTP-29.1.1.
pub fn copy_flat_tuple<H: HeapAlloc + ?Sized>(root: Term, dst: &mut H) -> Option<Term> {
    let tuple = crate::raw::Tuple::try_from(root).ok()?;
    let elements = tuple.words();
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
) -> Term {
    if root.is_immed() {
        return root;
    }
    let size = crate::size_object_litopt(root, literals);
    copy_struct_alloc(root, size, dst, Some(literals))
}

/// `copy_struct` into `dst` using a size already returned by [`crate::size_object_litopt`]
/// for the same `literals` snapshot. Does not walk the term to size it again.
/// Port of erts/emulator/beam/copy.c:647 (`copy_struct_x`), OTP-29.1.1.
pub fn copy_struct_litopt<H: HeapAlloc + ?Sized>(
    root: Term,
    dst: &mut H,
    size: usize,
    literals: &LiteralAreas,
) -> Term {
    if root.is_immed() || size == 0 {
        return root;
    }
    copy_struct_alloc(root, size, dst, Some(literals))
}

/// `erts_shcopy_t`: what [`copy_shared_calculate`] leaves for [`copy_shared_perform`].
// Port of erts/emulator/beam/global.h:1056-1077 (erts_shcopy_t) and global.h:1079-1098
// (INITIALIZE_SHCOPY), OTP-29.1.1.
pub struct ShCopy {
    /// `queue_default`, and `queue_start`/`queue_end` once the first half grew the
    /// breadth-first queue.
    queue_default: [MaybeUninit<u64>; DEF_EQUEUE_SIZE],
    queue: InfoArray,
    /// `bitstore_default` and `bitstore_start`: the head tag of each cons cell with a boxed
    /// tail, two bits per cell.
    bitstore_default: [MaybeUninit<u64>; DEF_WSTACK_SIZE],
    bitstore: InfoArray,
    /// `shtable_default` and `shtable_start`: four words per shared object (old head or
    /// header, old tail, forwarding pointer, back pointer), closed by a sentinel entry.
    shtable_default: [MaybeUninit<u64>; DEF_ESTACK_SIZE],
    shtable: InfoArray,
    literal_size: usize,
    copy_literals: bool,
    purge: LiteralAreas,
}

impl ShCopy {
    /// `INITIALIZE_SHCOPY(info)` and `info.copy_literals`: `purge` is the literal area being
    /// collected (`ERTS_COPY_LITERAL_AREA`).
    pub fn new(copy_literals: bool, purge: LiteralAreas) -> Self {
        Self {
            queue_default: [MaybeUninit::uninit(); DEF_EQUEUE_SIZE],
            queue: InfoArray::new(),
            bitstore_default: [MaybeUninit::uninit(); DEF_WSTACK_SIZE],
            bitstore: InfoArray::new(),
            shtable_default: [MaybeUninit::uninit(); DEF_ESTACK_SIZE],
            shtable: InfoArray::new(),
            literal_size: 0,
            copy_literals,
            purge,
        }
    }
}

/// `erts_debug:copy_shared/2`: preserve sharing and keep literal references
/// unless `copy_literals` is set or they lie in the purge area.
// Port of erts/emulator/beam/beam_debug.c:174-196 (erts_debug_copy_shared_2), OTP-29.1.1.
pub fn copy_shared<H: HeapAlloc + ?Sized>(
    root: Term,
    dst: &mut H,
    copy_literals: bool,
    literals: &LiteralAreas,
) -> Term {
    let mut info = ShCopy::new(copy_literals, *literals);
    // SAFETY: the caller owns the live source term and nothing else reads or moves it.
    let size = unsafe { copy_shared_calculate(root, &mut info) };
    // SAFETY: this restores the source from that calculation using the same metadata.
    unsafe { copy_shared_perform(root, size, &mut info, dst) }
}

fn copy_struct_alloc<H: HeapAlloc + ?Sized>(
    root: Term,
    size: usize,
    dst: &mut H,
    litopt: Option<&LiteralAreas>,
) -> Term {
    if root.is_immed() || size == 0 {
        return root;
    }
    let mut hpp = dst.alloc_halloc(size);
    copy_struct_x::<_, false>(root, &mut hpp, size, dst, litopt)
}

/// Cheney copy into one pre-sized heap block. Constant cons cells and leaf
/// objects grow down from the end; objects with children grow up from the start.
/// Port of erts/emulator/beam/copy.c:647 (`copy_struct_x`), OTP-29.1.1.
fn copy_struct_x<H: HeapAlloc + ?Sized, const SHARED: bool>(
    root: Term,
    hpp: &mut *mut u64,
    size: usize,
    dst: &mut H,
    litopt: Option<&LiteralAreas>,
) -> Term {
    if root.is_immed() || size == 0 {
        return root;
    }
    let layout = copy_struct_into_layout::<H, true, SHARED>(root, *hpp, size, dst, litopt);
    *hpp = hpp.wrapping_add(size);
    layout.root
}

/// Pending children of a one-pass copy; a term that needs more is sized first.
const ONE_PASS_STACK: usize = 64;

/// The most words a one-pass copy takes: what a copy that is given up can have cost.
const ONE_PASS_WORDS: usize = 256;

/// The words of the object at `objp` with the header `hdr`, and the first of them that may be a
/// pointer. `None` for an object [`copy_struct_one_pass`] does not take.
#[inline(always)]
fn one_pass_object(hdr: u64, objp: *const u64) -> Option<(usize, usize)> {
    let words = (hdr >> 6) as usize + 1;
    match hdr & 63 {
        ARITY => Some((words, 1)),
        MAP if (hdr >> 6) & 3 == 0 => {
            let size = usize::try_from(load(objp.wrapping_add(1)));
            Some((size.expect("flatmap size is Uint") + 3, 2))
        }
        SUB_BITS | FUN | RECORD | MAP | EXTERNAL_PID | EXTERNAL_PORT | EXTERNAL_REF => None,
        REF if crate::is_magic_ref_thing_with_hdr(hdr, load(objp.wrapping_add(1))) => None,
        _ => Some((words, words)),
    }
}

/// Copy a message to the free words `base..base + free` in one pass, without sizing it first.
/// `None` when it does not fit, takes more than `ONE_PASS_WORDS` or holds something other than
/// tuples, lists, flat maps and leaves without a reference count. The free words may then be
/// written, but nothing else has changed.
/// Returns the copy and its words, those `size_object_litopt` counts.
///
/// Beyond erts, which always sizes a message (docs/runtime/one-pass-message-copy.md).
///
/// # Safety
/// `base` must address `free` writable words that nothing reads or writes meanwhile, and `root`
/// must be a live pointer term outside them.
pub unsafe fn copy_struct_one_pass(
    root: Term,
    base: *mut u64,
    free: usize,
    literals: &LiteralAreas,
) -> Option<(Term, usize)> {
    let (literal_start, literal_end) = crate::literal::literal_area();
    let literal_size = literal_end - literal_start;
    let kept = |objp: *const u64| {
        is_kept_literal(objp as usize, literal_start, literal_size, Some(literals))
    };
    let mut stack = [const { MaybeUninit::<*mut u64>::uninit() }; ONE_PASS_STACK];
    let mut pending = 0usize;
    let end = base.wrapping_add(free.min(ONE_PASS_WORDS)) as usize;
    let mut htop = base;
    let mut res = root.0;
    // The word that holds a pointer to copy, replaced by the pointer to the copy.
    let mut argp: *mut u64 = &mut res;
    loop {
        let obj = load(argp);
        if obj & 3 == 1 {
            let mut objp = (obj - 1) as *const u64;
            while !kept(objp) {
                if end - (htop as usize) < 2 * 8 {
                    return None;
                }
                let cell = htop;
                htop = htop.wrapping_add(2);
                store(argp, Term::from_ptr(cell, 1).0);
                let head = load(objp);
                let tail = load(objp.wrapping_add(1));
                store(cell, head);
                argp = cell.wrapping_add(1);
                store(argp, tail);
                if head & 3 != 3 {
                    stack.get_mut(pending)?.write(cell);
                    pending += 1;
                }
                if tail & 3 != 1 {
                    if tail & 3 != 3 {
                        stack.get_mut(pending)?.write(argp);
                        pending += 1;
                    }
                    break;
                }
                objp = (tail - 1) as *const u64;
            }
        } else {
            let objp = (obj - 2) as *const u64;
            if !kept(objp) {
                let hdr = load(objp);
                let (words, first) = one_pass_object(hdr, objp)?;
                if words == 1 {
                    // The empty tuple is one global literal.
                    store(argp, crate::global_empty_tuple().0);
                } else {
                    if (end - (htop as usize)) / 8 < words {
                        return None;
                    }
                    let copy = htop;
                    htop = htop.wrapping_add(words);
                    store(argp, Term::from_ptr(copy, 2).0);
                    for ix in 0..first {
                        store(copy.wrapping_add(ix), load(objp.wrapping_add(ix)));
                    }
                    for ix in first..words {
                        let word = load(objp.wrapping_add(ix));
                        store(copy.wrapping_add(ix), word);
                        if word & 3 != 3 {
                            stack.get_mut(pending)?.write(copy.wrapping_add(ix));
                            pending += 1;
                        }
                    }
                }
            }
        }
        if pending == 0 {
            return Some((Term(res), (htop as usize - base as usize) / 8));
        }
        pending -= 1;
        // SAFETY: the slots below `pending` were written when it passed them.
        argp = unsafe { stack[pending].assume_init() };
    }
}

struct CopyLayout {
    root: Term,
    front_words: usize,
    back_words: usize,
}

impl CopyLayout {
    /// A shared copy met an off-heap thing.
    const REFUSED: Self = Self {
        root: Term::NON_VALUE,
        front_words: 0,
        back_words: 0,
    };
}

fn copy_struct_into_partial<H: HeapAlloc + ?Sized>(
    root: Term,
    base: *mut u64,
    available: usize,
    dst: &mut H,
    litopt: Option<&LiteralAreas>,
) -> CopyLayout {
    copy_struct_into_layout::<H, false, false>(root, base, available, dst, litopt)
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

fn copy_struct_into_layout<H: HeapAlloc + ?Sized, const REQUIRE_FULL: bool, const SHARED: bool>(
    root: Term,
    base: *mut u64,
    size: usize,
    dst: &mut H,
    litopt: Option<&LiteralAreas>,
) -> CopyLayout {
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
        return CopyLayout {
            root,
            front_words: 0,
            back_words: 0,
        };
    }
    // The pending pointer to copy and the word that receives the copy (copy.c `obj`, `argp`).
    let mut argp: *mut u64 = &mut res;
    let mut obj = root;
    // The reserved destination does not alias the live source term.
    // Port of copy.c:676-1010 (copy_struct_x): `L_copy` handles one pointer, then the
    // scan of `hp..htop` finds the next uncopied pointer and jumps back (`goto L_copy`).
    'copy: loop {
        if obj.0 & 3 == 1 {
            // L_copy_list.
            let mut objp = (obj.0 - 1) as *const u64;
            if is_kept_literal(objp as usize, literal_start, literal_size, litopt) {
                put::<SHARED>(argp, obj.0);
            } else {
                'list: loop {
                    let tp = argp;
                    let elem = Term(load(objp));
                    let tailp = if elem.is_immed() {
                        hbot = hbot.wrapping_sub(2);
                        put::<SHARED>(hbot, elem.0);
                        hbot.wrapping_add(1)
                    } else {
                        put::<SHARED>(htop, elem.0);
                        let tailp = htop.wrapping_add(1);
                        htop = htop.wrapping_add(2);
                        tailp
                    };
                    put::<SHARED>(tp, Term::from_ptr(tailp.wrapping_sub(1), 1).0);
                    argp = tailp;
                    obj = Term(load(objp.wrapping_add(1)));
                    if obj.0 & 3 != 1 {
                        match obj.0 & 3 {
                            2 => continue 'copy,
                            3 => {
                                put::<SHARED>(argp, obj.0);
                                break 'list;
                            }
                            _ => {
                                debug_assert!(false, "copy_struct bad list tail {:#x}", obj.0);
                                put::<SHARED>(argp, obj.0);
                                break 'list;
                            }
                        }
                    }
                    objp = (obj.0 - 1) as *const u64;
                    if is_kept_literal(objp as usize, literal_start, literal_size, litopt) {
                        put::<SHARED>(argp, obj.0);
                        break 'list;
                    }
                }
            }
        } else {
            // L_copy_boxed.
            let mut objp = (obj.0 - 2) as *const u64;
            if is_kept_literal(objp as usize, literal_start, literal_size, litopt) {
                put::<SHARED>(argp, obj.0);
            } else {
                let hdr = load(objp);
                // Debug-only: the sized block must hold this object (erts copy_struct
                // asserts `htop <= hbot` on exit; here also before each object).
                debug_assert!(
                    (hbot as usize).wrapping_sub(htop as usize) / 8 >= copy_object_words(objp, hdr),
                    "copy_struct overflow: root={:#x} size={size} src={:#x} hdr={hdr:#x} free={}",
                    root.0,
                    objp as usize,
                    (hbot as usize).wrapping_sub(htop as usize) / 8
                );
                match hdr & 63 {
                    SUB_BITS | EXTERNAL_PID | EXTERNAL_PORT | EXTERNAL_REF if SHARED => {
                        return CopyLayout::REFUSED;
                    }
                    REF if SHARED
                        && crate::is_magic_ref_thing_with_hdr(hdr, load(objp.wrapping_add(1))) =>
                    {
                        return CopyLayout::REFUSED;
                    }
                    ARITY => {
                        let n = (hdr >> 6) as usize;
                        if n == 0 {
                            put::<SHARED>(argp, crate::global_empty_tuple().0);
                        } else {
                            put::<SHARED>(argp, Term::from_ptr(htop, 2).0);
                            let tp = htop;
                            put::<SHARED>(htop, load(objp));
                            htop = htop.wrapping_add(1);
                            objp = objp.wrapping_add(1);
                            let mut const_flag = true;
                            for _ in 0..n {
                                let elem = Term(load(objp));
                                objp = objp.wrapping_add(1);
                                if !elem.is_immed() {
                                    const_flag = false;
                                }
                                put::<SHARED>(htop, elem.0);
                                htop = htop.wrapping_add(1);
                            }
                            if const_flag {
                                const_tuple = tp;
                            }
                        }
                    }
                    RECORD => {
                        let n = (hdr >> 6) as usize;
                        put::<SHARED>(argp, Term::from_ptr(htop, 2).0);
                        let words = n + 1;
                        put_words::<SHARED>(objp, htop, words);
                        htop = htop.wrapping_add(words);
                    }
                    SUB_BITS => {
                        hbot = copy_sub_bits(objp, argp, hbot, dst);
                    }
                    FUN => {
                        let nfree = ((hdr >> 16) & 255) as usize;
                        let words = 2 + nfree;
                        let dst_fun = htop;
                        put_words::<SHARED>(objp, dst_fun, words);
                        htop = htop.wrapping_add(words);
                        put::<SHARED>(argp, Term::from_ptr(dst_fun, 2).0);
                    }
                    EXTERNAL_PID | EXTERNAL_PORT | EXTERNAL_REF => {
                        htop = copy_off_heap_thing(objp, hdr, argp, htop, dst, false);
                    }
                    MAP => {
                        htop = copy_map::<SHARED>(objp, hdr, argp, htop);
                    }
                    REF if crate::is_magic_ref_thing_with_hdr(hdr, load(objp.wrapping_add(1))) => {
                        let owner = crate::MagicBin::thing_owner(load(objp.wrapping_add(1)), true);
                        let thing = htop;
                        htop = copy_off_heap_thing(objp, hdr, argp, htop, dst, true);
                        dst.link_magic_ref(thing, owner);
                    }
                    _ => {
                        let words = ((hdr >> 6) as usize) + 1;
                        hbot = hbot.wrapping_sub(words);
                        put_words::<SHARED>(objp, hbot, words);
                        put::<SHARED>(argp, Term::from_ptr(hbot, 2).0);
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
                return CopyLayout {
                    root: Term(res),
                    front_words: (htop as usize - base as usize) / 8,
                    back_words: (end as usize - hbot as usize) / 8,
                };
            }
            let word = load(hp);
            match word & 3 {
                1 | 2 => {
                    // SAFETY: this scan word is a tagged live cons or boxed object.
                    let objp = unsafe { Term(word).raw_ptr() };
                    argp = hp;
                    hp = hp.wrapping_add(1);
                    if !in_copy_area(objp, hstart, hsize) {
                        obj = Term(word);
                        continue 'copy;
                    }
                }
                0 => {
                    if header_is_thing(word) || hp == const_tuple {
                        hp = hp.wrapping_add(copy_scan_skip(word));
                    } else {
                        hp = hp.wrapping_add(1);
                    }
                }
                _ => hp = hp.wrapping_add(1),
            }
        }
    }
}

fn copy_map<const SHARED: bool>(
    objp: *const u64,
    hdr: u64,
    argp: *mut u64,
    htop: *mut u64,
) -> *mut u64 {
    // Port of copy.c:910-932. Flatmap words are header, size, keys, values.
    // HAMT heads copy the header then fall through to the node payload.
    let tp = htop;
    let map_type = (hdr >> 6) & 3;
    match map_type {
        0 => {
            let words = usize::from_ne_bytes(load(objp.wrapping_add(1)).to_ne_bytes()) + 3;
            put::<SHARED>(argp, Term::from_ptr(tp, 2).0);
            put_words::<SHARED>(objp, tp, words);
            tp.wrapping_add(words)
        }
        2 | 3 => {
            put::<SHARED>(tp, load(objp));
            // Port of erts/emulator/beam/erl_term.h (MAP_HEADER_VAL), OTP-29.1.1.
            let n = 1 + ((hdr >> 16) & 0xffff).count_ones() as usize;
            put_words::<SHARED>(objp.wrapping_add(1), tp.wrapping_add(1), n);
            put::<SHARED>(argp, Term::from_ptr(tp, 2).0);
            tp.wrapping_add(1 + n)
        }
        1 => {
            let n = 1 + ((hdr >> 16) & 0xffff).count_ones() as usize;
            put_words::<SHARED>(objp, tp, n);
            put::<SHARED>(argp, Term::from_ptr(tp, 2).0);
            tp.wrapping_add(n)
        }
        _ => {
            debug_assert!(false, "copy_struct bad hashmap type {map_type}");
            htop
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
    unsafe { std::ptr::copy_nonoverlapping(objp, tp, words) };
    store(argp, Term::from_ptr(tp, 2).0);
    if !magic_already_retained {
        let node = Node::ref_raw(super::external_thing_node(Term::from_ptr(tp, 2)));
        // The copied `next` belongs to the source list; the link below rewrites it.
        store(tp.wrapping_add(2), 0);
        dst.link_node(tp, node);
    }
    tp.wrapping_add(words)
}

#[cold]
#[inline(never)]
fn copy_sub_bits<H: HeapAlloc + ?Sized>(
    objp: *const u64,
    argp: *mut u64,
    mut hbot: *mut u64,
    dst: &mut H,
) -> *mut u64 {
    // Port of copy.c:812-864. A BinRef is copied with its sub-bits; a match
    // context over a heap bitstring becomes a heap bitstring of that window.
    let orig = Term(load(objp.wrapping_add(4)));
    // SAFETY: the live sub-bits stores its original boxed term in word four.
    let underlying = unsafe { orig.raw_ptr() };
    let uhdr = load(underlying);
    if uhdr == super::HEADER_BIN_REF {
        let to_br = hbot.wrapping_sub(3);
        let to_sb = to_br.wrapping_sub(5);
        hbot = to_sb;
        // SAFETY: the owner can pin this sub-bits and its live original BinRef.
        unsafe { super::erts_pin_writable_binary(objp.cast_mut(), underlying.cast_mut()) };
        // SAFETY: the live source BinRef retains the backing Binary through the copy.
        let (ptr, flags, overhead, owner) = unsafe { clone_binary_owner(orig) };
        // SAFETY: the copy also reserves a disjoint five-word destination for the SubBits.
        unsafe { std::ptr::copy_nonoverlapping(objp, to_sb, 5) };
        // SAFETY: the copy reserves a disjoint three-word destination for the BinRef.
        unsafe { std::ptr::copy_nonoverlapping(underlying, to_br, 3) };
        store(to_sb.wrapping_add(4), Term::from_ptr(to_br, 2).0);
        // SAFETY: the new BinRef is unpublished and owner retains its copied Binary.
        unsafe { retain_cloned_binary_owner(dst, to_br, ptr, flags, overhead, owner) };
        store(argp, Term::from_ptr(to_sb, 2).0);
        return hbot;
    }
    copy_match_context_bits(objp, argp, hbot)
}

/// A match context over a heap bitstring becomes a heap bitstring of its window, below `hbot`.
/// Reads only the sub-bits words, not the header of its original.
// Port of erts/emulator/beam/copy.c:849-860 and copy.c:1703-1716 (`HEAP_BITSTRING`), OTP-29.1.1.
fn copy_match_context_bits(objp: *const u64, argp: *mut u64, hbot: *mut u64) -> *mut u64 {
    let start = usize::from_ne_bytes(load(objp.wrapping_add(2)).to_ne_bytes());
    let end = usize::from_ne_bytes(load(objp.wrapping_add(3)).to_ne_bytes());
    let bits = end.wrapping_sub(start);
    let words = heap_bits_words(bits);
    let to = hbot.wrapping_sub(words);
    store(to, (((words - 1) as u64) << 6) | HEAP_BITS);
    store(to.wrapping_add(1), bits as u64);
    if words > 2 {
        let payload = (words - 2) * 8;
        let bytes = to.wrapping_add(2).cast::<u8>();
        // SAFETY: the reserved destination includes the whole exclusive payload.
        unsafe { bytes.write_bytes(0, payload) };
        let base = (load(objp.wrapping_add(1)) & !3) as *const u8;
        let src_len = start.saturating_add(bits).div_ceil(8);
        // SAFETY: the live SubBits describes the window in its original heap bitstring.
        let src = unsafe { std::slice::from_raw_parts(base, src_len) };
        // SAFETY: the destination bytes are initialized and disjoint from the source.
        let dst = unsafe { std::slice::from_raw_parts_mut(bytes, payload) };
        copy_binary_to_buffer(dst, src, start, bits);
    }
    store(argp, Term::from_ptr(to, 2).0);
    to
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
    crate::raw::copy_bits_fwd(dst, 0, src, src_offset, size);
}

#[inline]
fn in_copy_area(ptr: *const u64, start: *mut u64, nbytes: usize) -> bool {
    // Port of erl_alloc.h `ErtsInArea` as used by copy.c:712.
    (ptr as usize).wrapping_sub(start as usize) < nbytes
}

/// Whether the header has opaque payload words in a heap scan.
#[inline]
pub fn header_is_thing(hdr: u64) -> bool {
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

/// `TAG_PRIMARY_HEADER`, `_TAG_PRIMARY_MASK` and `_HEADER_SUBTAG_MASK` (erl_term.h).
const TAG_PRIMARY_HEADER: u64 = 0;
const HEADER_SUBTAG_MASK: u64 = 0x3c;
/// The primary tags a sharing-preserving traversal leaves in a header (erl_term.h:985-988).
const BOXED_VISITED: u64 = 1;
const BOXED_SHARED_UNPROCESSED: u64 = 2;
const BOXED_SHARED_PROCESSED: u64 = 3;
/// copy.c:1019-1022.
const LIST_SHARED_UNPROCESSED: u64 = 0;
const LIST_SHARED_PROCESSED: u64 = 1;
const HEAP_ELEM_TO_BE_FILLED: u64 = 1;
/// copy.c:1000.
const SHTABLE_INCR: usize = 4;
/// `ERL_SUB_BITS_SIZE`.
const ERL_SUB_BITS_SIZE: usize = 5;

#[inline(always)]
fn is_const(word: u64) -> bool {
    word & 3 == 3
}

/// `DECLARE_BITSTORE`, `BITSTORE_PUT` and `BITSTORE_CLOSE` (copy.c:270-293).
struct BitStorePut<'a> {
    stack: ErtsEStack<'a, u64, DEF_WSTACK_SIZE>,
    buffer: u64,
    bitoffs: u32,
}

impl BitStorePut<'_> {
    #[inline(always)]
    fn put(&mut self, value: u64) {
        self.buffer |= value << self.bitoffs;
        self.bitoffs += 2;
        if self.bitoffs >= u64::BITS {
            self.stack.push(self.buffer);
            self.bitoffs = 0;
            self.buffer = 0;
        }
    }

    fn close(&mut self) {
        if self.bitoffs > 0 {
            self.stack.push(self.buffer);
            self.bitoffs = 0;
        }
    }
}

/// The `BITSTORE_FETCH` state (copy.c:295-308): `words` is the store's `wstart`, advanced
/// past the words already read.
struct BitStoreFetch {
    words: *const u64,
    buffer: u64,
    bitoffs: u32,
}

/// `BITSTORE_FETCH(b, dst)`: the store has a word left when the buffer is empty.
macro_rules! bitstore_fetch {
    ($b:expr) => {{
        let b: &mut BitStoreFetch = $b;
        if b.bitoffs == 0 {
            b.buffer = load(b.words);
            b.words = b.words.wrapping_add(1);
            b.bitoffs = u64::BITS;
        }
        b.bitoffs -= 2;
        let result = b.buffer & 3;
        b.buffer >>= 2;
        result
    }};
}

/// The header of a boxed object as it was before the traversal marked it: a visited header
/// keeps its subtag bits, a shared one names an initialized entry in `shtable` (`SHTABLE_X`).
macro_rules! unmarked_header {
    ($word:expr, $shtable:expr) => {{
        let word: u64 = $word;
        let shtable: *const u64 = $shtable;
        match word & 3 {
            BOXED_SHARED_UNPROCESSED | BOXED_SHARED_PROCESSED => {
                load(shtable.wrapping_add((word >> 2) as usize)) & !3
            }
            _ => word & !3,
        }
    }};
}

/// `erts_exit(ERTS_ABORT_EXIT, "size_shared: bad tag for %#x\n", obj)`, out of line so the
/// walkers keep `obj` in a register.
#[cold]
#[inline(never)]
fn bad_tag(obj: u64) -> ! {
    crate::erl_init::erts_exit(
        crate::erl_init::ExitMode::Abort,
        &format!("size_shared: bad tag for {obj:#x}"),
    )
}

/// Copy object "obj" preserving sharing. First half: count size and calculate sharing.
///
/// Every heap object reached from `obj` is marked in place: a visited header gets
/// `BOXED_VISITED`, a visited cons cell gets a header tag in its head or tail, and an object
/// reached a second time is moved to the sharing table. Returns the words
/// [`copy_shared_perform`] needs.
///
/// # Safety
/// `obj` is a live term whose heap objects other than literals only the caller reads and
/// writes. [`copy_shared_perform`] with the same `info` must run before any of them is read,
/// written or moved again (no garbage collection in between): until it does, they are not
/// valid terms.
// Port of erts/emulator/beam/copy.c:1111-1376 (copy_shared_calculate), OTP-29.1.1.
pub unsafe fn copy_shared_calculate(obj: Term, info: &mut ShCopy) -> usize {
    let mut obj = obj.0;
    if is_const(obj) {
        return 0;
    }
    let empty_tuple_literal = crate::global_empty_tuple().0;
    let mut queue = ErtsEQueue::new(&mut info.queue_default);
    let mut bits = BitStorePut {
        stack: ErtsEStack::new(&mut info.bitstore_default),
        buffer: 0,
        bitoffs: 0,
    };
    let mut shtable = ErtsEStack::<u64, DEF_ESTACK_SIZE>::new(&mut info.shtable_default);
    let mut shtable_offset = 0u64;
    let mut sum = 0;
    // The caller owns every non-literal object reached by the traversal.
    loop {
        match obj & 3 {
            1 => {
                let ptr = (obj - 1) as *mut u64;
                if crate::literal::is_literal_address(ptr as usize) {
                    if info.copy_literals || info.purge.in_purge_area(ptr as usize) {
                        info.literal_size += size_object(Term(obj));
                    }
                } else {
                    let head = load(ptr);
                    let tail = load(ptr.wrapping_add(1));
                    if tail & 3 == TAG_PRIMARY_HEADER || head & 3 == TAG_PRIMARY_HEADER {
                        // Visited before: unless already shared, table it.
                        if tail != crate::THE_NON_VALUE {
                            let e = shtable_offset;
                            shtable.push4(head, tail, 0, ptr as u64);
                            shtable_offset += SHTABLE_INCR as u64;
                            store(ptr, (e << 2) | LIST_SHARED_UNPROCESSED);
                            store(ptr.wrapping_add(1), crate::THE_NON_VALUE);
                        }
                    } else {
                        match tail & 3 {
                            1 => store(ptr.wrapping_add(1), (tail - 1) | TAG_PRIMARY_HEADER),
                            3 => {
                                store(ptr, (head - (head & 3)) | TAG_PRIMARY_HEADER);
                                store(ptr.wrapping_add(1), (tail - 3) | (head & 3));
                            }
                            _ => {
                                bits.put(head & 3);
                                store(ptr, (head - (head & 3)) | TAG_PRIMARY_HEADER);
                                store(ptr.wrapping_add(1), (tail - 2) | TAG_PRIMARY_HEADER);
                            }
                        }
                        sum += 2;
                        if !is_const(head) {
                            queue.put(head);
                        }
                        obj = tail;
                        continue;
                    }
                }
            }
            2 => {
                let ptr = (obj - 2) as *mut u64;
                if crate::literal::is_literal_address(ptr as usize) {
                    if obj != empty_tuple_literal
                        && (info.copy_literals || info.purge.in_purge_area(ptr as usize))
                    {
                        info.literal_size += size_object(Term(obj));
                    }
                } else {
                    let hdr = load(ptr);
                    if hdr & 3 != TAG_PRIMARY_HEADER {
                        // Visited before: unless already shared, table it.
                        if hdr & 3 == BOXED_VISITED {
                            let e = shtable_offset;
                            shtable.push4(hdr, crate::THE_NON_VALUE, 0, ptr as u64);
                            shtable_offset += SHTABLE_INCR as u64;
                            store(ptr, (e << 2) | BOXED_SHARED_UNPROCESSED);
                        }
                    } else {
                        if hdr & 63 == SUB_BITS {
                            let underlying = (load(ptr.wrapping_add(4)) - 2) as *mut u64;
                            let orig_hdr = unmarked_header!(load(underlying), shtable.start());
                            if orig_hdr & HEADER_SUBTAG_MASK == BIN_REF {
                                // SAFETY: this traversal owns the live SubBits and original BinRef.
                                unsafe { super::erts_pin_writable_binary(ptr, underlying) };
                            }
                        }
                        store(ptr, (hdr - (hdr & 3)) + BOXED_VISITED);
                        match hdr & 63 {
                            ARITY | RECORD => {
                                // The empty tuple is the global literal handled above.
                                let arity = (hdr >> 6) as usize;
                                debug_assert!(arity != 0);
                                sum += arity + 1;
                                for index in 1..=arity {
                                    let child = load(ptr.wrapping_add(index));
                                    if !is_const(child) {
                                        queue.put(child);
                                    }
                                }
                            }
                            FUN => {
                                let num_free = ((hdr >> 16) & 255) as usize;
                                sum += 2 + num_free;
                                for index in 0..num_free {
                                    let child = load(ptr.wrapping_add(2 + index));
                                    if !is_const(child) {
                                        queue.put(child);
                                    }
                                }
                            }
                            SUB_BITS => {
                                let orig = load(ptr.wrapping_add(4));
                                let underlying = (orig - 2) as *const u64;
                                let orig_hdr = unmarked_header!(load(underlying), shtable.start());
                                if orig_hdr & HEADER_SUBTAG_MASK == BIN_REF {
                                    queue.put(orig);
                                    sum += ERL_SUB_BITS_SIZE;
                                } else {
                                    // A match context over a heap bitstring: a blunt copy
                                    // that ignores sharing.
                                    let end = usize::from_ne_bytes(
                                        load(ptr.wrapping_add(3)).to_ne_bytes(),
                                    );
                                    let start = usize::from_ne_bytes(
                                        load(ptr.wrapping_add(2)).to_ne_bytes(),
                                    );
                                    sum += heap_bits_words(end.wrapping_sub(start));
                                }
                            }
                            MAP => {
                                let header = crate::Header::from_bits(hdr);
                                // SAFETY: this live map has its initialized size word.
                                let words = unsafe { crate::boxed_object_words(header, ptr) };
                                sum += words;
                                for index in crate::hamt::child_range(header, words) {
                                    let child = load(ptr.wrapping_add(index));
                                    if !is_const(child) {
                                        queue.put(child);
                                    }
                                }
                            }
                            _ => sum += ((hdr >> 6) as usize) + 1,
                        }
                    }
                }
            }
            3 => {}
            _ => bad_tag(obj),
        }
        if queue.is_empty() {
            break;
        }
        obj = queue.get();
    }
    // The sentinel entry, then the persistent state.
    shtable.push4(crate::THE_NON_VALUE, crate::THE_NON_VALUE, 0, 0);
    bits.close();
    queue.save(&mut info.queue);
    bits.stack.into_info(&mut info.bitstore);
    shtable.into_info(&mut info.shtable);
    sum + info.literal_size
}

/// Copy object "obj" preserving sharing. Second half: copy and restore the object.
///
/// Allocates `size` words with `dst.alloc_halloc` and returns the copy.
///
/// # Safety
/// `obj` and `info` are the term and state of the [`copy_shared_calculate`] call that
/// returned `size`, and nothing has read, written or moved the term's objects since.
// Port of erts/emulator/beam/copy.c:1382-1891 (copy_shared_perform_x), OTP-29.1.1.
pub unsafe fn copy_shared_perform<H: HeapAlloc + ?Sized>(
    obj: Term,
    size: usize,
    info: &mut ShCopy,
    dst: &mut H,
) -> Term {
    if is_const(obj.0) {
        return obj;
    }
    let empty_tuple_literal = crate::global_empty_tuple().0;
    let copy_literals = info.copy_literals;
    let purge = info.purge;
    let mut bits = BitStoreFetch {
        words: info.bitstore.start(&info.bitstore_default),
        buffer: 0,
        bitoffs: 0,
    };
    let table = info.shtable.start_mut(&mut info.shtable_default);
    let mut queue = ErtsEQueue::from_saved(&mut info.queue_default, &info.queue);
    let mut obj = obj.0;
    let mut result = 0;
    let mut resp: *mut u64 = &mut result;
    let mut remaining = 0;
    let base = if size == 0 {
        std::ptr::null_mut()
    } else {
        dst.alloc_halloc(size)
    };
    let mut hp = base;
    let mut hscan = base;
    let mut hbot = base.wrapping_add(size);
    // The source marks and table entries come from copy_shared_calculate for this object.
    let entry = |e: usize| table.wrapping_add(e);
    'copy: loop {
        'cleanup_next: {
            match obj & 3 {
                1 => {
                    let mut ptr = (obj - 1) as *mut u64;
                    if crate::literal::is_literal_address(ptr as usize) {
                        if !(copy_literals || purge.in_purge_area(ptr as usize)) {
                            store(resp, obj);
                        } else {
                            let available = (hbot as usize - hp as usize) / 8;
                            let layout =
                                copy_struct_into_partial(Term(obj), hp, available, dst, None);
                            store(resp, layout.root.0);
                            hp = hp.wrapping_add(layout.front_words);
                            hbot = hbot.wrapping_sub(layout.back_words);
                        }
                        break 'cleanup_next;
                    }
                    let mut head = load(ptr);
                    let mut tail = load(ptr.wrapping_add(1));
                    if tail == crate::THE_NON_VALUE {
                        let e = (head >> 2) as usize;
                        if head & 3 == LIST_SHARED_PROCESSED {
                            store(resp, load(entry(e + 2)) | 1);
                            break 'cleanup_next;
                        }
                        store(ptr, (head - (head & 3)) + LIST_SHARED_PROCESSED);
                        head = load(entry(e));
                        tail = load(entry(e + 1));
                        ptr = entry(e);
                        store(entry(e + 2), hp as u64);
                    }
                    if tail & 3 == TAG_PRIMARY_HEADER {
                        if head & 3 == TAG_PRIMARY_HEADER {
                            let saved = bitstore_fetch!(&mut bits);
                            head = (head - TAG_PRIMARY_HEADER) + saved;
                            store(ptr, head);
                            tail = (tail - TAG_PRIMARY_HEADER) + 2;
                            store(ptr.wrapping_add(1), tail);
                        } else {
                            tail = (tail - TAG_PRIMARY_HEADER) + 1;
                            store(ptr.wrapping_add(1), tail);
                        }
                    } else if head & 3 == TAG_PRIMARY_HEADER {
                        head = (head - TAG_PRIMARY_HEADER) | (tail & 3);
                        store(ptr, head);
                        tail = (tail - (tail & 3)) | 3;
                        store(ptr.wrapping_add(1), tail);
                    } else {
                        debug_assert!(false, "cannot come here");
                        break 'cleanup_next;
                    }
                    if is_const(head) {
                        store(hp, head);
                    } else {
                        queue.put_unchecked(head);
                        store(hp, HEAP_ELEM_TO_BE_FILLED);
                    }
                    store(resp, (hp as u64) | 1);
                    resp = hp.wrapping_add(1);
                    hp = hp.wrapping_add(2);
                    obj = tail;
                    continue 'copy;
                }
                2 => {
                    let ptr = (obj - 2) as *mut u64;
                    if crate::literal::is_literal_address(ptr as usize) {
                        if obj == empty_tuple_literal
                            || !(copy_literals || purge.in_purge_area(ptr as usize))
                        {
                            store(resp, obj);
                        } else {
                            let available = (hbot as usize - hp as usize) / 8;
                            let layout =
                                copy_struct_into_partial(Term(obj), hp, available, dst, None);
                            store(resp, layout.root.0);
                            hp = hp.wrapping_add(layout.front_words);
                            hbot = hbot.wrapping_sub(layout.back_words);
                        }
                        break 'cleanup_next;
                    }
                    let mut hdr = load(ptr);
                    match hdr & 3 {
                        BOXED_SHARED_PROCESSED => {
                            let e = (hdr >> 2) as usize;
                            store(resp, load(entry(e + 2)) | 2);
                            break 'cleanup_next;
                        }
                        BOXED_SHARED_UNPROCESSED => {
                            let e = (hdr >> 2) as usize;
                            store(ptr, (hdr - (hdr & 3)) + BOXED_SHARED_PROCESSED);
                            hdr = load(entry(e)) - BOXED_VISITED;
                            store(entry(e), hdr);
                            store(entry(e + 2), hp as u64);
                        }
                        BOXED_VISITED => {
                            hdr -= BOXED_VISITED;
                            store(ptr, hdr);
                        }
                        _ => unreachable!("copy_shared_perform: unmarked header {hdr:#x}"),
                    }
                    match hdr & 63 {
                        ARITY | RECORD => {
                            let arity = (hdr >> 6) as usize;
                            store(resp, (hp as u64) | 2);
                            store(hp, hdr);
                            hp = hp.wrapping_add(1);
                            for index in 1..=arity {
                                let child = load(ptr.wrapping_add(index));
                                if is_const(child) {
                                    store(hp, child);
                                } else {
                                    queue.put_unchecked(child);
                                    store(hp, HEAP_ELEM_TO_BE_FILLED);
                                }
                                hp = hp.wrapping_add(1);
                            }
                        }
                        FUN => {
                            let num_free = ((hdr >> 16) & 255) as usize;
                            store(hp, hdr);
                            store(hp.wrapping_add(1), load(ptr.wrapping_add(1)));
                            for index in 0..num_free {
                                let mut child = load(ptr.wrapping_add(2 + index));
                                if !is_const(child) {
                                    queue.put_unchecked(child);
                                    child = HEAP_ELEM_TO_BE_FILLED;
                                }
                                store(hp.wrapping_add(2 + index), child);
                            }
                            store(resp, (hp as u64) | 2);
                            hp = hp.wrapping_add(2 + num_free);
                        }
                        MAP => {
                            let header = crate::Header::from_bits(hdr);
                            // SAFETY: the source map remains live through the traversal.
                            let words = unsafe { crate::boxed_object_words(header, ptr) };
                            let children = crate::hamt::child_range(header, words);
                            store(resp, (hp as u64) | 2);
                            store(hp, hdr);
                            // The flatmap size or the HAMT head's total size.
                            for index in 1..children.start {
                                store(hp.wrapping_add(index), load(ptr.wrapping_add(index)));
                            }
                            for index in children {
                                let mut child = load(ptr.wrapping_add(index));
                                if !is_const(child) {
                                    queue.put_unchecked(child);
                                    child = HEAP_ELEM_TO_BE_FILLED;
                                }
                                store(hp.wrapping_add(index), child);
                            }
                            hp = hp.wrapping_add(words);
                        }
                        BIN_REF => {
                            let words = ((hdr >> 6) as usize) + 1;
                            let to = hp;
                            // SAFETY: this live BinRef and its reserved copy do not overlap.
                            unsafe { std::ptr::copy_nonoverlapping(ptr, to, words) };
                            store(to, hdr);
                            // The binary was pinned by copy_shared_calculate.
                            // SAFETY: the source BinRef retains the backing Binary through this copy.
                            let (binary, flags, overhead, owner) =
                                unsafe { clone_binary_owner(Term(obj)) };
                            // SAFETY: to is the reserved BinRef copy and owner counts its Binary.
                            unsafe {
                                retain_cloned_binary_owner(dst, to, binary, flags, overhead, owner)
                            };
                            store(resp, (to as u64) | 2);
                            hp = hp.wrapping_add(words);
                        }
                        SUB_BITS => {
                            let orig = load(ptr.wrapping_add(4));
                            let orig_hdr = unmarked_header!(load((orig - 2) as *const u64), table);
                            if orig_hdr & HEADER_SUBTAG_MASK == BIN_REF {
                                queue.put_unchecked(orig);
                                // SAFETY: the live SubBits and its reserved copy are disjoint.
                                unsafe {
                                    std::ptr::copy_nonoverlapping(ptr, hp, ERL_SUB_BITS_SIZE)
                                };
                                store(hp, hdr);
                                store(hp.wrapping_add(4), HEAP_ELEM_TO_BE_FILLED);
                                store(resp, (hp as u64) | 2);
                                hp = hp.wrapping_add(ERL_SUB_BITS_SIZE);
                            } else {
                                // A blunt copy that ignores sharing.
                                hbot = copy_match_context_bits(ptr, resp, hbot);
                            }
                        }
                        EXTERNAL_PID | EXTERNAL_PORT | EXTERNAL_REF => {
                            let thing = hp;
                            hp = copy_off_heap_thing(ptr, hdr, resp, hp, dst, false);
                            // The source header may carry the processed mark.
                            store(thing, hdr);
                        }
                        REF if crate::is_magic_ref_thing_with_hdr(
                            hdr,
                            load(ptr.wrapping_add(1)),
                        ) =>
                        {
                            let owner =
                                crate::MagicBin::thing_owner(load(ptr.wrapping_add(1)), true);
                            let thing = hp;
                            hp = copy_off_heap_thing(ptr, hdr, resp, hp, dst, true);
                            store(thing, hdr);
                            dst.link_magic_ref(thing, owner);
                        }
                        _ => {
                            let words = ((hdr >> 6) as usize) + 1;
                            // SAFETY: sizing reserved these disjoint words for this live leaf.
                            unsafe { std::ptr::copy_nonoverlapping(ptr, hp, words) };
                            store(hp, hdr);
                            store(resp, (hp as u64) | 2);
                            hp = hp.wrapping_add(words);
                        }
                    }
                }
                3 => store(resp, obj),
                _ => bad_tag(obj),
            }
        }
        // cleanup_next: the next queued object goes to the next unfilled slot.
        if queue.is_empty() {
            break;
        }
        obj = queue.get();
        loop {
            debug_assert!(hscan < hp);
            let word = load(hscan);
            if remaining == 0 {
                if word == HEAP_ELEM_TO_BE_FILLED {
                    resp = hscan;
                    hscan = hscan.wrapping_add(2);
                    break;
                } else if word & 3 == TAG_PRIMARY_HEADER {
                    match word & 63 {
                        ARITY | RECORD => {
                            remaining = (word >> 6) as usize;
                            hscan = hscan.wrapping_add(1);
                        }
                        FUN => {
                            remaining = ((word >> 16) & 255) as usize;
                            hscan = hscan.wrapping_add(2);
                        }
                        MAP => {
                            let header = crate::Header::from_bits(word);
                            // SAFETY: this map was initialized when the copy cursor wrote it.
                            let words = unsafe { crate::boxed_object_words(header, hscan) };
                            let children = crate::hamt::child_range(header, words);
                            remaining = children.len();
                            hscan = hscan.wrapping_add(children.start);
                        }
                        SUB_BITS => {
                            if load(hscan.wrapping_add(4)) == HEAP_ELEM_TO_BE_FILLED {
                                hscan = hscan.wrapping_add(4);
                                remaining = 1;
                            } else {
                                hscan = hscan.wrapping_add(ERL_SUB_BITS_SIZE);
                            }
                        }
                        _ => hscan = hscan.wrapping_add(((word >> 6) as usize) + 1),
                    }
                } else {
                    hscan = hscan.wrapping_add(1);
                }
            } else if word == HEAP_ELEM_TO_BE_FILLED {
                resp = hscan;
                hscan = hscan.wrapping_add(1);
                remaining -= 1;
                break;
            } else {
                hscan = hscan.wrapping_add(1);
                remaining -= 1;
            }
        }
        debug_assert!(resp < hp);
    }

    // Step #4: restore the objects of every table entry.
    let mut e = 0;
    loop {
        let rev = load(entry(e + 3)) as *mut u64;
        if rev.is_null() {
            break;
        }
        if load(entry(e + 1)) != crate::THE_NON_VALUE {
            store(rev, load(entry(e)));
            store(rev.wrapping_add(1), load(entry(e + 1)));
        } else {
            store(rev, load(entry(e)));
            debug_assert_eq!(load(rev) & 3, TAG_PRIMARY_HEADER);
        }
        e += SHTABLE_INCR;
    }
    debug_assert_eq!(hbot, hp);
    Term(result)
}

/// `erts_debug:size_shared/1`: the words of `obj` with sharing preserved, ignoring literals.
// Port of erts/emulator/beam/copy.c:319-642 (size_shared), OTP-29.1.1.
pub fn size_shared(obj: Term) -> usize {
    let saved_obj = obj.0;
    let mut obj = obj.0;
    let mut sum = 0;
    let mut queue_default = [MaybeUninit::uninit(); DEF_EQUEUE_SIZE];
    let mut queue = ErtsEQueue::new(&mut queue_default);
    let mut bitstore_default = [MaybeUninit::uninit(); DEF_WSTACK_SIZE];
    let mut bits = BitStorePut {
        stack: ErtsEStack::new(&mut bitstore_default),
        buffer: 0,
        bitoffs: 0,
    };
    // The first loop marks the caller's non-literal objects and the second restores them.
    loop {
        match obj & 3 {
            1 => {
                let ptr = (obj - 1) as *mut u64;
                if !crate::literal::is_literal_address(ptr as usize) {
                    let head = load(ptr);
                    let tail = load(ptr.wrapping_add(1));
                    if tail & 3 != TAG_PRIMARY_HEADER && head & 3 != TAG_PRIMARY_HEADER {
                        match tail & 3 {
                            1 => store(ptr.wrapping_add(1), (tail - 1) | TAG_PRIMARY_HEADER),
                            3 => {
                                store(ptr, (head - (head & 3)) | TAG_PRIMARY_HEADER);
                                store(ptr.wrapping_add(1), (tail - 3) | (head & 3));
                            }
                            _ => {
                                bits.put(head & 3);
                                store(ptr, (head - (head & 3)) | TAG_PRIMARY_HEADER);
                                store(ptr.wrapping_add(1), (tail - 2) | TAG_PRIMARY_HEADER);
                            }
                        }
                        sum += 2;
                        if !is_const(head) {
                            queue.put(head);
                        }
                        obj = tail;
                        continue;
                    }
                }
            }
            2 => {
                let ptr = (obj - 2) as *mut u64;
                let hdr = load(ptr);
                if !crate::literal::is_literal_address(ptr as usize)
                    && hdr & 3 == TAG_PRIMARY_HEADER
                {
                    store(ptr, (hdr - (hdr & 3)) + BOXED_VISITED);
                    match hdr & 63 {
                        ARITY | RECORD => {
                            let arity = (hdr >> 6) as usize;
                            sum += arity + 1;
                            for index in 1..=arity {
                                let child = load(ptr.wrapping_add(index));
                                if !is_const(child) {
                                    queue.put(child);
                                }
                            }
                        }
                        FUN => {
                            let num_free = ((hdr >> 16) & 255) as usize;
                            sum += 2 + num_free;
                            for index in 0..num_free {
                                let child = load(ptr.wrapping_add(2 + index));
                                if !is_const(child) {
                                    queue.put(child);
                                }
                            }
                        }
                        BIN_REF => sum += ((hdr >> 6) as usize) + 1,
                        SUB_BITS => {
                            let orig = load(ptr.wrapping_add(4));
                            if load((orig - 2) as *const u64) & HEADER_SUBTAG_MASK == BIN_REF {
                                queue.put(orig);
                                sum += ERL_SUB_BITS_SIZE;
                            } else {
                                let end =
                                    usize::from_ne_bytes(load(ptr.wrapping_add(3)).to_ne_bytes());
                                let start =
                                    usize::from_ne_bytes(load(ptr.wrapping_add(2)).to_ne_bytes());
                                sum += heap_bits_words(end.wrapping_sub(start));
                            }
                        }
                        MAP => {
                            let header = crate::Header::from_bits(hdr);
                            // SAFETY: the live map's payload is available while its header is marked.
                            let words = unsafe { crate::boxed_object_words(header, ptr) };
                            sum += words;
                            for index in crate::hamt::child_range(header, words) {
                                let child = load(ptr.wrapping_add(index));
                                if !is_const(child) {
                                    queue.put(child);
                                }
                            }
                        }
                        _ => sum += ((hdr >> 6) as usize) + 1,
                    }
                }
            }
            3 => {}
            _ => bad_tag(obj),
        }
        if queue.is_empty() {
            break;
        }
        obj = queue.get();
    }

    // cleanup:
    obj = saved_obj;
    bits.close();
    let mut fetch = BitStoreFetch {
        words: bits.stack.start(),
        buffer: 0,
        bitoffs: 0,
    };
    loop {
        match obj & 3 {
            1 => {
                let ptr = (obj - 1) as *mut u64;
                if !crate::literal::is_literal_address(ptr as usize) {
                    let mut head = load(ptr);
                    let mut tail = load(ptr.wrapping_add(1));
                    let clean = if tail & 3 == TAG_PRIMARY_HEADER {
                        if head & 3 == TAG_PRIMARY_HEADER {
                            let saved = bitstore_fetch!(&mut fetch);
                            head = (head - TAG_PRIMARY_HEADER) | saved;
                            store(ptr, head);
                            tail = (tail - TAG_PRIMARY_HEADER) | 2;
                            store(ptr.wrapping_add(1), tail);
                        } else {
                            tail = (tail - TAG_PRIMARY_HEADER) | 1;
                            store(ptr.wrapping_add(1), tail);
                        }
                        false
                    } else if head & 3 == TAG_PRIMARY_HEADER {
                        head = (head - TAG_PRIMARY_HEADER) | (tail & 3);
                        store(ptr, head);
                        tail = (tail - (tail & 3)) | 3;
                        store(ptr.wrapping_add(1), tail);
                        false
                    } else {
                        true
                    };
                    if !clean {
                        if !is_const(head) {
                            queue.put_unchecked(head);
                        }
                        obj = tail;
                        continue;
                    }
                }
            }
            2 => {
                let ptr = (obj - 2) as *mut u64;
                let hdr = load(ptr);
                if !crate::literal::is_literal_address(ptr as usize)
                    && hdr & 3 != TAG_PRIMARY_HEADER
                {
                    debug_assert_eq!(hdr & 3, BOXED_VISITED);
                    let hdr = (hdr - BOXED_VISITED) + TAG_PRIMARY_HEADER;
                    store(ptr, hdr);
                    match hdr & 63 {
                        ARITY | RECORD => {
                            for index in 1..=(hdr >> 6) as usize {
                                let child = load(ptr.wrapping_add(index));
                                if !is_const(child) {
                                    queue.put_unchecked(child);
                                }
                            }
                        }
                        FUN => {
                            for index in 0..((hdr >> 16) & 255) as usize {
                                let child = load(ptr.wrapping_add(2 + index));
                                if !is_const(child) {
                                    queue.put_unchecked(child);
                                }
                            }
                        }
                        SUB_BITS => {
                            let orig = load(ptr.wrapping_add(4));
                            if load((orig - 2) as *const u64) & HEADER_SUBTAG_MASK == BIN_REF {
                                queue.put_unchecked(orig);
                            }
                        }
                        MAP => {
                            let header = crate::Header::from_bits(hdr);
                            // SAFETY: the map and its restored header are initialized.
                            let words = unsafe { crate::boxed_object_words(header, ptr) };
                            // copy.c:607 adds a HAMT node's words again in this pass.
                            if (hdr >> 6) & 3 != 0 {
                                sum += words;
                            }
                            for index in crate::hamt::child_range(header, words) {
                                let child = load(ptr.wrapping_add(index));
                                if !is_const(child) {
                                    queue.put_unchecked(child);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            3 => {}
            _ => bad_tag(obj),
        }
        if queue.is_empty() {
            break;
        }
        obj = queue.get();
    }
    sum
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
            0 => usize::from_ne_bytes(load(objp.wrapping_add(1)).to_ne_bytes()) + 3,
            1 => 1 + ((hdr >> 16) & 0xffff).count_ones() as usize,
            _ => 2 + ((hdr >> 16) & 0xffff).count_ones() as usize,
        },
        SUB_BITS => {
            let orig = (load(objp.wrapping_add(4)) - 2) as *const u64;
            if load(orig) == super::HEADER_BIN_REF {
                ERL_SUB_BITS_SIZE
            } else {
                // A match context over a heap bitstring is copied as the bits of its window.
                let at = |i| usize::from_ne_bytes(load(objp.wrapping_add(i)).to_ne_bytes());
                heap_bits_words(at(3).wrapping_sub(at(2)))
            }
        }
        _ => ((hdr >> 6) as usize) + 1,
    }
}
