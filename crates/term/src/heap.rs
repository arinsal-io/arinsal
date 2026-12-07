//! Process heap fields from `erts/emulator/beam/erl_process.h`, OTP-29.1.1.
//! Heap factory port of `erts/emulator/beam/erl_message.c`, OTP-29.1.1.
use crate::bits::{RefcBinary, WritableBinary};
use crate::identity::check_external_ref;
use crate::record::RecordSnapshot;
use crate::record_table::RecordLayout;
use crate::{
    ARITY, Atom, BIN_REF, EXTERNAL_PID, EXTERNAL_PORT, EXTERNAL_REF, ExportEntry, FLOAT, FunEntry,
    HEAP_BITS, MAP_HEADER_FLATMAP, MAX_SMALL, MIN_SMALL, NEG_BIG, Node, POS_BIG, RECORD, SUB_BITS,
    Term, TermError, TermKind, cmp, exact_eq,
};
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};
use std::cell::UnsafeCell;
use std::cmp::Ordering;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64};

const LITERAL_HEAP_BIT: usize = MAPPED_WORDS;
const MAPPED_WORDS: usize = 1 << (usize::BITS - 1);

/// Order of flatmap keys (`erts_cmp_flatmap_keys`), also the order of record fields.
// Port of erts/emulator/beam/erl_utils.h:267-271 (erts_cmp_flatmap_keys), OTP-29.1.1.
pub fn flat_key_cmp(a: Term, b: Term) -> isize {
    exact_flat_key_cmp(a, b, true)
}

pub(crate) fn exact_flat_key_cmp(a: Term, b: Term, flat_atom: bool) -> isize {
    if let (Some(a), Some(b)) = (a.as_atom(), b.as_atom())
        && flat_atom
    {
        return Term::atom(a)
            .tagged_word()
            .cmp(&Term::atom(b).tagged_word()) as isize;
    }
    if a.classify() == TermKind::Number && b.classify() == TermKind::Number {
        let af = a.header().is_some_and(|h| h & 63 == FLOAT);
        let bf = b.header().is_some_and(|h| h & 63 == FLOAT);
        return match (af, bf) {
            (false, true) => -1,
            (true, false) => 1,
            (true, true) => {
                // SAFETY: both headers identify live float terms.
                unsafe {
                    a.float_ref()
                        .unwrap()
                        .get()
                        .total_cmp(&b.float_ref().unwrap().get()) as isize
                }
            }
            (false, false) => cmp(a, b),
        };
    }
    match (a.classify(), b.classify()) {
        (TermKind::Tuple, TermKind::Tuple) => {
            // SAFETY: the tuple terms remain live during sorting.
            let (a, b) = unsafe { (a.tuple_ref().unwrap(), b.tuple_ref().unwrap()) };
            let order = a.len().cmp(&b.len()) as isize;
            if order != 0 {
                return order;
            }
            for i in 0..a.len() {
                let order = exact_flat_key_cmp(a.get(i).unwrap(), b.get(i).unwrap(), false);
                if order != 0 {
                    return order;
                }
            }
            0
        }
        (TermKind::List, TermKind::List) => {
            // SAFETY: the list cells remain live during sorting.
            let ((ah, at), (bh, bt)) = unsafe { (a.cons_ref().unwrap(), b.cons_ref().unwrap()) };
            let order = exact_flat_key_cmp(ah, bh, false);
            if order != 0 {
                return order;
            }
            exact_flat_key_cmp(at, bt, false)
        }
        (TermKind::Map, TermKind::Map) => {
            let (mut av, mut bv) = (crate::hamt::pairs(a), crate::hamt::pairs(b));
            let order = av.len().cmp(&bv.len()) as isize;
            if order != 0 {
                return order;
            }
            av.sort_by(|x, y| exact_flat_key_cmp(x.0, y.0, false).cmp(&0));
            bv.sort_by(|x, y| exact_flat_key_cmp(x.0, y.0, false).cmp(&0));
            for i in 0..av.len() {
                let order = exact_flat_key_cmp(av[i].0, bv[i].0, false);
                if order != 0 {
                    return order;
                }
            }
            for i in 0..av.len() {
                let order = exact_flat_key_cmp(av[i].1, bv[i].1, false);
                if order != 0 {
                    return order;
                }
            }
            0
        }
        _ => cmp(a, b),
    }
}

