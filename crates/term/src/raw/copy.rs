//! Port of erts/emulator/beam/copy.c, OTP-29.1.1.
use crate::heap::{ErlOffHeap, link_magic_thing, link_node_thing, load, store};
use crate::literal::LiteralAreas;
use crate::raw::DEF_WSTACK_SIZE;
use crate::raw::estack::{DEF_EQUEUE_SIZE, ErtsEQueue, ErtsEStack, InfoArray};
use crate::{
    ARITY, BIN_REF, EXTERNAL_PID, EXTERNAL_PORT, EXTERNAL_REF, FUN, HEAP_BITS, HeapAlloc, MAP,
    Node, RECORD, REF, SUB_BITS, Term, TermError, size_object,
};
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

/// Copy an Erlang term after sizing its entire reachable object graph.
/// Sharing of ordinary heap objects is deliberately not retained, as in erts.
///
/// Port of `copy_object_x` in erts/emulator/beam/copy.c, OTP-29.1.1, which has no failure
/// path: the exact size is computed first, a malformed object layout is an invariant violation.
pub fn copy_term<H: HeapAlloc + ?Sized>(root: Term, dst: &mut H) -> Term {
    // Port of erts/emulator/beam/copy.c:52 (`copy_object_x`): immediates are not sized.
    if root.is_immed() {
        return root;
    }
    let size = size_object(root);
    copy_struct_alloc(root, size, dst, None).expect("a live term has a valid copy layout")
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
) -> Term {
    if root.is_immed() {
        return root;
    }
    let size = crate::size_object_litopt(root, literals);
    copy_struct_alloc(root, size, dst, Some(literals))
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
    // SAFETY: `root` is a live term of the caller, which nothing else reads or moves until
    // the perform below has restored it; the destination is allocated in between.
    unsafe {
        let size = copy_shared_calculate(root, &mut info);
        copy_shared_perform(root, size, &mut info, dst)
    }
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
        Ok(copy_match_context_bits(objp, argp, hbot))
    }
}