/// Allocator for word-aligned, stable term objects.
pub trait HeapAlloc {
    /// Reserve contiguous words, or return `None` so the caller can collect.
    fn alloc(&mut self, words: usize) -> Option<*mut u64>;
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
    /// A slot handle for the first word at `ptr` in an allocated object.
    ///
    /// Most heaps keep an address. A reserved-slice allocator keeps an index so later fixups
    /// use the same bounds-checked slice as the object writes.
    #[inline]
    fn term_slot(&self, ptr: *mut u64) -> HeapTermSlot {
        HeapTermSlot::address(ptr as usize)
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
    /// Keep an off-heap binary alive until GC examines this heap's owners.
    fn retain_binary(&mut self, binary: Arc<RefcBinary>);
    /// Link a BinRef into this heap's ERTS off-heap or writable-binary chain.
    ///
    /// Port of `erts_wrap_refc_bitstring` in `erts/emulator/beam/erl_bits.c`, OTP-29.1.1:
    /// the ProcBin/BinRef is always chained; `erts_bin_nrml_alloc` does not fail.
    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        _writable: bool,
        _overhead_words: u64,
        owner: Option<arinsal_alloc::raw::OwnedBinaryRef>,
    ) {
        if let Some(owner) = owner {
            owner.transfer_to_bin_ref(bin_ref);
        }
        store(bin_ref.wrapping_add(2), 0);
    }
    /// Account for one retained Binary reference on the young virtual heap.
    fn add_bin_vheap(&mut self, words: u64) {
        let _ = words;
    }
    /// Retain a growable off-heap binary until collection examines its BinRef.
    ///
    /// Port of `OH_OVERHEAD` in `erts/emulator/beam/erl_message.h`, OTP-29.1.1: accounting
    /// cannot fail.
    fn retain_writable_binary(&mut self, binary: Arc<WritableBinary>) {
        drop(binary);
    }
    /// Retain a writable binary using erts' apparent size, in bits, for pre-GC overhead.
    fn retain_writable_binary_with_apparent_size(
        &mut self,
        binary: Arc<WritableBinary>,
        _apparent_size_bits: usize,
    ) {
        self.retain_writable_binary(binary)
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
        store(
            thing.wrapping_add(1),
            crate::MagicBin::into_raw(owner) as u64,
        );
        store(thing.wrapping_add(2), 0);
    }
    /// Whether the allocator keeps an off-heap list for magic references.
    fn supports_magic(&self) -> bool {
        false
    }
    /// Whether `HRelease` must mark this unused block with a heap filler.
    ///
    /// Process heaps omit the filler when the block ends at `HEAP_TOP`; fragments and
    /// non-top blocks need one so heap scans do not mistake the hole for terms.
    fn release_needs_filler(&self, _end: *mut u64, _start: *mut u64) -> bool {
        true
    }
    /// Give back the unused words `[start, end)` at the end of the latest allocation.
    // Port of erts/emulator/beam/erl_vm.h:164-173 (HRelease), OTP-29.1.1.
    fn release(&mut self, _end: *mut u64, _start: *mut u64) {}
    /// Return the unused tail of an HAlloc reservation.
    #[inline]
    fn release_halloc_tail(&mut self, end: *mut u64, start: *mut u64) {
        release_with_filler(self, end, start);
    }
    /// Trim a result built in the most recent fragment-only allocation.
    ///
    /// Port of `maybe_shrink` in `erts/emulator/beam/erl_arith.c:43-49`, OTP-29.1.1.
    #[inline(always)]
    fn shrink_fragment_tail(&mut self, start: *mut u64, allocated: usize, used: usize) {
        self.release(start.wrapping_add(allocated), start.wrapping_add(used));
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
    fn term_slot(&self, ptr: *mut u64) -> HeapTermSlot {
        (**self).term_slot(ptr)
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
    fn retain_binary(&mut self, binary: Arc<RefcBinary>) {
        (**self).retain_binary(binary)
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
    fn retain_writable_binary(&mut self, binary: Arc<WritableBinary>) {
        (**self).retain_writable_binary(binary)
    }
    fn retain_writable_binary_with_apparent_size(
        &mut self,
        binary: Arc<WritableBinary>,
        apparent_size_bits: usize,
    ) {
        (**self).retain_writable_binary_with_apparent_size(binary, apparent_size_bits)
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
    fn release_needs_filler(&self, end: *mut u64, start: *mut u64) -> bool {
        (**self).release_needs_filler(end, start)
    }
    fn release(&mut self, end: *mut u64, start: *mut u64) {
        (**self).release(end, start)
    }
    #[inline(always)]
    fn release_halloc_tail(&mut self, end: *mut u64, start: *mut u64) {
        (**self).release_halloc_tail(end, start);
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

/// Store one word into a block the caller owns (`HAlloc` memory, a reservation or a patched slot).
///
/// Private on purpose: every caller passes a pointer it obtained from the allocator for the
/// block it is filling, which is the one invariant a raw store needs.
#[inline]
pub(crate) fn store(ptr: *mut u64, value: u64) {
    // SAFETY: callers pass an in-bounds, initialized-or-reserved slot of a live heap block.
    unsafe { *ptr = value }
}

/// `TUPLE2(hp, a, b)`.
// Port of erts/emulator/beam/erl_term.h (`TUPLE2`), OTP-29.1.1.
#[inline(always)]
pub fn tuple2_at(hp: *mut u64, a: Term, b: Term) -> Term {
    store(hp, (2 << 6) | ARITY);
    store(hp.wrapping_add(1), a.bits());
    store(hp.wrapping_add(2), b.bits());
    Term::from_ptr(hp, 2)
}

/// `TUPLE3(hp, a, b, c)`.
// Port of erts/emulator/beam/erl_term.h (`TUPLE3`), OTP-29.1.1.
#[inline(always)]
pub fn tuple3_at(hp: *mut u64, a: Term, b: Term, c: Term) -> Term {
    store(hp, (3 << 6) | ARITY);
    store(hp.wrapping_add(1), a.bits());
    store(hp.wrapping_add(2), b.bits());
    store(hp.wrapping_add(3), c.bits());
    Term::from_ptr(hp, 2)
}

/// `TUPLE4(hp, a, b, c, d)`.
// Port of erts/emulator/beam/erl_term.h (`TUPLE4`), OTP-29.1.1.
#[inline(always)]
pub fn tuple4_at(hp: *mut u64, a: Term, b: Term, c: Term, d: Term) -> Term {
    store(hp, (4 << 6) | ARITY);
    store(hp.wrapping_add(1), a.bits());
    store(hp.wrapping_add(2), b.bits());
    store(hp.wrapping_add(3), c.bits());
    store(hp.wrapping_add(4), d.bits());
    Term::from_ptr(hp, 2)
}

/// `MAP1(hp, key, value)` with its two-word key tuple after the flatmap.
// Port of erts/emulator/beam/erl_term.h (MAP1), OTP-29.1.1.
#[inline(always)]
pub fn map1_at(hp: *mut u64, key: Term, value: Term) -> Term {
    let keys = hp.wrapping_add(4);
    store(keys, (1 << 6) | ARITY);
    store(keys.wrapping_add(1), key.bits());
    store(hp, MAP_HEADER_FLATMAP);
    store(hp.wrapping_add(1), 1);
    store(hp.wrapping_add(2), Term::from_ptr(keys, 2).bits());
    store(hp.wrapping_add(3), value.bits());
    Term::from_ptr(hp, 2)
}

/// `MAP3(hp, k1, v1, k2, v2, k3, v3)` with its four-word key tuple after the flatmap; the keys
/// must already be in map key order.
// Port of erts/emulator/beam/erl_term.h (MAP3), OTP-29.1.1.
#[inline(always)]
pub fn map3_at(hp: *mut u64, keys: [Term; 3], values: [Term; 3]) -> Term {
    let key_tuple = hp.wrapping_add(6);
    store(key_tuple, (3 << 6) | ARITY);
    for (index, key) in keys.into_iter().enumerate() {
        store(key_tuple.wrapping_add(1 + index), key.bits());
    }
    store(hp, MAP_HEADER_FLATMAP);
    store(hp.wrapping_add(1), 3);
    store(hp.wrapping_add(2), Term::from_ptr(key_tuple, 2).bits());
    for (index, value) in values.into_iter().enumerate() {
        store(hp.wrapping_add(3 + index), value.bits());
    }
    Term::from_ptr(hp, 2)
}

/// Allocate and fill a positive bignum at an `HAlloc` destination.
// Port of erts/emulator/beam/erl_term.h (`make_pos_bignum_header`) and
// beam_common.c (`save_stacktrace`), OTP-29.1.1.
#[inline(always)]
pub fn pos_bignum_prefix_at<const N: usize>(hp: *mut u64, digits: usize, prefix: [u64; N]) -> Term {
    store(hp, ((digits as u64) << 6) | POS_BIG);
    for (index, value) in prefix.into_iter().enumerate() {
        store(hp.wrapping_add(index + 1), value);
    }
    Term::from_ptr(hp, 2)
}

/// Allocate and fill a negative bignum at an `HAlloc` destination.
// Port of erts/emulator/beam/erl_term.h (`make_neg_bignum_header`) and bif.c (`raise_3`),
// OTP-29.1.1.
#[inline(always)]
pub fn neg_bignum_prefix_at<const N: usize>(hp: *mut u64, digits: usize, prefix: [u64; N]) -> Term {
    store(hp, ((digits as u64) << 6) | NEG_BIG);
    for (index, value) in prefix.into_iter().enumerate() {
        store(hp.wrapping_add(index + 1), value);
    }
    Term::from_ptr(hp, 2)
}

/// `HRelease(c_p, hp_end, hp)`: return the unused tail of a process heap allocation.
// Port of erts/emulator/beam/erl_vm.h:164-173 (`HRelease`) and erl_term.h:1500
// (`erts_write_heap_filler`), OTP-29.1.1.
#[inline(always)]
pub fn release_halloc_tail(heap: &mut ProcessHeap, end: *mut u64, used: *mut u64) {
    heap.release_halloc_tail(end, used);
}

#[inline]
fn release_with_filler<H: HeapAlloc + ?Sized>(heap: &mut H, end: *mut u64, used: *mut u64) {
    let words = (end as usize - used as usize) / std::mem::size_of::<u64>();
    if words > 0 {
        if HeapAlloc::release_needs_filler(heap, end, used) {
            store(used, ((words as u64 - 1) << 6) | POS_BIG);
        }
        HeapAlloc::release(heap, end, used);
    }
}

/// `heap_bits_size(num_bits)`.
// Port of erts/emulator/beam/erl_bits.h:160-161 (heap_bits_size), OTP-29.1.1.
#[inline(always)]
pub fn heap_bits_size(num_bits: usize) -> usize {
    let num_bytes = num_bits.div_ceil(8);
    2 + num_bytes.div_ceil(8)
}

// Port of erts/emulator/beam/erl_bits.c (erts_new_bitstring_refc), OTP-29.1.1.
#[inline(always)]
fn init_heap_bits(hp: *mut u64, size: usize) {
    let words = heap_bits_size(size);
    store(hp, (((words - 1) as u64) << 6) | HEAP_BITS);
    store(hp.wrapping_add(1), size as u64);
}

/// `HEAP_BITSTRING(hp, data, offset, size)`: write an on-heap bitstring at `hp`.
///
/// The caller advances `hp` by [`heap_bits_size`]`(size)`. `size` is at most
/// `ERL_ONHEAP_BITS_LIMIT` (512 bits), as in `bitstring_to_list_1`'s trailing cell.
// Port of erts/emulator/beam/erl_bits.h:171-176 (HEAP_BITSTRING), OTP-29.1.1.
pub fn write_heap_bitstring(hp: *mut u64, src: &[u8], offset: usize, size: usize) -> Term {
    let nbytes = size.div_ceil(8);
    init_heap_bits(hp, size);
    let mut buf = [0u8; 64];
    if size != 0 {
        crate::copy::copy_binary_to_buffer(&mut buf[..nbytes], src, offset, size);
    }
    let data_words = nbytes.div_ceil(8);
    for i in 0..data_words {
        let mut word = [0u8; 8];
        let from = i * 8;
        let to = (from + 8).min(nbytes);
        word[..to - from].copy_from_slice(&buf[from..to]);
        store(hp.wrapping_add(2 + i), u64::from_le_bytes(word));
    }
    Term::from_ptr(hp, 2)
}

/// Read one word from a block the caller owns or is tracing.
#[inline]
pub(crate) fn load(ptr: *const u64) -> u64 {
    // SAFETY: callers pass an in-bounds, initialized slot of a live heap block.
    unsafe { *ptr }
}

/// What an off-heap list node is: erts' list holds refc/writable binaries, magic references
/// and external things alike, told apart by the thing word.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OffHeapKind {
    /// A `BinRef` (`ProcBin`).
    BinRef,
    /// A magic reference thing (`ErtsMRefThing`).
    Magic,
    /// An external pid, port or reference thing (`ExternalThing`).
    Node,
}

/// The kind of an off-heap list node. A forwarded node keeps its type in the header of its copy.
#[inline]
pub(crate) fn off_heap_node_kind(node: usize) -> OffHeapKind {
    let mut header = load(node as *const u64);
    if header & 3 == 2 {
        header = load((header & !3) as *const u64);
    }
    match header & 63 {
        crate::REF => OffHeapKind::Magic,
        BIN_REF => OffHeapKind::BinRef,
        _ => OffHeapKind::Node,
    }
}

/// Whether an off-heap list node is a `BinRef`.
#[inline]
pub(crate) fn off_heap_node_is_bin_ref(node: usize) -> bool {
    off_heap_node_kind(node) == OffHeapKind::BinRef
}

/// Link an external thing at the head of an off-heap list, which takes over `node`'s counted
/// reference. External things add nothing to the list's overhead.
// Port of erts/emulator/beam/external.c (erts_ref_node_entry; `ohp->first = ...`), OTP-29.1.1.
pub(crate) fn link_node_thing(head: &mut usize, thing: *mut u64, node: Node) {
    store(thing.wrapping_add(1), node.into_raw());
    store(thing.wrapping_add(2), *head as u64);
    *head = thing as usize;
}

/// Link a magic reference thing at the head of an off-heap list, which takes over `owner`'s
/// counted reference, and charge `mb->orig_size` to the list's overhead.
// Port of erts/emulator/beam/erl_bif_unique.h (erts_mk_magic_ref: `ohp->first`,
// `OH_OVERHEAD`), OTP-29.1.1.
pub(crate) fn link_magic_thing(
    head: &mut usize,
    overhead: &mut u64,
    thing: *mut u64,
    owner: crate::MagicBin,
) {
    let words = (owner.orig_size() / 8) as u64;
    store(
        thing.wrapping_add(1),
        crate::MagicBin::into_raw(owner) as u64,
    );
    store(thing.wrapping_add(2), *head as u64);
    *head = thing as usize;
    *overhead = overhead.saturating_add(words);
}

/// Head and open tail slot of a chain built by [`TermBuilder::chain3_push`].
pub struct Tuple3Chain {
    head: Term,
    last: Option<*mut u64>,
}
impl Tuple3Chain {
    /// An empty chain.
    pub const fn new() -> Self {
        Self {
            head: Term::NIL,
            last: None,
        }
    }
    /// Close the chain with `tail`; an empty chain is just `tail`.
    pub fn finish(self, tail: Term) -> Term {
        match self.last {
            Some(last) => {
                store(last.wrapping_add(3), tail.bits());
                self.head
            }
            None => tail,
        }
    }
}
impl Default for Tuple3Chain {
    fn default() -> Self {
        Self::new()
    }
}

/// An append-only list whose open tail can survive a BIF reduction trap.
///
/// The caller must keep the heap stable while the chain is open. Trapping BIFs
/// do this by disabling collection until the continuation completes.
pub struct ConsHeapChain {
    head: Term,
    result_cdr: Option<usize>,
}

impl ConsHeapChain {
    /// Start an empty chain.
    /// Port of the initial result-cdr setup in `erl_bif_lists.c:697-705` and `:858-867`.
    pub const fn new() -> Self {
        Self {
            head: Term::NIL,
            result_cdr: None,
        }
    }

    /// Append one input-order cell with the same heap-fragment slack as `HAllocX`.
    ///
    /// Port of `erl_bif_lists.c:740-756` and `:881-899`, OTP-29.1.1.
    pub fn push<H: HeapAlloc + ?Sized>(
        &mut self,
        heap: &mut H,
        value: Term,
        remaining_cells: usize,
    ) -> Result<(), TermError> {
        let extra_words = remaining_cells
            .checked_mul(2)
            .ok_or(TermError::SystemLimit)?;
        let cell = heap
            .alloc_with_extra(2, extra_words)
            .ok_or(TermError::SystemLimit)?;
        let term = Term::from_ptr(cell, 1);
        if let Some(result_cdr) = self.result_cdr {
            store(result_cdr as *mut u64, term.bits());
        } else {
            self.head = term;
        }
        store(cell, value.bits());
        self.result_cdr = Some(cell.wrapping_add(1) as usize);
        Ok(())
    }

    /// Terminate the chain before yielding so the partial result remains valid.
    /// Port of `*context->result_cdr = NIL` in `erl_bif_lists.c:786` and `:919`.
    pub fn suspend(&self) {
        if let Some(result_cdr) = self.result_cdr {
            store(result_cdr as *mut u64, Term::NIL.bits());
        }
    }

    /// Close the chain with `tail` and return its head.
    /// Port of the result-cdr tail stores in `erl_bif_lists.c:767-771` and `:900-906`.
    pub fn finish(mut self, tail: Term) -> Term {
        if let Some(result_cdr) = self.result_cdr {
            store(result_cdr as *mut u64, tail.bits());
            self.result_cdr = None;
            self.head
        } else {
            tail
        }
    }
}

impl Drop for ConsHeapChain {
    // Port of the partial-result termination performed before trapping or BIF errors.
    fn drop(&mut self) {
        self.suspend();
    }
}

impl Default for ConsHeapChain {
    fn default() -> Self {
        Self::new()
    }
}

/// A block taken from a heap in one `HAlloc` whose unused tail is handed back on drop.
///
/// Port of the `HAlloc(worst case)` / `HRelease(hp_end, hp)` idiom used by BIFs such as
/// erts/emulator/beam/erl_map.c:3636-4130 (erts_internal_map_next_3), OTP-29.1.1: one block
/// (one heap fragment when the heap is full) instead of one allocation per term.
pub struct HeapReservation<'a, H: HeapAlloc + ?Sized> {
    heap: &'a mut H,
    start: *mut u64,
    cur: *mut u64,
    end: *mut u64,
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

/// A checked word in one reserved ETF decode slice.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HeapTermSlot {
    value: usize,
    indexed: bool,
}

impl HeapTermSlot {
    /// The slot at word `index` of a reservation slice.
    #[inline(always)]
    pub fn from_index(index: usize) -> Self {
        Self::index(index)
    }

    /// The word index of an indexed slot, `None` for an address slot.
    #[inline(always)]
    pub fn word_index(self) -> Option<usize> {
        self.indexed.then_some(self.value)
    }

    #[inline]
    fn address(value: usize) -> Self {
        Self {
            value,
            indexed: false,
        }
    }

    #[inline]
    fn index(value: usize) -> Self {
        Self {
            value,
            indexed: true,
        }
    }
}

/// A small heap binary reserved across a BIF trap while GC is disabled.
/// Port of `erts_new_bitstring` plus the retained `to` cursor in
/// `erts/emulator/beam/erl_iolist.c` (`list_to_bitstring_engine`), OTP-29.1.1.
pub struct HeapBinaryWriter {
    reservation: HeapReservationState,
    term: Term,
    bytes: usize,
    written: usize,
    restore_gc: bool,
    finished: bool,
}

impl HeapBinaryWriter {
    /// Reserve the final heap binary. The owning process heap must remain live and GC disabled
    /// until [`Self::finish`] is called.
    // Port of erts/emulator/beam/erl_bits.c:2841-2860 (`erts_new_bitstring`), OTP-29.1.1.
    pub fn new(heap: &mut ProcessHeap, bytes: usize) -> Result<Self, TermError> {
        if bytes > 64 {
            return Err(TermError::BadArg);
        }
        let words = 2 + bytes.div_ceil(8);
        let restore_gc = heap.gc_enabled();
        let start = heap.alloc_halloc(words);
        let reservation = HeapReservation {
            heap,
            start,
            cur: start,
            end: start.wrapping_add(words),
        };
        let start = reservation.cursor();
        store(start, (((words - 1) as u64) << 6) | HEAP_BITS);
        store(start.wrapping_add(1), (bytes * 8) as u64);
        for index in 0..bytes.div_ceil(8) {
            store(start.wrapping_add(2 + index), 0);
        }
        let term = Term::from_ptr(start, 2);
        let state = reservation.suspend();
        heap.set_gc_enabled(false);
        Ok(Self {
            reservation: state,
            term,
            bytes,
            written: 0,
            restore_gc,
            finished: false,
        })
    }

    /// Reserved payload length in bytes.
    pub fn len(&self) -> usize {
        self.bytes
    }

    /// Whether the reserved binary has an empty payload.
    pub fn is_empty(&self) -> bool {
        self.bytes == 0
    }

    /// The reserved payload, which `erts_iolist_to_buf` fills in place: the heap binary
    /// `erts_new_bitstring` returned together with its data pointer (`to_base`).
    // Port of erts/emulator/beam/erl_bits.c (erts_new_bitstring), OTP-29.1.1.
    pub fn bytes_mut(&mut self) -> &mut [u8] {
        assert!(!self.finished, "heap binary writer is finalized");
        let data = (self.term.0 & !7) as *mut u64;
        // SAFETY: `new` reserved `2 + ceil(bytes / 8)` words at `start` on the young heap or in
        // a heap fragment of the process, zeroed the payload words, and disabled GC, so the
        // block neither moves nor is shared while this writer, which borrows `self`, lives.
        unsafe { std::slice::from_raw_parts_mut(data.wrapping_add(2).cast::<u8>(), self.bytes) }
    }

    /// `erts_shrink_binary_term` of the reserved heap binary: only `used` bytes are visible.
    // Port of erts/emulator/beam/erl_bits.c (erts_shrink_binary_term), OTP-29.1.1.
    pub fn shrink_to(&mut self, used: usize) {
        assert!(!self.finished, "heap binary writer is finalized");
        assert!(used <= self.bytes, "shrink beyond the reservation");
        let start = (self.term.0 & !7) as *mut u64;
        store(start.wrapping_add(1), (used * 8) as u64);
        self.written = self.bytes;
    }

    /// Record that the payload was filled through [`Self::bytes_mut`].
    pub fn set_written(&mut self, bytes: usize) {
        assert!(bytes <= self.bytes, "written bytes exceed the reservation");
        self.written = bytes;
    }

    /// Append the next source chunk at the retained write offset.
    // Port of erts/emulator/beam/erl_iolist.c:425-620 (`generic_iolist_copy`), OTP-29.1.1.
    pub fn write(&mut self, heap: &mut ProcessHeap, chunk: &[u8]) -> Result<(), TermError> {
        assert!(!self.finished, "heap binary writer is finalized");
        assert!(
            !heap.gc_enabled(),
            "heap binary writer requires GC disabled"
        );
        let end = self
            .written
            .checked_add(chunk.len())
            .ok_or(TermError::SystemLimit)?;
        if end > self.bytes {
            return Err(TermError::BadArg);
        }
        assert_eq!(heap.allocator_identity(), self.reservation.allocator);
        let start = (self.term.0 & !7) as *mut u64;
        let mut input = 0;
        while input < chunk.len() {
            let offset = self.written + input;
            let in_word = offset % 8;
            let count = (8 - in_word).min(chunk.len() - input);
            let word = start.wrapping_add(2 + offset / 8);
            if in_word == 0 && count == 8 {
                let bytes: [u8; 8] = chunk[input..input + 8]
                    .try_into()
                    .expect("eight bytes remain in the chunk");
                store(word, u64::from_le_bytes(bytes));
            } else {
                let mut bytes = load(word).to_le_bytes();
                bytes[in_word..in_word + count].copy_from_slice(&chunk[input..input + count]);
                store(word, u64::from_le_bytes(bytes));
            }
            input += count;
        }
        self.written = end;
        Ok(())
    }

    /// Publish the fully written binary and release the retained reservation.
    // Port of erts/emulator/beam/erl_iolist.c:765-834 (`list_to_bitstring_dispatch`), OTP-29.1.1.
    pub fn finish(&mut self, heap: &mut ProcessHeap) -> Result<Term, TermError> {
        assert!(!self.finished, "heap binary writer is finalized");
        assert!(
            !heap.gc_enabled(),
            "heap binary writer requires GC disabled"
        );
        if self.written != self.bytes {
            return Err(TermError::BadArg);
        }
        let state = std::mem::replace(
            &mut self.reservation,
            HeapReservationState {
                start: 0,
                cur: 0,
                end: 0,
                allocator: 0,
            },
        );
        let mut reservation = HeapReservation::resume(heap, state);
        reservation.set_cursor(reservation.limit());
        drop(reservation);
        heap.set_gc_enabled(self.restore_gc);
        self.finished = true;
        Ok(self.term)
    }

    /// Discard a partial result and restore the process's previous GC state.
    // Port of erts/emulator/beam/erl_iolist.c:806-821 (trapped error cleanup), OTP-29.1.1.
    pub fn cancel(&mut self, heap: &mut ProcessHeap) {
        if self.finished {
            return;
        }
        assert!(
            !heap.gc_enabled(),
            "heap binary writer requires GC disabled"
        );
        let state = std::mem::replace(
            &mut self.reservation,
            HeapReservationState {
                start: 0,
                cur: 0,
                end: 0,
                allocator: 0,
            },
        );
        drop(HeapReservation::resume(heap, state));
        heap.set_gc_enabled(self.restore_gc);
        self.finished = true;
    }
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
        }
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
        }
    }
    /// Suspend this reservation without returning its unused words.
    pub fn suspend(self) -> HeapReservationState {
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
    pub fn regrow(&mut self, words: usize) {
        self.release_tail();
        let cur = self.heap.alloc_halloc(words);
        self.start = cur;
        self.end = cur.wrapping_add(words);
        self.cur = cur;
    }
    /// Port of erts/emulator/beam/erl_vm.h:164-173 (HRelease) with erl_term.h:1500
    /// (erts_write_heap_filler), OTP-29.1.1.
    #[inline(always)]
    fn release_tail(&mut self) {
        self.heap.release_halloc_tail(self.end, self.cur);
        self.cur = self.end;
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
        let start = match &mut self.mode {
            HeapFactoryMode::Message(factory) => factory.produce(3, extra).0,
            HeapFactoryMode::Halloc { block, .. } => Self::produce_halloc(block, heap, 3, extra),
            HeapFactoryMode::Closed => panic!("factory is closed"),
        };
        tuple2_at(start, key, value)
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
        HeapBlockBuilder {
            start: start as usize,
            words,
            written: 0,
            slot_base: heap.term_slot(start),
        }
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
        release_halloc_tail(heap, block.end as *mut u64, block.cur as *mut u64);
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
            release_halloc_tail(heap, block.end as *mut u64, block.cur as *mut u64);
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

    fn retain_binary(&mut self, binary: Arc<RefcBinary>) {
        match &mut self.off_heap {
            Some(fragment) => fragment.retain_binary(binary),
            None => self.heap.retain_binary(binary),
        }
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

    fn retain_writable_binary(&mut self, binary: Arc<WritableBinary>) {
        match &mut self.off_heap {
            Some(fragment) => fragment.retain_writable_binary(binary),
            None => self.heap.retain_writable_binary(binary),
        }
    }

    fn retain_writable_binary_with_apparent_size(
        &mut self,
        binary: Arc<WritableBinary>,
        apparent_size_bits: usize,
    ) {
        match &mut self.off_heap {
            Some(fragment) => {
                fragment.retain_writable_binary_with_apparent_size(binary, apparent_size_bits)
            }
            None => self
                .heap
                .retain_writable_binary_with_apparent_size(binary, apparent_size_bits),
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

    fn release_needs_filler(&self, end: *mut u64, start: *mut u64) -> bool {
        match &self.off_heap {
            Some(fragment) => fragment.release_needs_filler(end, start),
            None => self.heap.release_needs_filler(end, start),
        }
    }

    fn release(&mut self, end: *mut u64, start: *mut u64) {
        if self.off_heap.is_none() {
            self.heap.release(end, start);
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
        if words <= (self.end as usize - self.cur as usize) / 8 {
            let ptr = self.cur;
            self.cur = ptr.wrapping_add(words);
            ptr
        } else {
            self.heap.alloc_halloc_with_extra(words, 0)
        }
    }
    #[inline(always)]
    fn alloc_halloc_with_extra(&mut self, words: usize, extra: usize) -> *mut u64 {
        if words <= (self.end as usize - self.cur as usize) / 8 {
            let ptr = self.cur;
            self.cur = ptr.wrapping_add(words);
            ptr
        } else {
            // Port of erts/emulator/beam/erl_message.c:1385-1388
            // (erts_reserve_heap__, FACTORY_HALLOC), OTP-29.1.1.
            self.release_tail();
            let start = self.heap.alloc_halloc_with_extra(words, extra);
            self.start = start;
            self.end = start.wrapping_add(words);
            self.cur = self.end;
            start
        }
    }
    #[inline]
    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        if words <= (self.end as usize - self.cur as usize) / 8 {
            let ptr = self.cur;
            self.cur = ptr.wrapping_add(words);
            Some(ptr)
        } else {
            self.heap.alloc_with_extra(words, 0)
        }
    }
    #[inline]
    fn alloc_with_extra(&mut self, words: usize, extra_words: usize) -> Option<*mut u64> {
        // Port of `HAllocX`'s young-heap check and `erts_heap_alloc` fallback.
        if words <= (self.end as usize - self.cur as usize) / 8 {
            let ptr = self.cur;
            self.cur = ptr.wrapping_add(words);
            Some(ptr)
        } else {
            self.heap.alloc_with_extra(words, extra_words)
        }
    }
    // Port of erts/emulator/beam/erl_vm.h (HRelease): trim the latest cursor, either in
    // the reserved block or in the backing heap when an allocation used that heap directly.
    #[inline]
    fn release(&mut self, end: *mut u64, start: *mut u64) {
        if end == self.cur && (self.start as usize..=end as usize).contains(&(start as usize)) {
            self.cur = start;
        } else {
            self.heap.release(end, start);
        }
    }
    fn release_needs_filler(&self, end: *mut u64, start: *mut u64) -> bool {
        if end == self.cur && (self.start as usize..=end as usize).contains(&(start as usize)) {
            false
        } else {
            self.heap.release_needs_filler(end, start)
        }
    }
    fn alloc_fragment_only(&mut self, words: usize) -> Option<*mut u64> {
        self.heap.alloc_fragment_only(words)
    }
    fn retain_binary(&mut self, binary: Arc<RefcBinary>) {
        self.heap.retain_binary(binary)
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
    fn retain_writable_binary_with_apparent_size(
        &mut self,
        binary: Arc<WritableBinary>,
        apparent_size_bits: usize,
    ) {
        self.heap
            .retain_writable_binary_with_apparent_size(binary, apparent_size_bits)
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
    // A reservation is words of its process heap (erts factory `hp` into the same heap), so
    // every off-heap owner goes to the heap below, as the `&mut H` forwarding does.
    fn retain_writable_binary(&mut self, binary: Arc<WritableBinary>) {
        self.heap.retain_writable_binary(binary)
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

/// The erts process state word bits (`ERTS_PSFLG_*`).
// Port of erts/emulator/beam/erl_process.h:1231-1340, OTP-29.1.1.
pub mod psflg {
    /// `ERTS_PSFLGS_ZERO_BIT_OFFSET`: three two-bit priority fields precede the flags.
    const ZERO_BIT_OFFSET: u32 = 3 * 2;
    const fn bit(n: u32) -> u32 {
        1 << (ZERO_BIT_OFFSET + n)
    }
    /// `ERTS_PSFLG_IN_PRQ_MAX`/`HIGH`/`NORMAL`/`LOW`: the process has an entry in that priority
    /// queue (its own struct or a proxy).
    pub const IN_PRQ_MAX: u32 = bit(0);
    /// See [`IN_PRQ_MAX`].
    pub const IN_PRQ_HIGH: u32 = bit(1);
    /// See [`IN_PRQ_MAX`].
    pub const IN_PRQ_NORMAL: u32 = bit(2);
    /// See [`IN_PRQ_MAX`].
    pub const IN_PRQ_LOW: u32 = bit(3);
    /// The `IN_PRQ_*` bit of queue 0 (max priority); queue `q` is this shifted left by `q`.
    pub const IN_PRQ_OFFSET_BIT: u32 = IN_PRQ_MAX;
    /// `ERTS_PSFLGS_PRIO_MASK`: one two-bit priority field.
    pub const PRIO_MASK: u32 = 3;
    /// `ERTS_PSFLGS_ACT_PRIO_OFFSET`: the actual priority, the user priority possibly elevated
    /// by pending system tasks.
    pub const ACT_PRIO_OFFSET: u32 = 0;
    /// `ERTS_PSFLGS_ACT_PRIO_MASK`.
    pub const ACT_PRIO_MASK: u32 = PRIO_MASK << ACT_PRIO_OFFSET;
    /// `ERTS_PSFLGS_USR_PRIO_OFFSET`: the priority `process_flag(priority, _)` set.
    pub const USR_PRIO_OFFSET: u32 = 2;
    /// `ERTS_PSFLGS_USR_PRIO_MASK`.
    pub const USR_PRIO_MASK: u32 = PRIO_MASK << USR_PRIO_OFFSET;
    /// `ERTS_PSFLGS_GET_ACT_PRIO`.
    pub const fn act_prio(state: u32) -> u32 {
        (state >> ACT_PRIO_OFFSET) & PRIO_MASK
    }
    /// `ERTS_PSFLGS_GET_USR_PRIO`.
    pub const fn usr_prio(state: u32) -> u32 {
        (state >> USR_PRIO_OFFSET) & PRIO_MASK
    }
    /// `ERTS_PSFLGS_GET_PRQ_PRIO`.
    pub const fn prq_prio(state: u32) -> u32 {
        (state >> PRQ_PRIO_OFFSET) & PRIO_MASK
    }
    /// `ERTS_PSFLGS_IN_PRQ_MASK`.
    pub const IN_PRQ_MASK: u32 = IN_PRQ_MAX | IN_PRQ_HIGH | IN_PRQ_NORMAL | IN_PRQ_LOW;
    /// `ERTS_PSFLGS_IN_PRQ_MASK_OFFSET`: the first `IN_PRQ_*` bit.
    pub const IN_PRQ_OFFSET: u32 = ZERO_BIT_OFFSET;
    /// `ERTS_PSFLGS_PRQ_PRIO_OFFSET`: the priority queue the process struct itself is in.
    pub const PRQ_PRIO_OFFSET: u32 = 4;
    /// `ERTS_PSFLGS_PRQ_PRIO_MASK`.
    pub const PRQ_PRIO_MASK: u32 = 3 << PRQ_PRIO_OFFSET;
    /// `ERTS_PSFLG_FREE`.
    pub const FREE: u32 = bit(4);
    /// `ERTS_PSFLG_EXITING`.
    pub const EXITING: u32 = bit(5);
    /// `ERTS_PSFLG_MSG_SIG_IN_Q`: message signals in the outer signal queue.
    pub const MSG_SIG_IN_Q: u32 = bit(6);
    /// `ERTS_PSFLG_ACTIVE`.
    pub const ACTIVE: u32 = bit(7);
    /// `ERTS_PSFLG_IN_RUNQ`.
    pub const IN_RUNQ: u32 = bit(8);
    /// `ERTS_PSFLG_RUNNING`.
    pub const RUNNING: u32 = bit(9);
    /// `ERTS_PSFLG_SUSPENDED`.
    pub const SUSPENDED: u32 = bit(10);
    /// `ERTS_PSFLG_GC`: the process is being garbage collected (read by
    /// `erts_process_state2status`).
    pub const GC: u32 = bit(11);
    /// `ERTS_PSFLG_SYS_TASKS`: system tasks are queued on the process.
    pub const SYS_TASKS: u32 = bit(12);
    /// `ERTS_PSFLG_NMSG_SIG_IN_Q`: non-message signals in the outer signal queue.
    pub const NMSG_SIG_IN_Q: u32 = bit(13);
    /// `ERTS_PSFLG_ACTIVE_SYS`.
    pub const ACTIVE_SYS: u32 = bit(14);
    /// `ERTS_PSFLG_RUNNING_SYS`.
    pub const RUNNING_SYS: u32 = bit(15);
    /// `ERTS_PSFLG_PROXY`: the struct is a proxy entry, never set on a process struct.
    pub const PROXY: u32 = bit(16);
    /// `ERTS_PSFLG_DELAYED_SYS`: delayed (GC) system tasks while GC is disabled.
    pub const DELAYED_SYS: u32 = bit(17);
    /// `ERTS_PSFLG_OFF_HEAP_MSGQ`: the message queue is off heap, so a sender builds each
    /// message in a combined node instead of trying the receiver's heap
    /// (erl_message.c erts_alloc_message_heap_state).
    pub const OFF_HEAP_MSGQ: u32 = bit(18);
    /// `ERTS_PSFLG_SIG_Q`: unhandled signals in the middle signal queue.
    pub const SIG_Q: u32 = bit(19);
    /// `ERTS_PSFLG_SIG_IN_Q`: either kind of signal in the outer signal queue.
    pub const SIG_IN_Q: u32 = MSG_SIG_IN_Q | NMSG_SIG_IN_Q;
    /// `ERTS_PSFLG_DIRTY_CPU_PROC`: the process has work for a dirty CPU scheduler.
    pub const DIRTY_CPU_PROC: u32 = bit(20);
    /// `ERTS_PSFLG_DIRTY_IO_PROC`: the process has work for a dirty I/O scheduler.
    pub const DIRTY_IO_PROC: u32 = bit(21);
    /// `ERTS_PSFLG_DIRTY_ACTIVE_SYS`: the process waits for a dirty scheduler to run a system
    /// task (the dirty GC).
    pub const DIRTY_ACTIVE_SYS: u32 = bit(22);
    /// `ERTS_PSFLG_DIRTY_RUNNING_SYS`: a dirty scheduler executes a system task of the process.
    pub const DIRTY_RUNNING_SYS: u32 = bit(24);
    /// `ERTS_PSFLGS_DIRTY_WORK`.
    pub const DIRTY_WORK: u32 = DIRTY_CPU_PROC | DIRTY_IO_PROC | DIRTY_ACTIVE_SYS;
    /// `ERTS_PSFLG_DIRTY_RUNNING`: the process executes on a dirty scheduler.
    pub const DIRTY_RUNNING: u32 = bit(23);
    /// `ERTS_PSFLGS_VOLATILE_HEAP`.
    pub const VOLATILE_HEAP: u32 = EXITING | DIRTY_RUNNING | DIRTY_RUNNING_SYS;

    /// The initial state of a new process at priority `prio`: user and actual priority.
    // Port of erts/emulator/beam/erl_process.c:12511 (erl_create_process), OTP-29.1.1.
    pub const fn initial(prio: u32) -> u32 {
        (prio << USR_PRIO_OFFSET) | (prio << ACT_PRIO_OFFSET)
    }
}

/// Extra process-state bits on `p->xstate` besides the dirty-run-queue `IN_PRQ` bits.
// Port of erts/emulator/beam/erl_process.h:1390-1415, OTP-29.1.1.
pub mod pxsflg {
    /// `ERTS_PXSFLG_MAYBE_SELF_SIGS`: outstanding signals from this process to itself.
    // Port of erts/emulator/beam/erl_process.h:1404-1406, OTP-29.1.1.
    pub const MAYBE_SELF_SIGS: u32 = 1 << 8;
    /// A code modification permission was handed off to this process.
    pub const HANDOVER_CODE_MOD_PERM: u32 = 1 << 9;
    /// A code staging permission was handed off to this process.
    pub const HANDOVER_CODE_STAGE_PERM: u32 = 1 << 10;
    /// The process is collecting garbage.
    pub const GC: u32 = 1 << 11;
}

/// The `c_p->flags` bits (`F_*`).
// Port of erts/emulator/beam/erl_process.h:1630-1656 (F_*), OTP-29.1.1.
pub mod pflags {
    /// Schedule out after a hibernate operation.
    pub const F_HIBERNATE_SCHED: u32 = 1 << 0;
    /// In the timer queue.
    pub const F_INSLPQUEUE: u32 = 1 << 1;
    /// Timed out.
    pub const F_TIMO: u32 = 1 << 2;
    /// The heap grows at the next collection.
    pub const F_HEAP_GROW: u32 = 1 << 3;
    /// The next collection is a fullsweep.
    pub const F_NEED_FULLSWEEP: u32 = 1 << 4;
    /// The process has created ETS tables.
    pub const F_USING_DB: u32 = 1 << 5;
    /// The process is used in distribution (`net_kernel`): its exit runs
    /// `erts_do_net_exits`.
    pub const F_DISTRIBUTION: u32 = 1 << 6;
    /// The process has used the DDLL interface.
    pub const F_USING_DDLL: u32 = 1 << 7;
    /// The process has blocked multi-scheduling.
    pub const F_HAVE_BLCKD_MSCHED: u32 = 1 << 8;
    /// ETS super user.
    pub const F_ETS_SUPER_USER: u32 = 1 << 9;
    /// Force a collection at the next opportunity.
    pub const F_FORCE_GC: u32 = 1 << 10;
    /// Collection is disabled.
    pub const F_DISABLE_GC: u32 = 1 << 11;
    /// The abandoned heap is in use.
    pub const F_ABANDONED_HEAP_USE: u32 = 1 << 12;
    /// Collection is delayed (a receive looks at a message).
    pub const F_DELAY_GC: u32 = 1 << 13;
    /// Waiting to change schedulers online.
    pub const F_SCHDLR_ONLN_WAITQ: u32 = 1 << 14;
    /// The process has blocked normal multi-scheduling.
    pub const F_HAVE_BLCKD_NMSCHED: u32 = 1 << 15;
    /// Delayed delete of the process (dirty exit).
    pub const F_DELAYED_DEL_PROC: u32 = 1 << 16;
    /// Dirty copy literal area scheduled.
    pub const F_DIRTY_CLA: u32 = 1 << 17;
    /// Dirty hibernate collection scheduled.
    pub const F_DIRTY_GC_HIBERNATE: u32 = 1 << 18;
    /// Dirty major collection scheduled.
    pub const F_DIRTY_MAJOR_GC: u32 = 1 << 19;
    /// Dirty minor collection scheduled.
    pub const F_DIRTY_MINOR_GC: u32 = 1 << 20;
    /// The heap holds exactly the live data of a hibernated process.
    pub const F_HIBERNATED: u32 = 1 << 21;
    /// Trapping exits.
    pub const F_TRAP_EXIT: u32 = 1 << 22;
    /// A distributed fragmented send is in progress.
    pub const F_FRAGMENTED_SEND: u32 = 1 << 23;
    /// Debug: the last BIF call was a forced trap.
    pub const F_DBG_FORCED_TRAP: u32 = 1 << 24;
    /// Check whether a copy literal area collection is scheduled.
    pub const F_DIRTY_CHECK_CLA: u32 = 1 << 25;
    /// Truly asynchronous distribution.
    pub const F_ASYNC_DIST: u32 = 1 << 26;
}

/// `Process.static_flags` bit for a dirty scheduler's shadow process.
// Port of erts/emulator/beam/erl_process.h (ERTS_STC_FLG_SHADOW_PROC), OTP-29.1.1.
pub const ERTS_STC_FLG_SHADOW_PROC: u32 = 1 << 1;

/// `MBUF(p)`, `MSO(p)` and `HEAP_TOP(p)` as `erts_nif_call_function` found them.
pub struct NifCallSaved {
    mbuf: crate::raw::heap_frag::MbufList,
    off_heap: ErlOffHeap,
    htop: *mut u64,
}

/// Off-heap list of a process or heap fragment (`p->off_heap`).
///
/// Port of erts/emulator/beam/erl_message.h (`ErlOffHeap`), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ErlOffHeap {
    /// `off_heap.first`: head of the refc binary / fun / ref chain.
    pub first: usize,
    /// `off_heap.overhead`: administrative overhead used to force GC.
    pub overhead: u64,
}

/// Private signal queues of a process (`p->sig_qs`).
///
/// Port of erts/emulator/beam/erl_message.h (`ErtsSignalPrivQueues`), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ErtsSignalPrivQueues {
    /// Inner queue (`sig_qs.first`).
    pub first: usize,
    /// Inner queue (`sig_qs.last`): points at the last `next` field.
    pub last: usize,
    /// Inner queue (`sig_qs.save`): the `next` field a receive looks at.
    pub save: usize,
    /// Inner queue (`sig_qs.mq_len`).
    pub mq_len: isize,
    /// Middle queue (`sig_qs.cont`).
    pub cont: usize,
    /// Middle queue (`sig_qs.cont_last`).
    pub cont_last: usize,
    /// `sig_qs.nmsigs.next`.
    pub nmsigs_next: usize,
    /// `sig_qs.nmsigs.last`.
    pub nmsigs_last: usize,
    /// `sig_qs.mlenoffs`.
    pub mlenoffs: isize,
    /// `sig_qs.recv_mrk_blk`.
    pub recv_mrk_blk: *mut core::ffi::c_void,
    /// `sig_qs.flags`.
    pub flags: u32,
    _pad_flags: u32,
}

impl ErtsSignalPrivQueues {
    /// `FS_OFF_HEAP_MSGQ`: the requested queue mode is off-heap.
    pub const FS_OFF_HEAP_MSGQ: u32 = 1 << 0;
    /// `FS_ON_HEAP_MSGQ`: the requested queue mode is on-heap.
    pub const FS_ON_HEAP_MSGQ: u32 = 1 << 1;
    /// `FS_OFF_HEAP_MSGQ_CHNG`: a thread-progress operation or its signal is pending.
    pub const FS_OFF_HEAP_MSGQ_CHNG: u32 = 1 << 2;
}

/// Initial MFA, proxy target, or exit continuation in `Process.u`.
// Port of erts/emulator/beam/erl_process.h (struct process.u), OTP-29.1.1.
#[repr(C)]
pub union ProcessU {
    /// `u.initial`: the initial call in a live process.
    pub initial: crate::ErtsCodeMfa,
    /// `u.real_proc`: the process retained by a run-queue proxy.
    pub real_proc: *mut (),
    /// `u.terminate`: the suspended exit, then the literal-area release reference.
    pub terminate: *mut (),
}

/// `ErtsPTabElementCommon.u.alive`, used up to process-table deletion.
// Port of erts/emulator/beam/erl_ptab.h (ErtsPTabElementCommon), OTP-29.1.1.
#[repr(C)]
pub struct ErtsPTabAlive {
    /// Creation interval. The same word becomes `u.release.later` at exit.
    pub started_interval: AtomicU64,
    /// `RegProc *reg`, written with MAIN and the registry lock held.
    pub reg: *mut (),
    /// `ERTS_P_LINKS(p)`, under MAIN; the exit path detaches it before the release operation
    /// reuses the storage.
    pub links: crate::monitor_link::LinkTree,
    /// `ERTS_P_LT_MONITORS(p)`, under MAIN; detached like `links`.
    pub lt_monitors: crate::monitor_link::TargetMonitorList,
    /// `ERTS_P_MONITORS(p)`, under MAIN; detached like `links`.
    pub monitors: crate::monitor_link::MonitorTree,
}

/// `ErtsPTabElementCommon.u`: the live fields and the thread-progress release node.
// Port of erts/emulator/beam/erl_ptab.h (ErtsPTabElementCommon), OTP-29.1.1.
#[repr(C)]
pub union ErtsPTabData {
    /// Field storage while the process is in the table.
    pub alive: std::mem::ManuallyDrop<ErtsPTabAlive>,
    /// The release operation, initialized by `enqueue_later_op` at exit.
    pub release: [std::mem::MaybeUninit<usize>; 4],
}

/// The erts `struct process` prefix native code addresses through `c_p`.
///
/// Layout is erts 29.1.1 x86_64 / AArch64 `struct process` (`erl_process.h`) with
/// `ERLANG_FRAME_POINTERS`, lock-count off and debug off: 768 bytes, same field
/// order, sizes and padding. Arinsal-only `ProcessHeap` state follows this prefix.
/// Live `def_arg_reg`, `sig_qs`, `off_heap`, `bin_vheap_sz`, `state` and `xstate` sit at the
/// erts offsets so generated code and the runtime share one word each.
// Port of erts/emulator/beam/erl_process.h (`struct process`), OTP-29.1.1.
#[repr(C)]
pub struct NativeAbi {
    /// `p->common.id`: the tagged pid, offset 0 of erts `ErtsPTabElementCommon`. The one
    /// copy of the identifier: the process table writes it before the process is published
    /// (`erts_ptab_new_element`) and reads it here for every lookup.
    pub self_pid: u64,
    /// `p->common.refc.atmc`: references to the process struct, changed by any thread. Set to
    /// 1 when the process is entered into the process table.
    // Port of erts/emulator/beam/erl_ptab.h (ErtsPTabElementCommon.refc), OTP-29.1.1.
    pub refc: std::sync::atomic::AtomicUsize,
    /// `p->common.timer`: the receive timer, NONE or TIMEDOUT.
    // Port of erts/emulator/beam/erl_ptab.h (ErtsPTabElementCommon.timer), OTP-29.1.1.
    pub timer: AtomicU64,
    /// `p->common.u`: live process-table data overlaid with the release operation.
    pub ptab_data: UnsafeCell<ErtsPTabData>,
    /// `p->common.tracee.all_trace_flags`: the summary of the trace flags over every session,
    /// written under the TRACE lock and read by any thread without a lock.
    // Port of erts/emulator/beam/erl_ptab.h (ErtsTracee.all_trace_flags), OTP-29.1.1.
    pub all_trace_flags: AtomicU32,
    /// Alignment of `p->common.tracee.first_ref`.
    pub _pad_68_72: [u8; 4],
    /// `p->common.tracee.first_ref`: the head of the tracer references.
    pub first_ref: UnsafeCell<*mut ()>,
    /// Current young heap allocation pointer.
    pub htop: *mut u64,
    /// Erlang stack pointer, growing toward lower addresses.
    pub stop: *mut u64,
    /// `p->frame_pointer` (`ERLANG_FRAME_POINTERS`).
    pub frame_pointer: *mut u64,
    /// `c_p->freason` and `c_p->fvalue`.
    pub exc: crate::exc::ExcFields,
    /// Reductions remaining in the current scheduler slice.
    pub fcalls: i32,
    /// `c_p->flags`: the [`pflags`] `F_*` bits. Written only by the thread that holds the
    /// process (erts changes `p->flags` with the main lock held).
    pub flags: u32,
    /// `p->rcount`: active suspends of the process, read and written only under
    /// `ERTS_PROC_LOCK_STATUS`, also by other processes while this one runs.
    // Port of erts/emulator/beam/erl_process.h (`Process.rcount`), OTP-29.1.1.
    pub rcount: Rcount,
    /// `p->schedule_count`: visits left before the low-priority process runs.
    pub schedule_count: std::sync::atomic::AtomicU8,
    /// Current function arity.
    pub arity: u8,
    /// `p->max_arg_reg`: length of `arg_reg` (6 while it is `def_arg_reg`).
    pub max_arg_reg: u8,
    /// Padding to align `arg_reg`.
    pub _pad_135: u8,
    /// `p->arg_reg`: saved X registers, `def_arg_reg` until the file grows past six.
    pub arg_reg: *mut u64,
    /// `p->def_arg_reg[6]`; generated code keeps `REDS_IN` in `[5]` at offset 184.
    pub def_arg_reg: [Term; 6],
    /// Young heap start.
    pub heap: *mut u64,
    /// Young heap end.
    pub hend: *mut u64,
    /// Original young heap while the active heap is in an `ErlHeapFragment`.
    pub abandoned_heap: *mut u64,
    /// Size in words of the allocated young heap, including when it is abandoned.
    pub heap_sz: usize,
    /// Minimum young heap size in words.
    pub min_heap_size: usize,
    /// Minimum virtual binary heap size in words (`p->min_vheap_size`).
    pub min_vheap_size: u64,
    /// Maximum heap size in machine words with the three `MAX_HEAP_SIZE_*` flags.
    // Port of erts/emulator/beam/erl_process.h (`Process.max_heap_size`), OTP-29.1.1.
    pub max_heap_size: u64,
    /// Next instruction or native code pointer (`ErtsCodePtr i`).
    // Port of erts/emulator/beam/erl_process.h (`ErtsCodePtr i`), OTP-29.1.1.
    pub i: crate::ErtsCodePtr,
    /// Number of active catch tags in the process stack.
    pub catches: usize,
    /// Active return and exception trace frames on the process stack.
    // Port of erts/emulator/beam/erl_process.h (`Process.return_trace_frames`), OTP-29.1.1.
    pub return_trace_frames: isize,
    /// Reductions executed by this process across scheduler slices.
    // Port of erts/emulator/beam/erl_process.h (`Process.reds`), OTP-29.1.1.
    pub reds: u64,
    /// `p->group_leader`, a local pid or a boxed pid on the process heap.
    pub group_leader: Term,
    /// Saved stacktrace term word (`c_p->ftrace`).
    pub ftrace: u64,
    /// `p->next`: run queue link, or the real process for a dirty shadow.
    pub next: std::sync::atomic::AtomicPtr<()>,
    /// Process-local counter shared by unlink IDs and priority-message markers.
    pub uniq: i64,
    /// `p->sig_qs`: inner and middle queues. `save` is at offset 328.
    pub sig_qs: ErtsSignalPrivQueues,
    /// `p->bif_timers`: the root of the BIF timers aimed at the process, under
    /// `ERTS_PROC_LOCK_BTM`.
    // Port of erts/emulator/beam/erl_process.h (`Process.bif_timers`), OTP-29.1.1.
    pub bif_timers: UnsafeCell<*mut crate::erl_hl_timer::ErtsBifTimers>,
    /// `p->dictionary`: nullable `ProcDict *`, under MAIN.
    pub dictionary: UnsafeCell<Option<crate::erl_process_dict::ProcDict>>,
    /// `seq_trace_clock`: the process's next sequential trace serial is based on this clock.
    pub seq_trace_clock: u64,
    /// `seq_trace_lastcnt`: serial of the last sequential trace token received.
    pub seq_trace_lastcnt: u64,
    /// `seq_trace_token`: `SEQ_TRACE_TOKEN(p)`, `NIL` or the token five-tuple on this heap
    /// (erl_process.h), a GC root.
    pub seq_trace_token: Term,
    /// `p->u`, reused under MAIN when the process begins to exit.
    pub u: UnsafeCell<ProcessU>,
    /// Current function metadata pointer.
    pub current: *const core::ffi::c_void,
    /// `parent`.
    pub parent: Term,
    /// `p->static_flags`, set before publication by `erl_create_process`.
    pub static_flags: u32,
    /// Generational collections since the most recent full sweep.
    pub gen_gcs: u16,
    /// Generational collections allowed between full sweeps.
    pub max_gen_gcs: u16,
    /// First heap address safe for destructive tuple updates.
    pub high_water: *mut u64,
    /// End of the old-generation allocation.
    pub old_hend: *mut u64,
    /// Top of the initialized old-generation objects.
    pub old_htop: *mut u64,
    /// Beginning of the old-generation allocation, or null until one is needed.
    pub old_heap: *mut u64,
    /// `p->off_heap` (`first` at 520, `overhead` at 528).
    pub off_heap: ErlOffHeap,
    /// `p->wrt_bins`: head of the list of writable `BinRef`s, rebuilt in place by
    /// `sweep_off_heap`; 0 when empty.
    pub wrt_bins: usize,
    /// `c_p->mbuf`: the process's heap fragments, newest first. Generated code tests it
    /// against null after a light BIF.
    // Port of erts/emulator/beam/erl_process.h (`ErlHeapFragment* mbuf`), OTP-29.1.1.
    pub mbuf: crate::raw::heap_frag::MbufList,
    /// Heap fragment mark saved when a BIF first traps with collection disabled.
    // Port of erts/emulator/beam/erl_gc.c (erts_gc_after_bif_call_lhf), OTP-29.1.1.
    pub live_hf_end: usize,
    /// `c_p->msg_frag`: the head of the saved `ErtsMessage` list.
    pub msg_frag: Option<std::ptr::NonNull<u8>>,
    /// `c_p->mbuf_sz`: the used words of `mbuf` and of the heap fragments of `msg_frag`.
    pub mbuf_sz: usize,
    /// `p->psd`: nullable `ErtsPSD *`, allocated when a PSD value is first stored.
    pub psd: std::sync::atomic::AtomicPtr<crate::erl_process_psd::ErtsPSD>,
    /// `p->bin_vheap_sz`: young virtual binary heap block size.
    pub bin_vheap_sz: u64,
    /// `p->bin_old_vheap_sz`: old virtual binary heap block size.
    pub bin_old_vheap_sz: u64,
    /// `p->bin_old_vheap`: old virtual binary heap usage, in words.
    pub bin_old_vheap: u64,
    /// `p->sys_task_qs`: the system task queues, NULL while none is queued, under
    /// `ERTS_PROC_LOCK_STATUS`.
    pub sys_task_qs: UnsafeCell<Option<crate::erl_process_sys_task::SysTaskQsRef>>,
    /// `p->dirty_sys_tasks`: nullable task-list head under MAIN.
    pub dirty_sys_tasks: *mut (),
    /// `p->state`: `ERTS_PSFLG_*` bits. Generated code loads this word from `c_p`.
    pub state: AtomicU32,
    /// `p->xstate`: `ERTS_PXSFLG_*` bits for dirty queues, signals, and code permissions.
    // Port of erts/emulator/beam/erl_process.h (Process.xstate), OTP-29.1.1.
    pub xstate: AtomicU32,
    /// `p->sig_inq_contention_counter`: contended MSGQ acquisitions by senders, under MSGQ.
    pub sig_inq_contention_counter: std::sync::atomic::AtomicUsize,
    /// `p->sig_inq`: the outer signal queue, under `ERTS_PROC_LOCK_MSGQ`.
    pub sig_inq: UnsafeCell<crate::erl_proc_sig_queue::ErtsSignalInQueue>,
    /// `p->sig_inq_buffers`: the sender buffers, NULL while not installed.
    pub sig_inq_buffers: crate::erl_proc_sig_queue::BufferArraySlot,
    /// `p->trace_msg_q`: trace messages waiting for a busy receiver, under
    /// `ERTS_PROC_LOCK_TRACE`.
    pub trace_msg_q: UnsafeCell<crate::erl_proc_sig_queue::TraceMessageQueues>,
    /// `p->lock`: every lock bit, waiter bit and waiter queue of the process.
    pub lock: crate::erl_process_lock::ErtsProcLock,
    /// `p->scheduler_data`: the normal scheduler running the process, set and cleared by
    /// `erts_schedule`; the VM reads it through its typed view.
    pub scheduler_data: UnsafeCell<*const ()>,
    /// `p->run_queue`: aligned run queue pointer with the bound flag in bit zero.
    pub run_queue: std::sync::atomic::AtomicPtr<()>,
    /// `p->paused_bif_timers`: nullable, set while a suspend holds the BIF timers, under
    /// `ERTS_PROC_LOCK_BTM`.
    // Port of erts/emulator/beam/erl_process.h (`Process.paused_bif_timers`), OTP-29.1.1.
    pub paused_bif_timers: UnsafeCell<*mut crate::erl_hl_timer::ErtsPausedBifTimers>,
    /// The prefix is shared memory, as erts' `Process *`: other threads write `refc`, `all_trace_flags`,
    /// `state`, `xstate`, `timer`, `next`, `run_queue`, `schedule_count` and `rcount` while the
    /// process's own thread holds MAIN and a `&mut` to the process. `!Unpin` takes the
    /// uniqueness (`noalias`) assumption off every `&mut` that covers the prefix, which C's
    /// `Process *` never has; it is the stable form of `UnsafePinned` (RFC 3467) on those words.
    pub _shared: std::marker::PhantomData<std::marker::PhantomPinned>,
}

// SAFETY: the pointers address the owning `ProcessHeap`'s own blocks and immutable code; the
// heap moves between scheduler threads as a whole, exactly as it did when `htop`/`stop` were
// `usize`. Nothing aliases them from another thread while the process is not running.
unsafe impl Send for NativeAbi {}
// SAFETY: shared references expose only copies of the words.
unsafe impl Sync for NativeAbi {}

/// The `p->rcount` word. Its cell is private: a `&mut` to the process must not reach the
/// count (`UnsafeCell::get_mut`) without STATUS; [`NativeAbi::rcount_ptr`] is the only access.
#[repr(transparent)]
#[derive(Default)]
pub struct Rcount(UnsafeCell<u32>);

impl NativeAbi {
    /// `&p->rcount` of the prefix at `abi`; the caller reads and writes it only under the
    /// process's STATUS lock.
    // Port of erts/emulator/beam/erl_process.h (`Process.rcount`), OTP-29.1.1.
    #[inline(always)]
    pub fn rcount_ptr(abi: *const Self) -> *mut u32 {
        abi.wrapping_byte_add(std::mem::offset_of!(Self, rcount))
            .cast::<u32>()
            .cast_mut()
    }
}

impl Default for NativeAbi {
    fn default() -> Self {
        Self {
            self_pid: 0,
            refc: std::sync::atomic::AtomicUsize::new(0),
            timer: AtomicU64::new(0),
            ptab_data: UnsafeCell::new(ErtsPTabData {
                alive: std::mem::ManuallyDrop::new(ErtsPTabAlive {
                    started_interval: AtomicU64::new(0),
                    reg: std::ptr::null_mut(),
                    links: Default::default(),
                    lt_monitors: Default::default(),
                    monitors: Default::default(),
                }),
            }),
            all_trace_flags: AtomicU32::new(0),
            _pad_68_72: [0; 4],
            first_ref: UnsafeCell::new(std::ptr::null_mut()),
            htop: std::ptr::null_mut(),
            stop: std::ptr::null_mut(),
            frame_pointer: std::ptr::null_mut(),
            exc: crate::exc::ExcFields::default(),
            fcalls: 0,
            flags: 0,
            rcount: Rcount::default(),
            schedule_count: std::sync::atomic::AtomicU8::new(0),
            arity: 0,
            max_arg_reg: 6,
            _pad_135: 0,
            arg_reg: std::ptr::null_mut(),
            def_arg_reg: [Term::NIL; 6],
            heap: std::ptr::null_mut(),
            hend: std::ptr::null_mut(),
            abandoned_heap: std::ptr::null_mut(),
            heap_sz: 0,
            min_heap_size: 233,
            min_vheap_size: 46_422,
            max_heap_size: 0,
            i: crate::ErtsCodePtr::NULL,
            catches: 0,
            return_trace_frames: 0,
            reds: 0,
            group_leader: Term::NIL,
            ftrace: 0,
            next: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
            uniq: 0,
            sig_qs: ErtsSignalPrivQueues::default(),
            bif_timers: UnsafeCell::new(std::ptr::null_mut()),
            dictionary: UnsafeCell::new(None),
            seq_trace_clock: 0,
            seq_trace_lastcnt: 0,
            seq_trace_token: Term::NIL,
            u: UnsafeCell::new(ProcessU {
                initial: crate::ErtsCodeMfa {
                    module: 0,
                    function: 0,
                    arity: 0,
                },
            }),
            current: std::ptr::null(),
            parent: Term::atom(crate::atoms::UNDEFINED),
            static_flags: 0,
            gen_gcs: 0,
            max_gen_gcs: u16::MAX,
            high_water: std::ptr::null_mut(),
            old_hend: std::ptr::null_mut(),
            old_htop: std::ptr::null_mut(),
            old_heap: std::ptr::null_mut(),
            off_heap: ErlOffHeap::default(),
            wrt_bins: 0,
            mbuf: crate::raw::heap_frag::MbufList::EMPTY,
            live_hf_end: INVALID_HFRAG,
            msg_frag: None,
            mbuf_sz: 0,
            psd: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
            bin_vheap_sz: 46_422,
            // erl_process.c:13230-13231 (erts_init_empty_process: `bin_old_vheap_sz =
            // BIN_VH_MIN_SIZE`, `bin_old_vheap = 0`).
            bin_old_vheap_sz: 46_422,
            bin_old_vheap: 0,
            sys_task_qs: UnsafeCell::new(None),
            dirty_sys_tasks: std::ptr::null_mut(),
            state: AtomicU32::new(0),
            // Port of erts/emulator/beam/erl_process.c (erts_init_empty_process), OTP-29.1.1.
            xstate: AtomicU32::new(0),
            sig_inq_contention_counter: std::sync::atomic::AtomicUsize::new(0),
            sig_inq: UnsafeCell::new(crate::erl_proc_sig_queue::ErtsSignalInQueue::new_unbound()),
            sig_inq_buffers: crate::erl_proc_sig_queue::BufferArraySlot::new(),
            trace_msg_q: UnsafeCell::new(crate::erl_proc_sig_queue::TraceMessageQueues::new()),
            // `erts_proc_lock_init(p)` with the pid of the table slot, at alloc_process.
            lock: crate::erl_process_lock::ErtsProcLock::new(),
            scheduler_data: UnsafeCell::new(std::ptr::null()),
            run_queue: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
            paused_bif_timers: UnsafeCell::new(std::ptr::null_mut()),
            _shared: std::marker::PhantomData,
        }
    }
}

// erts 29.1.1 x86_64 `struct process` (gdb `ptype /o`, `erl +JDdump true` `[r13+N]`).
const _: () = assert!(std::mem::size_of::<NativeAbi>() == 768);
const _: () = assert!(std::mem::offset_of!(NativeAbi, min_heap_size) == 224);
const _: () = assert!(std::mem::offset_of!(NativeAbi, gen_gcs) == 484);
const _: () = assert!(std::mem::offset_of!(NativeAbi, max_gen_gcs) == 486);
const _: () = assert!(std::mem::offset_of!(NativeAbi, self_pid) == 0);
const _: () = assert!(std::mem::offset_of!(NativeAbi, refc) == 8);
const _: () = assert!(std::mem::offset_of!(NativeAbi, timer) == 16);
const _: () = assert!(std::mem::offset_of!(NativeAbi, ptab_data) == 24);
const _: () = assert!(std::mem::offset_of!(ErtsPTabAlive, reg) == 8);
const _: () = assert!(std::mem::offset_of!(ErtsPTabAlive, links) == 16);
const _: () = assert!(std::mem::offset_of!(ErtsPTabAlive, lt_monitors) == 24);
const _: () = assert!(std::mem::offset_of!(ErtsPTabAlive, monitors) == 32);
const _: () = assert!(std::mem::offset_of!(NativeAbi, all_trace_flags) == 64);
const _: () = assert!(std::mem::offset_of!(NativeAbi, first_ref) == 72);
const _: () = assert!(std::mem::offset_of!(NativeAbi, htop) == 80);
const _: () = assert!(std::mem::offset_of!(NativeAbi, stop) == 88);
const _: () = assert!(std::mem::offset_of!(NativeAbi, frame_pointer) == 96);
const _: () = assert!(std::mem::offset_of!(NativeAbi, exc) == 104);
const _: () = assert!(std::mem::offset_of!(NativeAbi, fcalls) == 120);
const _: () = assert!(std::mem::offset_of!(NativeAbi, flags) == 124);
const _: () = assert!(std::mem::offset_of!(NativeAbi, rcount) == 128);
// `NativeAbi` stays `!Unpin`: a blanket impl and an `Unpin` impl of the same trait make the
// method path ambiguous, so this fails to compile if the prefix ever becomes `Unpin`.
const _: fn() = || {
    trait AmbiguousIfUnpin<A> {
        fn check() {}
    }
    impl<T: ?Sized> AmbiguousIfUnpin<()> for T {}
    impl<T: ?Sized + Unpin> AmbiguousIfUnpin<u8> for T {}
    <NativeAbi as AmbiguousIfUnpin<_>>::check();
};
const _: () = assert!(std::mem::offset_of!(NativeAbi, schedule_count) == 132);
const _: () = assert!(std::mem::offset_of!(NativeAbi, arity) == 133);
const _: () = assert!(std::mem::offset_of!(NativeAbi, heap) == 192);
const _: () = assert!(std::mem::offset_of!(NativeAbi, hend) == 200);
const _: () = assert!(std::mem::offset_of!(NativeAbi, abandoned_heap) == 208);
const _: () = assert!(std::mem::offset_of!(NativeAbi, heap_sz) == 216);
const _: () = assert!(std::mem::offset_of!(NativeAbi, i) == 248);
const _: () = assert!(std::mem::offset_of!(NativeAbi, catches) == 256);
const _: () = assert!(std::mem::offset_of!(NativeAbi, return_trace_frames) == 264);
const _: () = assert!(std::mem::offset_of!(NativeAbi, reds) == 272);
const _: () = assert!(std::mem::offset_of!(NativeAbi, ftrace) == 288);
const _: () = assert!(std::mem::offset_of!(NativeAbi, uniq) == 304);
const _: () = assert!(std::mem::offset_of!(NativeAbi, u) == 440);
const _: () = assert!(std::mem::offset_of!(NativeAbi, current) == 464);
const _: () = assert!(std::mem::offset_of!(NativeAbi, static_flags) == 480);
const _: () = assert!(std::mem::offset_of!(NativeAbi, high_water) == 488);
const _: () = assert!(std::mem::offset_of!(NativeAbi, old_hend) == 496);
const _: () = assert!(std::mem::offset_of!(NativeAbi, old_htop) == 504);
const _: () = assert!(std::mem::offset_of!(NativeAbi, old_heap) == 512);
const _: () = assert!(std::mem::offset_of!(NativeAbi, max_arg_reg) == 134);
const _: () = assert!(std::mem::offset_of!(NativeAbi, arg_reg) == 136);
const _: () = assert!(std::mem::offset_of!(NativeAbi, def_arg_reg) == 144);
const _: () = assert!(std::mem::offset_of!(NativeAbi, max_heap_size) == 240);
const _: () = assert!(std::mem::offset_of!(NativeAbi, sig_qs) == 312);
const _: () = assert!(std::mem::offset_of!(ErtsSignalPrivQueues, save) == 16);
const _: () = assert!(std::mem::size_of::<ErtsSignalPrivQueues>() == 88);
const _: () = assert!(std::mem::offset_of!(NativeAbi, off_heap) == 520);
const _: () = assert!(std::mem::offset_of!(ErlOffHeap, overhead) == 8);
const _: () = assert!(std::mem::offset_of!(NativeAbi, mbuf) == 544);
const _: () = assert!(std::mem::offset_of!(NativeAbi, msg_frag) == 560);
const _: () = assert!(std::mem::offset_of!(NativeAbi, mbuf_sz) == 568);
const _: () = assert!(std::mem::offset_of!(NativeAbi, bin_vheap_sz) == 584);
const _: () = assert!(std::mem::offset_of!(NativeAbi, live_hf_end) == 552);
const _: () = assert!(std::mem::offset_of!(NativeAbi, seq_trace_clock) == 416);
const _: () = assert!(std::mem::offset_of!(NativeAbi, seq_trace_lastcnt) == 424);
const _: () = assert!(std::mem::offset_of!(NativeAbi, seq_trace_token) == 432);
const _: () = assert!(std::mem::offset_of!(NativeAbi, next) == 296);
const _: () = assert!(std::mem::offset_of!(NativeAbi, sys_task_qs) == 608);
const _: () = assert!(std::mem::offset_of!(NativeAbi, state) == 624);
const _: () = assert!(std::mem::offset_of!(NativeAbi, xstate) == 628);
const _: () = assert!(std::mem::offset_of!(NativeAbi, sig_inq_contention_counter) == 632);
const _: () = assert!(std::mem::offset_of!(NativeAbi, sig_inq) == 640);
const _: () = assert!(std::mem::offset_of!(NativeAbi, sig_inq_buffers) == 680);
const _: () = assert!(std::mem::offset_of!(NativeAbi, trace_msg_q) == 688);
const _: () = assert!(std::mem::offset_of!(NativeAbi, lock) == 696);
const _: () = assert!(std::mem::offset_of!(NativeAbi, run_queue) == 752);
const _: () = assert!(std::mem::offset_of!(NativeAbi, dictionary) == 408);
const _: () = assert!(std::mem::offset_of!(NativeAbi, psd) == 576);
const _: () = assert!(std::mem::offset_of!(NativeAbi, scheduler_data) == 744);
const _: () = assert!(pflags::F_DISABLE_GC == 0x800 && pflags::F_FORCE_GC == 0x400);
const _: () = assert!(pflags::F_DELAY_GC == 0x2000 && pflags::F_TRAP_EXIT == 0x40_0000);

/// A process heap with an upward bump pointer and a downward stack pointer.
#[repr(C)]
pub struct ProcessHeap {
    /// The fixed native ABI fields share storage with this heap's cursors.
    pub abi: NativeAbi,
}

/// `ERTS_INVALID_HFRAG_PTR` (erl_gc.h) as the address the marks hold.
const INVALID_HFRAG: usize = crate::raw::heap_frag::INVALID_HFRAG_PTR;

/// HAlloc space validated for a fixed heap object plus words reserved for following stores.
pub struct HAllocReservation<'a> {
    pub(crate) heap: &'a mut ProcessHeap,
    pub(crate) used_words: usize,
}

impl<'a> HAllocReservation<'a> {
    /// Advance HTOP by the object size after the caller's single HeapWordsLeft check.
    // Port of `HeapOnlyAlloc` in erts/emulator/beam/erl_vm.h:195-210, OTP-29.1.1.
    #[inline(always)]
    pub fn allocate(self) -> *mut u64 {
        self.allocate_with_heap().0
    }

    /// Advance HTOP and return the same process heap for ProcBin linking.
    #[inline(always)]
    pub fn allocate_with_heap(self) -> (*mut u64, &'a mut ProcessHeap) {
        (
            crate::raw::heap_only_alloc(&mut self.heap.abi.htop, self.used_words),
            self.heap,
        )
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

#[cfg(target_arch = "x86_64")]
static ERTS_FRAME_LAYOUT: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(ErtsFrameLayout::Ra as u8);

#[cfg(target_arch = "x86_64")]
static ERTS_REDZONE_BYTES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(S_REDZONE * 8);

/// Returns the active Erlang stack frame layout (`erts_frame_layout`).
// Port of erts/emulator/beam/erl_vm.h:80-86, OTP-29.1.1.
#[inline(always)]
pub fn erts_frame_layout() -> ErtsFrameLayout {
    #[cfg(target_arch = "x86_64")]
    {
        match ERTS_FRAME_LAYOUT.load(std::sync::atomic::Ordering::Relaxed) {
            0 => ErtsFrameLayout::Ra,
            _ => ErtsFrameLayout::FpRa,
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        ErtsFrameLayout::Ra
    }
}

/// Sets the active Erlang stack frame layout (`erts_frame_layout`) during `beamasm_init`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:276-289 (beamasm_init), OTP-29.1.1.
pub fn set_erts_frame_layout(layout: ErtsFrameLayout) {
    #[cfg(target_arch = "x86_64")]
    {
        ERTS_FRAME_LAYOUT.store(layout as u8, std::sync::atomic::Ordering::Relaxed);
        let redzone_bytes = match layout {
            ErtsFrameLayout::Ra => S_REDZONE * 8,
            ErtsFrameLayout::FpRa => (S_REDZONE * 2) * 8,
        };
        ERTS_REDZONE_BYTES.store(redzone_bytes, std::sync::atomic::Ordering::Relaxed);
    }
    #[cfg(not(target_arch = "x86_64"))]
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
    #[cfg(target_arch = "x86_64")]
    {
        ERTS_REDZONE_BYTES.load(std::sync::atomic::Ordering::Relaxed)
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        S_REDZONE * 8
    }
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
/// Off-heap owners of temporary inline storage (`ErlOffHeap`).
// Port of erts/emulator/beam/erl_message.h (`ErlOffHeap`), OTP-29.1.1.
#[repr(transparent)]
#[derive(Default)]
pub(crate) struct OffHeapLists(pub(crate) ErlOffHeap);

const _: () = assert!(std::mem::size_of::<OffHeapLists>() == std::mem::size_of::<ErlOffHeap>());

impl Drop for OffHeapLists {
    fn drop(&mut self) {
        crate::gc::release_off_heap_chain(self.0.first);
    }
}

impl ProcessHeap {
    /// Release process-owned heap storage after the exit phases have finished.
    // Port of erts/emulator/beam/erl_gc.c:2101-2148 (erts_deallocate_young_generation) and
    // erl_process.c:13394-13482 (delete_process), OTP-29.1.1.
    pub fn clear_for_exit(&mut self) {
        crate::raw::clear_for_exit(self);
    }

    /// Visit the used heap-fragment areas of the saved messages (`p->msg_frag`) until `visit`
    /// returns `true`; whether it did.
    // Port of erts/emulator/beam/beam_bif_load.c (erts_check_copy_literals_gc_need: the
    // `p->msg_frag` walk), OTP-29.1.1.
    pub fn for_each_saved_message_fragment(&self, visit: impl FnMut(&[u64]) -> bool) -> bool {
        crate::message::saved_message_fragments(self.abi.msg_frag, visit)
    }

    /// Byte offset of `c_p->mbuf` in the heap, which starts `c_p`.
    // Port of erts/emulator/beam/erl_process.h (`mbuf`), OTP-29.1.1.
    pub const MBUF_OFFSET: usize =
        std::mem::offset_of!(ProcessHeap, abi) + std::mem::offset_of!(NativeAbi, mbuf);
    /// Byte offset of `c_p->mbuf_sz` in the heap, for the native GC-desired test.
    // Port of erts/emulator/beam/erl_gc.h:132-139 (ERTS_IS_GC_DESIRED), OTP-29.1.1.
    pub const MBUF_SZ_OFFSET: usize =
        std::mem::offset_of!(ProcessHeap, abi) + std::mem::offset_of!(NativeAbi, mbuf_sz);
    /// Byte offset of the process off-heap overhead field.
    pub const OFF_HEAP_OVERHEAD_OFFSET: usize = std::mem::offset_of!(ProcessHeap, abi)
        + std::mem::offset_of!(NativeAbi, off_heap)
        + std::mem::offset_of!(ErlOffHeap, overhead);
    /// Byte offset of `bin_vheap_sz` in the heap, which starts `c_p`.
    pub const BIN_VHEAP_SIZE_OFFSET: usize =
        std::mem::offset_of!(ProcessHeap, abi) + std::mem::offset_of!(NativeAbi, bin_vheap_sz);
    /// Byte offset of `c_p->common.id` in the heap, which starts `c_p`.
    pub const COMMON_ID_OFFSET: usize =
        std::mem::offset_of!(ProcessHeap, abi) + std::mem::offset_of!(NativeAbi, self_pid);
    /// Byte offset of `c_p->state` in the heap, which starts `c_p`.
    pub const STATE_OFFSET: usize =
        std::mem::offset_of!(ProcessHeap, abi) + std::mem::offset_of!(NativeAbi, state);
    /// Byte offset of `c_p->def_arg_reg[5]` in the heap, which starts `c_p`.
    pub const DEF_ARG_REG5_OFFSET: usize = std::mem::offset_of!(ProcessHeap, abi)
        + std::mem::offset_of!(NativeAbi, def_arg_reg)
        + 5 * std::mem::size_of::<Term>();
    /// Byte offset of `c_p->sig_qs.save` in the heap, which starts `c_p`.
    pub const SIGQ_SAVE_OFFSET: usize = std::mem::offset_of!(ProcessHeap, abi)
        + std::mem::offset_of!(NativeAbi, sig_qs)
        + std::mem::offset_of!(ErtsSignalPrivQueues, save);

    /// Byte offset of `c_p->flags` ([`pflags`]) in the heap, which starts `c_p`.
    pub const FLAGS_OFFSET: usize =
        std::mem::offset_of!(ProcessHeap, abi) + std::mem::offset_of!(NativeAbi, flags);

    /// `!(c_p->flags & F_DISABLE_GC)`: collection may run.
    #[inline(always)]
    pub fn gc_enabled(&self) -> bool {
        self.abi.flags & pflags::F_DISABLE_GC == 0
    }

    /// Clear (`true`) or set (`false`) `F_DISABLE_GC`.
    #[inline(always)]
    pub fn set_gc_enabled(&mut self, enabled: bool) {
        self.set_flag(pflags::F_DISABLE_GC, !enabled);
    }

    /// `c_p->flags & F_FORCE_GC`: the next collection opportunity collects.
    #[inline(always)]
    pub fn force_gc(&self) -> bool {
        self.abi.flags & pflags::F_FORCE_GC != 0
    }

    /// Set or clear `F_FORCE_GC`.
    #[inline(always)]
    pub fn set_force_gc(&mut self, on: bool) {
        self.set_flag(pflags::F_FORCE_GC, on);
    }

    /// Set or clear one `F_*` bit of `c_p->flags`.
    #[inline(always)]
    pub fn set_flag(&mut self, flag: u32, on: bool) {
        if on {
            self.abi.flags |= flag;
        } else {
            self.abi.flags &= !flag;
        }
    }

    /// Whether `flag` (an `F_*` bit) is set in `c_p->flags`.
    #[inline(always)]
    pub fn has_flag(&self, flag: u32) -> bool {
        self.abi.flags & flag != 0
    }

    /// Create a heap with 64 words, including stack space.
    pub fn new() -> Self {
        Self::with_words(64)
    }
    /// Create a heap of the specified word capacity.
    pub fn with_words(words: usize) -> Self {
        let mut heap = Self::empty_fields();
        let base = crate::raw::heap_words::heap_alloc(ErtsAlcType::HEAP, words);
        heap.set_young_heap(base, words);
        heap.abi.htop = base;
        heap.abi.stop = heap.abi.hend;
        heap.abi.high_water = base;
        heap
    }

    /// The young heap of a process erl_create_process is building: `words` heap words, the
    /// minimum heap size the spawn options settled (already a heap-size table entry), and the
    /// native ABI fields of a process that has not run yet.
    // Port of erts/emulator/beam/erl_process.c (erl_create_process: the heap fields of the
    // allocated Process are set in place), OTP-29.1.1. Inlined so the caller's write into the
    // process block constructs the value there.
    #[inline(always)]
    pub fn spawned_at(
        words: usize,
        min_heap_size: usize,
        min_vheap_size: u64,
        fcalls: i32,
        arity: u8,
    ) -> Self {
        // The block is allocated before the value is built: with no call between the field
        // initializers and the caller's write, the fields are stored in the process block
        // directly, as erl_create_process sets them on the allocated Process.
        let base = crate::raw::heap_words::heap_alloc(ErtsAlcType::HEAP, words);
        Self {
            abi: NativeAbi {
                htop: base,
                stop: base.wrapping_add(words),
                heap: base,
                hend: base.wrapping_add(words),
                heap_sz: words,
                high_water: base,
                fcalls,
                arity,
                // erl_process.c:12562 (erl_create_process), OTP-29.1.1.
                min_heap_size,
                min_vheap_size,
                // erl_process.c:12606 (`p->bin_vheap_sz = p->min_vheap_size`).
                bin_vheap_sz: min_vheap_size,
                // erl_process.c:12563/12569 (`p->min_vheap_size`, the spawn option or
                // BIN_VH_MIN_SIZE, normalized when parsed) and :12607 (`p->bin_old_vheap_sz`).
                bin_old_vheap_sz: min_vheap_size,
                ..NativeAbi::default()
            },
        }
    }

    /// The fields of a heap that owns no block, for the constructors.
    #[inline(always)]
    fn empty_fields() -> Self {
        Self {
            abi: NativeAbi::default(),
        }
    }

    /// The heap fields of the invalid-PID process in a NIF message environment.
    // Port of erts/emulator/beam/erl_nif.c (setup_nif_env), OTP-29.1.1.
    pub fn nif_phony_process() -> std::mem::ManuallyDrop<Self> {
        static PHONY_HEAP: [u64; 32] = [0; 32];
        let start = PHONY_HEAP.as_ptr().cast_mut();
        let end = start.wrapping_add(s_redzone());
        let mut process = Self::empty_fields();
        process.abi.self_pid = crate::ptab::INVALID_PID.tagged_word();
        process.abi.heap = start;
        process.abi.htop = start;
        process.abi.hend = end;
        process.abi.stop = end;
        std::mem::ManuallyDrop::new(process)
    }

    /// The heap fields of a process `erts_init_empty_process` sets up: no heap block
    /// (`p->heap = NULL`), so HAlloc builds in heap fragments.
    // Port of erts/emulator/beam/erl_process.c:13205 (erts_init_empty_process), OTP-29.1.1.
    pub fn empty_process() -> Self {
        Self::empty_fields()
    }

    /// Free the off-heap objects and heap fragments of an empty process.
    // Port of erts/emulator/beam/erl_process.c:13373 (erts_cleanup_empty_process:
    // erts_cleanup_offheap_list of `off_heap.first` and `wrt_bins`, free_message_buffer of
    // `mbuf`), OTP-29.1.1.
    pub fn erts_cleanup_empty_process(&mut self) {
        crate::gc::release_off_heap_chain(self.abi.off_heap.first);
        self.abi.off_heap = ErlOffHeap::default();
        crate::gc::release_off_heap_chain(std::mem::take(&mut self.abi.wrt_bins));
        drop(self.abi.mbuf.take());
        self.abi.mbuf_sz = 0;
    }

    /// Whether an empty process holds heap fragments or off-heap objects
    /// (`p->mbuf || p->off_heap.first`).
    // Port of erts/emulator/beam/erl_db_util.c (cleanup_match_pseudo_process), OTP-29.1.1.
    pub fn has_mbuf_or_off_heap(&self) -> bool {
        !self.abi.mbuf.is_empty() || self.abi.off_heap.first != 0
    }

    /// Free an independent NIF environment's off-heap objects and fragments.
    // Port of erts/emulator/beam/erl_nif.c (enif_clear_env), OTP-29.1.1.
    pub fn clear_nif_message_heap(&mut self) {
        crate::gc::release_off_heap_chain(self.abi.off_heap.first);
        self.abi.off_heap = ErlOffHeap::default();
        crate::gc::release_off_heap_chain(std::mem::take(&mut self.abi.wrt_bins));
        drop(self.abi.mbuf.take());
        self.abi.mbuf_sz = 0;
    }

    /// Empty cached heap state of an initialized dirty shadow process.
    // Port of erts/emulator/beam/erl_process.c (erts_init_empty_process), OTP-29.1.1.
    pub fn empty_dirty_shadow() -> Self {
        let mut shadow = Self::empty_fields();
        shadow.abi.static_flags = ERTS_STC_FLG_SHADOW_PROC;
        shadow
    }

    /// Copy the heap cursors and backing-block references cached by `c_p` into its shadow.
    // Port of erts/emulator/beam/erl_nfunc_sched.h (erts_cache_dirty_shadow_proc), OTP-29.1.1.
    pub fn dirty_shadow_view(&self) -> Self {
        let mut shadow = Self::empty_dirty_shadow();
        shadow.abi.self_pid = self.abi.self_pid;
        shadow.cache_dirty_shadow(self);
        shadow
    }

    /// Refresh the shadow's heap state after its fragments have moved to the real process.
    // Port of erts/emulator/beam/erl_nfunc_sched.h:249-273 (erts_cache_dirty_shadow_proc),
    // OTP-29.1.1.
    pub fn cache_dirty_shadow(&mut self, process: &Self) {
        self.abi.htop = process.abi.htop;
        self.abi.stop = process.abi.stop;
        self.abi.heap = process.abi.heap;
        self.abi.hend = process.abi.hend;
        self.abi.abandoned_heap = process.abi.abandoned_heap;
        self.abi.heap_sz = process.abi.heap_sz;
        self.abi.high_water = process.abi.high_water;
        self.abi.old_heap = process.abi.old_heap;
        self.abi.old_htop = process.abi.old_htop;
        self.abi.old_hend = process.abi.old_hend;
    }

    /// Record the allocation state a failing builder can roll back to.
    // Port of erts/emulator/beam/erl_message.c (erts_factory_proc_init / erts_factory_proc_prealloc_init:
    // `original_htop`, `off_heap_saved`, `heap_frags_saved`, `heap_frags_saved_used`), OTP-29.1.1.
    pub fn factory_mark(&mut self) -> HeapFactoryMark {
        let saved = self.abi.mbuf.head();
        HeapFactoryMark {
            htop: self.htop_index(),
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
                let next = load((prev as *const u64).wrapping_add(2)) as usize;
                if next == mark.off_heap_first {
                    break;
                }
                prev = next;
            }
            store((prev as *mut u64).wrapping_add(2), 0);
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

    /// Reserve contiguous words for a process object.
    pub fn alloc(&mut self, words: usize) -> Option<*mut Term> {
        <Self as HeapAlloc>::alloc(self, words).map(|ptr| ptr.cast::<Term>())
    }
    /// Number of words consumed by heap objects.
    pub fn used_words(&self) -> usize {
        self.htop_index()
    }
    /// Write one allocated raw word for the `erts_debug:inconsistent_heap` test hook.
    ///
    /// This debug-only API deliberately permits invalid term headers and sentinels.
    pub fn debug_write_heap_word(&mut self, index: usize, word: u64) -> bool {
        if index >= self.htop_index() {
            return false;
        }
        store(self.abi.heap.wrapping_add(index), word);
        true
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
        let required = used_words.wrapping_add(extra_words);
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
        let required_bytes = used_words
            .wrapping_add(extra_words)
            .wrapping_mul(std::mem::size_of::<u64>());
        let top = self.abi.htop as usize;
        if self.heap_limit_addr().wrapping_sub(top) < required_bytes {
            None
        } else {
            Some(HAllocReservation {
                heap: self,
                used_words,
            })
        }
    }

    /// Link a freshly built append binary to the process writable-bin chain.
    // Port of `build_writable_bitstring` in erts/emulator/beam/erl_bits.c:1675-1700, OTP-29.1.1.
    #[inline(always)]
    pub fn link_writable_append_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        overhead_words: u64,
        owner: arinsal_alloc::raw::OwnedBinaryRef,
    ) {
        crate::raw::store(bin_ref.wrapping_add(2) as usize, self.abi.wrt_bins as u64);
        self.abi.wrt_bins = bin_ref as usize;
        self.abi.off_heap.overhead = self.abi.off_heap.overhead.wrapping_add(overhead_words);
        owner.transfer_to_bin_ref(bin_ref);
    }
    /// Allocate on the young heap only when `HAlloc` stays below `HEAP_LIMIT`.
    ///
    /// Port of `HAlloc` / `HAllocX` in erts/emulator/beam/erl_vm.h:154-162, OTP-29.1.1:
    /// `!HEAP_START(p) || HeapWordsLeft(p) < sz` then `erts_heap_alloc`, else bump `HEAP_TOP`.
    /// Never fails: the slow path is a heap fragment, as erts.
    #[inline(always)]
    pub fn alloc_halloc(&mut self, words: usize) -> *mut u64 {
        self.alloc_halloc_with_extra(words, 0)
    }
    /// `HRelease(p, endp, ptr)`: give back `ptr..endp`, the unused tail of the newest `HAlloc`.
    ///
    /// A block with a later allocation after it is not the newest one: its builder writes a
    /// filler instead ([`release_halloc_tail`]).
    // Port of erts/emulator/beam/erl_vm.h:164-173 (HRelease), OTP-29.1.1.
    #[inline(always)]
    pub fn hrelease(&mut self, endp: *mut u64, ptr: *mut u64) {
        if ptr == endp {
        } else if self.abi.heap <= ptr && ptr < self.abi.htop {
            debug_assert_eq!(self.abi.htop, endp);
            self.abi.htop = ptr;
        } else {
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
    /// Build a two-element tuple with the process-heap `HAlloc(3)` path.
    ///
    /// Port of `HAlloc` in erts/emulator/beam/erl_vm.h and `TUPLE2` in
    /// erts/emulator/beam/erl_term.h, OTP-29.1.1.
    #[inline(always)]
    pub fn halloc_tuple2(&mut self, first: Term, second: Term) -> Term {
        let hp = self.alloc_halloc(3);
        store(hp, (2 << 6) | ARITY);
        store(hp.wrapping_add(1), first.bits());
        store(hp.wrapping_add(2), second.bits());
        Term::from_ptr(hp, 2)
    }
    /// Port `append_element_2`'s one allocation and forward element copy.
    // Port of erts/emulator/beam/bif.c:3083-3108 (append_element_2), OTP-29.1.1.
    pub fn append_element(&mut self, source: crate::raw::Tuple<'_>, value: Term) -> Term {
        let arity = source.arity();
        let words = arity + 2;
        let hp = self.alloc_halloc(words);
        store(hp, (((arity + 1) as u64) << 6) | ARITY);
        for (index, element) in source.elements().enumerate() {
            store(hp.wrapping_add(index + 1), element.bits());
        }
        store(hp.wrapping_add(words - 1), value.bits());
        Term::from_ptr(hp, 2)
    }

    /// Port `delete_element_2`'s one allocation and forward copy around the removed element.
    // Port of erts/emulator/beam/bif.c:3144-3180 (delete_element_2), OTP-29.1.1.
    pub fn delete_element(&mut self, source: crate::raw::Tuple<'_>, index: usize) -> Term {
        let arity = source.arity();
        if arity == 1 {
            return crate::global_empty_tuple();
        }
        let words = arity;
        let hp = self.alloc_halloc(words);
        store(hp, (((arity - 1) as u64) << 6) | ARITY);
        let mut elements = source.elements();
        let mut dst = 1;
        for _ in 1..index {
            store(hp.wrapping_add(dst), elements.next().unwrap().bits());
            dst += 1;
        }
        let _removed = elements.next().unwrap();
        for element in elements {
            store(hp.wrapping_add(dst), element.bits());
            dst += 1;
        }
        Term::from_ptr(hp, 2)
    }

    /// Port `insert_element_3`'s one allocation and two forward copy loops.
    // Port of erts/emulator/beam/bif.c:3110-3141 (insert_element_3), OTP-29.1.1.
    pub fn insert_element(
        &mut self,
        source: crate::raw::Tuple<'_>,
        index: usize,
        value: Term,
    ) -> Term {
        let arity = source.arity();
        let words = arity + 2;
        let hp = self.alloc_halloc(words);
        store(hp, (((arity + 1) as u64) << 6) | ARITY);
        let slot = index - 1;
        let mut elements = source.elements();
        let mut dst = 1;
        for _ in 0..slot {
            store(hp.wrapping_add(dst), elements.next().unwrap().bits());
            dst += 1;
        }
        store(hp.wrapping_add(dst), value.bits());
        dst += 1;
        for element in elements {
            store(hp.wrapping_add(dst), element.bits());
            dst += 1;
        }
        Term::from_ptr(hp, 2)
    }

    /// Port `make_tuple_2`'s allocation and initialization loop after size validation.
    // Port of erts/emulator/beam/bif.c:3006-3024 (make_tuple_2), OTP-29.1.1.
    pub fn make_tuple(&mut self, len: usize, initial: Term) -> Term {
        if len == 0 {
            return crate::global_empty_tuple();
        }
        let words = len + 1;
        let hp = self.alloc_halloc(words);
        store(hp, ((len as u64) << 6) | ARITY);
        for at in 0..len {
            store(hp.wrapping_add(at + 1), initial.bits());
        }
        Term::from_ptr(hp, 2)
    }

    /// Port `make_tuple_3`'s allocation, initialization, and update-list traversal order.
    // Port of erts/emulator/beam/bif.c:3027-3077 (make_tuple_3), OTP-29.1.1.
    pub fn make_tuple_with_list(
        &mut self,
        len: usize,
        initial: Term,
        mut list: Term,
    ) -> Result<Term, TermError> {
        let tuple = if len == 0 {
            crate::global_empty_tuple()
        } else {
            let words = len + 1;
            let hp = self.alloc_halloc(words);
            store(hp, ((len as u64) << 6) | ARITY);
            for at in 0..len {
                store(hp.wrapping_add(at + 1), initial.bits());
            }
            Term::from_ptr(hp, 2)
        };
        let tuple_ptr = (tuple.bits().wrapping_sub(2)) as *mut u64;
        while let Ok(cons) = crate::raw::Cons::try_from(list) {
            list = cons.tail();
            let entry = crate::raw::Tuple::try_from(cons.head())
                .ok()
                .filter(|entry| entry.arity() == 2)
                .ok_or(TermError::BadArg)?;
            let index = entry
                .get(0)
                .and_then(Term::as_small)
                .and_then(|index| usize::try_from(index).ok())
                .and_then(|index| index.checked_sub(1))
                .filter(|index| *index < len)
                .ok_or(TermError::BadArg)?;
            let value = entry.get(1).ok_or(TermError::BadArg)?;
            store(tuple_ptr.wrapping_add(index + 1), value.bits());
        }
        if list != Term::NIL {
            return Err(TermError::BadArg);
        }
        Ok(tuple)
    }

    /// Return the current heap top and stack boundary for a VM-local bump cursor.
    /// The pointers remain valid until this heap collects or grows.
    pub fn heap_cursor(&self) -> (*mut u64, *mut u64) {
        (self.abi.htop, self.abi.stop)
    }
    /// `HEAP_LIMIT(p)`: the address `HAlloc` may fill the young heap up to.
    // Port of erts/emulator/beam/erl_process.h:990-998 (HEAP_LIMIT), OTP-29.1.1.
    #[inline(always)]
    pub fn heap_limit(&self) -> *mut u64 {
        self.abi.heap.wrapping_add(self.heap_limit_words())
    }
    /// `MBUF(p)` as `(fragment, mem, used_size, alloc_size)`, or `None` without heap fragments.
    // Port of erts/emulator/beam/erl_process.h (MBUF), OTP-29.1.1.
    #[inline(always)]
    pub fn mbuf_head(&self) -> Option<(*mut crate::message::HeapFragment, *mut u64, usize, usize)> {
        let bp = self.abi.mbuf.head()?;
        Some((bp.as_ptr(), bp.mem(), bp.used_size(), bp.alloc_size()))
    }
    /// Set `MBUF(p)->used_size` and move `p->mbuf_sz` by the same amount.
    // Port of erts/emulator/beam/erl_nif.c:573-590 (flush_env, the heap fragment arm),
    // OTP-29.1.1.
    #[inline(always)]
    pub fn set_mbuf_head_used(&mut self, used: usize) {
        let bp = self
            .abi
            .mbuf
            .head()
            .expect("flush_env with a heap fragment");
        debug_assert!(used <= bp.alloc_size());
        self.abi.mbuf_sz = (self.abi.mbuf_sz + used).wrapping_sub(bp.used_size());
        bp.set_used_size(used);
    }
    /// Return the start and end of the young heap allocation.
    pub fn heap_bounds(&self) -> (*mut u64, *mut u64) {
        (self.abi.heap, self.abi.hend)
    }
    /// Publish an allocated young generation in `Process` after allocation or resizing.
    pub(crate) fn set_young_heap(&mut self, base: *mut u64, words: usize) {
        self.abi.heap = base;
        self.abi.hend = base.wrapping_add(words);
        self.abi.heap_sz = words;
    }

    /// Detach the old generation when a major collection or process exit will free it.
    pub(crate) fn take_old_heap(&mut self) -> *mut u64 {
        self.abi.old_htop = std::ptr::null_mut();
        self.abi.old_hend = std::ptr::null_mut();
        std::mem::replace(&mut self.abi.old_heap, std::ptr::null_mut())
    }
    /// Mature boundary as an index in the current young heap.
    pub(crate) fn high_water_index(&self) -> usize {
        (self.abi.high_water as usize).wrapping_sub(self.abi.heap as usize) >> 3
    }
    /// Set the mature boundary after collection.
    pub(crate) fn set_high_water_index(&mut self, index: usize) {
        self.abi.high_water = self.abi.heap.wrapping_add(index);
    }
    /// Return the address of the young-heap high-water boundary.
    pub fn high_water_ptr(&self) -> *mut u64 {
        self.abi.high_water
    }
    /// Commit a VM-local cursor before collection or another heap allocator runs.
    pub fn set_heap_top(&mut self, top: *mut u64) {
        let base = self.abi.heap as usize;
        let address = top as usize;
        // The cursor is the BIF's own bump of the native HTOP (erts stores `HEAP_TOP` unchecked),
        // so the range test is a debug check, not a release cost on every light BIF.
        debug_assert!(
            address >= base && address <= base + self.stop_index() * 8,
            "heap top={address:#x} base={base:#x} stop={:#x} end={:#x}",
            base + self.stop_index() * 8,
            self.abi.hend as usize,
        );
        debug_assert_eq!((address - base) % 8, 0);
        self.set_htop_index((address - base) / 8);
    }
    /// The young heap top as a word index from the heap base.
    #[inline(always)]
    pub(crate) fn htop_index(&self) -> usize {
        (self.abi.htop as usize).wrapping_sub(self.abi.heap as usize) >> 3
    }
    /// Sets the young heap top from a word index.
    #[inline(always)]
    pub(crate) fn set_htop_index(&mut self, index: usize) {
        self.abi.htop = self.abi.heap.wrapping_add(index);
    }
    /// The stack pointer as a word index from the heap base.
    #[inline(always)]
    pub(crate) fn stop_index(&self) -> usize {
        (self.abi.stop as usize).wrapping_sub(self.abi.heap as usize) >> 3
    }
    /// Sets the stack pointer from a word index.
    #[inline(always)]
    pub(crate) fn set_stop_index(&mut self, index: usize) {
        self.abi.stop = self.abi.heap.wrapping_add(index);
    }
    /// The young heap top as an address, `c_p->htop`.
    #[inline(always)]
    pub fn heap_top_addr(&self) -> usize {
        self.abi.htop as usize
    }
    /// Young heap top as a word index.
    #[inline]
    pub fn heap_top_index(&self) -> usize {
        self.htop_index()
    }
    /// Stack pointer as a word index.
    #[inline]
    pub fn stack_index(&self) -> usize {
        self.stop_index()
    }
    /// Capacity of the heap fragments in words (`mbuf_sz`), as [`ProcessHeap::gc_desired`]
    /// compares it.
    #[inline]
    pub fn mbuf_size(&self) -> usize {
        self.abi.mbuf_sz
    }
    /// Address of the word at `index` in the young heap block.
    #[inline]
    pub fn word_address(&self, index: usize) -> *mut u64 {
        self.abi.heap.wrapping_add(index)
    }
    /// Commit the native Erlang stack pointer before collection or interpretation.
    pub fn set_stack_pointer(&mut self, stop: *mut u64) {
        let base = self.abi.heap as usize;
        let address = stop as usize;
        assert!(address >= base && address <= self.abi.hend as usize);
        assert_eq!((address - base) % 8, 0);
        let index = (address - base) / 8;
        assert!(index >= self.htop_index());
        self.set_stop_index(index);
    }
    /// Reserve stack words from the high end.
    pub fn reserve_stack(&mut self, words: usize) -> bool {
        if words > self.free_words() {
            return false;
        }
        self.set_stop_index(self.stop_index() - (words));
        true
    }
    /// Start of `erts_nif_call_function` for a process: the heap fragments and the off-heap
    /// list the call allocates are separate from the process's own.
    // Port of erts/emulator/beam/erl_nif.c:5440-5452 (erts_nif_call_function, `p != NULL`),
    // OTP-29.1.1: `orig_hf = MBUF(p); orig_oh = MSO(p); orig_htop = HEAP_TOP(p);
    // MBUF(p) = NULL; clear_offheap(&MSO(p));`.
    pub fn begin_nif_call(&mut self) -> NifCallSaved {
        NifCallSaved {
            mbuf: self.abi.mbuf.take(),
            off_heap: std::mem::take(&mut self.abi.off_heap),
            htop: self.abi.htop,
        }
    }

    /// End of `erts_nif_call_function`: free what the call allocated and restore the saved
    /// process state. `p->mbuf_sz` keeps the words the call allocated (nothing in erts
    /// subtracts them), so `MBUF_SIZE(p)` stays an upper bound of the fragment sizes.
    // Port of erts/emulator/beam/erl_nif.c:5460-5473 (erts_nif_call_function, `p != NULL`),
    // OTP-29.1.1: `erts_cleanup_offheap(&MSO(p)); free_message_buffer(MBUF(p));
    // MBUF(p) = orig_hf; MSO(p) = orig_oh; HEAP_TOP(p) = orig_htop;`.
    pub fn end_nif_call(&mut self, saved: NifCallSaved) {
        crate::gc::release_off_heap_chain(self.abi.off_heap.first);
        drop(std::mem::replace(&mut self.abi.mbuf, saved.mbuf));
        self.abi.off_heap = saved.off_heap;
        self.abi.htop = saved.htop;
    }
    /// Allocate a side fragment when a BIF cannot collect at this point.
    pub fn heap_fragment(&mut self, words: usize) -> *mut u64 {
        self.heap_fragment_with_extra(words, 0)
    }

    /// The heap fragments of `c_p->mbuf`, newest first, as `(mem, used_size)`.
    #[inline]
    pub(crate) fn mbufs(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.abi
            .mbuf
            .iter()
            .map(|bp| (bp.mem() as usize, bp.used_size()))
    }

    /// Every area of young objects outside the young heap block, as `(start address, used
    /// words)`: the `mbuf` fragments and the abandoned heap.
    pub(crate) fn heap_frag_areas(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.mbufs()
            .chain(self.abandoned_heap().map(|heap| (heap.start, heap.used)))
    }

    /// Whether `address` lies in the used words of a heap fragment area
    /// ([`ProcessHeap::heap_frag_areas`]).
    pub(crate) fn in_heap_frag_area(&self, address: usize) -> bool {
        self.heap_frag_areas()
            .any(|(start, used)| address >= start && address < start.saturating_add(used * 8))
    }

    /// Link a standalone message buffer to this process's `mbuf`.
    // Port of erts/emulator/beam/erl_message.c:563 (erts_link_mbuf_to_proc), OTP-29.1.1.
    pub fn link_message_buffer(&mut self, mut fragment: crate::message::NodeFragment) {
        let last = fragment.fragment_mut().save_fragment_chain(self);
        self.abi.mbuf.prepend_with_tail(fragment.into_mbuf(), last);
    }

    /// Flush the heap a dirty job built directly into this process's free heap window.
    // Port of erts/emulator/beam/erl_nfunc_sched.h (erts_flush_dirty_shadow_proc), OTP-29.1.1.
    pub fn flush_dirty_shadow(&mut self, source: &mut ProcessHeap) {
        debug_assert!(source.abi.static_flags & ERTS_STC_FLG_SHADOW_PROC != 0);
        debug_assert_eq!(source.abi.stop, self.abi.stop);
        debug_assert_eq!(source.abi.heap, self.abi.heap);
        debug_assert_eq!(source.abi.hend, self.abi.hend);
        debug_assert_eq!(source.abi.abandoned_heap, self.abi.abandoned_heap);
        debug_assert_eq!(source.abi.heap_sz, self.abi.heap_sz);
        debug_assert_eq!(source.abi.high_water, self.abi.high_water);
        debug_assert_eq!(source.abi.old_heap, self.abi.old_heap);
        debug_assert_eq!(source.abi.old_htop, self.abi.old_htop);
        debug_assert_eq!(source.abi.old_hend, self.abi.old_hend);
        debug_assert!(self.abi.htop <= source.abi.htop && source.abi.htop <= self.abi.stop);

        self.abi.htop = source.abi.htop;
        self.abi.mbuf.prepend(source.abi.mbuf.take());
        self.abi.mbuf_sz += source.abi.mbuf_sz;
        source.abi.mbuf_sz = 0;
        self.absorb_fragment_owners(source);
    }

    /// Words of message data held by a standalone message heap: the used part of its block
    /// and of each heap fragment.
    // Port of erts/emulator/beam/erl_message.h (erts_msg_attached_data_size), OTP-29.1.1.
    pub fn message_data_size(&self) -> usize {
        self.mbufs()
            .map(|(_, used)| used)
            .fold(self.htop_index(), usize::saturating_add)
    }

    /// Link the off-heap objects of a message fragment into this process's off-heap list
    /// and add its virtual binary heap overhead.
    // Port of erts/emulator/beam/erl_message.c:980-990 (erts_save_message_in_proc) and
    // erl_gc.c:2524 (OH_OVERHEAD in erts_copy_one_frag), OTP-29.1.1.
    pub(crate) fn absorb_fragment_owners(&mut self, source: &mut ProcessHeap) {
        self.abi.off_heap.overhead = self
            .abi
            .off_heap
            .overhead
            .saturating_add(source.abi.off_heap.overhead);
        source.abi.off_heap.overhead = 0;
        Self::prepend_bin_ref_chain(
            &mut self.abi.off_heap.first,
            std::mem::take(&mut source.abi.off_heap.first),
        );
        Self::prepend_bin_ref_chain(
            &mut self.abi.wrt_bins,
            std::mem::take(&mut source.abi.wrt_bins),
        );
        self.abi.bin_old_vheap = self
            .abi
            .bin_old_vheap
            .saturating_add(std::mem::take(&mut source.abi.bin_old_vheap));
    }

    /// Transfer one message fragment's off-heap list and its overhead.
    // Port of erts/emulator/beam/erl_message.c:980-990 (erts_save_message_in_proc), OTP-29.1.1.
    pub(crate) fn absorb_message_off_heap(&mut self, source: ErlOffHeap) {
        Self::prepend_bin_ref_chain(&mut self.abi.off_heap.first, source.first);
        self.abi.off_heap.overhead = self.abi.off_heap.overhead.saturating_add(source.overhead);
    }

    fn prepend_bin_ref_chain(head: &mut usize, prefix: usize) {
        if prefix == 0 {
            return;
        }
        let mut tail = prefix;
        loop {
            let next = load((tail as *const u64).wrapping_add(2)) as usize;
            if next == 0 {
                break;
            }
            tail = next;
        }
        store((tail as *mut u64).wrapping_add(2), *head as u64);
        *head = prefix;
    }
    /// Number of off-heap binary owners retained by this process.
    pub fn off_heap_count(&self) -> usize {
        Self::bin_ref_chain_count(self.abi.off_heap.first)
            + Self::bin_ref_chain_count(self.abi.wrt_bins)
    }

    fn bin_ref_chain_count(mut head: usize) -> usize {
        let mut count = 0;
        while head != 0 {
            count += usize::from(off_heap_node_is_bin_ref(head));
            head = load((head as *const u64).wrapping_add(2)) as usize;
        }
        count
    }

    /// Number of bytes in the process's retained non-writable binaries.
    pub fn off_heap_binary_bytes(&self) -> u64 {
        let mut bytes = 0u64;
        let mut head = self.abi.off_heap.first;
        while head != 0 {
            if off_heap_node_is_bin_ref(head) {
                let val = load((head as *const u64).wrapping_add(1));
                bytes = bytes.saturating_add(load((val as *const u64).wrapping_add(3)));
            }
            head = load((head as *const u64).wrapping_add(2)) as usize;
        }
        bytes
    }

    /// Size the process-info list of binary references or magic references.
    // Port of erts/emulator/beam/erl_bif_info.c (erts_bld_bin_list, bld_magic_ref_bin_list),
    // OTP-29.1.1.
    pub fn process_info_bin_list_words(&self, magic: bool) -> usize {
        crate::raw::process_info_bin_list(self, magic, None).0
    }

    /// Return one `(identity, byte length, refcount)` per retained binary reference.
    pub fn off_heap_binary_info(&self) -> Vec<(usize, usize, usize)> {
        let mut info = Vec::new();
        crate::raw::for_each_process_info_binary(self, false, |binary, size| {
            info.push((
                binary,
                size,
                crate::raw::process_info_binary_refcount(binary, false),
            ));
        });
        info
    }

    /// Minimum virtual binary heap capacity, in machine words.
    pub fn min_bin_vheap_size(&self) -> u64 {
        self.abi.min_vheap_size
    }

    /// Current young virtual binary heap usage, in machine words.
    pub fn bin_vheap_used(&self) -> u64 {
        self.abi.off_heap.overhead
    }

    /// Current old virtual binary heap usage, in machine words.
    pub fn bin_old_vheap_used(&self) -> u64 {
        self.abi.bin_old_vheap
    }

    /// Old virtual binary heap usage plus off-heap overhead used by `max_heap_size`.
    // Port of erts/emulator/beam/erl_gc.c:3730 (`has_reached_max_heap_size`), OTP-29.1.1.
    pub fn max_heap_off_heap_words(&self) -> u64 {
        self.abi.bin_old_vheap + self.abi.off_heap.overhead
    }

    /// Current young virtual binary heap block size, in machine words.
    pub fn bin_vheap_block_size(&self) -> u64 {
        self.abi.bin_vheap_sz
    }

    /// Current old virtual binary heap block size, in machine words.
    pub fn bin_old_vheap_block_size(&self) -> u64 {
        self.abi.bin_old_vheap_sz
    }

    /// Initialize the binary virtual heap at the process's normalized minimum.
    // Port of erts/emulator/beam/erl_process.c:12563,12606 (erl_create_process), OTP-29.1.1.
    pub fn init_bin_vheap_size(&mut self, words: u64) {
        self.abi.min_vheap_size = words;
        self.abi.bin_vheap_sz = words;
        self.abi.bin_old_vheap_sz = words;
    }

    /// Whether off-heap binary overhead has reached the young virtual heap limit.
    // Port of erts/emulator/beam/erl_gc.h:132-139 (ERTS_IS_GC_DESIRED), OTP-29.1.1.
    #[inline(always)]
    pub fn bin_vheap_gc_due(&self) -> bool {
        self.abi.off_heap.overhead > self.abi.bin_vheap_sz
    }

    /// A BIF disables collection to trap: keep its `live_hf_end` as `c_p->live_hf_end`.
    // Port of erts/emulator/beam/erl_gc.c:428-436 (erts_gc_after_bif_call_lhf: the first trap
    // with F_DISABLE_GC saves live_hf_end), OTP-29.1.1.
    pub fn save_live_frags_mark(&mut self, live_hf_end: usize) {
        if self.abi.live_hf_end == INVALID_HFRAG {
            self.abi.live_hf_end = live_hf_end;
        }
    }

    /// The `live_hf_end` `garbage_collect` works with: the argument its caller passed
    /// (`ERTS_INVALID_HFRAG_PTR` for every caller but `erts_gc_after_bif_call_lhf`), replaced
    /// by `c_p->live_hf_end` when a trapped BIF saved one. The fragments in front of it on
    /// `c_p->mbuf` are completely live.
    // Port of erts/emulator/beam/erl_gc.c:418-478 (erts_gc_after_bif_call_lhf) and
    // erl_gc.c:796-798, 935 (garbage_collect: `else if (p->live_hf_end != INVALID)` and the
    // reset at the end), OTP-29.1.1.
    pub(crate) fn gc_live_hf_end(
        &mut self,
        live_hf_end: usize,
    ) -> Option<*mut crate::raw::heap_frag::ErlHeapFragment> {
        let saved = std::mem::replace(&mut self.abi.live_hf_end, INVALID_HFRAG);
        let mark = if self.has_abandoned_heap() {
            INVALID_HFRAG
        } else if saved != INVALID_HFRAG {
            saved
        } else {
            live_hf_end
        };
        (mark != INVALID_HFRAG).then_some(mark as *mut crate::raw::heap_frag::ErlHeapFragment)
    }
}
impl Default for ProcessHeap {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ProcessHeap {
    fn drop(&mut self) {
        if self.abi.static_flags & ERTS_STC_FLG_SHADOW_PROC != 0 {
            // erl_process.c (erts_cleanup_empty_process): the real process owns the heaps.
            crate::gc::release_off_heap_chain(self.abi.off_heap.first);
            crate::gc::release_off_heap_chain(self.abi.wrt_bins);
        } else {
            self.clear_for_exit();
        }
    }
}
impl HeapAlloc for ProcessHeap {
    fn allocator_identity(&self) -> usize {
        self.abi.heap as usize
    }
    fn words_left(&self) -> Option<usize> {
        self.alloc_words_left()
    }
    // Port of erts/emulator/beam/erl_vm.h:164-173 (HRelease) and erl_process.h:1586-1598
    // (erts_heap_frag_shrink), OTP-29.1.1.
    fn release_needs_filler(&self, end: *mut u64, start: *mut u64) -> bool {
        if start == end {
            return false;
        }
        let base = self.abi.heap as usize;
        let top = base + self.htop_index() * 8;
        let address = start as usize;
        !(address >= base && address < top && end as usize == top)
    }
    // Port of erts/emulator/beam/erl_vm.h:164-173 (HRelease), OTP-29.1.1.
    #[inline(always)]
    fn release_halloc_tail(&mut self, end: *mut u64, start: *mut u64) {
        if start == end {
            return;
        }
        if end == self.abi.htop && start >= self.abi.heap && start < end {
            self.abi.htop = start;
        } else {
            release_with_filler(self, end, start);
        }
    }
    fn release(&mut self, end: *mut u64, start: *mut u64) {
        // Port of erts/emulator/beam/erl_vm.h:164-173 (HRelease): on the heap the top moves
        // back, else the newest fragment shrinks (erts_heap_frag_shrink).
        let base = self.abi.heap as usize;
        let top = base + self.htop_index() * 8;
        let address = start as usize;
        if address >= base && address < top && end as usize == top {
            self.set_htop_index((address - base) / 8);
            return;
        }
        let Some(bp) = self.abi.mbuf.head() else {
            return;
        };
        let used = bp.used_size();
        let mem = bp.mem() as usize;
        let mem_end = mem + used * 8;
        if address >= mem
            && address <= mem_end
            && end as usize == mem_end
            && (address - mem).is_multiple_of(8)
        {
            self.erts_heap_frag_shrink(start);
        }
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
        ProcessHeap::alloc_halloc(self, words)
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
    fn retain_binary(&mut self, binary: Arc<RefcBinary>) {
        drop(binary);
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
        store(bin_ref.wrapping_add(2), *head as u64);
        *head = bin_ref as usize;
        if let Some(owner) = owner {
            owner.transfer_to_bin_ref(bin_ref);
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

enum HeapChunk {
    Ordinary(Vec<UnsafeCell<u64>>),
    Literal(crate::literal::LiteralChunk),
}

impl HeapChunk {
    fn new(words: usize, literal: bool) -> Option<Self> {
        if literal {
            crate::literal::allocate_chunk(words).map(Self::Literal)
        } else {
            Some(Self::Ordinary(Vec::with_capacity(words)))
        }
    }

    fn as_ptr(&self) -> *const UnsafeCell<u64> {
        match self {
            Self::Ordinary(chunk) => chunk.as_ptr(),
            Self::Literal(chunk) => chunk.as_ptr().cast(),
        }
    }

    fn capacity(&self) -> usize {
        match self {
            Self::Ordinary(chunk) => chunk.capacity(),
            Self::Literal(chunk) => chunk.capacity(),
        }
    }

    fn initialize_until(&mut self, start: usize, end: usize) -> bool {
        match self {
            Self::Ordinary(chunk) => {
                chunk.resize_with(end, || UnsafeCell::new(0));
                true
            }
            Self::Literal(chunk) => chunk.initialize_words(start, end),
        }
    }
}

/// Growable heap whose separately allocated chunks never move.
pub struct VecHeap {
    // Each chunk reserves its full capacity up front and never grows past it, so words
    // handed out stay put; only words actually allocated are initialized.
    chunks: Vec<HeapChunk>,
    off_heap: ErlOffHeap,
    used: usize,
    total_used: usize,
    chunk_words: usize,
}

// SAFETY: Reading an allocated literal through a shared heap is safe. Every
// operation that can write or grow VecHeap requires exclusive `&mut self`.
unsafe impl Sync for VecHeap {}
impl VecHeap {
    /// Create a standalone heap.
    pub fn new() -> Self {
        Self::with_initial_chunk_words(1024)
    }

    /// Create a growable heap whose first chunk has `words` capacity.
    pub fn with_initial_chunk_words(words: usize) -> Self {
        let words = words.max(1);
        Self {
            chunks: Vec::new(),
            off_heap: ErlOffHeap::default(),
            used: 0,
            total_used: 0,
            chunk_words: words,
        }
    }

    /// Clear allocated values and reuse the first chunk at the given initial capacity.
    pub fn reset(&mut self, initial_chunk_words: usize) {
        while self.chunks.len() > 1 {
            let chunk = self.chunks.pop().unwrap();
            #[cfg(any(feature = "validate-terms", debug_assertions, test))]
            crate::validate::forget_stable_range(chunk.as_ptr() as usize);
            drop(chunk);
        }
        crate::gc::release_off_heap_chain(self.off_heap.first);
        self.off_heap = ErlOffHeap::default();
        self.used = 0;
        self.total_used = 0;
        let literal = self.chunk_words & LITERAL_HEAP_BIT;
        self.chunk_words = initial_chunk_words.max(1) | literal;
    }
    /// Create a stable heap for module literal terms.
    pub fn new_literal() -> Self {
        let mut heap = Self::new();
        heap.chunk_words |= LITERAL_HEAP_BIT;
        heap
    }
    fn with_literal_chunk_words(words: usize) -> Self {
        let mut heap = Self::with_initial_chunk_words(words);
        heap.chunk_words |= LITERAL_HEAP_BIT;
        heap
    }
    fn is_literal_area(&self) -> bool {
        self.chunk_words & LITERAL_HEAP_BIT != 0
    }
    fn next_chunk_words(&self) -> usize {
        self.chunk_words & !LITERAL_HEAP_BIT
    }
    /// Number of allocated words.
    pub fn used_words(&self) -> usize {
        self.total_used
    }
    /// Whether a pointer belongs to any allocation in this area.
    pub fn contains(&self, ptr: *const u64) -> bool {
        let address = ptr as usize;
        self.chunks.iter().any(|chunk| {
            address >= chunk.as_ptr() as usize
                && address < (chunk.as_ptr() as usize + chunk.capacity() * 8)
        })
    }
    /// Address ranges occupied by initialized or reserved heap chunks.
    pub fn pointer_ranges(&self) -> Vec<(usize, usize)> {
        self.chunks
            .iter()
            .map(|chunk| {
                let start = chunk.as_ptr() as usize;
                (start, start.saturating_add(chunk.capacity() * 8))
            })
            .collect()
    }

    /// Move the loader's staging heap into one `ErtsLiteralArea`, relocating its table entries.
    // Port of erts/emulator/beam/beam_file.c (beamfile_move_literals), OTP-29.1.1.
    pub fn move_literals<'a>(
        mut self,
        roots: impl Iterator<Item = &'a mut Term>,
    ) -> crate::LiteralAreaOwner {
        assert!(!self.is_literal_area());
        let mut fragments = self.chunks.iter().map(|chunk| match chunk {
            HeapChunk::Ordinary(words) => (words.as_ptr() as usize, words.len()),
            HeapChunk::Literal(_) => unreachable!("loader fragments use ordinary heap storage"),
        });
        crate::gc::move_literals(
            self.total_used,
            &mut fragments,
            &mut self.off_heap.first,
            roots,
        )
    }
}

impl Default for VecHeap {
    fn default() -> Self {
        Self::new()
    }
}
impl Drop for VecHeap {
    fn drop(&mut self) {
        crate::gc::release_off_heap_chain(self.off_heap.first);
        #[cfg(any(feature = "validate-terms", debug_assertions, test))]
        for chunk in &self.chunks {
            crate::validate::forget_stable_range(chunk.as_ptr() as usize);
        }
    }
}
impl HeapAlloc for VecHeap {
    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        let needed = self.used.checked_add(words)?;
        if self.chunks.is_empty() || needed > self.chunks.last()?.capacity() {
            let size = self.next_chunk_words().max(words);
            // erts hands out heap words uninitialized (erl_alloc.c); reserving without
            // zeroing keeps a short-lived heap from touching its whole first chunk.
            self.chunks
                .push(HeapChunk::new(size, self.is_literal_area())?);
            self.used = 0;
            let literal_bit = self.chunk_words & LITERAL_HEAP_BIT;
            self.chunk_words = self.next_chunk_words().saturating_mul(2) | literal_bit;
            // g_asan: literal areas and other VecHeaps stay address-stable.
            #[cfg(any(feature = "validate-terms", debug_assertions, test))]
            if let Some(chunk) = self.chunks.last() {
                crate::validate::note_stable_range(chunk.as_ptr() as usize, chunk.capacity() * 8);
            }
        }
        let chunk = self.chunks.last_mut()?;
        let end = self.used + words;
        // Within the reserved capacity: the buffer does not move.
        if !chunk.initialize_until(self.used, end) {
            return None;
        }
        // SAFETY: checked against chunk length above.
        let ptr = unsafe { chunk.as_ptr().add(self.used).cast::<u64>().cast_mut() };
        self.used += words;
        self.total_used += words;
        Some(ptr)
    }
    fn retain_binary(&mut self, binary: Arc<RefcBinary>) {
        drop(binary);
    }
    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        _writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_alloc::raw::OwnedBinaryRef>,
    ) {
        store(bin_ref.wrapping_add(2), self.off_heap.first as u64);
        self.off_heap.first = bin_ref as usize;
        if let Some(owner) = owner {
            owner.transfer_to_bin_ref(bin_ref);
        }
        self.off_heap.overhead = self.off_heap.overhead.saturating_add(overhead_words);
    }
    fn add_bin_vheap(&mut self, _words: u64) {}
    fn retain_writable_binary(&mut self, binary: Arc<WritableBinary>) {
        drop(binary);
    }
    fn supports_writable_binary(&self) -> bool {
        true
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

/// A single fixed-size heap block served by `temp_alloc` and released with its off-heap owners.
///
/// Port of `db_alloc_tmp_uncompressed` / `db_free_tmp_uncompressed` in
/// `erts/emulator/beam/erl_db_util.c`, OTP-29.1.1: one temporary allocation holds the tuple
/// words, and its independent off-heap chain is cleaned before the allocation is freed.
pub struct TemporaryHeap {
    block: AllocBlock,
    capacity: usize,
    used: usize,
    off_heap: ErlOffHeap,
}

impl TemporaryHeap {
    /// Allocate one `ERTS_ALC_T_TMP` block with capacity for `words` heap words.
    pub fn new(words: usize) -> Result<Self, arinsal_alloc::alloc_util::AllocError> {
        let allocation_words = words
            .checked_add(2)
            .ok_or(arinsal_alloc::alloc_util::AllocError::OutOfBounds)?;
        let mut block = AllocBlock::new(ErtsAlcType::TMP, allocation_words)?;
        block.as_mut_slice()[..2].fill(0);
        block.as_mut_slice()[1] = words as u64;
        #[cfg(any(feature = "validate-terms", debug_assertions, test))]
        crate::validate::note_stable_range(block.as_mut_ptr() as usize, allocation_words * 8);
        Ok(Self {
            block,
            capacity: words,
            used: 0,
            off_heap: ErlOffHeap::default(),
        })
    }

    /// Number of words reserved from the block.
    pub fn used_words(&self) -> usize {
        self.used
    }

    /// Words remaining in this fixed temporary block.
    pub fn remaining_words(&self) -> usize {
        self.capacity - self.used
    }

    /// Copy a tuple into this block, copying its key first and other elements in reverse order.
    ///
    /// Port of `db_copy_from_comp` in `erts/emulator/beam/erl_db_util.c`, OTP-29.1.1.
    pub fn tuple_from_fn<E: From<TermError>>(
        &mut self,
        arity: usize,
        keypos: usize,
        mut copy_element: impl FnMut(usize, &mut Self) -> Result<Term, E>,
    ) -> Result<Term, E> {
        let key_index = keypos
            .checked_sub(1)
            .filter(|&index| index < arity)
            .ok_or_else(|| E::from(TermError::BadArg))?;
        let words = arity
            .checked_add(1)
            .ok_or_else(|| E::from(TermError::SystemLimit))?;
        let start = self.alloc_halloc(words);
        store(start, ((arity as u64) << 6) | ARITY);
        for index in
            std::iter::once(key_index).chain((0..arity).rev().filter(|&index| index != key_index))
        {
            let value = copy_element(index, self)?;
            store(start.wrapping_add(index + 1), value.bits());
        }
        Ok(Term::from_ptr(start, 2))
    }
}

impl Drop for TemporaryHeap {
    fn drop(&mut self) {
        self.block.as_mut_slice()[0] = self.off_heap.first as u64;
        crate::gc::release_off_heap_chain(self.off_heap.first);
        #[cfg(any(feature = "validate-terms", debug_assertions, test))]
        crate::validate::forget_stable_range(self.block.as_mut_ptr() as usize);
    }
}

impl HeapAlloc for TemporaryHeap {
    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        let end = self.used.checked_add(words)?;
        if end > self.capacity {
            return None;
        }
        let ptr = self.block.as_mut_ptr().wrapping_add(2 + self.used);
        self.used = end;
        Some(ptr)
    }

    fn retain_binary(&mut self, binary: Arc<RefcBinary>) {
        drop(binary);
    }

    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        _writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_alloc::raw::OwnedBinaryRef>,
    ) {
        store(bin_ref.wrapping_add(2), self.off_heap.first as u64);
        self.off_heap.first = bin_ref as usize;
        if let Some(owner) = owner {
            owner.transfer_to_bin_ref(bin_ref);
        }
        self.off_heap.overhead = self.off_heap.overhead.saturating_add(overhead_words);
    }

    fn add_bin_vheap(&mut self, _words: u64) {}

    fn retain_writable_binary(&mut self, binary: Arc<WritableBinary>) {
        drop(binary);
    }

    fn supports_writable_binary(&self) -> bool {
        true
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

/// Exact-size `ERTS_ALC_T_TMP` term storage with no heap-fragment header.
// Port of the raw TMP buffer in erts/emulator/beam/erl_gc.c:3790-3792 (`reached_max_heap_size`),
// OTP-29.1.1.
pub struct TemporaryTermBuffer {
    block: AllocBlock,
    capacity: usize,
    used: usize,
}

impl TemporaryTermBuffer {
    /// Allocate exactly `words` term words from `ERTS_ALC_T_TMP`.
    pub fn new(words: usize) -> Result<Self, arinsal_alloc::alloc_util::AllocError> {
        #[cfg_attr(
            not(any(feature = "validate-terms", debug_assertions, test)),
            allow(unused_mut)
        )]
        let mut block = AllocBlock::new(ErtsAlcType::TMP, words)?;
        #[cfg(any(feature = "validate-terms", debug_assertions, test))]
        crate::validate::note_stable_range(block.as_mut_ptr() as usize, words * 8);
        Ok(Self {
            block,
            capacity: words,
            used: 0,
        })
    }
}

impl Drop for TemporaryTermBuffer {
    fn drop(&mut self) {
        #[cfg(any(feature = "validate-terms", debug_assertions, test))]
        crate::validate::forget_stable_range(self.block.as_mut_ptr() as usize);
    }
}

impl HeapAlloc for TemporaryTermBuffer {
    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        let end = self.used.checked_add(words)?;
        if end > self.capacity {
            return None;
        }
        let ptr = self.block.as_mut_ptr().wrapping_add(self.used);
        self.used = end;
        Some(ptr)
    }

    fn alloc_halloc_with_extra(&mut self, words: usize, extra: usize) -> *mut u64 {
        let Some(required) = self
            .used
            .checked_add(words)
            .and_then(|n| n.checked_add(extra))
        else {
            allocation_oom(words, extra);
        };
        if required > self.capacity {
            allocation_oom(words, extra);
        }
        self.alloc(words)
            .unwrap_or_else(|| allocation_oom(words, extra))
    }

    fn alloc_with_extra(&mut self, words: usize, extra: usize) -> Option<*mut u64> {
        Some(self.alloc_halloc_with_extra(words, extra))
    }

    fn retain_binary(&mut self, binary: Arc<RefcBinary>) {
        drop(binary);
    }

    fn link_node(&mut self, _thing: *mut u64, _node: Node) {
        unreachable!("process_gc_info does not allocate node terms");
    }
}

pub use crate::raw::heap_frag::TemporaryHeapFactory;

/// Immutable module literals. Address-range checks avoid consuming a pointer tag bit.
pub struct LiteralArea {
    heap: VecHeap,
}
impl LiteralArea {
    /// Create an empty literal area.
    pub fn new() -> Self {
        Self {
            heap: VecHeap::new_literal(),
        }
    }
    /// Reserve a first chunk sized for a known literal graph.
    pub fn with_capacity_words(words: usize) -> Self {
        Self {
            heap: VecHeap::with_literal_chunk_words(words),
        }
    }
    /// Build literals before publishing the area to readers.
    pub fn builder(&mut self) -> TermBuilder<'_, VecHeap> {
        TermBuilder::new(&mut self.heap)
    }
    /// Copy a term and all of its children into this unpublished area, preserving sharing and
    /// copying the literals it references.
    pub fn copy_from(&mut self, term: Term) -> Result<Term, TermError> {
        Ok(crate::copy_shared(
            term,
            &mut self.heap,
            true,
            &crate::LiteralAreas::empty(),
        ))
    }
    /// Number of initialized words in this area.
    pub fn used_words(&self) -> usize {
        self.heap.used_words()
    }
    /// Check whether a tagged pointer lies in this area's allocations.
    pub fn is_literal(&self, term: Term) -> bool {
        term.is_pointer() && self.heap.contains((term.bits() & !7) as *const u64)
    }
    /// Address ranges used by the literal-reference collector's pointer checks.
    pub fn pointer_ranges(&self) -> Vec<(usize, usize)> {
        self.heap.pointer_ranges()
    }

    /// Finish an area built with a single, pre-sized allocation.
    // Port of erts/emulator/beam/erl_bif_persistent.c (persistent_term_put), OTP-29.1.1.
    pub fn finish(mut self) -> crate::LiteralAreaOwner {
        assert_eq!(self.heap.chunks.len(), 1);
        let Some(HeapChunk::Literal(chunk)) = self.heap.chunks.pop() else {
            unreachable!("literal allocation has a literal-area header");
        };
        crate::LiteralAreaOwner::from_chunk(
            chunk,
            self.heap.total_used,
            std::mem::take(&mut self.heap.off_heap.first),
        )
    }
}
impl Default for LiteralArea {
    fn default() -> Self {
        Self::new()
    }
}

/// Build terms in any stable heap. Methods report exhaustion without moving objects.
pub struct TermBuilder<'a, H: HeapAlloc + ?Sized> {
    pub(crate) heap: &'a mut H,
}

/// One used element of a `term_to_iovec` I/O vector (`iov[ix]` with `termv[ix]`).
pub enum IovecSegment {
    /// `termv[ix]`: the input bitstring whose Binary the element references, `len` bytes.
    Term {
        /// The referenced bitstring term.
        term: Term,
        /// `iov_len`.
        len: usize,
    },
    /// `len` bytes at `offset` of the result binary.
    Own {
        /// The byte offset in `result_bin` (after `realloc_offset`).
        offset: usize,
        /// `iov_len`.
        len: usize,
    },
}

/// A reserved tuple whose elements can be filled in place before it is returned.
pub struct TupleBuilder<'a> {
    start: *mut u64,
    len: usize,
    _heap: std::marker::PhantomData<&'a mut ()>,
}

impl TupleBuilder<'_> {
    /// Replace one zero-based tuple element.
    pub fn set(&mut self, index: usize, value: Term) -> Result<(), TermError> {
        if index >= self.len {
            return Err(TermError::BadArg);
        }
        store(self.start.wrapping_add(index + 1), value.bits());
        Ok(())
    }

    /// Return the filled tuple.
    pub fn finish(self) -> Term {
        Term::from_ptr(self.start, 2)
    }
}

impl<'a, H: HeapAlloc + ?Sized> TermBuilder<'a, H> {
    /// Attach a builder to a heap.
    pub fn new(heap: &'a mut H) -> Self {
        Self { heap }
    }

    /// Borrow the allocator used by this builder for heap operations outside term construction.
    pub fn heap_alloc(&mut self) -> &mut H {
        self.heap
    }

    /// Reserve one contiguous HAlloc block for `len` cons cells.
    ///
    /// Push heads in reverse list order, then call [`ConsListBuilder::finish`] with the final tail.
    ///
    /// Port of erts/emulator/beam/erl_map.c:1222 and :2277, OTP-29.1.1.
    pub fn reserve_cons_list(&mut self, len: usize) -> ConsListBuilder {
        let start = if len == 0 {
            std::ptr::null_mut()
        } else {
            self.words(len * 2)
        };
        ConsListBuilder {
            start: start as usize,
            len,
            written: 0,
            head: Term::NIL,
            first_cdr: None,
            last_cdr: None,
        }
    }
    /// Reserve a boxed heap object and fill its header and terms in allocation order.
    ///
    /// Port of `erts_produce_heap(factory, words, extra)` in
    /// erts/emulator/beam/erl_map.c:857-911, OTP-29.1.1. The reservation can live
    /// across a reduction yield while the object is filled.
    pub fn reserve_boxed_words(&mut self, words: usize, extra: usize) -> HeapBlockBuilder {
        debug_assert!(words > 0);
        let start = self.heap.alloc_halloc_with_extra(words, extra);
        HeapBlockBuilder {
            start: start as usize,
            words,
            written: 0,
            slot_base: self.heap.term_slot(start),
        }
    }
    /// Reserve a tuple header and its element slots for an incremental decoder.
    ///
    /// Elements are written in decode order, so the block can stay in a parser
    /// frame while nested terms allocate later heap words. Port of the tuple
    /// reservation in `dec_term`, erts/emulator/beam/external.c, OTP-29.1.1.
    pub fn reserve_tuple_block(&mut self, arity: usize) -> Result<HeapBlockBuilder, TermError> {
        if arity == 0 {
            return Err(TermError::BadArg);
        }
        if arity > (1 << 24) - 1 {
            return Err(TermError::SystemLimit);
        }
        let words = arity.checked_add(1).ok_or(TermError::SystemLimit)?;
        let mut block = self.reserve_boxed_words(words, 0);
        block.write_header((arity as u64) << 6 | ARITY);
        Ok(block)
    }
    pub(crate) fn words(&mut self, words: usize) -> *mut u64 {
        self.heap.alloc_halloc(words)
    }
    /// Copy one already sized term into this builder's exact destination block.
    ///
    /// Port of erts/emulator/beam/copy.c (`copy_struct_x`), OTP-29.1.1.
    pub fn copy_struct(&mut self, root: Term, words: usize) -> Term {
        crate::copy::copy_struct(root, self.heap, words)
    }
    /// Build a tuple with OTP's arity header.
    pub fn tuple(&mut self, values: &[Term]) -> Result<Term, TermError> {
        self.tuple_iter(values.len(), values.iter().copied())
    }

    /// Build a 2-tuple with the fixed `HAlloc(3)` layout used by map BIF results.
    ///
    /// Port of `maps_find_2` and `maps_take_2` in erts/emulator/beam/erl_map.c:225-267,
    /// OTP-29.1.1.
    #[inline(always)]
    pub fn tuple2(&mut self, first: Term, second: Term) -> Term {
        tuple2_at(self.words(3), first, second)
    }

    /// Build a 3-tuple with the fixed `HAlloc(4)` layout of `TUPLE3`.
    ///
    /// Port of the `ftrace` tuple of `save_stacktrace` in erts/emulator/beam/beam_common.c:1042,
    /// OTP-29.1.1.
    #[inline(always)]
    pub fn tuple3(&mut self, first: Term, second: Term, third: Term) -> Term {
        let start = self.words(4);
        store(start, (3 << 6) | ARITY);
        store(start.wrapping_add(1), first.bits());
        store(start.wrapping_add(2), second.bits());
        store(start.wrapping_add(3), third.bits());
        Term::from_ptr(start, 2)
    }

    /// Build a 4-tuple with the fixed `HAlloc(5)` layout of `TUPLE4`.
    ///
    /// Port of `TUPLE4` in erts/emulator/beam/erl_term.h, OTP-29.1.1.
    #[inline(always)]
    pub fn tuple4(&mut self, first: Term, second: Term, third: Term, fourth: Term) -> Term {
        let start = self.words(5);
        store(start, (4 << 6) | ARITY);
        store(start.wrapping_add(1), first.bits());
        store(start.wrapping_add(2), second.bits());
        store(start.wrapping_add(3), third.bits());
        store(start.wrapping_add(4), fourth.bits());
        Term::from_ptr(start, 2)
    }

    /// Build a 5-tuple with the fixed `HAlloc(6)` layout of `TUPLE5`.
    ///
    /// Port of `TUPLE5` in erts/emulator/beam/erl_term.h, OTP-29.1.1.
    #[inline(always)]
    pub fn tuple5(
        &mut self,
        first: Term,
        second: Term,
        third: Term,
        fourth: Term,
        fifth: Term,
    ) -> Term {
        let start = self.words(6);
        store(start, (5 << 6) | ARITY);
        store(start.wrapping_add(1), first.bits());
        store(start.wrapping_add(2), second.bits());
        store(start.wrapping_add(3), third.bits());
        store(start.wrapping_add(4), fourth.bits());
        store(start.wrapping_add(5), fifth.bits());
        Term::from_ptr(start, 2)
    }

    /// Build a list of 2-tuples by consing each pair from one `5 * len` word reservation.
    ///
    /// Port of `pd_hash_get_all` in erts/emulator/beam/erl_process_dict.c, OTP-29.1.1.
    /// The caller supplies pairs in bucket scan order; the returned list is reversed as each
    /// tuple is consed onto the head.
    pub fn tuple2_list_from_iter_reversed(
        &mut self,
        len: usize,
        pairs: impl IntoIterator<Item = (Term, Term)>,
    ) -> Result<Term, TermError> {
        if len == 0 {
            return Ok(Term::NIL);
        }
        let words = len.checked_mul(5).ok_or(TermError::SystemLimit)?;
        let start = self.words(words);
        let mut result = Term::NIL;
        let mut count = 0;
        for (index, (key, value)) in pairs.into_iter().enumerate() {
            if index >= len {
                return Err(TermError::BadArg);
            }
            let tuple = start.wrapping_add(index * 5);
            store(tuple, (2 << 6) | ARITY);
            store(tuple.wrapping_add(1), key.bits());
            store(tuple.wrapping_add(2), value.bits());
            let cons = tuple.wrapping_add(3);
            store(cons, Term::from_ptr(tuple, 2).bits());
            store(cons.wrapping_add(1), result.bits());
            result = Term::from_ptr(cons, 1);
            count += 1;
        }
        if count != len {
            return Err(TermError::BadArg);
        }
        Ok(result)
    }

    /// Reserve and initialize a nonempty tuple so a BIF can apply indexed updates in place.
    /// Port of the `HAlloc` and element stores in `make_tuple_3`,
    /// erts/emulator/beam/bif.c:3033-3074, OTP-29.1.1.
    pub fn reserve_tuple(
        &mut self,
        len: usize,
        initial: Term,
    ) -> Result<TupleBuilder<'_>, TermError> {
        if len == 0 || len > (1 << 24) - 1 {
            return Err(if len == 0 {
                TermError::BadArg
            } else {
                TermError::SystemLimit
            });
        }
        let start = self.words(len + 1);
        store(start, (len as u64) << 6 | ARITY);
        for index in 0..len {
            store(start.wrapping_add(index + 1), initial.bits());
        }
        Ok(TupleBuilder {
            start,
            len,
            _heap: std::marker::PhantomData,
        })
    }

    /// Build a tuple from an exact-length iterator without staging its elements.
    pub fn tuple_iter(
        &mut self,
        len: usize,
        mut values: impl ExactSizeIterator<Item = Term>,
    ) -> Result<Term, TermError> {
        if values.len() != len {
            return Err(TermError::BadArg);
        }
        self.tuple_from_fn(len, |_, _| {
            values.next().expect("tuple iterator length was checked")
        })
    }

    /// Build a tuple while reading each element from the heap that will own it.
    pub fn tuple_from_fn(
        &mut self,
        len: usize,
        mut value_at: impl FnMut(usize, &mut H) -> Term,
    ) -> Result<Term, TermError> {
        if len > (1 << 24) - 1 {
            return Err(TermError::SystemLimit);
        }
        if len == 0 {
            return Ok(crate::global_empty_tuple());
        }
        let p = self.words(len + 1);
        store(p, (len as u64) << 6 | ARITY);
        for i in 0..len {
            // words() reserved exactly the header and elements.
            store(p.wrapping_add(i + 1), value_at(i, self.heap).bits());
        }
        Ok(Term::from_ptr(p, 2))
    }

    /// Copy a tuple and append one element in the same allocation.
    ///
    /// Port of `append_element_2`, erts/emulator/beam/bif.c:3083-3108, OTP-29.1.1.
    #[inline]
    pub fn tuple_append(
        &mut self,
        source: &crate::TupleRef<'_>,
        appended: Term,
    ) -> Result<Term, TermError> {
        let arity = source.len();
        let len = arity.checked_add(1).ok_or(TermError::BadArg)?;
        if len > (1 << 24) - 1 {
            return Err(TermError::BadArg);
        }
        let p = self.words(len + 1);
        store(p, (len as u64) << 6 | ARITY);
        let mut dst = p.wrapping_add(1);
        for value in source.iter() {
            store(dst, value.bits());
            dst = dst.wrapping_add(1);
        }
        store(dst, appended.bits());
        Ok(Term::from_ptr(p, 2))
    }

    /// Append `{first, second, _}` to a destructively patched 3-tuple chain.
    ///
    /// The previous tuple's tail slot is patched to point at the new one, like
    /// `*patch_ptr = make_tuple(hp); patch_ptr = &hp[3];` in erl_map.c.
    // Port of erts/emulator/beam/erl_map.c:3920-3927 (iterator tuple chain), OTP-29.1.1.
    #[inline(always)]
    pub fn chain3_push(&mut self, chain: &mut Tuple3Chain, first: Term, second: Term) {
        let words = self.words(4);
        store(words, (3u64 << 6) | ARITY);
        store(words.wrapping_add(1), first.bits());
        store(words.wrapping_add(2), second.bits());
        store(words.wrapping_add(3), Term::NIL.bits());
        let tuple = Term::from_ptr(words, 2);
        match chain.last {
            Some(last) => store(last.wrapping_add(3), tuple.bits()),
            None => chain.head = tuple,
        }
        chain.last = Some(words);
    }
}

// Port of erts/emulator/beam/big.c (small_to_big), OTP-29.1.1.
fn small_to_big_words(value: i64) -> [u64; 2] {
    let negative = value < 0;
    [
        (1 << 6) | if negative { NEG_BIG } else { POS_BIG },
        value.unsigned_abs(),
    ]
}

fn with_integer_parts<R>(term: Term, body: impl FnOnce(&[u64], bool) -> R) -> Option<R> {
    if let Some(value) = term.as_small() {
        let digits = [value.unsigned_abs()];
        Some(body(&digits, value < 0))
    } else {
        term.with_bignum_parts_mut(|digits, negative| body(digits, negative))
    }
}

fn normalized_integer_at(
    header: *mut u64,
    digits: *mut u64,
    digit_count: usize,
    negative: bool,
) -> (Term, usize) {
    let mut digit_count = digit_count;
    while digit_count > 1 && load(digits.wrapping_add(digit_count - 1)) == 0 {
        digit_count -= 1;
    }
    let magnitude = load(digits);
    let small_limit = if negative {
        MAX_SMALL as u64 + 1
    } else {
        MAX_SMALL as u64
    };
    if digit_count == 1 && magnitude <= small_limit {
        let value = if negative {
            -(magnitude as i64)
        } else {
            magnitude as i64
        };
        (
            Term::small(value).expect("normalized integer fits a small term"),
            0,
        )
    } else {
        store(
            header,
            ((digit_count as u64) << 6) | if negative { NEG_BIG } else { POS_BIG },
        );
        (Term::from_ptr(header, 2), digit_count + 1)
    }
}

/// File and line of one MFA frame: `[{file, File}, {line, Line}]`.
///
/// `file_atom` and `line_atom` are the predefined `file` and `line` atoms.
/// `file` is the literal filename term (`fi->fname_ptr[file]`).
pub struct MfaLocation {
    /// The atom `file`.
    pub file_atom: Term,
    /// Literal filename.
    pub file: Term,
    /// The atom `line`.
    pub line_atom: Term,
    /// Source line as a small integer.
    pub line: Term,
}

impl<'a, H: HeapAlloc + ?Sized> TermBuilder<'a, H> {
    /// Box a positive bignum from little-endian digits without normalising to a small.
    pub fn pos_bignum_from_digits(&mut self, digits: &[u64]) -> Result<Term, TermError> {
        self.pos_bignum_fill(digits.len(), |index| digits[index])
    }

    /// Allocate a positive bignum and store each digit once.
    ///
    /// Port of `HAlloc` plus the stores into `struct StackTrace` in
    /// erts/emulator/beam/beam_common.c:884-893, OTP-29.1.1. `digit_at` runs while the
    /// words are written; there is no separate zero-filled buffer.
    pub fn pos_bignum_fill(
        &mut self,
        digits: usize,
        digit_at: impl FnMut(usize) -> u64,
    ) -> Result<Term, TermError> {
        if digits == 0 || digits > 65_535 {
            return Err(TermError::SystemLimit);
        }
        let p = self.words(1 + digits);
        self.write_bignum(p, digits, false, digit_at);
        Ok(Term::from_ptr(p, 2))
    }

    /// Allocate a negative bignum with an exact digit count and store each digit once.
    ///
    /// Port of `make_neg_bignum_header` and the `StackTrace` allocation in
    /// erts/emulator/beam/bif.c:1675-1685, OTP-29.1.1.
    pub fn neg_bignum_fill(
        &mut self,
        digits: usize,
        digit_at: impl FnMut(usize) -> u64,
    ) -> Result<Term, TermError> {
        if digits == 0 || digits > 65_535 {
            return Err(TermError::SystemLimit);
        }
        let p = self.words(1 + digits);
        self.write_bignum(p, digits, true, digit_at);
        Ok(Term::from_ptr(p, 2))
    }

    /// Allocate a positive bignum header and leave the digits for the caller to fill.
    ///
    /// Port of `HAlloc` of `struct StackTrace` in beam_common.c:889-893, OTP-29.1.1.
    /// The digit words are not a second buffer; `with_bignum_digits_mut` stores them.
    pub fn pos_bignum_reserve(&mut self, digits: usize) -> Result<Term, TermError> {
        if digits == 0 || digits > 65_535 {
            return Err(TermError::SystemLimit);
        }
        let p = self.words(1 + digits);
        store(p, ((digits as u64) << 6) | POS_BIG);
        for index in 0..digits {
            store(p.wrapping_add(1 + index), 0);
        }
        Ok(Term::from_ptr(p, 2))
    }

    /// Reserve a positive bignum as an incremental heap block, without touching its digits.
    ///
    /// The caller must initialize every digit it will later read before exposing the term.
    /// Port of the `HAlloc` and header store for `struct StackTrace` in
    /// erts/emulator/beam/beam_common.c:889-893, OTP-29.1.1.
    pub fn pos_bignum_block(&mut self, digits: usize) -> Result<HeapBlockBuilder, TermError> {
        if digits == 0 || digits > 65_535 {
            return Err(TermError::SystemLimit);
        }
        let words = digits.checked_add(1).ok_or(TermError::SystemLimit)?;
        let mut block = self.reserve_boxed_words(words, 0);
        block.write_header(((digits as u64) << 6) | POS_BIG);
        Ok(block)
    }

    /// Allocate a positive bignum of `digits` words and store its first digits, leaving the rest
    /// for the caller. Same layout and contract as [`Self::pos_bignum_block`], in one `HAlloc`
    /// with plain stores.
    ///
    /// Port of `HAlloc` and the header and field stores of `struct StackTrace` in
    /// erts/emulator/beam/beam_common.c:889-897, OTP-29.1.1.
    #[inline(always)]
    pub fn pos_bignum_prefix<const N: usize>(
        &mut self,
        digits: usize,
        prefix: [u64; N],
    ) -> Result<Term, TermError> {
        if digits < N || digits > 65_535 {
            return Err(TermError::SystemLimit);
        }
        let start = self.words(digits + 1);
        store(start, ((digits as u64) << 6) | POS_BIG);
        for (index, value) in prefix.into_iter().enumerate() {
            store(start.wrapping_add(1 + index), value);
        }
        Ok(Term::from_ptr(start, 2))
    }

    /// Cons `{Module, Function, ArityOrArgs, Location}` onto `tail`, with `location_tail`
    /// following any file and line entries.
    ///
    /// Without `location`, `location_tail` is the frame location. The frame and list cell are
    /// one allocation.
    // Port of erts/emulator/beam/utils.c:3430 (`erts_build_mfa_item`) and
    // beam_common.c:1280 (`CONS` of that item), OTP-29.1.1.
    pub fn cons_mfa_frame(
        &mut self,
        module: Term,
        function: Term,
        arity_or_args: Term,
        location: Option<MfaLocation>,
        location_tail: Term,
        tail: Term,
    ) -> Term {
        let words = if location.is_some() { 17 } else { 7 };
        let hp = self.words(words);
        let loc = if let Some(MfaLocation {
            file_atom,
            file: file_term,
            line_atom,
            line: line_term,
        }) = location
        {
            store(hp, (2 << 6) | ARITY);
            store(hp.wrapping_add(1), line_atom.bits());
            store(hp.wrapping_add(2), line_term.bits());
            let line_tuple = Term::from_ptr(hp, 2);
            store(hp.wrapping_add(3), line_tuple.bits());
            store(hp.wrapping_add(4), location_tail.bits());
            let line_cons = Term::from_ptr(hp.wrapping_add(3), 1);
            store(hp.wrapping_add(5), (2 << 6) | ARITY);
            store(hp.wrapping_add(6), file_atom.bits());
            store(hp.wrapping_add(7), file_term.bits());
            let file_tuple = Term::from_ptr(hp.wrapping_add(5), 2);
            store(hp.wrapping_add(8), file_tuple.bits());
            store(hp.wrapping_add(9), line_cons.bits());
            (Term::from_ptr(hp.wrapping_add(8), 1), 10)
        } else {
            (location_tail, 0)
        };
        let (loc, at) = loc;
        store(hp.wrapping_add(at), (4 << 6) | ARITY);
        store(hp.wrapping_add(at + 1), module.bits());
        store(hp.wrapping_add(at + 2), function.bits());
        store(hp.wrapping_add(at + 3), arity_or_args.bits());
        store(hp.wrapping_add(at + 4), loc.bits());
        let frame = Term::from_ptr(hp.wrapping_add(at), 2);
        let cell = at + 5;
        store(hp.wrapping_add(cell), frame.bits());
        store(hp.wrapping_add(cell + 1), tail.bits());
        Term::from_ptr(hp.wrapping_add(cell), 1)
    }

    /// Write `STRING_EXT` bytes as one contiguous run of cons cells.
    /// Port of erts/emulator/beam/external.c:4615 (STRING_EXT), OTP-29.1.1.
    pub fn byte_string_list(&mut self, bytes: &[u8]) -> Term {
        if bytes.is_empty() {
            return Term::NIL;
        }
        let p = self.words(bytes.len() * 2);
        for (i, byte) in bytes.iter().enumerate() {
            let cell = p.wrapping_add(i * 2);
            store(cell, Term::small(i64::from(*byte)).unwrap().bits());
            let tail = if i + 1 == bytes.len() {
                Term::NIL.bits()
            } else {
                Term::from_ptr(cell.wrapping_add(2), 1).bits()
            };
            store(cell.wrapping_add(1), tail);
        }
        Term::from_ptr(p, 1)
    }

    /// Build a two-word cons cell.
    pub fn cons(&mut self, head: Term, tail: Term) -> Term {
        let p = self.words(2);
        store(p, head.bits());
        store(p.wrapping_add(1), tail.bits());
        Term::from_ptr(p, 1)
    }
    /// Build a list in iteration order from one reservation of `2 * n` words.
    /// Port of the single `HAlloc(c_p, 2*n)` followed by `buf_to_intlist`
    /// (erts/emulator/beam/utils.c) that `integer_to_list` in
    /// erts/emulator/beam/bif.c issues: the whole run lands on the heap or in
    /// one heap fragment, never split across both.
    pub fn list_from_iter(&mut self, values: impl IntoIterator<Item = Term>) -> Term {
        let values: Vec<Term> = values.into_iter().collect();
        self.list_from_slice(&values)
    }
    /// Build a list from a reverse-scannable iterator with one heap reservation.
    ///
    /// Port of `erts_make_list_from_utf8_buf` in erts/emulator/beam/erl_unicode.c,
    /// OTP-29.1.1.
    pub fn list_from_reverse_iter(
        &mut self,
        len: usize,
        mut values: impl DoubleEndedIterator<Item = Term>,
    ) -> Result<Term, TermError> {
        if len == 0 {
            return Ok(Term::NIL);
        }
        let words = len.checked_mul(2).ok_or(TermError::SystemLimit)?;
        let run = self.words(words);
        let mut tail = Term::NIL;
        for index in 0..len {
            let value = values.next_back().ok_or(TermError::BadArg)?;
            let cell = run.wrapping_add(2 * index);
            store(cell, value.bits());
            store(cell.wrapping_add(1), tail.bits());
            tail = Term::from_ptr(cell, 1);
        }
        if values.next_back().is_some() {
            return Err(TermError::BadArg);
        }
        Ok(tail)
    }
    /// Build a list from a slice with one reservation of `2 * n` words.
    pub fn list_from_slice(&mut self, values: &[Term]) -> Term {
        self.list_from_slice_with_tail(values, Term::NIL)
    }
    /// Build a list of the characters of `text` ending in `tail`.
    // Port of erts/emulator/beam/atom.c (erts_atom_to_string with a tail), OTP-29.1.1.
    pub fn string_to_list_with_tail(&mut self, text: &str, tail: Term) -> Term {
        let chars: Vec<Term> = text
            .chars()
            .map(|c| Term::small(c as i64).unwrap())
            .collect();
        self.list_from_slice_with_tail(&chars, tail)
    }
    /// Build a list of `values` ending in `end` from one reservation of `2 * n` words.
    pub fn list_from_slice_with_tail(&mut self, values: &[Term], end: Term) -> Term {
        if values.is_empty() {
            return end;
        }
        let run = self.words(values.len() * 2);
        let mut tail = end;
        for (index, value) in values.iter().enumerate().rev() {
            let cell = run.wrapping_add(2 * index);
            store(cell, value.bits());
            store(cell.wrapping_add(1), tail.bits());
            tail = Term::from_ptr(cell, 1);
        }
        tail
    }
    /// Build a list of the byte values of `bytes` with one reservation of `2 * n` words.
    pub fn bytes_to_list(&mut self, bytes: &[u8]) -> Term {
        self.bytes_to_list_with_tail(bytes, Term::NIL)
    }

    /// Prepend the byte values of `bytes` to `tail` in one heap reservation.
    // Port of erts/emulator/beam/utils.c:3040 (buf_to_intlist), OTP-29.1.1.
    pub fn bytes_to_list_with_tail(&mut self, bytes: &[u8], mut tail: Term) -> Term {
        if bytes.is_empty() {
            return tail;
        }
        let mut hp = self.words(bytes.len() * 2);
        for &byte in bytes.iter().rev() {
            store(hp, Term::make_small(i64::from(byte)).bits());
            store(hp.wrapping_add(1), tail.bits());
            tail = Term::from_ptr(hp, 1);
            hp = hp.wrapping_add(2);
        }
        tail
    }
    /// Build a list of Unicode scalar values.
    pub fn string_to_list(&mut self, text: &str) -> Term {
        self.list_from_iter(text.chars().map(|c| Term::small(c as i64).unwrap()))
    }
    /// Box a 64-bit float, retaining its exact bit pattern.
    pub fn float(&mut self, value: f64) -> Term {
        let p = self.words(2);
        store(p, (1 << 6) | FLOAT);
        store(p.wrapping_add(1), value.to_bits());
        Term::from_ptr(p, 2)
    }
    /// Select immediate or bignum storage for an `i64`.
    pub fn int_from_i64(&mut self, value: i64) -> Term {
        self.int_from_i128(i128::from(value))
    }
    /// Select immediate or bignum storage for an `i128`: a small when it fits, otherwise the
    /// one or two magnitude digits written straight into a bignum.
    // Port of erts/emulator/beam/erl_bif_unique.c (bld_unique_integer_term) and big.c
    // (erts_sint64_to_big), OTP-29.1.1.
    pub fn int_from_i128(&mut self, value: i128) -> Term {
        if let Some(small) = i64::try_from(value).ok().and_then(Term::small) {
            return small;
        }
        let negative = value < 0;
        let magnitude = value.unsigned_abs();
        let (low, high) = (magnitude as u64, (magnitude >> 64) as u64);
        let digits = if high == 0 { 1 } else { 2 };
        let p = self.words(1 + digits);
        self.write_bignum(
            p,
            digits,
            negative,
            |index| if index == 0 { low } else { high },
        );
        Term::from_ptr(p, 2)
    }
    /// Select immediate or positive bignum storage for an unsigned integer.
    pub fn int_from_u64(&mut self, value: u64) -> Term {
        if value <= MAX_SMALL as u64 {
            return Term::small(value as i64).unwrap();
        }
        let p = self.words(2);
        self.write_bignum(p, 1, false, |index| if index == 0 { value } else { 0 });
        Term::from_ptr(p, 2)
    }
    /// Multiply two small integers using the temporary bignum used by `small_times`.
    ///
    /// Port of `small_times` in erts/emulator/beam/big.c and its stack-result copy in
    /// `erts_mixed_times`, erts/emulator/beam/erl_arith.c, OTP-29.1.1.
    pub fn small_times(&mut self, x: i64, y: i64) -> Result<Term, TermError> {
        if x == 0 || y == 0 {
            return Ok(Term::small(0).unwrap());
        }
        if x == 1 {
            return Term::small(y).ok_or(TermError::BadArg);
        }
        if y == 1 {
            return Term::small(x).ok_or(TermError::BadArg);
        }

        let negative = (x < 0) != (y < 0);
        let product = (x.unsigned_abs() as u128) * (y.unsigned_abs() as u128);
        let low = product as u64;
        let high = (product >> 64) as u64;
        let small_magnitude = if negative {
            MAX_SMALL as u64 + 1
        } else {
            MAX_SMALL as u64
        };
        if high == 0 && low <= small_magnitude {
            let value = if negative { -(low as i64) } else { low as i64 };
            return Ok(Term::small(value).unwrap());
        }

        let arity = if high == 0 { 1 } else { 2 };
        let mut temporary = [0_u64; 3];
        temporary[0] = ((arity as u64) << 6) | if negative { NEG_BIG } else { POS_BIG };
        temporary[1] = low;
        temporary[2] = high;

        let words = arity + 1;
        let p = self
            .heap
            .alloc_fragment_only(words)
            .unwrap_or_else(|| allocation_oom(words, 512));
        for (index, word) in temporary[..words].iter().copied().enumerate() {
            store(p.wrapping_add(index), word);
        }
        Ok(Term::from_ptr(p, 2))
    }

    /// Multiply boxed bignums and small integers directly into their result allocation.
    ///
    /// Port of `erts_mixed_times` in erts/emulator/beam/erl_arith.c and `big_times` in
    /// erts/emulator/beam/big.c, OTP-29.1.1.
    #[inline(always)]
    pub fn bignum_times(&mut self, a: Term, b: Term) -> Result<Term, TermError> {
        let mut operand_sizes = [0; 2];
        self.bignum_times_with_sizes(a, b, a.as_small(), b.as_small(), &mut operand_sizes)
    }

    /// Multiply two integers and add the third directly into one heap-fragment allocation.
    // Port of erts/emulator/beam/erl_arith.c:919-1013 (`erts_mul_add`) and
    // erts/emulator/beam/big.c:3854-3879 (`big_mul_add`), OTP-29.1.1.
    pub fn integer_mul_add(&mut self, a: Term, b: Term, c: Term) -> Result<Term, TermError> {
        let mut output = Err(TermError::BadArg);
        with_integer_parts(a, |x, x_negative| {
            with_integer_parts(b, |y, y_negative| {
                with_integer_parts(c, |z, z_negative| {
                    let allocated_words = x
                        .len()
                        .saturating_add(y.len())
                        .max(z.len())
                        .saturating_add(2);
                    let Some(block) = self.heap.alloc_fragment_only(allocated_words) else {
                        output = Err(TermError::SystemLimit);
                        return;
                    };
                    let digits = block.wrapping_add(1);
                    let (result_digits, negative) = crate::bignum::mul_add_into(
                        x, x_negative, y, y_negative, z, z_negative, digits,
                    );
                    if result_digits == 1 {
                        let magnitude = load(digits);
                        let small_magnitude = if negative {
                            MAX_SMALL as u64 + 1
                        } else {
                            MAX_SMALL as u64
                        };
                        if magnitude <= small_magnitude {
                            self.heap.shrink_fragment_tail(block, allocated_words, 0);
                            let value = if negative {
                                -(magnitude as i64)
                            } else {
                                magnitude as i64
                            };
                            output = Ok(Term::small(value).unwrap());
                            return;
                        }
                    }
                    if result_digits > 65_535 {
                        self.heap.shrink_fragment_tail(block, allocated_words, 0);
                        output = Err(TermError::SystemLimit);
                        return;
                    }
                    store(
                        block,
                        ((result_digits as u64) << 6) | if negative { NEG_BIG } else { POS_BIG },
                    );
                    let used_words = result_digits + 1;
                    if used_words < allocated_words {
                        self.heap
                            .shrink_fragment_tail(block, allocated_words, used_words);
                    }
                    output = Ok(Term::from_ptr(block, 2));
                })
                .unwrap_or_else(|| output = Err(TermError::BadArg));
            })
            .unwrap_or_else(|| output = Err(TermError::BadArg));
        })
        .ok_or(TermError::BadArg)?;
        output
    }

    /// Divide two integers into quotient and remainder using one fragment reservation.
    // Port of `erts_int_div_rem` in erts/emulator/beam/erl_arith.c and `big_div_rem` in
    // erts/emulator/beam/big.c, OTP-29.1.1.
    pub fn integer_div_rem(&mut self, a: Term, b: Term) -> Result<(Term, Term), TermError> {
        let mut output = Err(TermError::BadArg);
        with_integer_parts(a, |x, x_negative| {
            with_integer_parts(b, |y, y_negative| {
                if y.len() == 1 && y[0] == 0 {
                    output = Err(TermError::BadArg);
                    return;
                }
                let ordering = match x.len().cmp(&y.len()) {
                    std::cmp::Ordering::Equal => x.iter().rev().cmp(y.iter().rev()),
                    ordering => ordering,
                };
                match ordering {
                    std::cmp::Ordering::Less => {
                        output = Ok((Term::small(0).unwrap(), a));
                        return;
                    }
                    std::cmp::Ordering::Equal => {
                        let quotient =
                            Term::small(if x_negative == y_negative { 1 } else { -1 }).unwrap();
                        output = Ok((quotient, Term::small(0).unwrap()));
                        return;
                    }
                    std::cmp::Ordering::Greater => {}
                }

                let quotient_digits = x.len() - y.len() + 1;
                let quotient_words = quotient_digits + 1;
                let remainder_words = x.len() + 1;
                let Some(allocated_words) = quotient_words.checked_add(remainder_words) else {
                    output = Err(TermError::SystemLimit);
                    return;
                };
                let Some(fragment) = self.heap.alloc_fragment_only(allocated_words) else {
                    output = Err(TermError::SystemLimit);
                    return;
                };
                let quotient_buffer = fragment.wrapping_add(1);
                let remainder_header = fragment.wrapping_add(quotient_words);
                let remainder_buffer = remainder_header.wrapping_add(1);
                let (quotient_size, remainder_size) =
                    crate::bignum_div::div_rem_into(x, y, quotient_buffer, remainder_buffer);
                let (quotient, quotient_used) = normalized_integer_at(
                    fragment,
                    quotient_buffer,
                    quotient_size,
                    x_negative != y_negative,
                );
                let (remainder, remainder_used) = normalized_integer_at(
                    remainder_header,
                    remainder_buffer,
                    remainder_size,
                    x_negative,
                );

                if remainder_used == 0 {
                    self.heap
                        .shrink_fragment_tail(fragment, allocated_words, quotient_used);
                } else {
                    if quotient_used < quotient_words {
                        let hole_words = quotient_words - quotient_used;
                        store(
                            fragment.wrapping_add(quotient_used),
                            (((hole_words - 1) as u64) << 6) | POS_BIG,
                        );
                    }
                    self.heap.shrink_fragment_tail(
                        fragment,
                        allocated_words,
                        quotient_words + remainder_used,
                    );
                }
                output = Ok((quotient, remainder));
            })
            .unwrap_or_else(|| output = Err(TermError::BadArg));
        })
        .ok_or(TermError::BadArg)?;
        output
    }

    /// Multiply and return the operand sizes already read by the tag dispatch.
    ///
    /// Port of `erts_mixed_times` and `big_times` in `erl_arith.c` and `big.c`, OTP-29.1.1.
    #[inline(always)]
    pub fn bignum_times_with_sizes(
        &mut self,
        a: Term,
        b: Term,
        a_small: Option<i64>,
        b_small: Option<i64>,
        operand_sizes: &mut [usize; 2],
    ) -> Result<Term, TermError> {
        *operand_sizes = [0; 2];
        match (a_small, b_small) {
            (Some(small), None) => b
                .with_bignum_parts_mut(|digits, negative| {
                    if small == 0 {
                        return Ok(Term::small(0).unwrap());
                    }
                    if small == 1 {
                        return Ok(b);
                    }
                    let digit_count = digits.len();
                    operand_sizes[0] = 1;
                    operand_sizes[1] = digit_count;
                    let temporary = small_to_big_words(small);
                    self.bignum_product(
                        &temporary[1..],
                        digits,
                        (small < 0) != negative,
                        digit_count + 3,
                    )
                })
                .ok_or(TermError::BadArg)?,
            (None, Some(small)) => a
                .with_bignum_parts_mut(|digits, negative| {
                    if small == 0 {
                        return Ok(Term::small(0).unwrap());
                    }
                    if small == 1 {
                        return Ok(a);
                    }
                    let digit_count = digits.len();
                    operand_sizes[0] = digit_count;
                    operand_sizes[1] = 1;
                    let temporary = small_to_big_words(small);
                    self.bignum_product(
                        digits,
                        &temporary[1..],
                        negative != (small < 0),
                        digit_count + 3,
                    )
                })
                .ok_or(TermError::BadArg)?,
            (None, None) => a
                .with_bignum_parts_mut(|x, x_negative| {
                    b.with_bignum_parts_mut(|y, y_negative| {
                        operand_sizes[0] = x.len();
                        operand_sizes[1] = y.len();
                        self.bignum_product(x, y, x_negative != y_negative, x.len() + y.len() + 1)
                    })
                    .ok_or(TermError::BadArg)?
                })
                .ok_or(TermError::BadArg)?,
            (Some(_), Some(_)) => Err(TermError::BadArg),
        }
    }

    fn bignum_product(
        &mut self,
        x: &[u64],
        y: &[u64],
        negative: bool,
        allocated_words: usize,
    ) -> Result<Term, TermError> {
        // Port of erl_arith.c:43-49 (`maybe_shrink`) and big.c:3827 (`big_times`), OTP-29.1.1.
        // The caller has already computed BIG_NEED_SIZE from the operand sizes.
        // Keep that exact reservation and trim only after big_norm reports the result arity.
        let p = self
            .heap
            .alloc_fragment_only(allocated_words)
            .unwrap_or_else(|| allocation_oom(allocated_words, 512));
        let r = p.wrapping_add(1);
        let result_digits = crate::bignum::times_into(x, y, r);

        if result_digits == 1 {
            let magnitude = load(r);
            let small_magnitude = if negative {
                MAX_SMALL as u64 + 1
            } else {
                MAX_SMALL as u64
            };
            if magnitude <= small_magnitude {
                self.heap.shrink_fragment_tail(p, allocated_words, 0);
                let value = if negative {
                    -(magnitude as i64)
                } else {
                    magnitude as i64
                };
                return Ok(Term::small(value).unwrap());
            }
        }

        if result_digits > 65_535 {
            self.heap.shrink_fragment_tail(p, allocated_words, 0);
            return Err(TermError::SystemLimit);
        }

        store(
            p,
            ((result_digits as u64) << 6) | if negative { NEG_BIG } else { POS_BIG },
        );
        let used_words = result_digits + 1;
        if used_words < allocated_words {
            self.heap
                .shrink_fragment_tail(p, allocated_words, used_words);
        }
        Ok(Term::from_ptr(p, 2))
    }

    /// Select immediate or bignum storage from little-endian `ErtsDigit` words.
    // Port of erts/emulator/beam/big.c (big_norm), OTP-29.1.1.
    pub fn int_from_digits(&mut self, digits: &[u64], negative: bool) -> Result<Term, TermError> {
        self.int_from_digit_count(digits.len(), negative, |index| digits[index])
    }

    /// Select immediate or bignum storage from little-endian magnitude bytes.
    // Port of erts/emulator/beam/big.c (bytes_to_big / big_norm), OTP-29.1.1.
    pub fn int_from_bytes(&mut self, bytes: &[u8], negative: bool) -> Result<Term, TermError> {
        let digits = bytes.len().div_ceil(8);
        self.int_from_digit_count(digits, negative, |index| {
            let start = index * 8;
            let end = (start + 8).min(bytes.len());
            let mut digit = 0_u64;
            for byte in bytes[start..end].iter().rev() {
                digit = (digit << 8) | u64::from(*byte);
            }
            digit
        })
    }

    /// Select immediate or bignum storage from big-endian magnitude bytes.
    // Port of erts/emulator/beam/erl_bif_binary.c (do_decode_unsigned), OTP-29.1.1.
    pub fn int_from_bytes_be(&mut self, bytes: &[u8], negative: bool) -> Result<Term, TermError> {
        let digits = bytes.len().div_ceil(8);
        self.int_from_digit_count(digits, negative, |index| {
            let end = bytes.len() - index * 8;
            let start = end.saturating_sub(8);
            bytes[start..end]
                .iter()
                .fold(0_u64, |digit, byte| (digit << 8) | u64::from(*byte))
        })
    }

    fn int_from_digit_count(
        &mut self,
        digits: usize,
        negative: bool,
        mut digit_at: impl FnMut(usize) -> u64,
    ) -> Result<Term, TermError> {
        let mut significant = digits;
        while significant != 0 && digit_at(significant - 1) == 0 {
            significant -= 1;
        }
        if significant == 0 {
            return Ok(Term::small(0).unwrap());
        }
        if significant == 1 {
            let magnitude = digit_at(0);
            let small_limit = if negative {
                MIN_SMALL.unsigned_abs()
            } else {
                MAX_SMALL as u64
            };
            if magnitude <= small_limit {
                let integer = magnitude as i64;
                return Ok(Term::small(if negative { -integer } else { integer }).unwrap());
            }
        }
        if significant > 65_535 {
            return Err(TermError::SystemLimit);
        }
        let p = self.words(1 + significant);
        self.write_bignum(p, significant, negative, digit_at);
        Ok(Term::from_ptr(p, 2))
    }

    fn write_bignum(
        &mut self,
        p: *mut u64,
        digits: usize,
        negative: bool,
        mut digit_at: impl FnMut(usize) -> u64,
    ) {
        store(
            p,
            ((digits as u64) << 6) | if negative { NEG_BIG } else { POS_BIG },
        );
        for index in 0..digits {
            store(p.wrapping_add(index + 1), digit_at(index));
        }
    }
    /// Build a byte-aligned binary.
    // Port of erts/emulator/beam/erl_bits.c:2874-2878 (`erts_new_binary_from_data`), OTP-29.1.1.
    pub fn binary(&mut self, bytes: &[u8]) -> Term {
        self.new_bitstring_from_data(bytes)
    }

    /// Allocate the final binary and copy in the payload. The size must fit in bits.
    // Port of erts/emulator/beam/erl_bits.c:2874-2878 (erts_new_binary_from_data), OTP-29.1.1.
    pub fn new_binary_from_data(&mut self, bytes: &[u8]) -> Term {
        self.new_bitstring_from_data(bytes)
    }

    // Port of erts/emulator/beam/erl_bits.c:2820-2858 (erts_new_bitstring_refc,
    // erts_new_bitstring_from_data), OTP-29.1.1.
    fn new_bitstring_from_data(&mut self, bytes: &[u8]) -> Term {
        debug_assert!(bytes.len() <= usize::MAX / 8);
        let bit_len = bytes.len() * 8;
        let (term, payload) = if bytes.len() <= 64 {
            let data_words = bytes.len().div_ceil(8);
            let hp = self.heap.alloc_halloc(2 + data_words);
            store(hp, (((1 + data_words) as u64) << 6) | HEAP_BITS);
            store(hp.wrapping_add(1), bit_len as u64);
            (Term::from_ptr(hp, 2), hp.wrapping_add(2) as usize)
        } else {
            let binary = RefcBinary::new_uninit(bytes.len());
            let payload = binary.as_ptr() as usize;
            (self.install_refc_binary(binary, bit_len), payload)
        };
        if !bytes.is_empty() {
            crate::raw::copy_to_binary_payload(payload, bytes);
        }
        term
    }

    /// Allocate a binary in its final heap or Binary storage before filling it.
    // Port of erts/emulator/beam/erl_bits.c:2841-2860 (erts_new_bitstring), OTP-29.1.1.
    pub fn binary_from_fn(
        &mut self,
        size: usize,
        fill: impl FnOnce(&mut [u8]),
    ) -> Result<Term, TermError> {
        self.binary_from_fn_with_len(size, |destination| {
            fill(destination);
            Ok(destination.len())
        })
    }

    /// Allocate a byte-aligned binary with capacity `size` and publish the callback's length.
    // Port of erts/emulator/beam/erl_bits.c:2881-2904 (`erts_shrink_binary_term`), OTP-29.1.1.
    pub fn binary_from_fn_with_len(
        &mut self,
        size: usize,
        fill: impl FnOnce(&mut [u8]) -> Result<usize, TermError>,
    ) -> Result<Term, TermError> {
        let bit_len = size.checked_mul(8).ok_or(TermError::SystemLimit)?;
        if size <= 64 {
            return self.heap_bitstring_with_data_len(bit_len, false, |destination| {
                fill(destination)?
                    .checked_mul(8)
                    .ok_or(TermError::SystemLimit)
            });
        }
        let mut binary = RefcBinary::new_uninit(size);
        let written = fill(binary.bytes_mut_unique().ok_or(TermError::BadArg)?)?;
        if written > size {
            return Err(TermError::BadArg);
        }
        Ok(self.install_refc_binary(
            binary,
            written.checked_mul(8).ok_or(TermError::SystemLimit)?,
        ))
    }
    /// Reserve the BinRef that owns the common copy buffer for an iovec.
    // Port of erts/emulator/beam/erl_iolist.c (iolist_to_iovec_engine), OTP-29.1.1.
    pub fn iolist_iovec_bin_ref(&mut self, size: usize) -> (Term, usize) {
        let hp = self.heap.alloc_halloc(3);
        store(hp, (2 << 6) | BIN_REF);
        let binary = RefcBinary::new_uninit(size);
        let address = binary.as_ptr() as usize;
        let owner = binary.into_reference();
        store(hp.wrapping_add(1), owner.header_ptr() as u64);
        self.heap
            .link_bin_ref(hp, false, (size / 8) as u64, Some(owner));
        (Term::from_ptr(hp, 2), address)
    }
    /// Build a bitstring with high bits significant in its final byte.
    pub fn bitstring(&mut self, bytes: &[u8], bit_len: usize) -> Term {
        debug_assert!(bit_len <= bytes.len().saturating_mul(8));
        let count = bit_len.div_ceil(8);
        if count <= 64 {
            // Port of erts/emulator/beam/erl_bits.c (erts_new_bitstring), OTP-29.1.1.
            let (term, payload) = self.bitstring_with_address(bit_len);
            if count > 0 {
                let mut data = [0u8; 64];
                data[..count].copy_from_slice(&bytes[..count]);
                if !bit_len.is_multiple_of(8) {
                    data[count - 1] &= 0xff << (8 - bit_len % 8);
                }
                crate::raw::copy_to_binary_payload(payload, &data[..count]);
            }
            return term;
        }
        // Port of erts/emulator/beam/external.c (`dec_term`, BINARY_EXT / BIT_BINARY_EXT),
        // OTP-29.1.1: allocate the final refc binary and copy the payload once.
        let mut binary = RefcBinary::new_uninit(count);
        let data = binary
            .bytes_mut_unique()
            .expect("a fresh Binary has one owner");
        data.copy_from_slice(&bytes[..count]);
        if !bit_len.is_multiple_of(8)
            && let Some(last) = data.last_mut()
        {
            *last &= 0xff << (8 - bit_len % 8);
        }
        self.install_refc_binary(binary, bit_len)
    }

    /// Allocate the final bitstring and return its payload address for a native writer.
    ///
    /// The returned address remains valid while the term is rooted and the heap is not moved.
    // Port of erts/emulator/beam/erl_bits.c (`erts_new_bitstring`), OTP-29.1.1.
    #[inline]
    pub fn bitstring_with_address(&mut self, bit_len: usize) -> (Term, usize) {
        let count = bit_len.div_ceil(8);
        if count <= 64 {
            let hp = self.heap.alloc_halloc(heap_bits_size(bit_len));
            init_heap_bits(hp, bit_len);
            return (Term::from_ptr(hp, 2), hp.wrapping_add(2) as usize);
        }
        let binary = RefcBinary::new_uninit(count);
        let address = binary.as_ptr() as usize;
        let term = self.install_refc_binary(binary, bit_len);
        (term, address)
    }

    /// A sub-binary of `len` bytes at `offset` of a refc binary the caller keeps, as the
    /// driver delivers a slice of its input buffer without copying it
    /// (`driver_deliver_term` with `ERL_DRV_BINARY`, io.c).
    pub fn refc_slice(
        &mut self,
        binary: &RefcBinary,
        offset: usize,
        len: usize,
    ) -> Result<Term, TermError> {
        if offset.checked_add(len).is_none_or(|end| end > binary.len()) {
            return Err(TermError::BadArg);
        }
        self.refc_bits(binary, offset * 8, len * 8)
    }

    /// `erts_refc_inc(&bin->intern.refc, 1)` then `erts_wrap_refc_bitstring(.., bin, data,
    /// offset, size)`: a bitstring of `bit_len` bits at bit `start_bit` of `binary`, the term
    /// holding one more reference to it.
    // Port of erts/emulator/beam/erl_bits.c (erts_wrap_refc_bitstring), OTP-29.1.1.
    pub fn refc_bits(
        &mut self,
        binary: &RefcBinary,
        start_bit: usize,
        bit_len: usize,
    ) -> Result<Term, TermError> {
        if start_bit
            .checked_add(bit_len)
            .is_none_or(|end| end > binary.len().saturating_mul(8))
        {
            return Err(TermError::BadArg);
        }
        let owner = binary.share().ok_or(TermError::SystemLimit)?;
        Ok(self.install_refc_owner(
            owner,
            binary.as_ptr(),
            (binary.len() / 8) as u64,
            start_bit,
            bit_len,
        ))
    }

    /// Wrap a filled refc binary in its heap term: the `erts_build_proc_bin` step after
    /// `erts_bin_nrml_alloc` and the payload writes.
    pub fn refc_binary(&mut self, binary: RefcBinary, bit_len: usize) -> Result<Term, TermError> {
        if bit_len > binary.len().saturating_mul(8) {
            return Err(TermError::BadArg);
        }
        Ok(self.install_refc_binary(binary, bit_len))
    }

    /// `erts_wrap_refc_bitstring`: a bitstring of `size` bits at bit `offset` of `bytes`, which
    /// the Binary `owner` keeps alive; the term's BinRef takes over that reference. `bytes` is
    /// the Binary's own payload, or for a magic Binary (`enif_make_resource_binary`) memory its
    /// resource keeps alive. Always off-heap, whatever the size.
    // Port of erts/emulator/beam/erl_bits.c (erts_wrap_refc_bitstring), OTP-29.1.1.
    pub fn wrap_refc_bitstring(
        &mut self,
        owner: arinsal_alloc::raw::OwnedBinaryRef,
        bytes: *const u8,
        offset: usize,
        size: usize,
    ) -> Term {
        // The overhead is the allocated size of the Binary (`bin->orig_size`).
        let size_words = (owner.capacity().expect("live Binary") / 8) as u64;
        self.install_refc_owner(owner, bytes, size_words, offset, size)
    }

    /// The list of a `term_to_iovec` result: `count` is the most elements the I/O vector
    /// can give (`vlen - 2*fragments`), `segments` its used elements from the last. A
    /// [`IovecSegment::Term`] reuses its input bitstring, shrunk to the element's length; a
    /// [`IovecSegment::Own`] is a sub bitstring of one speculative BinRef to `result_bin`,
    /// linked only when used (else `result_bin` is freed). One `HAlloc` with `HRelease` of
    /// the rest.
    // Port of erts/emulator/beam/external.c (erts_term_to_binary_int, return_normal),
    // OTP-29.1.1.
    pub fn iovec_list(
        &mut self,
        result_bin: RefcBinary,
        segments: impl Iterator<Item = IovecSegment>,
        count: usize,
    ) -> Term {
        const BIN_REF_SIZE: usize = 3;
        const SUB_BITS_SIZE: usize = 5;
        // Max per vec entry, cons + sub binary; then the BinRef for the result bin.
        let hsz = (2 + SUB_BITS_SIZE) * count + BIN_REF_SIZE;
        let start = self.heap.alloc_halloc(hsz);
        let hp_end = start.wrapping_add(hsz);
        let adjustment = result_bin.as_ptr() as usize & 3;
        let size_words = (result_bin.len() / 8) as u64;
        let result_bin = result_bin.into_reference();
        let binary_header = result_bin.header_ptr();
        let result_ref = start;
        let mut hp = start.wrapping_add(BIN_REF_SIZE);
        let mut result = Term::NIL;
        let mut referenced_cbin = false;
        // SAFETY: `[start, hp_end)` is one reservation; each write below stays before
        // `hp_end` (at most `count` segments of cons + sub bitstring after the BinRef). A
        // `Term` segment is a live SubBits of the encoded term (five words).
        unsafe {
            // Speculatively create a BinRef to hold any direct references into the
            // result_bin; it is linked into the off-heap list only when used.
            *result_ref = (2 << 6) | BIN_REF;
            *result_ref.add(1) = binary_header as u64;
            for segment in segments {
                let segment = match segment {
                    IovecSegment::Term { term, len } => {
                        let from = term.raw_ptr();
                        debug_assert_eq!(*from & 63, SUB_BITS);
                        if (len * 8) as u64 != *from.add(3) - *from.add(2) {
                            // A shrunken copy.
                            std::ptr::copy_nonoverlapping(from, hp, SUB_BITS_SIZE);
                            *hp.add(3) = *hp.add(2) + (len * 8) as u64;
                            let segment = Term::from_ptr(hp, 2);
                            hp = hp.add(SUB_BITS_SIZE);
                            segment
                        } else {
                            term
                        }
                    }
                    IovecSegment::Own { offset, len } => {
                        *hp = (4 << 6) | SUB_BITS;
                        *hp.add(1) = binary_header.wrapping_add(4) as u64 & !3;
                        *hp.add(2) = ((adjustment + offset) * 8) as u64;
                        *hp.add(3) = ((adjustment + offset + len) * 8) as u64;
                        *hp.add(4) = Term::from_ptr(result_ref, 2).bits();
                        let segment = Term::from_ptr(hp, 2);
                        hp = hp.add(SUB_BITS_SIZE);
                        referenced_cbin = true;
                        segment
                    }
                };
                *hp = segment.bits();
                *hp.add(1) = result.bits();
                result = Term::from_ptr(hp, 1);
                hp = hp.add(2);
            }
        }
        assert!(hp <= hp_end);
        let words = (hp_end as usize - hp as usize) / 8;
        if words > 0 {
            if self.heap.release_needs_filler(hp_end, hp) {
                store(hp, ((words as u64 - 1) << 6) | POS_BIG);
            }
            self.heap.release(hp_end, hp);
        }
        if referenced_cbin {
            // Ownership has been transferred to the result_ref.
            self.heap
                .link_bin_ref(result_ref, false, size_words, Some(result_bin));
        }
        result
    }

    fn install_refc_binary(&mut self, binary: RefcBinary, bit_len: usize) -> Term {
        let bytes = binary.as_ptr();
        let size_words = (binary.len() / 8) as u64;
        self.install_refc_owner(binary.into_reference(), bytes, size_words, 0, bit_len)
    }

    // Port of erts/emulator/beam/erl_bits.c (erts_wrap_refc_bitstring) and erl_bits.h
    // (erl_sub_bits_init: an unaligned base is rounded down and the start shifted), OTP-29.1.1.
    fn install_refc_owner(
        &mut self,
        binary_owner: arinsal_alloc::raw::OwnedBinaryRef,
        bytes: *const u8,
        size_words: u64,
        start_bit: usize,
        bit_len: usize,
    ) -> Term {
        let binary_header = binary_owner.header_ptr();
        // erts_term_to_binary_int reserves the BinRef with HAlloc before
        // erts_wrap_refc_bitstring; the heap-fragment path is needed when young space is full.
        let ref_ptr = self.heap.alloc_halloc(8);
        let sub_ptr = ref_ptr.wrapping_add(3);
        store(ref_ptr, (2 << 6) | BIN_REF);
        store(ref_ptr.wrapping_add(1), binary_header as u64);
        let sub = crate::raw::init_refc_sub_bits(
            sub_ptr,
            Term::from_ptr(ref_ptr, 2),
            bytes as usize,
            start_bit,
            bit_len,
        );
        self.heap
            .link_bin_ref(ref_ptr, false, size_words, Some(binary_owner));
        sub
    }

    /// A BinRef that only keeps `owner` alive until the next collection sweeps it, linked
    /// into the off-heap list with its overhead, followed by `extra_words` reserved words in
    /// the same allocation (returned). `enif_make_binary` puts the HeapBits copy of a small
    /// NIF binary there; `fill_iovec_with_slice` attaches its copy buffer with none.
    // Port of erts/emulator/beam/erl_nif.c (enif_make_binary, fill_iovec_with_slice: the
    // dummy BinRef on `MSO(env->proc).first` with ERTS_BR_OVERHEAD), OTP-29.1.1.
    pub fn dummy_bin_ref(
        &mut self,
        owner: arinsal_alloc::raw::OwnedBinaryRef,
        extra_words: usize,
    ) -> *mut u64 {
        let size_words = (owner.capacity().expect("live Binary") / 8) as u64;
        let ref_ptr = self.heap.alloc_halloc(3 + extra_words);
        // SAFETY: the allocation reserves the three BinRef words.
        unsafe {
            *ref_ptr = (2 << 6) | BIN_REF;
            *ref_ptr.add(1) = owner.header_ptr() as u64;
        }
        self.heap
            .link_bin_ref(ref_ptr, false, size_words, Some(owner));
        ref_ptr.wrapping_add(3)
    }

    /// `enif_make_binary` of a NIF binary of at most `ERL_ONHEAP_BINARY_LIMIT` bytes: the
    /// Binary moves to a dummy BinRef (so `bytes` stays readable until the NIF returns) and
    /// the term is a HeapBits copy in the same allocation.
    // Port of erts/emulator/beam/erl_nif.c (enif_make_binary, `bin->size <=
    // ERL_ONHEAP_BINARY_LIMIT`), OTP-29.1.1.
    pub fn heap_bits_with_dummy_bin_ref(
        &mut self,
        owner: arinsal_alloc::raw::OwnedBinaryRef,
        bytes: &[u8],
    ) -> Term {
        let words = 2 + bytes.len().div_ceil(8);
        let p = self.dummy_bin_ref(owner, words);
        // SAFETY: `dummy_bin_ref` reserved `words` words at `p` after the BinRef.
        unsafe {
            *p = (((words - 1) as u64) << 6) | HEAP_BITS;
            *p.add(1) = (bytes.len() * 8) as u64;
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.add(2).cast::<u8>(), bytes.len());
        }
        Term::from_ptr(p, 2)
    }

    /// Build an on-heap bitstring by copying two byte ranges directly into its payload.
    ///
    /// The 64-byte bound matches `ERL_ONHEAP_BINARY_LIMIT`; larger bitstrings use the
    /// reference-counted path. Port of erts/emulator/beam/jit/arm/instr_bs.cpp:1882 and
    /// erts/emulator/beam/jit/beam_jit_common.cpp:816-849, OTP-29.1.1.
    pub fn heap_bitstring_from_parts(
        &mut self,
        prefix: &[u8],
        suffix: &[u8],
        bit_len: usize,
    ) -> Result<Term, TermError> {
        let available = prefix.len().saturating_add(suffix.len());
        if bit_len > available.saturating_mul(8) {
            return Err(TermError::BadArg);
        }
        let count = bit_len.div_ceil(8);
        if count > 64 {
            return Err(TermError::SystemLimit);
        }
        let prefix_count = prefix.len().min(count);
        let suffix_count = count - prefix_count;
        self.heap_bitstring_with_data(bit_len, false, |destination| {
            destination[..prefix_count].copy_from_slice(&prefix[..prefix_count]);
            destination[prefix_count..count].copy_from_slice(&suffix[..suffix_count]);
        })
    }

    /// Copy a bit range directly into an on-heap bitstring.
    ///
    /// Port of erts/emulator/beam/erl_bits.c:2641-2673 (`erts_build_sub_bitstring`) and
    /// erts/emulator/beam/erl_bits.h:541 (`copy_binary_to_buffer`), OTP-29.1.1.
    pub fn heap_bitstring_from_range(
        &mut self,
        source: &[u8],
        source_offset: usize,
        bit_len: usize,
    ) -> Result<Term, TermError> {
        self.heap_bitstring_from_range_with_fragment(source, source_offset, bit_len, false)
    }

    fn heap_bitstring_from_range_with_fragment(
        &mut self,
        source: &[u8],
        source_offset: usize,
        bit_len: usize,
        fragment_only: bool,
    ) -> Result<Term, TermError> {
        if source_offset
            .checked_add(bit_len)
            .is_none_or(|end| end > source.len().saturating_mul(8))
        {
            return Err(TermError::BadArg);
        }
        if bit_len.div_ceil(8) > 64 {
            return Err(TermError::SystemLimit);
        }
        self.heap_bitstring_with_data(bit_len, fragment_only, |destination| {
            if !source_offset.is_multiple_of(8) || !bit_len.is_multiple_of(8) {
                destination.fill(0);
            }
            crate::copy::copy_binary_to_buffer(destination, source, source_offset, bit_len);
        })
    }

    /// Build a BIF sub-bitstring, copying results within the on-heap limit.
    ///
    /// Port of erts/emulator/beam/erl_bits.c:2620-2654
    /// (`erts_build_sub_bitstring`), OTP-29.1.1.
    pub fn sub_binary_bif(
        &mut self,
        original: Term,
        start: usize,
        bit_len: usize,
    ) -> Result<Term, TermError> {
        self.sub_binary_inner(original, start, bit_len, true, true)
    }

    fn heap_bitstring_with_data(
        &mut self,
        bit_len: usize,
        fragment_only: bool,
        fill: impl FnOnce(&mut [u8]),
    ) -> Result<Term, TermError> {
        self.heap_bitstring_with_data_len(bit_len, fragment_only, |destination| {
            fill(destination);
            Ok(bit_len)
        })
    }

    fn heap_bitstring_with_data_len(
        &mut self,
        bit_len: usize,
        fragment_only: bool,
        fill: impl FnOnce(&mut [u8]) -> Result<usize, TermError>,
    ) -> Result<Term, TermError> {
        let count = bit_len.div_ceil(8);
        let words = heap_bits_size(bit_len);
        let p = if fragment_only {
            self.heap
                .alloc_fragment_only(words)
                .unwrap_or_else(|| allocation_oom(words, 512))
        } else {
            // Port of erts/emulator/beam/erl_bits.c (erts_new_bitstring_refc), OTP-29.1.1.
            self.heap.alloc_halloc(words)
        };
        init_heap_bits(p, bit_len);
        // SAFETY: the allocation covers the complete heap-bitstring header and rounded payload.
        let written_bits = unsafe {
            let destination = std::slice::from_raw_parts_mut(p.add(2).cast::<u8>(), count);
            let written_bits = fill(destination)?;
            if written_bits > bit_len {
                return Err(TermError::BadArg);
            }
            *p.add(1) = written_bits as u64;
            let written_bytes = written_bits.div_ceil(8);
            if !written_bits.is_multiple_of(8) && written_bytes > 0 {
                destination[written_bytes - 1] &= 0xff << (8 - (written_bits % 8));
            }
            written_bits
        };
        let _ = written_bits;
        Ok(Term::from_ptr(p, 2))
    }
    /// Create a slice of a bitstring, retaining the original owner.
    pub fn sub_binary(
        &mut self,
        original: Term,
        start: usize,
        bit_len: usize,
    ) -> Result<Term, TermError> {
        self.sub_binary_inner(original, start, bit_len, false, false)
    }

    /// Port of erts/emulator/beam/erl_bits.c:2635 (`erts_build_sub_bitstring`), OTP-29.1.1:
    /// extract an on-heap bitstring when `bit_len <= ERL_ONHEAP_BITS_LIMIT`.
    pub fn extracted_sub_binary(
        &mut self,
        original: Term,
        start: usize,
        bit_len: usize,
    ) -> Result<Term, TermError> {
        self.sub_binary_inner(original, start, bit_len, true, false)
    }

    fn sub_binary_inner(
        &mut self,
        original: Term,
        start: usize,
        bit_len: usize,
        copy_bif_small: bool,
        fragment_only: bool,
    ) -> Result<Term, TermError> {
        if !copy_bif_small {
            crate::bits::writable_finalize(original);
        }
        // SAFETY: The original binary and heap remain live during construction.
        let view = unsafe { original.binary_ref() }.ok_or(TermError::BadArg)?;
        if copy_bif_small && !view.bit_len().is_multiple_of(8) {
            return Err(TermError::BadArg);
        }
        if start
            .checked_add(bit_len)
            .is_none_or(|end| end > view.bit_len())
        {
            return Err(TermError::BadArg);
        }
        if copy_bif_small && bit_len.div_ceil(8) <= 64 {
            let source_offset = view
                .start_bit()
                .checked_add(start)
                .ok_or(TermError::BadArg)?;
            return self.heap_bitstring_with_data(bit_len, fragment_only, |destination| {
                if !source_offset.is_multiple_of(8) || !bit_len.is_multiple_of(8) {
                    destination.fill(0);
                }
                crate::copy::copy_binary_to_buffer(
                    destination,
                    view.bytes(),
                    source_offset,
                    bit_len,
                );
            });
        }
        let mut owner = original;
        while owner.header().is_some_and(|h| h & 63 == SUB_BITS) {
            // SAFETY: a live SubBits has its original term in word four.
            owner = Term(unsafe { *owner.raw_ptr().add(4) });
        }
        let small_heap_source = owner.header().is_none_or(|h| h & 63 != BIN_REF);
        if small_heap_source && bit_len.div_ceil(8) <= 64 {
            let source_offset = view
                .start_bit()
                .checked_add(start)
                .ok_or(TermError::BadArg)?;
            return self.heap_bitstring_from_range_with_fragment(
                view.bytes(),
                source_offset,
                bit_len,
                fragment_only,
            );
        }
        if owner.header().is_none_or(|h| h & 63 != BIN_REF) {
            return Err(TermError::BadArg);
        }
        let words = 5;
        let p = if fragment_only {
            self.heap
                .alloc_fragment_only(words)
                .unwrap_or_else(|| allocation_oom(words, 512))
        } else {
            self.heap.alloc_halloc(words)
        };
        let absolute = view.start_bit() + start;
        // SAFETY: `words` reserves one five-word SUB_BITS; its original term is the
        // existing BinRef, which the source heap keeps live.
        unsafe {
            // Port of erts/emulator/beam/erl_bits.c (erts_build_sub_bitstring) and
            // erts_bs_get_binary_2, OTP-29.1.1: a sub-bitstring points at the existing
            // BinRef and neither adds a ProcBin to the off-heap list nor charges the
            // binary to the virtual heap again.
            let volatile = if crate::bits::binary_owner_is_writable(owner) {
                crate::bits::SUB_BITS_VOLATILE
            } else {
                0
            };
            *p = (4 << 6) | SUB_BITS;
            // `base` is the source's resolved ERTS_GET_BITSTRING base: already aligned, and
            // `absolute` already includes the source's alignment adjustment.
            *p.add(1) = view.bytes().as_ptr() as u64 | volatile;
            *p.add(2) = absolute as u64;
            *p.add(3) = (absolute + bit_len) as u64;
            *p.add(4) = owner.bits();
            Ok(Term::from_ptr(p, 2))
        }
    }
    /// Construct a sorted flatmap; last duplicate key wins.
    pub fn flatmap_from_pairs(&mut self, pairs: &[(Term, Term)]) -> Result<Term, TermError> {
        let mut random = || crate::erts_sched_local_random_no_scheduler(0);
        self.flatmap_from_pairs_with_random(pairs, &mut random)
    }

    /// [`flatmap_from_pairs`] using the scheduler random source of the calling erts path.
    pub fn flatmap_from_pairs_with_random(
        &mut self,
        pairs: &[(Term, Term)],
        random: &mut impl FnMut() -> u32,
    ) -> Result<Term, TermError> {
        // Port of erts/emulator/beam/erl_utils.h:267 (erts_cmp_flatmap_keys), OTP-29.1.1.
        let mut sorted: Vec<_> = pairs.iter().copied().enumerate().collect();
        sorted.sort_by(|a, b| flat_key_cmp(a.1.0, b.1.0).cmp(&0).then(a.0.cmp(&b.0)));
        let mut unique: Vec<(Term, Term)> = Vec::with_capacity(sorted.len());
        for (_, pair) in sorted {
            if unique.last().is_some_and(|prior| exact_eq(prior.0, pair.0)) {
                *unique.last_mut().unwrap() = pair;
            } else {
                unique.push(pair);
            }
        }
        if unique.len() > 32 {
            return Ok(crate::hamt::build_hamt_from_unique_with_random(
                &unique, self.heap, random,
            ));
        }
        let keys = self.tuple(&unique.iter().map(|p| p.0).collect::<Vec<_>>())?;
        let values: Vec<Term> = unique.iter().map(|p| p.1).collect();
        self.flatmap_with_key_tuple(keys, &values)
    }
    /// Construct the map of a decoded `MAP_EXT`: the pairs come in stream order, are sorted by
    /// key, and a repeated key is an error.
    // Port of erts/emulator/beam/external.c:5047-5060, 5428-5445 (dec_term maps: the keys are
    // sorted and a duplicate fails the decode), OTP-29.1.1.
    pub fn map_from_decoded_pairs(
        &mut self,
        pairs: &mut [(Term, Term)],
    ) -> Result<Term, TermError> {
        let mut random = || crate::erts_sched_local_random_no_scheduler(0);
        self.map_from_decoded_pairs_with_random(pairs, &mut random)
    }

    /// [`map_from_decoded_pairs`] using the scheduler random source of the calling erts path.
    pub fn map_from_decoded_pairs_with_random(
        &mut self,
        pairs: &mut [(Term, Term)],
        random: &mut impl FnMut() -> u32,
    ) -> Result<Term, TermError> {
        if pairs.is_empty() {
            return self.flatmap_from_pairs_with_random(&[], random);
        }
        pairs.sort_by(|a, b| flat_key_cmp(a.0, b.0).cmp(&0));
        if pairs.windows(2).any(|pair| exact_eq(pair[0].0, pair[1].0)) {
            return Err(TermError::BadArg);
        }
        if pairs.len() > 32 {
            return Ok(crate::hamt::build_hamt_from_unique_with_random(
                pairs, self.heap, random,
            ));
        }
        let keys: Vec<Term> = pairs.iter().map(|pair| pair.0).collect();
        let values: Vec<Term> = pairs.iter().map(|pair| pair.1).collect();
        self.flatmap_from_sorted_arrays(&keys, &values)
    }
    /// Construct a flatmap that shares a sorted key tuple, allocating its header and values.
    ///
    /// Port of erts/emulator/beam/beam_common.c:2203-2283 (`erts_gc_update_map_exact`), OTP-29.1.1.
    pub fn flatmap_with_key_tuple(
        &mut self,
        keys: Term,
        values: &[Term],
    ) -> Result<Term, TermError> {
        // `keys` must be the sorted key tuple of a flatmap with exactly `values.len()` keys (the caller's map).
        if keys.classify() != crate::TermKind::Tuple
            || keys
                .header()
                .is_none_or(|header| (header >> 6) as usize != values.len())
            || values.len() > 32
        {
            return Err(TermError::BadArg);
        }
        let p = self.words(3 + values.len());
        // SAFETY: header, size, keys, values are reserved.
        unsafe {
            *p = MAP_HEADER_FLATMAP;
            *p.add(1) = values.len() as u64;
            *p.add(2) = keys.bits();
            for (i, value) in values.iter().enumerate() {
                *p.add(3 + i) = value.bits();
            }
        }
        Ok(Term::from_ptr(p, 2))
    }
    /// Construct a flatmap from evaluated keys, sorting the owned key tuple in place.
    ///
    /// `keys` must be the fresh tuple produced while evaluating the map expression; OTP sorts
    /// that tuple and the map values together in its `matchMkFlatMap` instruction.
    // Port of erts/emulator/beam/erl_map.c:3218-3252 (erts_usort_flatmap), OTP-29.1.1.
    pub fn flatmap_with_key_tuple_usort(
        &mut self,
        keys: Term,
        values: &[Term],
    ) -> Result<Term, TermError> {
        let map = self.flatmap_with_key_tuple(keys, values)?;
        crate::raw::usort_flatmap_in_place(map);
        Ok(map)
    }
    /// Build a decoded flatmap from already sorted, distinct key and value arrays.
    ///
    /// The key tuple and map share one reservation, as `erts_map_from_ks_and_vs` does.
    pub fn flatmap_from_sorted_arrays(
        &mut self,
        keys: &[Term],
        values: &[Term],
    ) -> Result<Term, TermError> {
        if keys.len() != values.len() || keys.is_empty() || keys.len() > 32 {
            return Err(TermError::BadArg);
        }
        let size = keys.len();
        let words = size
            .checked_mul(2)
            .and_then(|words| words.checked_add(4))
            .ok_or(TermError::SystemLimit)?;
        let mut block = self.reserve_boxed_words(words, 0);
        block.write_header((size as u64) << 6);
        for key in keys {
            block.write_term(*key);
        }
        let key_tuple = block.term_at(0);
        block.write_header(MAP_HEADER_FLATMAP);
        block.write_header(size as u64);
        block.write_term(key_tuple);
        for value in values {
            block.write_term(*value);
        }
        Ok(block.finish_at(size + 1))
    }

    /// Build a flatmap from key and value arrays, sorting the reserved flatmap in place.
    ///
    /// Port of erts/emulator/beam/erl_map.c:673 (`erts_map_from_ks_and_vs`) and :3187
    /// (`erts_validate_and_sort_flatmap`), OTP-29.1.1.
    pub fn flatmap_from_arrays(
        &mut self,
        keys: &[Term],
        values: &[Term],
    ) -> Result<Term, TermError> {
        if keys.len() != values.len() || keys.is_empty() || keys.len() > 32 {
            return Err(TermError::BadArg);
        }
        let size = keys.len();
        let words = size
            .checked_mul(2)
            .and_then(|words| words.checked_add(4))
            .ok_or(TermError::SystemLimit)?;
        let mut block = self.reserve_boxed_words(words, 0);
        block.write_header((size as u64) << 6);
        for key in keys {
            block.write_term(*key);
        }
        let key_tuple = block.term_at(0);
        block.write_header(MAP_HEADER_FLATMAP);
        block.write_header(size as u64);
        block.write_term(key_tuple);
        for value in values {
            block.write_term(*value);
        }

        for ix in 1..size {
            let mut jx = ix;
            while jx > 0 {
                let key = block.term_at(1 + jx);
                let prior = block.term_at(jx);
                match flat_key_cmp(key, prior).cmp(&0) {
                    Ordering::Equal => return Err(TermError::BadArg),
                    Ordering::Greater => break,
                    Ordering::Less => {
                        block.replace_term_at(1 + jx, prior);
                        block.replace_term_at(jx, key);
                        let value_offset = size + 4 + jx;
                        let prior_value_offset = value_offset - 1;
                        let value = block.term_at(value_offset);
                        let prior_value = block.term_at(prior_value_offset);
                        block.replace_term_at(value_offset, prior_value);
                        block.replace_term_at(prior_value_offset, value);
                        jx -= 1;
                    }
                }
            }
        }
        Ok(block.finish_at(size + 1))
    }
    /// Port of erts/emulator/beam/erl_record.c:701-779 (records_create_4), OTP-29.1.1.
    /// Construct a native record, reusing the canonical definition of its module when one
    /// matches (`erts_canonical_record_def`). Fields are supplied in definition order and
    /// stored in atom-index order.
    pub fn native_record(
        &mut self,
        module: Atom,
        name: Atom,
        exported: bool,
        fields: &[(Atom, Term)],
    ) -> Result<Term, TermError> {
        let layout = RecordLayout::new(module, name, exported, fields.iter().map(|(k, _)| *k))?;
        let count = fields.len();
        let order_words = count + usize::from(count != 0);
        let definition_words = 6 + count;
        let mut block = HeapReservation::new(self.heap, order_words + definition_words + 2 + count);
        let mut builder = TermBuilder::new(&mut block);
        let definition = builder.record_definition_tuple(&layout);
        let instance = builder.words(2 + count);
        store(instance, ((1 + count) as u64) << 6 | RECORD);
        for (index, (original, _)) in layout.sorted.iter().enumerate() {
            store(instance.wrapping_add(2 + index), fields[*original].1.bits());
        }
        let canonical = crate::record_table::canonical_definition(&layout).unwrap_or(definition);
        store(instance.wrapping_add(1), canonical.bits());
        Ok(Term::from_ptr(instance, 2))
    }
    /// Port of erts/emulator/beam/beam_file.c:1100-1310 (parse_record_chunk), OTP-29.1.1.
    /// Build the literal `[Definition | DefaultValues]` cons of one compiler-emitted record:
    /// the definition tuple and a tuple of default values in atom-index order, where
    /// `None` (a field without default) is stored as `catch(0)`.
    pub fn native_record_literal(
        &mut self,
        module: Atom,
        name: Atom,
        exported: bool,
        fields: &[(Atom, Option<Term>)],
    ) -> Result<Term, TermError> {
        let layout = RecordLayout::new(module, name, exported, fields.iter().map(|(k, _)| *k))?;
        let definition = self.record_definition_tuple(&layout);
        let defaults: Vec<_> = layout
            .sorted
            .iter()
            .map(|(original_index, _)| fields[*original_index].1.unwrap_or(Term::catch(0)))
            .collect();
        let defaults = self.tuple(&defaults)?;
        Ok(self.cons(definition, defaults))
    }
    // Port of erts/emulator/beam/erl_record.c (records_create_4), OTP-29.1.1.
    fn record_definition_tuple(&mut self, layout: &RecordLayout) -> Term {
        let count = layout.sorted.len();
        let order = if count == 0 {
            crate::global_empty_tuple()
        } else {
            let order = self.words(count + 1);
            store(order, (count as u64) << 6 | ARITY);
            for (index, sorted_index) in layout.order.iter().enumerate() {
                store(
                    order.wrapping_add(1 + index),
                    Term::make_small(*sorted_index as i64).bits(),
                );
            }
            Term::from_ptr(order, 2)
        };
        let def = self.words(6 + count);
        store(def, ((5 + count) as u64) << 6 | ARITY);
        store(def.wrapping_add(1), order.bits());
        store(
            def.wrapping_add(2),
            Term::make_small(i64::from(layout.hash)).bits(),
        );
        store(def.wrapping_add(3), Term::atom(layout.module).bits());
        store(def.wrapping_add(4), Term::atom(layout.name).bits());
        store(def.wrapping_add(5), layout.exported_term().bits());
        for (index, (_, key)) in layout.sorted.iter().enumerate() {
            store(def.wrapping_add(6 + index), Term::atom(*key).bits());
        }
        Term::from_ptr(def, 2)
    }
    /// Copy a native record with selected field replacements.
    pub fn update_native_record(
        &mut self,
        snapshot: &RecordSnapshot,
        changes: &[(Atom, Term)],
    ) -> Result<Term, TermError> {
        if changes.is_empty() {
            return Ok(snapshot.instance);
        }
        let mut values = snapshot.values.clone();
        for (key, value) in changes {
            let Some(original_index) = snapshot.fields.iter().position(|field| field == key) else {
                return Err(TermError::BadArg);
            };
            let sorted_index = snapshot.fields[..original_index]
                .iter()
                .filter(|field| field.0 < key.0)
                .count()
                + snapshot.fields[original_index + 1..]
                    .iter()
                    .filter(|field| field.0 < key.0)
                    .count();
            let slot = values.get_mut(sorted_index).ok_or(TermError::BadArg)?;
            *slot = *value;
        }
        Ok(self.native_record_instance(snapshot.definition, &values))
    }
    /// Build an instance of `definition` from field values in atom-index order.
    pub fn native_record_instance(&mut self, definition: Term, values: &[Term]) -> Term {
        let instance = self.words(2 + values.len());
        // SAFETY: instance has header, definition pointer, and all field values.
        unsafe {
            *instance = ((1 + values.len()) as u64) << 6 | RECORD;
            *instance.add(1) = definition.bits();
            for (i, value) in values.iter().enumerate() {
                *instance.add(2 + i) = value.bits();
            }
        }
        Term::from_ptr(instance, 2)
    }
    /// Construct a local fun, with a two-word head and captured environment.
    /// The runtime fun table owns the entry after this builder returns.
    pub fn local_fun(&mut self, entry: &FunEntry, free: &[Term]) -> Result<Term, TermError> {
        let entry = crate::fun::fun_entry_get_or_make_stub(entry);
        let header =
            crate::fun::local_header(entry.arity, free.len()).ok_or(TermError::SystemLimit)?;
        let p = self.words(2 + free.len());
        // SAFETY: header, entry pointer, and environment words were reserved.
        unsafe {
            *p = header;
            *p.add(1) = std::ptr::from_ref(entry) as u64;
            for (i, value) in free.iter().enumerate() {
                *p.add(2 + i) = value.bits();
            }
        }
        Ok(Term::from_ptr(p, 2))
    }
    /// Construct an export fun with no environment.
    pub fn export_fun(&mut self, entry: Arc<ExportEntry>) -> Term {
        let entry =
            crate::fun::export_get_or_make_stub(entry.module(), entry.function(), entry.arity());
        // The fun is `entry`'s shared lambda; decoders pass the entry
        // `erts_export_get_or_make_stub` found.
        // Port of erts/emulator/beam/export.c:44-56 (create_shared_lambda), OTP-29.1.1.
        crate::fun::export_lambda_entry(entry)
    }

    /// Construct the shared lambda for an MFA through the runtime export table.
    // Port of erts/emulator/beam/export.c:228-242 (`erts_export_get_or_make_stub`), OTP-29.1.1.
    pub fn export_fun_by_mfa(
        &mut self,
        module: crate::Atom,
        function: crate::Atom,
        arity: u32,
    ) -> Term {
        crate::fun::export_lambda(module, function, arity)
    }

    /// Build the heap object referenced by a global `Export.lambda` literal.
    pub(crate) fn export_fun_in_heap(&mut self, entry: &ExportEntry) -> Term {
        let p = self.words(2);
        store(p, crate::fun::export_header(entry.arity()));
        store(p.wrapping_add(1), std::ptr::from_ref(entry) as u64);
        Term::from_ptr(p, 2)
    }
    /// Construct an external pid with the OTP four-word ExternalThing head.
    pub fn external_pid(&mut self, node: Node, index: u32, serial: u32) -> Term {
        let p = self.words(4);
        // SAFETY: four words are reserved; `link_node` stores the counted node word.
        unsafe {
            *p = (3 << 6) | EXTERNAL_PID;
            *p.add(1) = std::ptr::from_ref(node.entry()) as u64;
            *p.add(2) = 0;
            *p.add(3) = (index as u64) | ((serial as u64) << 32);
        }
        self.heap.link_node(p, node);
        Term::from_ptr(p, 2)
    }
    /// Construct an external port.
    pub fn external_port(&mut self, node: Node, id: u64) -> Term {
        let p = self.words(4);
        // SAFETY: four words are reserved; `link_node` stores the counted node word.
        unsafe {
            *p = (3 << 6) | EXTERNAL_PORT;
            *p.add(1) = std::ptr::from_ref(node.entry()) as u64;
            *p.add(2) = 0;
            *p.add(3) = id;
        }
        self.heap.link_node(p, node);
        Term::from_ptr(p, 2)
    }
    /// Construct an external ordinary or pid reference.
    // Port of erts/emulator/beam/erl_term.h:1142-1161 (ExternalThing layout), OTP-29.1.1.
    pub fn external_ref(&mut self, node: Node, ids: &[u32]) -> Result<Term, TermError> {
        check_external_ref(ids)?;
        let words = 3 + (ids.len() + 1).div_ceil(2);
        let p = self.words(words);
        // SAFETY: words includes the external head and packed 32-bit count and ids.
        unsafe {
            *p = (((words - 1) as u64) << 6) | EXTERNAL_REF;
            *p.add(1) = std::ptr::from_ref(node.entry()) as u64;
            *p.add(2) = 0;
            *p.add(3) = ids.len() as u64;
            // Heap words are not cleared on allocation; the id words are OR-ed together.
            for word in 4..words {
                *p.add(word) = 0;
            }
            for (i, id) in ids.iter().enumerate() {
                let index = i + 1;
                let slot = p.add(3 + index / 2);
                if index % 2 == 0 {
                    *slot |= *id as u64;
                } else {
                    *slot |= (*id as u64) << 32;
                }
            }
        }
        self.heap.link_node(p, node);
        Ok(Term::from_ptr(p, 2))
    }
    /// Construct an ordinary local reference (three 32-bit components).
    #[inline]
    pub fn local_ref(&mut self, ids: [u32; 3]) -> Term {
        Term::local_ref(self.heap, ids)
    }

    /// Construct a local PID reference with its creator PID term.
    pub fn local_pid_ref(&mut self, ids: [u32; 3], pid: Term) -> Result<Term, TermError> {
        Term::local_pid_ref(self.heap, ids, pid)
    }

    /// Construct a local PID reference from its serialized creator PID words.
    pub fn local_pid_ref_from_words(
        &mut self,
        ids: [u32; 3],
        pid_low: u32,
        pid_high: u32,
    ) -> Result<Term, TermError> {
        Term::local_pid_ref_from_words(self.heap, ids, pid_low, pid_high)
    }
}

/// A boxed heap object filled in order after one contiguous allocation.
pub struct HeapBlockBuilder {
    start: usize,
    words: usize,
    written: usize,
    slot_base: HeapTermSlot,
}

impl HeapBlockBuilder {
    /// Append consecutive header and term words after one reservation.
    // erts initializes a `HAlloc`ed block with plain stores: the size was fixed by the caller
    // before the allocation, so nothing here can fail.
    #[inline(always)]
    pub(crate) fn write_words(&mut self, values: &[u64]) {
        debug_assert!(self.written + values.len() <= self.words);
        for (offset, value) in values.iter().copied().enumerate() {
            crate::raw::store(
                self.start + (self.written + offset) * std::mem::size_of::<u64>(),
                value,
            );
        }
        self.written += values.len();
    }

    /// Append a non-term header word to the reserved object.
    #[inline(always)]
    pub fn write_header(&mut self, value: u64) {
        self.write_word(value)
    }

    /// Append an Erlang term to the reserved object.
    #[inline(always)]
    pub fn write_term(&mut self, value: Term) {
        self.write_word(value.bits())
    }

    /// Append a previously saved term word, such as one popped from a HAMT build stack.
    #[inline(always)]
    pub fn write_term_bits(&mut self, value: u64) {
        self.write_word(value)
    }

    /// Append reserved words from last to first, as the HAMT builder's stack pop loop does.
    #[inline(always)]
    pub fn write_term_bits_reversed(&mut self, values: &[u64]) {
        debug_assert!(self.written + values.len() <= self.words);
        for (offset, value) in values.iter().rev().enumerate() {
            crate::raw::store(
                self.start + (self.written + offset) * std::mem::size_of::<u64>(),
                *value,
            );
        }
        self.written += values.len();
    }

    /// A boxed term at a previously initialized word offset in the reservation.
    pub fn term_at(&self, word_offset: usize) -> Term {
        debug_assert!(word_offset < self.written);
        Term::from_ptr((self.start as *mut u64).wrapping_add(word_offset), 2)
    }

    /// Replace a term in an initialized slot of the reservation.
    pub fn replace_term_at(&mut self, word_offset: usize, term: Term) {
        debug_assert!(word_offset < self.written);
        crate::raw::store(
            self.start + word_offset * std::mem::size_of::<u64>(),
            term.bits(),
        );
    }

    /// Identify a term slot in the reserved object before it is initialized.
    pub fn term_slot(&self, word_offset: usize) -> Result<HeapTermSlot, TermError> {
        if word_offset >= self.words {
            return Err(TermError::BadArg);
        }
        if self.slot_base.indexed {
            Ok(HeapTermSlot::index(
                self.slot_base
                    .value
                    .checked_add(word_offset)
                    .ok_or(TermError::BadArg)?,
            ))
        } else {
            Ok(HeapTermSlot::address(
                self.start
                    .checked_add(word_offset * std::mem::size_of::<u64>())
                    .ok_or(TermError::BadArg)?,
            ))
        }
    }

    /// Initialize consecutive tuple slots as a reverse `dec_term` work chain.
    // Port of the `tuple_loop` slot chain in erts/emulator/beam/external.c (dec_term), OTP-29.1.1.
    #[inline(always)]
    pub fn write_next_chain(
        &self,
        first_word_offset: usize,
        count: usize,
        continuation: Option<HeapTermSlot>,
    ) -> Result<HeapTermSlot, TermError> {
        let end = first_word_offset
            .checked_add(count)
            .filter(|end| first_word_offset > 0 && *end <= self.words)
            .ok_or(TermError::BadArg)?;
        if count == 0 || !self.slot_base.indexed {
            return Err(TermError::BadArg);
        }
        let base = (self.start as *mut u64).wrapping_sub(self.slot_base.value);
        let mut next = match continuation {
            Some(slot) if slot.indexed => base.wrapping_add(slot.value) as usize,
            Some(_) => return Err(TermError::BadArg),
            None => 0,
        };
        let first = self
            .slot_base
            .value
            .checked_add(first_word_offset)
            .ok_or(TermError::BadArg)?;
        for offset in (first_word_offset..end).rev() {
            let index = self
                .slot_base
                .value
                .checked_add(offset)
                .ok_or(TermError::BadArg)?;
            store((self.start as *mut u64).wrapping_add(offset), next as u64);
            next = base.wrapping_add(index) as usize;
        }
        Ok(HeapTermSlot::index(first))
    }

    /// Initialize the final cell of a decoded external list as the chain's tail.
    // Port of the final-cell setup in erts/emulator/beam/external.c (dec_term, LIST_EXT), OTP-29.1.1.
    #[inline(always)]
    pub fn write_list_tail(
        &self,
        continuation: Option<HeapTermSlot>,
    ) -> Result<HeapTermSlot, TermError> {
        if self.words < 2 || !self.words.is_multiple_of(2) || !self.slot_base.indexed {
            return Err(TermError::BadArg);
        }
        let car_offset = self.words - 2;
        let cdr_offset = self.words - 1;
        let car = self
            .slot_base
            .value
            .checked_add(car_offset)
            .ok_or(TermError::BadArg)?;
        let cdr = self
            .slot_base
            .value
            .checked_add(cdr_offset)
            .ok_or(TermError::BadArg)?;
        let base = (self.start as *mut u64).wrapping_sub(self.slot_base.value);
        let continuation = match continuation {
            Some(slot) if slot.indexed => base.wrapping_add(slot.value) as usize,
            Some(_) => return Err(TermError::BadArg),
            None => 0,
        };
        store(
            (self.start as *mut u64).wrapping_add(cdr_offset),
            continuation as u64,
        );
        // external.c:4592 `objp[0] = (Eterm) (objp+1)`: the last car links to its own cdr,
        // where the list tail is decoded.
        store(
            (self.start as *mut u64).wrapping_add(car_offset),
            base.wrapping_add(cdr) as u64,
        );
        Ok(HeapTermSlot::index(car))
    }

    /// Link decoded list cells from the end toward the first unfilled element slot.
    // Port of the LIST_EXT loop in erts/emulator/beam/external.c (dec_term), OTP-29.1.1.
    #[inline(always)]
    pub fn write_list_chain(
        &self,
        first_cell: usize,
        count: usize,
        mut chain: HeapTermSlot,
    ) -> Result<HeapTermSlot, TermError> {
        let cells = self.words / 2;
        let end = first_cell
            .checked_add(count)
            .filter(|end| count > 0 && *end < cells && self.words.is_multiple_of(2))
            .ok_or(TermError::BadArg)?;
        if !self.slot_base.indexed || !chain.indexed {
            return Err(TermError::BadArg);
        }
        let base = (self.start as *mut u64).wrapping_sub(self.slot_base.value);
        for cell in (first_cell..end).rev() {
            let car_offset = cell.checked_mul(2).ok_or(TermError::BadArg)?;
            let cdr_offset = car_offset.checked_add(1).ok_or(TermError::BadArg)?;
            let car = self
                .slot_base
                .value
                .checked_add(car_offset)
                .ok_or(TermError::BadArg)?;
            let next_cell =
                Term::from_ptr((self.start as *mut u64).wrapping_add(cdr_offset + 1), 1);
            store(
                (self.start as *mut u64).wrapping_add(cdr_offset),
                next_cell.bits(),
            );
            store(
                (self.start as *mut u64).wrapping_add(car_offset),
                base.wrapping_add(chain.value) as u64,
            );
            chain = HeapTermSlot::index(car);
        }
        Ok(chain)
    }

    /// Return a list term pointing at two words in the reserved object.
    pub fn list_at(&self, word_offset: usize) -> Result<Term, TermError> {
        if word_offset >= self.words.saturating_sub(1) {
            return Err(TermError::BadArg);
        }
        Ok(Term::from_ptr(
            (self.start as *mut u64).wrapping_add(word_offset),
            1,
        ))
    }

    #[inline(always)]
    fn write_word(&mut self, value: u64) {
        debug_assert!(self.written < self.words);
        let slot = (self.start as *mut u64).wrapping_add(self.written);
        store(slot, value);
        self.written += 1;
    }

    /// Finish after every reserved word has been initialized.
    #[inline(always)]
    pub fn finish(self) -> Term {
        self.finish_at(0)
    }

    /// Finish and return a boxed term whose header starts at `word_offset`.
    pub fn finish_at(self, word_offset: usize) -> Term {
        debug_assert!(self.written == self.words && word_offset < self.words);
        Term::from_ptr((self.start as *mut u64).wrapping_add(word_offset), 2)
    }
}

/// A contiguous list reservation returned by [`TermBuilder::reserve_cons_list`].
pub struct ConsListBuilder {
    start: usize,
    len: usize,
    written: usize,
    head: Term,
    first_cdr: Option<usize>,
    last_cdr: Option<usize>,
}

impl ConsListBuilder {
    /// Build the reservation by prepending an exact reverse-order sequence to `tail`.
    /// The size check is outside the loop so each cell follows the HAlloc/CONS sequence directly.
    /// Port of `while(n--) { res = CONS(hp, value, res); hp += 2; }` in
    /// `erts/emulator/beam/erl_map.c:1222-1225` and :2277-2280, OTP-29.1.1.
    #[inline]
    pub fn prepend_exact_with_tail(
        self,
        mut values: impl Iterator<Item = Term>,
        tail: Term,
    ) -> Term {
        assert_eq!(self.written, 0, "an exact reservation is filled at once");
        let mut head = tail;
        let mut cell = self.start as *mut u64;
        let mut valid = true;
        for _ in 0..self.len {
            let value = values.next().unwrap_or_else(|| {
                valid = false;
                Term::NIL
            });
            store(cell, value.bits());
            store(cell.wrapping_add(1), head.bits());
            head = Term::from_ptr(cell, 1);
            cell = cell.wrapping_add(2);
        }
        valid &= values.next().is_none();
        assert!(valid, "the iterator yields exactly the reserved length");
        head
    }

    /// Build a list directly from a flatmap's stored tagged-word array.
    ///
    /// Port of the indexed `while(n--) { CONS(hp, ks[n], res); hp += 2; }`
    /// loops in erts/emulator/beam/erl_map.c:1222-1225 and :2277-2280,
    /// OTP-29.1.1.
    #[inline]
    pub fn prepend_exact_words_with_tail(
        self,
        values: &[u64],
        tail: Term,
    ) -> Result<Term, TermError> {
        if self.written != 0 || values.len() != self.len {
            return Err(TermError::BadArg);
        }
        let mut head = tail;
        let mut cell = self.start as *mut u64;
        for &value in values.iter().rev() {
            store(cell, value);
            store(cell.wrapping_add(1), head.bits());
            head = Term::from_ptr(cell, 1);
            cell = cell.wrapping_add(2);
        }
        Ok(head)
    }

    /// Build a tuple's list from element pairs, in the same order as `tuple_to_list_1`.
    ///
    /// OTP's optimized `while (n--)` copy handles two tuple elements per loop branch.
    // Port of erts/emulator/beam/bif.c:3762-3777 (tuple_to_list_1), OTP-29.1.1.
    #[inline(always)]
    pub fn prepend_tuple_words_with_tail(
        self,
        values: &[u64],
        tail: Term,
    ) -> Result<Term, TermError> {
        if self.written != 0 || values.len() != self.len {
            return Err(TermError::BadArg);
        }
        let mut head = tail;
        let mut cell = self.start as *mut u64;
        let (pairs, remainder) = values.as_chunks::<2>();
        if let Some(&value) = remainder.first() {
            store(cell, value);
            store(cell.wrapping_add(1), head.bits());
            head = Term((cell as u64).wrapping_add(1));
            cell = cell.wrapping_add(2);
        }
        for pair in pairs.iter().rev() {
            store(cell, pair[1]);
            store(cell.wrapping_add(1), head.bits());
            head = Term((cell as u64).wrapping_add(1));
            cell = cell.wrapping_add(2);

            store(cell, pair[0]);
            store(cell.wrapping_add(1), head.bits());
            head = Term((cell as u64).wrapping_add(1));
            cell = cell.wrapping_add(2);
        }
        Ok(head)
    }

    /// Fill the next reserved cons cell as an independent pair and return its term.
    /// Port of `CONS(hp, key, value)` in `erts/emulator/beam/erl_map.c:521`, OTP-29.1.1.
    #[inline(always)]
    pub fn cons_cell(&mut self, head: Term, tail: Term) -> Result<Term, TermError> {
        if self.written == self.len {
            return Err(TermError::BadArg);
        }
        let cell = (self.start as *mut u64).wrapping_add(2 * self.written);
        store(cell, head.bits());
        store(cell.wrapping_add(1), tail.bits());
        self.written += 1;
        Ok(Term::from_ptr(cell, 1))
    }

    /// Fill a bounded run of independent cons cells and report each leaf term.
    ///
    /// The output range is checked once before the loop, then the pointer advances like
    /// `hp += 2` in the bulk HAMT constructors. This keeps the per-entry loop free of a
    /// repeated destination-capacity check while remaining bounded by the reservation.
    /// Port of leaf construction in erts/emulator/beam/erl_map.c:513-531 and :732-739,
    /// OTP-29.1.1.
    #[inline(always)]
    pub fn fill_cons_cells_with(
        &mut self,
        count: usize,
        mut pairs: impl Iterator<Item = (Term, Term)>,
        mut on_cell: impl FnMut(usize, Term, Term, Term),
    ) -> Result<(), TermError> {
        let end = self
            .written
            .checked_add(count)
            .ok_or(TermError::SystemLimit)?;
        if end > self.len {
            return Err(TermError::BadArg);
        }
        let mut cell = (self.start as *mut u64).wrapping_add(2 * self.written);
        for index in self.written..end {
            let (head, tail) = pairs.next().ok_or(TermError::BadArg)?;
            store(cell, head.bits());
            store(cell.wrapping_add(1), tail.bits());
            on_cell(index, head, tail, Term::from_ptr(cell, 1));
            cell = cell.wrapping_add(2);
            self.written = index + 1;
        }
        Ok(())
    }

    /// Allocate the next cell and link it to the list built so far.
    ///
    /// Push values in reverse output order to match `res = CONS(hp, value, res); hp += 2`.
    /// Port of `CONS(hp, key, res)` in `erts/emulator/beam/erl_map.c:1225` and :2280.
    #[inline(always)]
    pub fn prepend(&mut self, value: Term) -> Result<(), TermError> {
        if self.written == self.len {
            return Err(TermError::BadArg);
        }
        let index = self.written;
        let cell = (self.start as *mut u64).wrapping_add(2 * index);
        store(cell, value.bits());
        store(cell.wrapping_add(1), self.head.bits());
        if index == 0 {
            self.first_cdr = Some(cell.wrapping_add(1) as usize);
        }
        self.head = Term::from_ptr(cell, 1);
        self.written += 1;
        Ok(())
    }

    /// Append one decoded list head in input order, linking it after the previous cell.
    /// Port of the forward `dec_term` LIST_EXT cell writes in external.c, OTP-29.1.1.
    #[inline(always)]
    pub fn append(&mut self, value: Term) -> Result<(), TermError> {
        if self.written == self.len {
            return Err(TermError::BadArg);
        }
        let cell = (self.start as *mut u64).wrapping_add(2 * self.written);
        store(cell, value.bits());
        store(cell.wrapping_add(1), Term::NIL.bits());
        let term = Term::from_ptr(cell, 1);
        if let Some(last_cdr) = self.last_cdr {
            store(last_cdr as *mut u64, term.bits());
        } else {
            self.head = term;
            self.first_cdr = Some(cell.wrapping_add(1) as usize);
        }
        self.last_cdr = Some(cell.wrapping_add(1) as usize);
        self.written += 1;
        Ok(())
    }

    /// Prepend a bounded run using the caller's exact count, checking capacity once per chunk.
    ///
    /// This keeps a resumable map projection's inner loop to the `CONS` stores and pointer
    /// advance used by `hashmap_keys`/`hashmap_values` in erl_map.c:2827-2879.
    #[inline]
    pub fn prepend_chunk(
        &mut self,
        count: usize,
        mut values: impl Iterator<Item = Term>,
    ) -> Result<(), TermError> {
        let end = self
            .written
            .checked_add(count)
            .ok_or(TermError::SystemLimit)?;
        if end > self.len {
            return Err(TermError::BadArg);
        }
        if count == 0 {
            return Ok(());
        }

        let mut cell = (self.start as *mut u64).wrapping_add(2 * self.written);
        if self.written == 0 {
            self.first_cdr = Some(cell.wrapping_add(1) as usize);
        }
        let mut head = self.head;
        for _ in 0..count {
            let value = values.next().ok_or(TermError::BadArg)?;
            store(cell, value.bits());
            store(cell.wrapping_add(1), head.bits());
            head = Term::from_ptr(cell, 1);
            cell = cell.wrapping_add(2);
        }
        self.head = head;
        self.written = end;
        Ok(())
    }

    /// Finish the list with `tail`; every reserved cell must have been filled.
    #[inline(always)]
    pub fn finish(self, tail: Term) -> Result<Term, TermError> {
        if self.written != self.len {
            return Err(TermError::BadArg);
        }
        if self.len == 0 {
            return Ok(tail);
        }
        store(
            self.last_cdr
                .or(self.first_cdr)
                .expect("nonempty list has a cdr slot") as *mut u64,
            tail.bits(),
        );
        Ok(self.head)
    }

    /// Finish a reservation filled with independent cons cells.
    pub fn finish_cells(self) -> Result<(), TermError> {
        if self.written == self.len {
            Ok(())
        } else {
            Err(TermError::BadArg)
        }
    }
}

impl Term {
    /// Construct an ordinary local reference (three 32-bit components) directly on any heap.
    #[inline]
    pub fn local_ref(heap: &mut (impl HeapAlloc + ?Sized), ids: [u32; 3]) -> Self {
        Self::local_ref_with_pid(heap, ids, None)
    }

    /// Allocate an ordinary local reference before obtaining its scheduler counter values.
    // Port of erts/emulator/beam/erl_bif_unique.c (`make_ref_0`), OTP-29.1.1.
    #[inline]
    pub fn local_ref_with_ids(
        heap: &mut (impl HeapAlloc + ?Sized),
        ids: impl FnOnce() -> [u32; 3],
    ) -> Option<Self> {
        crate::raw::local_ref_with_ids(heap, ids)
    }

    /// Allocate an ordinary local reference with process `HAlloc` and heap-fragment fallback.
    // Port of erts/emulator/beam/erl_bif_unique.c (`make_ref_0`), OTP-29.1.1.
    #[inline]
    pub fn local_ref_with_process_heap(
        heap: &mut ProcessHeap,
        ids: impl FnOnce() -> [u32; 3],
    ) -> Self {
        crate::raw::local_ref_with_process_heap(heap, ids)
    }

    /// Construct a local PID reference with its three reference numbers and creator PID.
    ///
    /// Port of erts/emulator/beam/erl_term.h:905-919 (`write_pid_ref_thing`), OTP-29.1.1.
    pub fn local_pid_ref(
        heap: &mut (impl HeapAlloc + ?Sized),
        ids: [u32; 3],
        pid: Term,
    ) -> Result<Self, TermError> {
        let pid_data = pid.as_pid_data().ok_or(TermError::BadArg)?;
        let pid_word = pid.tagged_word();
        debug_assert_eq!(Term(pid_word).as_pid_data(), Some(pid_data));
        Ok(Self::local_ref_with_pid(heap, ids, Some(pid_word)))
    }

    /// Construct a local PID reference from the serialized creator PID words.
    pub fn local_pid_ref_from_words(
        heap: &mut (impl HeapAlloc + ?Sized),
        ids: [u32; 3],
        pid_low: u32,
        pid_high: u32,
    ) -> Result<Self, TermError> {
        let pid_data = u64::from(pid_low) | (u64::from(pid_high) << 32);
        if Term(pid_data).as_pid_data().is_none() {
            return Err(TermError::BadArg);
        }
        Ok(Self::local_ref_with_pid(heap, ids, Some(pid_data)))
    }

    // Port of erts/emulator/beam/erl_term.h:844-919 (`write_ref_thing` / `write_pid_ref_thing`), OTP-29.1.1.
    fn local_ref_with_pid(
        heap: &mut (impl HeapAlloc + ?Sized),
        mut ids: [u32; 3],
        pid_data: Option<u64>,
    ) -> Self {
        if pid_data.is_some() {
            // Port of erts/emulator/beam/erl_bif_unique.h:108 (`ERTS_REF1_PID_MARKER_BIT__`),
            // OTP-29.1.1.
            ids[1] |= 1 << 16;
        }
        let words = if pid_data.is_some() { 4 } else { 3 };
        let p = heap.alloc_halloc(words);
        crate::raw::write_ref_thing(p, ids, pid_data);
        Term::from_ptr(p, 2)
    }
}

impl<'a, H: HeapAlloc + ?Sized> TermBuilder<'a, H> {
    /// `NEW_FUN_EXT` of `dec_term` after the module, index, uniq and pid were decoded: the
    /// `ErlFunThing` at `funp` (`ERL_FUN_SIZE + num_free` words the decoder took before) gets
    /// its header and entry; the environment words stay for the `next` chain.
    // Port of erts/emulator/beam/external.c (dec_term, NEW_FUN_EXT), OTP-29.1.1.
    pub fn init_decoded_fun(
        funp: crate::raw::HeapSlotPtr,
        entry: &FunEntry,
        free: usize,
    ) -> Result<Term, TermError> {
        let entry = crate::fun::fun_entry_get_or_make_stub(entry);
        let header = crate::fun::local_header(entry.arity, free).ok_or(TermError::SystemLimit)?;
        funp.store(header);
        funp.offset(1).store(std::ptr::from_ref(entry) as u64);
        Ok(Term::from_ptr(funp.as_ptr(), 2))
    }

    /// `RECORD_EXT` of `dec_term`: the canonical definition and the instance; the field value
    /// words, in the order of the encoded keys, are returned for the `next` chain.
    // Port of erts/emulator/beam/external.c (dec_term, RECORD_EXT) and erl_record.c
    // (erts_canonical_record_def), OTP-29.1.1.
    pub fn decoded_native_record(
        &mut self,
        module: Atom,
        name: Atom,
        exported: bool,
        keys: &[Atom],
    ) -> Result<(Term, Vec<crate::raw::HeapSlotPtr>), TermError> {
        let layout = RecordLayout::new(module, name, exported, keys.iter().copied())?;
        let definition = match crate::record_table::canonical_definition(&layout) {
            Some(canonical) => canonical,
            None => TermBuilder::new(&mut *self.heap).record_definition_tuple(&layout),
        };
        let count = keys.len();
        let ptr = self.words(2 + count);
        store(ptr, ((1 + count) as u64) << 6 | RECORD);
        store(ptr.wrapping_add(1), definition.bits());
        let base = crate::raw::HeapSlotPtr::from_ptr(ptr).ok_or(TermError::BadArg)?;
        let slots = layout
            .order
            .iter()
            .map(|sorted_index| base.offset(2 + sorted_index))
            .collect();
        Ok((Term::from_ptr(ptr, 2), slots))
    }
}

impl<'a, H: HeapAlloc + ?Sized> TermBuilder<'a, H> {
    /// Box a reference to an opaque owner for NIF resources and future native handles.
    pub fn magic_ref(&mut self, owner: crate::MagicBin) -> Term {
        let p = self.words(3);
        // Port of erts/emulator/beam/erl_term.h:883-890 (write_magic_ref_thing), OTP-29.1.1:
        // an ErtsMRefThing is header, magic binary pointer and the off-heap `next` slot.
        // erts_mk_magic_ref links the thing at the head of the off-heap list and charges
        // `mb->orig_size` to the virtual binary heap.
        store(p, crate::REF_THING_HEADER);
        store(p.wrapping_add(1), crate::MagicBin::as_ptr(&owner) as u64);
        store(p.wrapping_add(2), 0);
        let words = (owner.orig_size() / 8) as u64;
        self.heap.link_magic_ref(p, owner);
        self.heap.add_bin_vheap(words);
        Term::from_ptr(p, 2)
    }
}

/// Borrowed bitstring view. An unaligned slice includes the surrounding bytes;
/// `start_bit` and `bit_len` identify the significant bit interval.
pub struct BinaryRef<'a> {
    bytes: &'a [u8],
    start: usize,
    bits: usize,
    referenced_size: usize,
    off_heap: bool,
    refc: bool,
}
impl<'a> BinaryRef<'a> {
    /// Whole backing bytes; unused bits may be present at the ends.
    pub fn bytes(&self) -> &'a [u8] {
        self.bytes
    }
    /// Number of significant bits.
    pub fn bit_len(&self) -> usize {
        self.bits
    }
    /// Starting bit within the backing data.
    pub fn start_bit(&self) -> usize {
        self.start
    }
    /// Size in bytes of the backing binary owner, or the heap bitstring itself.
    pub fn referenced_size(&self) -> usize {
        self.referenced_size
    }
    /// Whether an off-heap binary (refc, external or writable) owns the bytes, like a
    /// non-null `BinRef` from `ERTS_GET_BITSTRING_REF` in erts; on-heap bitstrings do not.
    pub fn is_off_heap(&self) -> bool {
        self.off_heap
    }
    /// Whether a reference-counted `Binary` owns the backing bytes.
    pub fn is_refc(&self) -> bool {
        self.refc
    }
}
impl Term {
    /// Borrow a binary's underlying bytes.
    ///
    /// # Safety
    /// The owning heap and any off-heap binary owner must remain live. No
    /// writable append may run while a view of its owner is retained.
    // Port of erts/emulator/beam/erl_bits.h:376-405 (`ERTS_GET_BITSTRING_REF`), OTP-29.1.1.
    #[inline(always)]
    pub unsafe fn binary_ref<'a>(self) -> Option<BinaryRef<'a>> {
        let header = self.header()?;
        // SAFETY: The header determines the initialized object layout.
        let p = unsafe { self.raw_ptr() };
        if header & 63 == HEAP_BITS {
            // SAFETY: HeapBits has size in word 1 and data starting in word 2.
            let bits = unsafe { *p.add(1) } as usize;
            // SAFETY: HeapBits data begins at word two.
            let base = unsafe { p.add(2).cast::<u8>() };
            // SAFETY: The builder allocated ceil(bits / 8) data bytes.
            let bytes = unsafe { std::slice::from_raw_parts(base, bits.div_ceil(8)) };
            Some(BinaryRef {
                bytes,
                start: 0,
                bits,
                referenced_size: bits.div_ceil(8),
                off_heap: false,
                refc: false,
            })
        } else if header & 63 == SUB_BITS {
            // SAFETY: SUB_BITS stores base_flags, start/end and a live original in words 1-4.
            let (base_flags, start, end, original) = unsafe {
                (
                    *p.add(1),
                    *p.add(2) as usize,
                    *p.add(3) as usize,
                    Term(*p.add(4)),
                )
            };
            let off_heap = original.header().is_some_and(|h| h & 63 == BIN_REF);
            let (refc, referenced_size) = if off_heap {
                // Port of erts/emulator/beam/erl_bif_binary.c:2520-2530, OTP-29.1.1.
                // SAFETY: original is a retained BinRef and the caller prevents mutation.
                unsafe {
                    let owner = *original.raw_ptr().add(1);
                    (true, *(owner as *const u64).add(3) as usize)
                }
            } else {
                // SAFETY: a match context may refer directly to live HeapBits data.
                (false, unsafe {
                    (*original.raw_ptr().add(1) as usize).div_ceil(8)
                })
            };
            let base = if base_flags & crate::bits::SUB_BITS_VOLATILE == 0 {
                (base_flags & !3) as *const u8
            } else {
                // `ERTS_LIKELY(!erl_sub_bits_was_writable(_sb))`: this arm is the cold one.
                std::hint::cold_path();
                // A writable source may move at any point: follow `br->val->orig_bytes`, and
                // cache it once the Binary is no longer writable.
                // SAFETY: a volatile SUB_BITS always refers to a live BinRef whose `val` is a
                // plain Binary header, and the owning process is the only writer of this term.
                unsafe {
                    let binary = *original.raw_ptr().add(1) as *const u64;
                    let base = binary.add(crate::bits::BINARY_HEADER_WORDS).cast::<u8>();
                    if *binary & crate::bits::BINARY_FLAG_WRITABLE == 0 {
                        *p.cast_mut().add(1) = base as u64;
                    }
                    base
                }
            };
            // SAFETY: The original allocation keeps this bit interval live from `base`.
            let bytes = unsafe { std::slice::from_raw_parts(base, end.div_ceil(8)) };
            Some(BinaryRef {
                bytes,
                start,
                bits: end - start,
                referenced_size,
                off_heap,
                refc,
            })
        } else {
            None
        }
    }
}
#[cfg(test)]
mod heap_block_tests {
    use super::{HeapAlloc, ProcessHeap, TemporaryHeapFactory, Term, TermBuilder, VecHeap, pflags};

    #[test]
    fn clear_for_exit_releases_heap_storage_and_preserves_the_process_prefix() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        // Port of erts/emulator/beam/erl_process.c:13394 (delete_process) and
        // erl_gc.c:2101 (erts_deallocate_young_generation): heap ownership ends, while the
        // process prefix remains available to the post-exit scheduler path.
        let mut heap = ProcessHeap::with_words(64);
        heap.abi.self_pid = 0x1234;
        heap.abi.fcalls = 3882;
        heap.abi.i = crate::ErtsCodePtr::from_addr(0x1111);
        heap.abi.current = 0x2222_usize as *const core::ffi::c_void;
        heap.abi.flags = pflags::F_FORCE_GC;
        heap.abi.def_arg_reg[5] = Term(4000);
        heap.abi.exc.fvalue = 0x3333;
        heap.abi
            .state
            .store(0x4444, std::sync::atomic::Ordering::Relaxed);
        heap.clear_for_exit();
        similar_asserts::assert_eq!(heap.abi.self_pid, 0x1234);
        similar_asserts::assert_eq!(heap.abi.fcalls, 3882);
        similar_asserts::assert_eq!(heap.abi.i, crate::ErtsCodePtr::from_addr(0x1111));
        similar_asserts::assert_eq!(heap.abi.current, 0x2222_usize as *const core::ffi::c_void);
        similar_asserts::assert_eq!(heap.abi.flags, pflags::F_FORCE_GC);
        similar_asserts::assert_eq!(heap.abi.def_arg_reg[5].tagged_word(), 4000);
        similar_asserts::assert_eq!(heap.abi.exc.fvalue, 0x3333);
        similar_asserts::assert_eq!(
            heap.abi.state.load(std::sync::atomic::Ordering::Relaxed),
            0x4444
        );
        assert!(heap.abi.heap.is_null());
        assert!(heap.abi.hend.is_null());
        similar_asserts::assert_eq!(heap.abi.heap_sz, 0);
        similar_asserts::assert_eq!(heap.abi.mbuf_sz, 0);
    }

    #[test]
    fn clear_for_exit_frees_the_temporary_heap_fragment_of_an_abandoned_generation() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut heap = ProcessHeap::with_words(64);
        heap.delay_collection(1);
        assert!(heap.has_abandoned_heap());
        heap.clear_for_exit();
        assert!(!heap.has_abandoned_heap());
        assert!(heap.abi.heap.is_null());
        assert!(heap.abi.mbuf.is_empty());
        assert!(!heap.has_flag(pflags::F_ABANDONED_HEAP_USE));
    }

    #[test]
    fn positive_bignum_block_leaves_digits_for_incremental_fill() {
        let mut heap = VecHeap::new();
        let mut block = TermBuilder::new(&mut heap).pos_bignum_block(3).unwrap();
        let term = block.term_at(0);
        for digit in [11, 22, 33] {
            block.write_header(digit);
        }
        similar_asserts::assert_eq!(block.finish_at(0), term);
        similar_asserts::assert_eq!(
            term.with_bignum_digits_mut(|digits| digits.to_vec()),
            Some(vec![11, 22, 33])
        );
    }

    #[test]
    fn temporary_factory_grows_and_keeps_prior_terms_stable() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut heap = TemporaryHeapFactory::new();
        let first = TermBuilder::new(&mut heap)
            .tuple(&[Term::small(17).unwrap()])
            .unwrap();
        let values = (0..400).map(|value| Term::small(value).unwrap());
        let list = TermBuilder::new(&mut heap).list_from_iter(values);

        // SAFETY: Both terms are allocated by `heap`, which remains alive through these reads.
        let tuple_value = unsafe { first.tuple_ref().unwrap().get(0).unwrap() };
        similar_asserts::assert_eq!(tuple_value, Term::small(17).unwrap());
        similar_asserts::assert_eq!(crate::term_sequence(list).unwrap().len(), 400);
    }

    #[test]
    #[ignore = "timing: cargo test --release -p arinsal_term heap_fragment_cycle_bench -- --ignored --nocapture"]
    fn heap_fragment_cycle_bench() {
        std::thread::spawn(|| {
            similar_asserts::assert_eq!(
                arinsal_alloc::register_thread(arinsal_alloc::ThreadKind::Scheduler(1)),
                Ok(1)
            );
            let mut state = 0x2545_f491_4f6c_dd1d_u64;
            let mut next = move || {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state
            };
            let cycles: usize = std::env::var("FRAG_CYCLES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(200_000);
            let mut heap = ProcessHeap::with_words(64);
            let mut best = f64::MAX;
            for _ in 0..5 {
                let started = std::time::Instant::now();
                for _ in 0..cycles {
                    for _ in 0..26 {
                        std::hint::black_box(heap.heap_fragment(1 + (next() % 12) as usize));
                    }
                    // free_message_buffer(c_p->mbuf), as a collection does.
                    drop(heap.abi.mbuf.take());
                    heap.abi.mbuf_sz = 0;
                }
                best = best.min(started.elapsed().as_nanos() as f64 / (cycles as f64 * 26.0));
            }
            eprintln!("heap fragment path: {best:.2} ns per alloc+free pair");
        })
        .join()
        .unwrap();
    }

    #[test]
    fn hrelease_returns_the_tail_to_the_young_heap_or_the_newest_fragment() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut heap = ProcessHeap::with_words(64);
        let block = heap.alloc_halloc(8);
        let endp = block.wrapping_add(8);
        heap.hrelease(endp, endp);
        similar_asserts::assert_eq!(heap.abi.htop, endp);
        heap.hrelease(endp, block.wrapping_add(3));
        similar_asserts::assert_eq!(heap.abi.htop, block.wrapping_add(3));

        // Larger than the young heap: `HAlloc` takes a heap fragment.
        let fragment = heap.alloc_halloc(200);
        similar_asserts::assert_eq!(heap.mbuf_size(), 200);
        heap.hrelease(fragment.wrapping_add(200), fragment.wrapping_add(5));
        similar_asserts::assert_eq!(heap.mbuf_size(), 5);
        similar_asserts::assert_eq!(heap.abi.htop, block.wrapping_add(3));
    }

    #[test]
    fn vec_heap_reset_reuses_the_first_chunk_and_discards_overflow() {
        let mut heap = VecHeap::with_initial_chunk_words(8);
        let first = heap.alloc(8).unwrap();
        heap.alloc(8).unwrap();
        similar_asserts::assert_eq!(heap.chunks.len(), 2);

        heap.reset(8);

        similar_asserts::assert_eq!(heap.chunks.len(), 1);
        similar_asserts::assert_eq!(heap.alloc(8).unwrap(), first);
    }

    #[test]
    fn heap_realloc_preserves_words_and_can_shrink() {
        use crate::raw::heap_words::heap_realloc;
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut heap = ProcessHeap::with_words(64);
        assert!(heap.abi.old_heap.is_null());
        super::store(heap.abi.heap, 0x1111);
        super::store(heap.abi.heap.wrapping_add(3), 0x2222);
        super::store(heap.abi.heap.wrapping_add(60), 0x3333);
        let grown = heap_realloc(heap.abi.heap, heap.abi.heap_sz, 128);
        heap.set_young_heap(grown, 128);
        similar_asserts::assert_eq!(heap.capacity_words(), 128);
        similar_asserts::assert_eq!(super::load(grown), 0x1111);
        similar_asserts::assert_eq!(super::load(grown.wrapping_add(3)), 0x2222);
        similar_asserts::assert_eq!(super::load(grown.wrapping_add(60)), 0x3333);
        let shrunk = heap_realloc(heap.abi.heap, heap.abi.heap_sz, 32);
        heap.set_young_heap(shrunk, 32);
        similar_asserts::assert_eq!(heap.capacity_words(), 32);
        similar_asserts::assert_eq!(super::load(shrunk), 0x1111);
        similar_asserts::assert_eq!(super::load(shrunk.wrapping_add(3)), 0x2222);
    }

    #[test]
    fn heap_fragment_reuses_hallocx_extra_words() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut heap = ProcessHeap::with_words(1);
        let first = heap.heap_fragment_with_extra(2, 200);
        let second = heap.heap_fragment_with_extra(3, 200);

        similar_asserts::assert_eq!(
            second as usize,
            first as usize + 2 * std::mem::size_of::<u64>()
        );
        similar_asserts::assert_eq!(heap.mbuf_size(), 5);
        let released_to = second as usize + std::mem::size_of::<u64>();
        let end = (second as usize + 3 * std::mem::size_of::<u64>()) as *mut u64;
        heap.release(end, released_to as *mut u64);
        similar_asserts::assert_eq!(heap.mbuf_size(), 3);
        similar_asserts::assert_eq!(heap.heap_fragment_with_extra(1, 200) as usize, released_to);
    }
}