/// A match context over a heap bitstring becomes a heap bitstring of its window, below `hbot`.
/// Reads only the sub-bits words, not the header of its original.
// Port of erts/emulator/beam/copy.c:849-860 and copy.c:1703-1716 (`HEAP_BITSTRING`), OTP-29.1.1.
fn copy_match_context_bits(objp: *const u64, argp: *mut u64, hbot: *mut u64) -> *mut u64 {
    // SAFETY: `objp` is a live sub-bits whose base, start and end describe its window. The
    // destination below `hbot` has the heap-bitstring words its size reserved, and they do
    // not overlap the source.
    unsafe {
        let start = *objp.add(2) as usize;
        let end = *objp.add(3) as usize;
        let bits = end.wrapping_sub(start);
        let words = heap_bits_words(bits);
        let to = hbot.sub(words);
        *to = (((words - 1) as u64) << 6) | HEAP_BITS;
        *to.add(1) = bits as u64;
        if words > 2 {
            let payload = (words - 2) * 8;
            std::ptr::write_bytes(to.add(2).cast::<u8>(), 0, payload);
            let base = (*objp.add(1) & !3) as *const u8;
            let src_len = start.saturating_add(bits).div_ceil(8);
            let src = std::slice::from_raw_parts(base, src_len);
            let dst = std::slice::from_raw_parts_mut(to.add(2).cast::<u8>(), payload);
            copy_binary_to_buffer(dst, src, start, bits);
        }
        *argp = Term::from_ptr(to, 2).0;
        to
    }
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

/// `DEF_ESTACK_SIZE` (global.h:322): the default array of the sharing table.
const DEF_ESTACK_SIZE: usize = 16;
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

/// `BITSTORE_FETCH(b, dst)`, expanded inside the caller's `unsafe` block: the store has a word
/// left when the buffer is empty.
macro_rules! bitstore_fetch {
    ($b:expr) => {{
        let b: &mut BitStoreFetch = $b;
        if b.bitoffs == 0 {
            b.buffer = *b.words;
            b.words = b.words.add(1);
            b.bitoffs = u64::BITS;
        }
        b.bitoffs -= 2;
        let result = b.buffer & 3;
        b.buffer >>= 2;
        result
    }};
}

/// The header of a boxed object as it was before the traversal marked it: a visited header
/// keeps its subtag bits, a shared one is `SHTABLE_X` of its entry in `shtable`. Expanded
/// inside the caller's `unsafe` block: a shared mark names an entry of `shtable`.
macro_rules! unmarked_header {
    ($word:expr, $shtable:expr) => {{
        let word: u64 = $word;
        let shtable: *const u64 = $shtable;
        match word & 3 {
            BOXED_SHARED_UNPROCESSED | BOXED_SHARED_PROCESSED => {
                *shtable.add((word >> 2) as usize) & !3
            }
            _ => word & !3,
        }
    }};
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
    // SAFETY: the caller's contract: every non-literal object reached from `obj` is live and
    // writable by this traversal alone, and literals are only read.
    unsafe {
        loop {
            match obj & 3 {
                1 => {
                    let ptr = (obj - 1) as *mut u64;
                    if crate::literal::is_literal_address(ptr as usize) {
                        if info.copy_literals || info.purge.in_purge_area(ptr as usize) {
                            info.literal_size += size_object(Term(obj));
                        }
                    } else {
                        let head = *ptr;
                        let tail = *ptr.add(1);
                        if tail & 3 == TAG_PRIMARY_HEADER || head & 3 == TAG_PRIMARY_HEADER {
                            // Visited before: unless already shared, table it.
                            if tail != crate::THE_NON_VALUE {
                                let e = shtable_offset;
                                shtable.push4(head, tail, 0, ptr as u64);
                                shtable_offset += SHTABLE_INCR as u64;
                                *ptr = (e << 2) | LIST_SHARED_UNPROCESSED;
                                *ptr.add(1) = crate::THE_NON_VALUE;
                            }
                        } else {
                            match tail & 3 {
                                1 => *ptr.add(1) = (tail - 1) | TAG_PRIMARY_HEADER,
                                3 => {
                                    *ptr = (head - (head & 3)) | TAG_PRIMARY_HEADER;
                                    *ptr.add(1) = (tail - 3) | (head & 3);
                                }
                                _ => {
                                    bits.put(head & 3);
                                    *ptr = (head - (head & 3)) | TAG_PRIMARY_HEADER;
                                    *ptr.add(1) = (tail - 2) | TAG_PRIMARY_HEADER;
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
                        let hdr = *ptr;
                        if hdr & 3 != TAG_PRIMARY_HEADER {
                            // Visited before: unless already shared, table it.
                            if hdr & 3 == BOXED_VISITED {
                                let e = shtable_offset;
                                shtable.push4(hdr, crate::THE_NON_VALUE, 0, ptr as u64);
                                shtable_offset += SHTABLE_INCR as u64;
                                *ptr = (e << 2) | BOXED_SHARED_UNPROCESSED;
                            }
                        } else {
                            if hdr & 63 == SUB_BITS {
                                // erts_pin_writable_binary (copy.c:1288-1289) for a sub-bits
                                // over a BinRef, with the original's header unmarked for the
                                // call.
                                let underlying = (*ptr.add(4) - 2) as *mut u64;
                                let marked = *underlying;
                                let orig_hdr = unmarked_header!(marked, shtable.start());
                                if orig_hdr & HEADER_SUBTAG_MASK == BIN_REF {
                                    *underlying = orig_hdr;
                                    crate::bits::writable_finalize(Term(obj));
                                    *underlying = marked;
                                }
                            }
                            *ptr = (hdr - (hdr & 3)) + BOXED_VISITED;
                            match hdr & 63 {
                                ARITY | RECORD => {
                                    // The empty tuple is the global literal handled above.
                                    let arity = (hdr >> 6) as usize;
                                    debug_assert!(arity != 0);
                                    sum += arity + 1;
                                    for index in 1..=arity {
                                        let child = *ptr.add(index);
                                        if !is_const(child) {
                                            queue.put(child);
                                        }
                                    }
                                }
                                FUN => {
                                    let num_free = ((hdr >> 16) & 255) as usize;
                                    sum += 2 + num_free;
                                    for index in 0..num_free {
                                        let child = *ptr.add(2 + index);
                                        if !is_const(child) {
                                            queue.put(child);
                                        }
                                    }
                                }
                                SUB_BITS => {
                                    let orig = *ptr.add(4);
                                    let underlying = (orig - 2) as *const u64;
                                    let orig_hdr = unmarked_header!(*underlying, shtable.start());
                                    if orig_hdr & HEADER_SUBTAG_MASK == BIN_REF {
                                        queue.put(orig);
                                        sum += ERL_SUB_BITS_SIZE;
                                    } else {
                                        // A match context over a heap bitstring: a blunt copy
                                        // that ignores sharing.
                                        let window = (*ptr.add(3)).wrapping_sub(*ptr.add(2));
                                        sum += heap_bits_words(window as usize);
                                    }
                                }
                                MAP => {
                                    let words = crate::boxed_object_words(hdr, ptr);
                                    sum += words;
                                    for index in crate::hamt::child_range(hdr, words) {
                                        let child = *ptr.add(index);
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
                _ => crate::erl_init::erts_exit(
                    crate::erl_init::ExitMode::Abort,
                    &format!("size_shared: bad tag for {obj:#x}"),
                ),
            }
            if queue.is_empty() {
                break;
            }
            obj = queue.get();
        }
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
    // SAFETY: the caller's contract: the objects reached from `obj` carry the marks of
    // `copy_shared_calculate` and the table entries it made, and `base` has the `size` words
    // that calculation counted.
    unsafe {
        let entry = |e: usize| table.add(e);
        'copy: loop {
            'cleanup_next: {
                match obj & 3 {
                    1 => {
                        let mut ptr = (obj - 1) as *mut u64;
                        if crate::literal::is_literal_address(ptr as usize) {
                            if !(copy_literals || purge.in_purge_area(ptr as usize)) {
                                *resp = obj;
                            } else {
                                let available = (hbot as usize - hp as usize) / 8;
                                let layout =
                                    copy_struct_into_partial(Term(obj), hp, available, dst, None)
                                        .expect("a live literal has a valid copy layout");
                                *resp = layout.root.0;
                                hp = hp.add(layout.front_words);
                                hbot = hbot.sub(layout.back_words);
                            }
                            break 'cleanup_next;
                        }
                        let mut head = *ptr;
                        let mut tail = *ptr.add(1);
                        if tail == crate::THE_NON_VALUE {
                            let e = (head >> 2) as usize;
                            if head & 3 == LIST_SHARED_PROCESSED {
                                *resp = *entry(e + 2) | 1;
                                break 'cleanup_next;
                            }
                            *ptr = (head - (head & 3)) + LIST_SHARED_PROCESSED;
                            head = *entry(e);
                            tail = *entry(e + 1);
                            ptr = entry(e);
                            *entry(e + 2) = hp as u64;
                        }
                        if tail & 3 == TAG_PRIMARY_HEADER {
                            if head & 3 == TAG_PRIMARY_HEADER {
                                let saved = bitstore_fetch!(&mut bits);
                                head = (head - TAG_PRIMARY_HEADER) + saved;
                                *ptr = head;
                                tail = (tail - TAG_PRIMARY_HEADER) + 2;
                                *ptr.add(1) = tail;
                            } else {
                                tail = (tail - TAG_PRIMARY_HEADER) + 1;
                                *ptr.add(1) = tail;
                            }
                        } else if head & 3 == TAG_PRIMARY_HEADER {
                            head = (head - TAG_PRIMARY_HEADER) | (tail & 3);
                            *ptr = head;
                            tail = (tail - (tail & 3)) | 3;
                            *ptr.add(1) = tail;
                        } else {
                            debug_assert!(false, "cannot come here");
                            break 'cleanup_next;
                        }
                        if is_const(head) {
                            *hp = head;
                        } else {
                            queue.put_unchecked(head);
                            *hp = HEAP_ELEM_TO_BE_FILLED;
                        }
                        *resp = (hp as u64) | 1;
                        resp = hp.add(1);
                        hp = hp.add(2);
                        obj = tail;
                        continue 'copy;
                    }
                    2 => {
                        let ptr = (obj - 2) as *mut u64;
                        if crate::literal::is_literal_address(ptr as usize) {
                            if obj == empty_tuple_literal
                                || !(copy_literals || purge.in_purge_area(ptr as usize))
                            {
                                *resp = obj;
                            } else {
                                let available = (hbot as usize - hp as usize) / 8;
                                let layout =
                                    copy_struct_into_partial(Term(obj), hp, available, dst, None)
                                        .expect("a live literal has a valid copy layout");
                                *resp = layout.root.0;
                                hp = hp.add(layout.front_words);
                                hbot = hbot.sub(layout.back_words);
                            }
                            break 'cleanup_next;
                        }
                        let mut hdr = *ptr;
                        match hdr & 3 {
                            BOXED_SHARED_PROCESSED => {
                                let e = (hdr >> 2) as usize;
                                *resp = *entry(e + 2) | 2;
                                break 'cleanup_next;
                            }
                            BOXED_SHARED_UNPROCESSED => {
                                let e = (hdr >> 2) as usize;
                                *ptr = (hdr - (hdr & 3)) + BOXED_SHARED_PROCESSED;
                                hdr = *entry(e) - BOXED_VISITED;
                                *entry(e) = hdr;
                                *entry(e + 2) = hp as u64;
                            }
                            BOXED_VISITED => {
                                hdr -= BOXED_VISITED;
                                *ptr = hdr;
                            }
                            _ => unreachable!("copy_shared_perform: unmarked header {hdr:#x}"),
                        }
                        match hdr & 63 {
                            ARITY | RECORD => {
                                let arity = (hdr >> 6) as usize;
                                *resp = (hp as u64) | 2;
                                *hp = hdr;
                                hp = hp.add(1);
                                for index in 1..=arity {
                                    let child = *ptr.add(index);
                                    if is_const(child) {
                                        *hp = child;
                                    } else {
                                        queue.put_unchecked(child);
                                        *hp = HEAP_ELEM_TO_BE_FILLED;
                                    }
                                    hp = hp.add(1);
                                }
                            }
                            FUN => {
                                let num_free = ((hdr >> 16) & 255) as usize;
                                *hp = hdr;
                                *hp.add(1) = *ptr.add(1);
                                for index in 0..num_free {
                                    let mut child = *ptr.add(2 + index);
                                    if !is_const(child) {
                                        queue.put_unchecked(child);
                                        child = HEAP_ELEM_TO_BE_FILLED;
                                    }
                                    *hp.add(2 + index) = child;
                                }
                                *resp = (hp as u64) | 2;
                                hp = hp.add(2 + num_free);
                            }
                            MAP => {
                                let words = crate::boxed_object_words(hdr, ptr);
                                let children = crate::hamt::child_range(hdr, words);
                                *resp = (hp as u64) | 2;
                                *hp = hdr;
                                // The flatmap size or the HAMT head's total size.
                                for index in 1..children.start {
                                    *hp.add(index) = *ptr.add(index);
                                }
                                for index in children {
                                    let mut child = *ptr.add(index);
                                    if !is_const(child) {
                                        queue.put_unchecked(child);
                                        child = HEAP_ELEM_TO_BE_FILLED;
                                    }
                                    *hp.add(index) = child;
                                }
                                hp = hp.add(words);
                            }
                            BIN_REF => {
                                let words = ((hdr >> 6) as usize) + 1;
                                let to = hp;
                                std::ptr::copy_nonoverlapping(ptr, to, words);
                                *to = hdr;
                                // The binary was pinned by copy_shared_calculate.
                                let (binary, flags, overhead, owner) =
                                    crate::bits::clone_binary_owner(Term(obj))
                                        .expect("a live BinRef has a binary to share");
                                crate::bits::retain_cloned_binary_owner(
                                    dst, to, binary, flags, overhead, owner,
                                );
                                *resp = (to as u64) | 2;
                                hp = hp.add(words);
                            }
                            SUB_BITS => {
                                let orig = *ptr.add(4);
                                let orig_hdr = unmarked_header!(*((orig - 2) as *const u64), table);
                                if orig_hdr & HEADER_SUBTAG_MASK == BIN_REF {
                                    queue.put_unchecked(orig);
                                    std::ptr::copy_nonoverlapping(ptr, hp, ERL_SUB_BITS_SIZE);
                                    *hp = hdr;
                                    *hp.add(4) = HEAP_ELEM_TO_BE_FILLED;
                                    *resp = (hp as u64) | 2;
                                    hp = hp.add(ERL_SUB_BITS_SIZE);
                                } else {
                                    // A blunt copy that ignores sharing.
                                    hbot = copy_match_context_bits(ptr, resp, hbot);
                                }
                            }
                            EXTERNAL_PID | EXTERNAL_PORT | EXTERNAL_REF => {
                                let thing = hp;
                                hp = copy_off_heap_thing(ptr, hdr, resp, hp, dst, false);
                                // The source header may carry the processed mark.
                                *thing = hdr;
                            }
                            REF if crate::is_magic_ref_thing_with_hdr(hdr, *ptr.add(1)) => {
                                let owner = crate::MagicBin::thing_owner(*ptr.add(1), true);
                                let thing = hp;
                                hp = copy_off_heap_thing(ptr, hdr, resp, hp, dst, true);
                                *thing = hdr;
                                dst.link_magic_ref(thing, owner);
                            }
                            _ => {
                                let words = ((hdr >> 6) as usize) + 1;
                                std::ptr::copy_nonoverlapping(ptr, hp, words);
                                *hp = hdr;
                                *resp = (hp as u64) | 2;
                                hp = hp.add(words);
                            }
                        }
                    }
                    3 => *resp = obj,
                    _ => crate::erl_init::erts_exit(
                        crate::erl_init::ExitMode::Abort,
                        &format!("size_shared: bad tag for {obj:#x}"),
                    ),
                }
            }
            // cleanup_next: the next queued object goes to the next unfilled slot.
            if queue.is_empty() {
                break;
            }
            obj = queue.get();
            loop {
                debug_assert!(hscan < hp);
                let word = *hscan;
                if remaining == 0 {
                    if word == HEAP_ELEM_TO_BE_FILLED {
                        resp = hscan;
                        hscan = hscan.add(2);
                        break;
                    } else if word & 3 == TAG_PRIMARY_HEADER {
                        match word & 63 {
                            ARITY | RECORD => {
                                remaining = (word >> 6) as usize;
                                hscan = hscan.add(1);
                            }
                            FUN => {
                                remaining = ((word >> 16) & 255) as usize;
                                hscan = hscan.add(2);
                            }
                            MAP => {
                                let words = crate::boxed_object_words(word, hscan);
                                let children = crate::hamt::child_range(word, words);
                                remaining = children.len();
                                hscan = hscan.add(children.start);
                            }
                            SUB_BITS => {
                                if *hscan.add(4) == HEAP_ELEM_TO_BE_FILLED {
                                    hscan = hscan.add(4);
                                    remaining = 1;
                                } else {
                                    hscan = hscan.add(ERL_SUB_BITS_SIZE);
                                }
                            }
                            _ => hscan = hscan.add(((word >> 6) as usize) + 1),
                        }
                    } else {
                        hscan = hscan.add(1);
                    }
                } else if word == HEAP_ELEM_TO_BE_FILLED {
                    resp = hscan;
                    hscan = hscan.add(1);
                    remaining -= 1;
                    break;
                } else {
                    hscan = hscan.add(1);
                    remaining -= 1;
                }
            }
            debug_assert!(resp < hp);
        }

        // Step #4: restore the objects of every table entry.
        let mut e = 0;
        loop {
            let rev = *entry(e + 3) as *mut u64;
            if rev.is_null() {
                break;
            }
            if *entry(e + 1) != crate::THE_NON_VALUE {
                *rev = *entry(e);
                *rev.add(1) = *entry(e + 1);
            } else {
                *rev = *entry(e);
                debug_assert_eq!(*rev & 3, TAG_PRIMARY_HEADER);
            }
            e += SHTABLE_INCR;
        }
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
    // SAFETY: `obj` is a live term of the caller. Its non-literal objects are marked visited
    // by the first loop and restored by the second before this returns; nothing else runs
    // in between.
    unsafe {
        loop {
            match obj & 3 {
                1 => {
                    let ptr = (obj - 1) as *mut u64;
                    if !crate::literal::is_literal_address(ptr as usize) {
                        let head = *ptr;
                        let tail = *ptr.add(1);
                        if tail & 3 != TAG_PRIMARY_HEADER && head & 3 != TAG_PRIMARY_HEADER {
                            match tail & 3 {
                                1 => *ptr.add(1) = (tail - 1) | TAG_PRIMARY_HEADER,
                                3 => {
                                    *ptr = (head - (head & 3)) | TAG_PRIMARY_HEADER;
                                    *ptr.add(1) = (tail - 3) | (head & 3);
                                }
                                _ => {
                                    bits.put(head & 3);
                                    *ptr = (head - (head & 3)) | TAG_PRIMARY_HEADER;
                                    *ptr.add(1) = (tail - 2) | TAG_PRIMARY_HEADER;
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
                    let hdr = *ptr;
                    if !crate::literal::is_literal_address(ptr as usize)
                        && hdr & 3 == TAG_PRIMARY_HEADER
                    {
                        *ptr = (hdr - (hdr & 3)) + BOXED_VISITED;
                        match hdr & 63 {
                            ARITY | RECORD => {
                                let arity = (hdr >> 6) as usize;
                                sum += arity + 1;
                                for index in 1..=arity {
                                    let child = *ptr.add(index);
                                    if !is_const(child) {
                                        queue.put(child);
                                    }
                                }
                            }
                            FUN => {
                                let num_free = ((hdr >> 16) & 255) as usize;
                                sum += 2 + num_free;
                                for index in 0..num_free {
                                    let child = *ptr.add(2 + index);
                                    if !is_const(child) {
                                        queue.put(child);
                                    }
                                }
                            }
                            BIN_REF => sum += ((hdr >> 6) as usize) + 1,
                            SUB_BITS => {
                                let orig = *ptr.add(4);
                                if *((orig - 2) as *const u64) & HEADER_SUBTAG_MASK == BIN_REF {
                                    queue.put(orig);
                                    sum += ERL_SUB_BITS_SIZE;
                                } else {
                                    let window = (*ptr.add(3)).wrapping_sub(*ptr.add(2));
                                    sum += heap_bits_words(window as usize);
                                }
                            }
                            MAP => {
                                let words = crate::boxed_object_words(hdr, ptr);
                                sum += words;
                                for index in crate::hamt::child_range(hdr, words) {
                                    let child = *ptr.add(index);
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
                _ => crate::erl_init::erts_exit(
                    crate::erl_init::ExitMode::Abort,
                    &format!("size_shared: bad tag for {obj:#x}"),
                ),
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
                        let mut head = *ptr;
                        let mut tail = *ptr.add(1);
                        let clean = if tail & 3 == TAG_PRIMARY_HEADER {
                            if head & 3 == TAG_PRIMARY_HEADER {
                                let saved = bitstore_fetch!(&mut fetch);
                                head = (head - TAG_PRIMARY_HEADER) | saved;
                                *ptr = head;
                                tail = (tail - TAG_PRIMARY_HEADER) | 2;
                                *ptr.add(1) = tail;
                            } else {
                                tail = (tail - TAG_PRIMARY_HEADER) | 1;
                                *ptr.add(1) = tail;
                            }
                            false
                        } else if head & 3 == TAG_PRIMARY_HEADER {
                            head = (head - TAG_PRIMARY_HEADER) | (tail & 3);
                            *ptr = head;
                            tail = (tail - (tail & 3)) | 3;
                            *ptr.add(1) = tail;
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
                    let hdr = *ptr;
                    if !crate::literal::is_literal_address(ptr as usize)
                        && hdr & 3 != TAG_PRIMARY_HEADER
                    {
                        debug_assert_eq!(hdr & 3, BOXED_VISITED);
                        let hdr = (hdr - BOXED_VISITED) + TAG_PRIMARY_HEADER;
                        *ptr = hdr;
                        match hdr & 63 {
                            ARITY | RECORD => {
                                for index in 1..=(hdr >> 6) as usize {
                                    let child = *ptr.add(index);
                                    if !is_const(child) {
                                        queue.put_unchecked(child);
                                    }
                                }
                            }
                            FUN => {
                                for index in 0..((hdr >> 16) & 255) as usize {
                                    let child = *ptr.add(2 + index);
                                    if !is_const(child) {
                                        queue.put_unchecked(child);
                                    }
                                }
                            }
                            SUB_BITS => {
                                let orig = *ptr.add(4);
                                if *((orig - 2) as *const u64) & HEADER_SUBTAG_MASK == BIN_REF {
                                    queue.put_unchecked(orig);
                                }
                            }
                            MAP => {
                                let words = crate::boxed_object_words(hdr, ptr);
                                // copy.c:607 adds a HAMT node's words again in this pass.
                                if (hdr >> 6) & 3 != 0 {
                                    sum += words;
                                }
                                for index in crate::hamt::child_range(hdr, words) {
                                    let child = *ptr.add(index);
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
                _ => crate::erl_init::erts_exit(
                    crate::erl_init::ExitMode::Abort,
                    &format!("size_shared: bad tag for {obj:#x}"),
                ),
            }
            if queue.is_empty() {
                break;
            }
            obj = queue.get();
        }
    }
    sum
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
