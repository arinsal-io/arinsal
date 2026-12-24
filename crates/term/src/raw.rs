//! Raw heap word access for the collector: the one place where `crates/term` code that
//! moves objects dereferences a heap address. Callers pass addresses, never references, and
//! uphold the contract of each primitive.
//!
//! The second half of the file is the typed accessor set for validated terms ([`Cons`],
//! [`Tuple`], [`boxed_header`]); it is public so that BIF loops outside this crate can walk
//! lists and tuples with erts-shaped code while staying in safe Rust.
//! Ports of erts/emulator/beam/erl_term.h and binary.c, OTP-29.1.1.
//! The `eq` array reads port erts/emulator/beam/utils.c.

use crate::{ARITY, BIN_REF, HEAP_BITS, Header, HeapAlloc, ProcessHeap, SUB_BITS, Term, TermError};
use arinsal_alloc::typed::{
    ErtsAlcType, erts_alloc, erts_alloc_enomem, erts_alloc_fnf, erts_free, erts_realloc,
};
use std::cell::UnsafeCell;
use std::marker::PhantomData;
use std::mem::{ManuallyDrop, MaybeUninit};
use std::ptr::NonNull;
use std::sync::atomic::Ordering;

pub(crate) mod bignum;
pub(crate) mod bignum_div;
pub(crate) mod erl_bits;
mod erl_map;
mod off_heap;
pub(crate) use erl_bits::{
    AlignedBinaryBytes, copy_bits_fwd, erts_cmp_bits, erts_get_aligned_binary_bytes,
    with_unaligned_binary_bytes,
};
pub use erl_bits::{
    UninitBitstring, copy_binary_to_buffer, copy_binary_to_buffer_raw, erts_bs_start_match_3,
    writable_bytes_mut,
};
pub use erl_map::boxed_object_words;
pub use erl_map::{HashMapNode, HxNodeArray, hashmap_from_array, hashmap_subtree_size};
pub(crate) use erl_map::{boxed_term_range, produce_heap};
pub(crate) use erl_map::{hashmap_iterator_init, hashmap_iterator_next};
pub(crate) use erl_map::{hxnode, node_cmp_hash, node_cmp_key, swap_nodes};
pub(crate) use off_heap::{OffHeapHeader, OffHeapSlot};

// SAFETY: The pointers address the process's own blocks and immutable code. Scheduler ownership
// transfers the process as a whole, with concurrent field access governed by the process locks.
unsafe impl Send for crate::NativeAbi {}
// SAFETY: Shared references expose only copies of the pointer words.
unsafe impl Sync for crate::NativeAbi {}

// SAFETY: The heap is address-stable, and its shared readers only access immutable allocations.
// The heap's mutation methods require an exclusive borrow.
unsafe impl Sync for crate::VecHeap {}

/// `ErtsCodePtr`: an instruction or continuation pointer into BEAM/BeamAsm code (`const void *`).
// Port of erts/emulator/beam/sys.h:465 (`typedef const void *ErtsCodePtr`),
// beam_code.h, and erl_term.h:1373-1383 (`_is_legal_cp`, `make_cp`, `is_CP`, `cp_val`),
// OTP-29.1.1.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct ErtsCodePtr(*const core::ffi::c_void);

impl ErtsCodePtr {
    /// Null code pointer (`NULL`).
    pub const NULL: Self = Self(core::ptr::null());

    /// Construct a code pointer from a raw code address.
    #[inline(always)]
    pub const fn from_addr(addr: usize) -> Self {
        Self(addr as *const core::ffi::c_void)
    }

    /// Construct a code pointer from a raw C pointer (`const void *`).
    #[inline(always)]
    pub const fn from_ptr(ptr: *const core::ffi::c_void) -> Self {
        Self(ptr)
    }

    /// Raw C pointer representation (`ErtsCodePtr` in FFI).
    #[inline(always)]
    pub const fn as_ptr(self) -> *const core::ffi::c_void {
        self.0
    }

    /// Numeric code address (`0` when null).
    #[inline(always)]
    pub fn addr(self) -> usize {
        self.0 as usize
    }

    /// Whether this code pointer is null.
    #[inline(always)]
    pub fn is_null(self) -> bool {
        self.0.is_null()
    }

    /// Non-null numeric address, or `None` when null.
    #[inline(always)]
    pub fn non_null_addr(self) -> Option<usize> {
        let addr = self.addr();
        (addr != 0).then_some(addr)
    }

    /// `_is_legal_cp`: whether the low two tag bits (`_CPMASK`) are zero so this code pointer
    /// can be stored as a tagged CP word on an Erlang stack.
    // Port of erts/emulator/beam/erl_term.h:1373 (`_is_legal_cp`), OTP-29.1.1.
    #[inline(always)]
    pub fn is_legal_cp(self) -> bool {
        is_cp(self.addr() as u64)
    }

    /// `make_cp(x)`: encode a legal continuation pointer as a stack `Term`.
    // Port of erts/emulator/beam/erl_term.h:1374-1376 (`make_cp`) and erl_term.c:214, OTP-29.1.1.
    #[inline(always)]
    pub fn make_cp(self) -> Term {
        debug_assert!(
            self.is_legal_cp(),
            "make_cp: unaligned code pointer {:p}",
            self.0
        );
        Term(self.addr() as u64)
    }

    /// `cp_val(x)`: decode a stack `Term` carrying a CP back into an `ErtsCodePtr`.
    // Port of erts/emulator/beam/erl_term.h:1381-1383 (`cp_val`) and erl_term.c:215, OTP-29.1.1.
    #[inline(always)]
    pub fn from_cp(word: Term) -> Self {
        debug_assert!(is_cp(word.0), "cp_val: word {:#x} is not a CP", word.0);
        Self::from_addr(usize::try_from(word.0).unwrap())
    }
}

impl Default for ErtsCodePtr {
    #[inline(always)]
    fn default() -> Self {
        Self::NULL
    }
}

/// `is_CP(x)`: whether a raw word has the continuation-pointer tag bits (`0b00`) used by erts.
// Port of erts/emulator/beam/erl_term.h:1378-1379 (`is_CP`), OTP-29.1.1.
#[inline(always)]
pub const fn is_cp(word: u64) -> bool {
    word & 3 == 0
}

/// `make_cp(x)`: encode a legal continuation pointer as a stack `Term`.
// Port of erts/emulator/beam/erl_term.h:1374-1376 (`make_cp`) and erl_term.c:214, OTP-29.1.1.
#[inline(always)]
pub fn make_cp(ptr: ErtsCodePtr) -> Term {
    ptr.make_cp()
}

/// `cp_val(x)`: decode a stack `Term` carrying a CP back into an `ErtsCodePtr`.
// Port of erts/emulator/beam/erl_term.h:1381-1383 (`cp_val`) and erl_term.c:215, OTP-29.1.1.
#[inline(always)]
pub fn cp_val(word: Term) -> ErtsCodePtr {
    ErtsCodePtr::from_cp(word)
}

impl ProcessHeap {
    /// Allocate `words`, with `extra` available if allocation needs a new fragment.
    // Port of erts/emulator/beam/erl_vm.h:154-160 (HAllocX), OTP-29.1.1.
    #[inline(always)]
    pub fn alloc_halloc_with_extra(&mut self, words: usize, extra: usize) -> *mut u64 {
        // SAFETY: self owns both the heap and its fragment list.
        unsafe { halloc(self, words, extra) }
    }

    /// Extend the newest fragment or link a new one to the process's fragment list.
    // Port of erts/emulator/beam/utils.c:135-192 (erts_heap_alloc), OTP-29.1.1.
    pub fn heap_fragment_with_extra(&mut self, words: usize, extra: usize) -> *mut u64 {
        // SAFETY: self owns the process's fragment list.
        unsafe { erts_heap_alloc(self, words, extra) }
    }
}

// Port of erts/emulator/beam/erl_process.h:997-999 (HEAP_LIMIT), OTP-29.1.1.
#[inline(always)]
pub(crate) fn heap_limit_addr(htop: *mut u64, stop: *mut u64) -> usize {
    let top = htop as usize;
    let red = (stop as usize).wrapping_sub(crate::erl_vm_h::s_redzone_bytes());
    top.max(red)
}

/// A heap pointer tied to the exclusive borrow of the allocation's owner.
// Port of the `Eterm *` returned by HAlloc/HeapOnlyAlloc, erl_vm.h, OTP-29.1.1.
#[repr(transparent)]
struct Hp<'h>(NonNull<u64>, PhantomData<&'h mut [MaybeUninit<u64>]>);

/// Reserved heap words that can be consumed by an in-place term constructor.
/// The heap remains borrowed until initialization consumes the reservation.
// Port of HAlloc/HeapOnlyAlloc in erts/emulator/beam/erl_vm.h, OTP-29.1.1.
#[must_use]
pub struct Uninit<'h> {
    hp: Hp<'h>,
    words: usize,
}

impl<'h> From<&'h mut [u64]> for Uninit<'h> {
    /// Borrow an initialized scratch array for term construction.
    // Port of erts/emulator/beam/erl_term.h (CONS and TUPLEn), OTP-29.1.1.
    #[inline]
    fn from(words: &'h mut [u64]) -> Self {
        let (hp, len) = (words.as_mut_ptr(), words.len());
        Self::from_allocation(words, hp, len)
    }
}

impl<'h> From<&'h mut [MaybeUninit<u64>]> for Uninit<'h> {
    /// Borrow an uninitialized scratch array for term construction.
    // Port of erts/emulator/beam/erl_term.h (CONS and TUPLEn), OTP-29.1.1.
    #[inline]
    fn from(words: &'h mut [MaybeUninit<u64>]) -> Self {
        let (hp, len) = (words.as_mut_ptr().cast(), words.len());
        Self::from_allocation(words, hp, len)
    }
}

impl<'h> From<&'h mut arinsal_alloc::typed::AllocBlock> for Uninit<'h> {
    /// Borrow allocator-owned temporary heap words.
    // Port of erts/emulator/beam/erl_trace.c (trace_port_receive), OTP-29.1.1.
    #[inline]
    fn from(block: &'h mut arinsal_alloc::typed::AllocBlock) -> Self {
        let (hp, len) = (block.as_mut_ptr(), block.len());
        Self::from_allocation(block, hp, len)
    }
}

/// A term writer asked for more words than its `HAlloc` reservation holds.
///
/// Out of line and argument-free: the bound check in [`Uninit::take`] and [`Uninit::into_ptr`]
/// stays a compare and branch, with no formatting or panic location in the caller.
#[cold]
#[inline(never)]
fn heap_reservation_overrun() -> ! {
    panic!("term size differs from its heap reservation")
}

impl<'h> Uninit<'h> {
    /// Consume the reservation as uninitialized words and its starting heap pointer.
    // Port of HAlloc in erts/emulator/beam/erl_vm.h, OTP-29.1.1.
    #[inline(always)]
    pub fn into_words(self) -> (&'h mut [MaybeUninit<u64>], *mut u64) {
        let hp = self.hp.0.as_ptr();
        // SAFETY: this reservation exclusively borrows its owner and covers these words.
        let words = unsafe { std::slice::from_raw_parts_mut(hp.cast(), self.words) };
        (words, hp)
    }

    /// Tie an existing allocation to its owner. `hp` must name `words` newly reserved words
    /// belonging to that owner, including a non-null cursor for an empty reservation.
    #[inline(always)]
    pub(crate) fn from_allocation(_owner: &'h mut impl ?Sized, hp: *mut u64, words: usize) -> Self {
        // SAFETY: the allocator supplies a non-null cursor even for a zero-word reservation.
        let hp = unsafe { NonNull::new_unchecked(hp) };
        Self {
            hp: Hp(hp, PhantomData),
            words,
        }
    }

    /// Consume the reservation for the writer of all `words` words.
    ///
    /// erts sizes `HAlloc` for the `TUPLEn`/`CONS` written at `hp` and checks it only in
    /// DEBUG builds. This safe API keeps the bound in release as one compare and a branch to
    /// a cold out-of-line panic, so the caller's register allocation stays as without it.
    #[inline(always)]
    pub(crate) fn into_ptr(self, words: usize) -> *mut u64 {
        if words != self.words {
            heap_reservation_overrun();
        }
        self.hp.0.as_ptr()
    }

    /// Partition an allocation at the word offset used to advance the erts heap cursor.
    // Port of `hp += size` after TUPLE/CONS, erts/emulator/beam/erl_term.h, OTP-29.1.1.
    #[inline(always)]
    pub fn split_at(mut self, words: usize) -> (Self, Self) {
        let prefix = self.take(words);
        (prefix, self)
    }

    /// Take the prefix and advance the remaining reservation.
    ///
    /// erts sizes its `HAlloc` for the `hp += size` steps that follow and checks them only in
    /// DEBUG builds. This safe API keeps the bound in release as one compare and a branch to
    /// a cold out-of-line panic, so the caller's register allocation stays as without it.
    // Port of `hp += size` after TUPLE/CONS, erts/emulator/beam/erl_term.h, OTP-29.1.1.
    #[inline(always)]
    pub fn take(&mut self, words: usize) -> Self {
        if words > self.words {
            heap_reservation_overrun();
        }
        // SAFETY: the bound above keeps the split within the allocation or at its
        // one-past-end cursor.
        let next = unsafe { self.hp.0.add(words) };
        let hp = std::mem::replace(&mut self.hp, Hp(next, PhantomData));
        self.words -= words;
        Self { hp, words }
    }

    /// Write `CONS(hp, car, cdr)` into this reservation.
    // Port of erts/emulator/beam/erl_term.h (CONS), OTP-29.1.1.
    #[inline(always)]
    pub fn cons_at(self, car: Term, cdr: Term) -> Term {
        cons_at(self.into_ptr(2), car, cdr)
    }

    /// Tag the last cell of the reserved list prefix before the caller fills it.
    // Port of erts/emulator/beam/dist.c (erts_internal_dist_spawn_request_4), OTP-29.1.1.
    #[inline]
    pub fn last_cons(&self) -> Term {
        assert!(self.words >= 2);
        make_list(self.hp.0.as_ptr().wrapping_add(self.words - 2))
    }

    /// Write one option cell at the high end of the remaining prefix.
    /// The caller sets the last CDR to the reusable tail before exposing the list.
    // Port of erts/emulator/beam/dist.c (erts_internal_dist_spawn_request_4), OTP-29.1.1.
    #[inline]
    pub fn cons_from_end(&mut self, car: Term) -> Term {
        assert!(self.words >= 2);
        self.words -= 2;
        let hp = self.hp.0.as_ptr().wrapping_add(self.words);
        cons_at(hp, car, make_list(hp.wrapping_sub(2)))
    }

    /// Whether every word in this reservation was taken.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.words == 0
    }

    /// The reserved cursor saved across slices of a trapping binary-to-list conversion.
    // Port of erts/emulator/beam/binary.c (ErtsB2LState.hp), OTP-29.1.1.
    #[inline]
    pub fn into_bin_list_cursor(self, bytes: usize) -> usize {
        self.into_ptr(2 * bytes).expose_provenance()
    }

    // Port of erts/emulator/beam/erl_record.c (erl_create_local_native_record), OTP-29.1.1.
    pub(crate) fn record_instance(self, definition: Term, values: &[Term]) -> Term {
        let hp = self.into_ptr(2 + values.len());
        write_record_instance(hp, definition, values.len(), |index| values[index])
    }

    // Port of erts/emulator/beam/erl_term.h (MAKE_FUN_HEADER) and external.c
    // (dec_term, NEW_FUN_EXT), OTP-29.1.1.
    pub(crate) fn local_fun(self, entry: &crate::FunEntry, free: &[Term]) -> Term {
        let hp = self.into_ptr(2 + free.len());
        store_at(
            hp,
            crate::fun::local_fun_header(entry.arity, u8::try_from(free.len()).unwrap()),
        );
        store_at(hp.wrapping_add(1), std::ptr::from_ref(entry) as u64);
        for (index, value) in free.iter().enumerate() {
            store_at(hp.wrapping_add(2 + index), value.bits());
        }
        Term::from_ptr(hp, 2)
    }

    // Port of erts_make_list_from_utf8_buf in erts/emulator/beam/erl_unicode.c, OTP-29.1.1.
    pub(crate) fn prepend_reverse_iter(
        self,
        mut values: impl DoubleEndedIterator<Item = Term>,
    ) -> Term {
        let cells = self.words / 2;
        let mut hp = self.hp.0.as_ptr();
        let mut tail = Term::NIL;
        for _ in 0..cells {
            let value = values
                .next_back()
                .expect("iterator matches the reservation");
            tail = cons_at(hp, value, tail);
            hp = hp.wrapping_add(2);
        }
        debug_assert!(values.next_back().is_none());
        tail
    }
}

/// Reserve uninitialized words via `HAlloc` without collecting the heap.
// Port of HAlloc in erts/emulator/beam/erl_vm.h, OTP-29.1.1.
#[inline(always)]
pub fn halloc_uninit(heap: &mut (impl HeapAlloc + ?Sized), words: usize) -> Uninit<'_> {
    heap.halloc(words)
}

impl crate::ProcessHeap {
    /// Write `ErtsRecordInstance` at HTOP. The caller ensures room before writing and advances
    /// HTOP only after every explicit field has matched the definition.
    // Port of erts/emulator/beam/erl_record.c (erl_create_local_native_record,
    // erl_update_native_record), OTP-29.1.1.
    pub fn write_record_at_htop(
        &mut self,
        definition: Term,
        field_count: usize,
        field: impl FnMut(usize) -> Term,
    ) -> Term {
        debug_assert!(self.heap_words_left() >= field_count + 2);
        write_record_instance(self.abi.htop, definition, field_count, field)
    }
}

// Port of erts/emulator/beam/erl_record.h (ErtsRecordInstance, MAKE_RECORD_HEADER), OTP-29.1.1.
fn write_record_instance(
    hp: *mut u64,
    definition: Term,
    field_count: usize,
    mut field: impl FnMut(usize) -> Term,
) -> Term {
    store_at(hp, ((1 + field_count) as u64) << 6 | crate::RECORD);
    store_at(hp.wrapping_add(1), definition.bits());
    for index in 0..field_count {
        store_at(hp.wrapping_add(2 + index), field(index).bits());
    }
    Term::from_ptr(hp, 2)
}

/// Allocate `words` from HTOP, or from the process's fragment list when its heap is full.
// Port of erts/emulator/beam/erl_vm.h:154-160 (HAllocX), OTP-29.1.1.
///
/// # Safety
/// The caller owns the heap cursors and fragment list of the live process at `p`.
#[inline(always)]
pub unsafe fn halloc(p: *mut ProcessHeap, words: usize, extra: usize) -> *mut u64 {
    // SAFETY: MAIN covers HTOP.
    let top = unsafe { (*p).abi.htop };
    // SAFETY: MAIN covers the heap start.
    let heap = unsafe { (*p).abi.heap };
    if heap.is_null() || {
        // SAFETY: MAIN covers the live heap's stack cursor.
        let stop = unsafe { (*p).abi.stop };
        (heap_limit_addr(top, stop).wrapping_sub(top as usize) >> 3) < words
    } {
        // SAFETY: the caller owns the process fragment list under MAIN.
        return unsafe { erts_heap_alloc(p, words, extra) };
    }
    // SAFETY: MAIN permits advancing HTOP into the space checked above.
    unsafe { (*p).abi.htop = top.wrapping_add(words) };
    top
}

// Port of erts/emulator/beam/erl_bif_info.c (erts_bld_bin_list, bld_magic_ref_bin_list),
// OTP-29.1.1. Each BinRef and magic reference keeps its binary alive through both passes.
pub(crate) fn process_info_bin_list(
    process: &ProcessHeap,
    magic: bool,
    mut builder: Option<&mut crate::TermBuilder<'_, BlockHeap<'_>>>,
) -> (usize, Term) {
    let mut words = 0;
    let mut list = Term::NIL;
    for_each_process_info_binary(process, magic, |binary, size| {
        words += 6
            + 2 * usize::from(binary as u64 > crate::MAX_SMALL as u64)
            + 2 * usize::from(size as u64 > crate::MAX_SMALL as u64);
        if let Some(builder) = builder.as_deref_mut() {
            let count = Term::make_small(process_info_binary_refcount(binary, magic) as i64);
            let address = builder.int_from_u64(binary as u64);
            let size = builder.int_from_u64(size as u64);
            let row = builder.tuple3(address, size, count);
            list = builder.cons(row, list);
        }
    });
    (words, list)
}

pub(crate) fn for_each_process_info_binary(
    process: &ProcessHeap,
    magic: bool,
    mut visit: impl FnMut(usize, usize),
) {
    let ordinary_heads = [process.abi.off_heap.first, process.abi.wrt_bins]
        .into_iter()
        .chain(
            heap_frag::iter(process.abi.mbuf.as_ptr()).map(|fragment| fragment.off_heap_first()),
        );
    let heads = ordinary_heads.take(if magic { 1 } else { usize::MAX });
    for mut head in heads {
        while head != 0 {
            use crate::heap::{OffHeapKind, off_heap_node_kind};
            let kind = off_heap_node_kind(head);
            if (magic && kind == OffHeapKind::Magic) || (!magic && kind == OffHeapKind::BinRef) {
                let address = usize::try_from(load(head + 8)).unwrap();
                let size = if magic {
                    // SAFETY: this live magic reference holds the count for the binary header.
                    let binary =
                        unsafe { &*std::ptr::with_exposed_provenance::<crate::MagicRef>(address) };
                    binary.orig_size()
                } else {
                    usize::try_from(load(address + 24)).unwrap()
                };
                visit(address, size);
            }
            head = usize::try_from(load(head + 16)).unwrap();
        }
    }
}

pub(crate) fn process_info_binary_refcount(address: usize, magic: bool) -> usize {
    if magic {
        // SAFETY: called during a live process off-heap walk, which holds this magic binary.
        unsafe { &*std::ptr::with_exposed_provenance::<crate::MagicRef>(address) }.refc()
    } else {
        // SAFETY: the live BinRef retains an aligned Binary.intern.refc word.
        unsafe {
            &*std::ptr::with_exposed_provenance::<std::sync::atomic::AtomicUsize>(address + 16)
        }
        .load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl crate::HeapFactoryBuilder<'_> {
    /// Build the sized list of binary references or magic references in this factory block.
    // Port of erts/emulator/beam/erl_bif_info.c (process_info_aux), OTP-29.1.1.
    pub fn build_process_info_bin_list(&mut self, magic: bool) -> Term {
        let words = self.words_left().expect("bounded factory block");
        if words == 0 {
            return Term::NIL;
        }
        let start = self
            .alloc_halloc(words)
            .cast::<std::mem::MaybeUninit<u64>>();
        // SAFETY: the factory reserved exactly this block and no other reader uses its words.
        let memory = unsafe { std::slice::from_raw_parts_mut(start, words) };
        let mut block = BlockHeap::over_uninit(memory);
        let mut builder = crate::TermBuilder::new(&mut block);
        let (used, list) = process_info_bin_list(self.process_heap(), magic, Some(&mut builder));
        debug_assert_eq!(used, words);
        list
    }
}

// Port of erts/emulator/beam/utils.c:135-192 (erts_heap_alloc), OTP-29.1.1.
#[cold]
#[inline(never)]
unsafe fn erts_heap_alloc(p: *mut ProcessHeap, words: usize, extra: usize) -> *mut u64 {
    // SAFETY: MAIN owns the fragment list.
    let mbuf = unsafe { &mut (*p).abi.mbuf };
    if let Some(bp) = mbuf.head() {
        let used = bp.used_size();
        if words <= bp.alloc_size() - used {
            bp.set_used_size(used + words);
            // SAFETY: MAIN owns the count of words used in process fragments.
            unsafe { (*p).abi.mbuf_sz += words };
            return bp.mem().wrapping_add(used);
        }
    }
    // SAFETY: MAIN owns the used-word count, which is disjoint from the borrowed list.
    let mbuf_sz = unsafe { &mut (*p).abi.mbuf_sz };
    erts_heap_alloc_new_fragment(mbuf, words, extra, mbuf_sz)
}

// Port of erts/emulator/beam/utils.c:171-191 (erts_heap_alloc), OTP-29.1.1.
// Keep the allocator's register-save frame off the existing-fragment path.
#[cold]
#[inline(never)]
fn erts_heap_alloc_new_fragment(
    mbuf: &mut heap_frag::MbufList,
    words: usize,
    extra: usize,
    mbuf_sz: &mut usize,
) -> *mut u64 {
    let bp = heap_frag::HeapFrag::new_message_buffer(words.wrapping_add(extra), words);
    mbuf.push(bp);
    *mbuf_sz += words;
    bp.mem()
}

pub(crate) fn clear_for_exit(p: &mut ProcessHeap) {
    // SAFETY: the unique heap borrow owns the off-heap chain and writable binary list.
    unsafe { cleanup_process_off_heap(p) };
    // SAFETY: the unique borrow owns the heap generations after off-heap cleanup.
    unsafe { deallocate_process_heap(p) };
}

/// Release off-heap owners before freeing the heap and fragments that link them.
// Port of erts/emulator/beam/erl_process.c:13444-13453 (delete_process), OTP-29.1.1.
///
/// # Safety
/// `p` is a real process heap with its off-heap state exclusively owned by the caller.
pub unsafe fn cleanup_process_off_heap(p: *mut ProcessHeap) {
    debug_assert!(
        // SAFETY: the caller owns the live process heap and can read its flags.
        !unsafe { (*p).abi.static_flags }.intersects(crate::ERTS_STC_FLG_SHADOW_PROC)
    );
    // SAFETY: the caller owns the chain head for this process.
    let first = unsafe { (*p).abi.off_heap.first };
    crate::gc::release_off_heap_chain(first);
    // SAFETY: the caller exclusively owns the now released off-heap chain.
    unsafe { (*p).abi.off_heap = crate::ErlOffHeap::default() };
    // SAFETY: the caller exclusively owns the writable binary list.
    let writable = unsafe { std::mem::take(&mut (*p).abi.wrt_bins) };
    crate::gc::release_off_heap_chain(writable);
}

/// Release the young and old generations of an exiting process.
// Port of erts/emulator/beam/erl_process.c:13459-13473 (delete_process), OTP-29.1.1.
///
/// # Safety
/// The caller owns the heap fields of `p`, and its off-heap owners have been released.
pub unsafe fn deallocate_process_heap(p: *mut ProcessHeap) {
    let null = std::ptr::null_mut();
    // SAFETY: the caller exclusively owns the young generation.
    let heap = unsafe { std::mem::replace(&mut (*p).abi.heap, null) };
    // SAFETY: the caller exclusively owns the abandoned generation.
    let abandoned = unsafe { std::mem::replace(&mut (*p).abi.abandoned_heap, null) };
    // SAFETY: the caller owns the process flags under the heap's exclusive access.
    unsafe { (*p).abi.flags &= !crate::pflags::F_ABANDONED_HEAP_USE };
    // SAFETY: the caller uniquely owns the fragment list and its disjoint accounting fields.
    let fragments = unsafe { (*p).abi.mbuf.take() };
    // SAFETY: the caller owns the saved-message head, disjoint from the other fields.
    let msg_frag = unsafe { &mut (*p).abi.msg_frag };
    // SAFETY: the caller owns the fragment word count, disjoint from the saved-message head.
    let mbuf_size = unsafe { &mut (*p).abi.mbuf_sz };
    crate::gc::deallocate_young_generation(heap, abandoned, fragments, msg_frag, mbuf_size);
    // SAFETY: the caller owns the heap fields and the token state. The process header
    // permits concurrent writes to the other locks' fields through their own cells.
    let abi = unsafe { &mut (*p).abi };
    abi.heap_sz = 0;
    abi.hend = null;
    abi.htop = null;
    abi.stop = null;
    abi.high_water = null;
    abi.clear_map_callers();
    abi.old_htop = null;
    abi.old_hend = null;
    let old_heap = std::mem::replace(&mut abi.old_heap, null);
    heap_words::heap_free(ErtsAlcType::OLD_HEAP, old_heap);
    abi.live_hf_end = INVALID_HFRAG_PTR;
}

/// `ERTS_IS_GC_DESIRED_INTERNAL`, with the live heap and stack cursor values.
// Port of erts/emulator/beam/erl_gc.h:132-142, OTP-29.1.1.
///
/// # Safety
/// The caller owns MAIN for the live process at `p` and supplies its current cursors.
#[inline(always)]
pub unsafe fn is_gc_desired_internal(
    p: *const crate::NativeAbi,
    htop: *const u64,
    stop: *const u64,
    extra_flags: crate::PFlags,
) -> bool {
    let free = (stop.addr() as isize).wrapping_sub(htop.addr() as isize) >> 3;
    // SAFETY: MAIN covers the fragment size.
    let mbuf_size = unsafe { (*p).mbuf_sz };
    // SAFETY: MAIN covers the off-heap overhead.
    let overhead = unsafe { (*p).off_heap.overhead };
    // SAFETY: MAIN covers the binary heap threshold.
    let bin_heap_size = unsafe { (*p).bin_vheap_sz };
    // SAFETY: MAIN covers the process flags.
    let flags = unsafe { (*p).flags };
    (free < mbuf_size as isize)
        | (overhead > bin_heap_size)
        | flags.intersects(crate::pflags::F_FORCE_GC | extra_flags)
}

/// Advance HTOP after the caller has reserved `used_words` below the heap limit.
// Port of erts/emulator/beam/erl_vm.h:202-210 (`HeapOnlyAlloc`), OTP-29.1.1.
#[inline(always)]
pub fn heap_only_alloc(htop: &mut *mut u64, used_words: usize) -> *mut u64 {
    let top = *htop;
    *htop = top.wrapping_add(used_words);
    top
}

use crate::Atom;

// Port of erts/emulator/beam/erl_term_hashing.c:805 (make_hash2_ctx_bin_dtor), OTP-29.1.1.
crate::magic_payload!(crate::ErtsMakeHash2Context => make_hash2_ctx_bin_dtor);
crate::exclusive_magic_payload!(crate::ErtsMakeHash2Context);

/// Scratch buffer for trapping unaligned binary hashing (`ERTS_ALC_T_PHASH2_TRAP`).
///
/// Ownership is linear (no `Copy`/`Clone` and no `Drop` on the handle itself so `TrapLocation`
/// stays drop-free); callers free it via [`Self::free_if_allocated`] either on completion or in
/// `ErtsMakeHash2Context::drop`.
// Port of erts/emulator/beam/erl_term_hashing.c:1359,1401 (`ctx.buf`, `ERTS_ALC_T_PHASH2_TRAP`),
// OTP-29.1.1.
pub(crate) struct Phash2TrapBuf {
    ptr: usize,
    len: usize,
}

impl Phash2TrapBuf {
    pub(crate) const EMPTY: Self = Self { ptr: 0, len: 0 };

    #[cold]
    pub(crate) fn alloc(bytes: usize) -> Self {
        let block = erts_alloc_fnf(ErtsAlcType::PHASH2_TRAP, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::PHASH2_TRAP, bytes));
        // SAFETY: `erts_alloc_fnf` returned `bytes` writable bytes; zeroing matches `vec![0; len]`.
        unsafe { std::ptr::write_bytes(block.as_ptr(), 0, bytes) };
        Self {
            ptr: block.as_ptr() as usize,
            len: bytes,
        }
    }

    #[inline(always)]
    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `Phash2TrapBuf` is neither `Copy` nor `Clone` and its allocation is live until
        // `free_if_allocated`, so `&mut self` guarantees exclusive access to `self.len` bytes.
        unsafe { std::slice::from_raw_parts_mut(self.ptr as *mut u8, self.len) }
    }

    #[cold]
    pub(crate) fn free_if_allocated(&mut self) {
        if let Some(ptr) = NonNull::new(self.ptr as *mut u8) {
            self.ptr = 0;
            self.len = 0;
            erts_free(ErtsAlcType::PHASH2_TRAP, ptr);
        }
    }
}

/// `t->seg_table[ix>>INDEX_PAGE_SHIFT][ix&INDEX_PAGE_MASK]`: the entry of a published index.
///
/// The caller checks the table's published entry count first (or holds an atom of a live term).
/// `index_put_entry` stores the page and the slot before it increases that count with release
/// ordering, so both pointers are initialized for every accepted index.
// Port of erts/emulator/beam/index.h:79 (erts_index_lookup), OTP-29.1.1.
#[inline(always)]
pub(crate) fn index_lookup_published<'a, E>(
    seg_table: *mut *mut *mut crate::index_table::IndexSlot,
    ix: usize,
) -> &'a E {
    use crate::index_table::{INDEX_PAGE_MASK, INDEX_PAGE_SHIFT};
    use std::sync::atomic::AtomicPtr;
    // SAFETY: a published index is below `limit`, so its page pointer lies in the live
    // `seg_table` vector; the writer stores it atomically before publishing the index.
    let page = unsafe { AtomicPtr::from_ptr(seg_table.wrapping_add(ix >> INDEX_PAGE_SHIFT)) }
        .load(Ordering::Acquire);
    // SAFETY: a published index implies its page and slot were stored first; the slot is
    // written atomically by `index_put_entry` only.
    let slot = unsafe { AtomicPtr::from_ptr(page.wrapping_add(ix & INDEX_PAGE_MASK)) }
        .load(Ordering::Acquire);
    // SAFETY: the slot is the leading `IndexSlot` of an entry `E`; the append-only table keeps
    // a published entry live for the borrow.
    unsafe { &*slot.cast::<E>() }
}

static COPY_LITERAL_AREA: std::sync::atomic::AtomicPtr<crate::ErtsLiteralArea> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// Take ownership of a published literal allocation when it leaves its table.
///
/// # Safety
/// `area` must be the uniquely owned, initialized `ERTS_ALC_T_LITERAL` block.
// Port of erts/emulator/beam/erl_bif_persistent.c (delete_tuple), OTP-29.1.1.
pub unsafe fn take_literal_area(area: NonNull<crate::ErtsLiteralArea>) -> crate::LiteralAreaOwner {
    crate::LiteralAreaOwner::from_raw(std::num::NonZeroUsize::new(area.as_ptr() as usize).unwrap())
}

pub(crate) fn owned_literal_area(area: &crate::LiteralAreaOwner) -> &crate::ErtsLiteralArea {
    // SAFETY: the owner keeps the initialized header live for the borrow.
    unsafe { &*area.as_ptr() }
}

/// `ERTS_SET_COPY_LITERAL_AREA`: the collector publishes an owned area or null.
///
/// # Safety
/// Only the collector can replace the pointer. The previous area must stay live
/// until thread progress and the scheduler block counters allow its release.
pub unsafe fn publish_copy_literal_area(area: *mut crate::ErtsLiteralArea) {
    COPY_LITERAL_AREA.store(area, Ordering::Release);
}

/// `ERTS_COPY_LITERAL_AREA`: the header address published by the literal collector.
pub fn copy_literal_area_ptr() -> *mut crate::ErtsLiteralArea {
    COPY_LITERAL_AREA.load(Ordering::Acquire)
}

/// The area published by the literal collector for an outstanding copy task.
///
/// # Safety
/// The collector must be waiting for this process's copy reply for the duration
/// of the borrow, or the area must be protected by thread progress or a block counter.
pub unsafe fn current_copy_literal_area<'a>() -> Option<&'a crate::ErtsLiteralArea> {
    let area = copy_literal_area_ptr();
    // SAFETY: the caller keeps the published header live for the borrow.
    unsafe { area.as_ref() }
}

/// Read the published area's start and byte size, or two zero words when inactive.
pub(crate) fn copy_literal_area() -> (usize, usize) {
    // The collector retains the published area until its release handshake has passed
    // every process that can be copying from it.
    // SAFETY: this is called from within a scheduler's copy or collector pass.
    unsafe { current_copy_literal_area() }.map_or((0, 0), |area| {
        let (start, end) = area.range();
        (start, end - start)
    })
}

// The signatures are compiler-checked (`const _` below and at each definition), so
// `erts_start_timer_callback` and `erts_find_or_insert_dist_entry` are `safe`. The dist entry
// reference calls stay unsafe: they act on a `DistEntry` reference the caller must hold.
unsafe extern "Rust" {
    #[link_name = "erts_start_timer_callback"]
    safe fn start_timer_callback_ffi(
        timeout_ms: u64,
        callback: fn(*mut core::ffi::c_void),
        arg: *mut core::ffi::c_void,
    );
    #[link_name = "erts_find_or_insert_dist_entry"]
    safe fn find_or_insert_dist_entry_ffi(sysname: u64) -> NonNull<crate::DistEntryHead>;
    #[link_name = "erts_deref_dist_entry"]
    fn deref_dist_entry_ffi(dep: NonNull<crate::DistEntryHead>);
    #[link_name = "erts_ref_dist_entry"]
    fn ref_dist_entry_ffi(dep: NonNull<crate::DistEntryHead>);
}

// Signatures of the declarations above, checked against the same alias at each definition so
// a mismatch fails the build instead of linking a wrong Rust ABI.
/// Signature of `erts_start_timer_callback`.
pub type ErtsStartTimerCallbackFn = fn(u64, fn(*mut core::ffi::c_void), *mut core::ffi::c_void);
/// Signature of `erts_find_or_insert_dist_entry`.
pub type ErtsFindOrInsertDistEntryFn = fn(u64) -> NonNull<crate::DistEntryHead>;
/// Signature of `erts_deref_dist_entry`.
pub type ErtsDerefDistEntryFn = unsafe fn(NonNull<crate::DistEntryHead>);
/// Signature of `erts_ref_dist_entry`.
pub type ErtsRefDistEntryFn = unsafe fn(NonNull<crate::DistEntryHead>);

const _: ErtsStartTimerCallbackFn = start_timer_callback_ffi;
const _: ErtsFindOrInsertDistEntryFn = find_or_insert_dist_entry_ffi;
const _: ErtsDerefDistEntryFn = deref_dist_entry_ffi;
const _: ErtsRefDistEntryFn = ref_dist_entry_ffi;

/// Start the erts timer callback for a node-table entry.
pub(crate) fn start_timer_callback(
    timeout_ms: u64,
    callback: fn(*mut core::ffi::c_void),
    arg: *mut core::ffi::c_void,
) {
    start_timer_callback_ffi(timeout_ms, callback, arg)
}

/// Find or create the distribution entry whose atom is stored in an `ErlNode`.
pub(crate) fn find_or_insert_dist_entry(sysname: Atom) -> NonNull<crate::DistEntryHead> {
    find_or_insert_dist_entry_ffi(crate::Term::atom(sysname).tagged_word())
}

/// Release a `DistEntry` reference held by an `ErlNode` or an external descriptor.
pub(crate) fn deref_dist_entry(dep: NonNull<crate::DistEntryHead>) {
    // SAFETY: the owner acquired one reference and calls this once when disposing of it.
    unsafe { deref_dist_entry_ffi(dep) }
}

/// Take a reference to a distribution entry the caller keeps live.
pub(crate) fn ref_dist_entry(dep: NonNull<crate::DistEntryHead>) {
    // SAFETY: `dep` is borrowed from a live ErlNode or distribution controller.
    unsafe { ref_dist_entry_ffi(dep) }
}

// The VM owns the staged tables. Term construction crosses this link-time boundary just as
// erts' external.c calls the fun/export table functions directly.
// `safe`: a call's only precondition is that the definition has this signature, which the
// `const _` checks below and at each definition make the compiler enforce.
unsafe extern "Rust" {
    safe fn erts_fun_entry_get_or_make_stub(
        candidate: &crate::FunEntry,
    ) -> &'static crate::FunEntry;
    safe fn erts_export_get_or_make_stub(
        module: crate::Atom,
        function: crate::Atom,
        arity: u32,
    ) -> &'static crate::ExportEntry;
}

/// Signature of `erts_fun_entry_get_or_make_stub`.
pub type ErtsFunEntryGetOrMakeStubFn = fn(&crate::FunEntry) -> &'static crate::FunEntry;
/// Signature of `erts_export_get_or_make_stub`.
pub type ErtsExportGetOrMakeStubFn =
    fn(crate::Atom, crate::Atom, u32) -> &'static crate::ExportEntry;

const _: ErtsFunEntryGetOrMakeStubFn = erts_fun_entry_get_or_make_stub;
const _: ErtsExportGetOrMakeStubFn = erts_export_get_or_make_stub;

/// Calls the runtime's staged local-fun table.
pub(crate) fn fun_entry_get_or_make_stub(candidate: &crate::FunEntry) -> &'static crate::FunEntry {
    erts_fun_entry_get_or_make_stub(candidate)
}

/// Allocates the word for a zero-capture `ErlFunThing` before the loader publishes it.
/// The returned word may only be emitted as a code operand until its entry is bound.
// Port of erts/emulator/beam/generators.tab (MakeLiteralFun), OTP-29.1.1.
pub fn unbound_lambda_literal(heap: &mut crate::VecHeap, arity: u8) -> u64 {
    let header = crate::fun::local_fun_header(arity, 0);
    let words = heap.alloc_halloc(2);
    store_at(words, header);
    store_at(words.wrapping_add(1), 0);
    Term::from_ptr(words, 2).tagged_word()
}

/// Puts the canonical entry into a loader-owned zero-capture literal.
///
/// # Safety
///
/// `literal` must come from `unbound_lambda_literal`, in a live literal heap
/// inaccessible to running code. The fun table must retain `entry`.
// Port of erts/emulator/beam/jit/asm_load.c:1225-1237, OTP-29.1.1.
pub unsafe fn bind_lambda_literal(literal: u64, entry: &crate::FunEntry) {
    let words = (literal & !7) as *mut u64;
    let slot = words.wrapping_add(1);
    assert_eq!(load_at(slot), 0);
    store_at(slot, std::ptr::from_ref(entry) as u64);
}

/// Calls the runtime's code-indexed export table.
pub(crate) fn export_get_or_make_stub(
    module: crate::Atom,
    function: crate::Atom,
    arity: u32,
) -> &'static crate::ExportEntry {
    erts_export_get_or_make_stub(module, function, arity)
}

pub(crate) mod copy;
pub(crate) mod dist_ext;
pub mod node_table;
pub use copy::{
    BlockHeap, cleanup_off_heap, cleanup_off_heap_comp, copy_ets_element_into,
    copy_ets_element_shared, copy_struct_at, copy_struct_litopt_at, copy_struct_one_pass,
    for_each_off_heap_binary, for_each_off_heap_binary_comp, header_is_thing,
};
pub mod byte_stage;
pub mod cons_run;
pub mod estack;
pub mod heap_frag;
/// `ERTS_INVALID_HFRAG_PTR` (erl_gc.h), the `live_hf_end` of a collection no BIF epilogue started.
pub use heap_frag::INVALID_HFRAG_PTR;
pub(crate) mod atom_table;
pub mod heap_words;
pub mod magic_bin;
pub mod process_create;
pub mod pstack;
pub(crate) mod rwmtx_data;
pub mod shared_words;

/// Copy one self-contained table block word by word, offsetting its pointers and linking its
/// off-heap things into `dst`. The caller reserves one destination word per source word.
// Port of erts/emulator/beam/copy.c:1936 (`copy_shallow_x`), OTP-29.1.1.
pub fn copy_shallow_x(
    block: &[u64],
    hpp: &mut *mut u64,
    off_heap: &mut crate::ErlOffHeap,
) -> *mut u64 {
    let offset = (*hpp as u64).wrapping_sub(block.as_ptr() as u64);
    copy_shallow_from::<false>(block.as_ptr(), block.len(), offset, hpp, off_heap)
}

/// Finish a word-for-word copy of `words` words of a table block, made at `copy`: move its pointers
/// by `offset` and link its off-heap things, which the table block keeps alive, into `off_heap`.
// Port of erts/emulator/beam/copy.c:1936 (`copy_shallow_x`), OTP-29.1.1.
pub fn finish_shallow_copy(
    copy: *mut u64,
    words: usize,
    offset: u64,
    off_heap: &mut crate::ErlOffHeap,
) {
    copy_shallow_from::<true>(copy, words, offset, &mut { copy }, off_heap);
}

/// `copy_shallow_x` of `words` words at `tp`, whose pointers move by `offset`. `IN_PLACE` when the
/// words are already at `*hpp`, so that only what changes is stored.
#[inline(always)]
fn copy_shallow_from<const IN_PLACE: bool>(
    mut tp: *const u64,
    words: usize,
    offset: u64,
    hpp: &mut *mut u64,
    off_heap: &mut crate::ErlOffHeap,
) -> *mut u64 {
    let mut remaining = words;
    let start = *hpp;
    let mut hp = start;
    let empty = crate::global_empty_tuple().0;
    while remaining != 0 {
        remaining -= 1;
        let value = load_at(tp);
        tp = tp.wrapping_add(1);
        let target = hp;
        hp = hp.wrapping_add(1);
        let tag = value & 3;
        if tag == 3 {
            if !IN_PLACE {
                store_at(target, value);
            }
        } else if tag != 0 {
            let relocated = if value == empty {
                empty
            } else {
                value.wrapping_add(offset)
            };
            store_at(target, relocated);
        } else {
            let source = tp.wrapping_sub(1);
            if !IN_PLACE {
                store_at(target, value);
            }
            let copy_tail = |tp: &mut *const u64, hp: &mut *mut u64, words| {
                if IN_PLACE {
                    *tp = tp.wrapping_add(words);
                    *hp = hp.wrapping_add(words);
                    return;
                }
                for _ in 0..words {
                    store_at(*hp, load_at(*tp));
                    *tp = tp.wrapping_add(1);
                    *hp = hp.wrapping_add(1);
                }
            };
            let off_heap_entry = match value & 63 {
                ARITY | crate::RECORD => continue,
                SUB_BITS => {
                    copy_tail(&mut tp, &mut hp, 3);
                    store_at(hp, load_at(tp).wrapping_add(offset));
                    tp = tp.wrapping_add(1);
                    hp = hp.wrapping_add(1);
                    remaining -= 4;
                    continue;
                }
                BIN_REF => {
                    // SAFETY: source is a BinRef of the live block, whose Binary it retains.
                    let (_, _, overhead, owner) =
                        unsafe { copy::clone_binary_owner(Term::from_ptr(source.cast_mut(), 2)) };
                    off_heap.overhead += overhead;
                    std::mem::forget(owner);
                    true
                }
                crate::EXTERNAL_PID | crate::EXTERNAL_PORT | crate::EXTERNAL_REF => {
                    let node = crate::Node::ref_raw(external_thing_node(Term::from_ptr(
                        source.cast_mut(),
                        2,
                    )));
                    std::mem::forget(node);
                    true
                }
                crate::REF => {
                    let data = load_at(tp);
                    if crate::is_magic_ref_thing_with_hdr(value, data) {
                        std::mem::forget(crate::MagicBin::thing_owner(data, true));
                        true
                    } else {
                        false
                    }
                }
                _ => false,
            };
            let arity = crate::Header::from_bits(value).header_arity();
            remaining -= arity;
            copy_tail(&mut tp, &mut hp, arity);
            if off_heap_entry {
                OffHeapHeader::from_ptr(target).set_next(off_heap.first);
                off_heap.first = target as usize;
            }
        }
    }
    *hpp = hp;
    start
}

/// `br->val` of an off-heap bitstring: the address of its `Binary`, read without taking a
/// count; `None` for a heap bitstring (erts: `br == NULL`). The term keeps the `Binary` alive,
/// so the address may be used only while the term is live, or after an own count was taken.
// Port of erts/emulator/beam/erl_bits.h (ERTS_GET_BITSTRING_REF / ERTS_PIN_BITSTRING:
// `br->val`), OTP-29.1.1.
#[inline]
pub fn bitstring_br_val(term: Term) -> Option<NonNull<u64>> {
    if term.header()? & 63 != SUB_BITS {
        return None;
    }
    let original = Term(boxed_word(term, 4));
    if original.header()? & 63 != BIN_REF {
        return None;
    }
    NonNull::new(boxed_word(original, 1) as *mut u64)
}

/// Borrow `br->val` from the live bitstring after `ERTS_PIN_BITSTRING`.
// Port of erts/emulator/beam/erl_bits.h (ERTS_PIN_BITSTRING: `br->val`), OTP-29.1.1.
pub fn pinned_bitstring_binary(term: &Term) -> Option<arinsal_alloc::raw::BinaryView<'_>> {
    let binary = bitstring_br_val(*term)?;
    // SAFETY: the running process's pinned bitstring holds the BinRef's count and
    // pinning prevents reallocating its Binary while used.
    Some(unsafe { arinsal_alloc::raw::BinaryView::from_header(binary.as_ptr()) })
}

/// Allocate an ordinary local reference before invoking the callback that returns its numbers.
// Port of erts/emulator/beam/erl_bif_unique.c (`make_ref_0`), OTP-29.1.1.
pub fn local_ref_with_ids(
    heap: &mut (impl HeapAlloc + ?Sized),
    ids: impl FnOnce() -> [u32; 3],
) -> Option<Term> {
    let ptr = heap.alloc_with_extra(3, 0)?;
    Some(write_local_ref(ptr, ids()))
}

/// Process-heap `HAlloc` and fragment fallback, followed by the scheduler reference operation.
// Port of erts/emulator/beam/erl_bif_unique.c (`make_ref_0`), OTP-29.1.1.
pub fn local_ref_with_process_heap(
    heap: &mut ProcessHeap,
    ids: impl FnOnce(&ProcessHeap) -> [u32; 3],
) -> Term {
    let ptr = heap.alloc_halloc(3);
    write_local_ref(ptr, ids(heap))
}

/// Write an ordinary or PID reference into a caller-reserved heap object.
// Port of erts/emulator/beam/erl_term.h (`write_ref_thing`, `write_pid_ref_thing`), OTP-29.1.1.
pub(crate) fn write_ref_thing(ptr: *mut u64, ids: [u32; 3], pid_data: Option<u64>) {
    store_at(
        ptr,
        if pid_data.is_some() {
            crate::PID_REF_THING_HEADER
        } else {
            crate::REF_THING_HEADER
        },
    );
    store_at(ptr.wrapping_add(1), ((ids[0] as u64) << 32) | 0xffff_ffff);
    store_at(ptr.wrapping_add(2), ((ids[2] as u64) << 32) | ids[1] as u64);
    if let Some(pid_data) = pid_data {
        store_at(ptr.wrapping_add(3), pid_data);
    }
}

#[inline]
fn write_local_ref(ptr: *mut u64, ids: [u32; 3]) -> Term {
    // Port of erts/emulator/beam/erl_term.h (`write_ref_thing`), OTP-29.1.1.
    store_at(ptr, crate::REF_THING_HEADER);
    store_at(ptr.wrapping_add(1), ((ids[0] as u64) << 32) | 0xffff_ffff);
    store_at(ptr.wrapping_add(2), ((ids[2] as u64) << 32) | ids[1] as u64);
    Term::from_ptr(ptr, 2)
}

/// Words in an `ErtsORefThing` on the supported 64-bit targets.
// Port of erts/emulator/beam/erl_term.h (ERTS_REF_THING_SIZE), OTP-29.1.1.
pub const ERTS_REF_THING_SIZE: usize = 3;

/// Create an ordinary reference in the caller's stack buffer.
// Port of erts/emulator/beam/erl_bif_unique.c (erts_make_ref_in_buffer), OTP-29.1.1.
pub fn erts_make_ref_in_buffer(buffer: &mut [MaybeUninit<u64>; ERTS_REF_THING_SIZE]) -> Term {
    let mut numbers = [0; 3];
    arinsal_erts_process::unique::erts_make_ref_in_array(&mut numbers);
    write_local_ref(buffer.as_mut_ptr().cast(), numbers)
}

/// Reads a term from its stored tagged word, such as a process's `common.id`.
///
/// # Safety contract
/// If `bits` encodes a pointer, its storage must stay live and unmoved while the term is used.
#[inline(always)]
pub fn term_from_bits(bits: u64) -> Term {
    // SAFETY: callers keep the storage of pointer-bearing terms live and unmoved.
    unsafe { Term::from_raw_bits(bits) }
}

/// `union { Eterm elements[N]; struct {..} rhs_set; } u` of a list BIF context.
///
/// The owner's stage says which member is live, as in C. Access goes through a shared
/// reference because the context also holds a pointer into itself (`result_cdr`).
///
/// Contract of the element accessors: `index` (and `index + len`) is below `N`, the elements
/// member is live and every element read was stored before. Contract of the set accessors: the
/// set member is live and no other access to it is in progress.
// Port of erts/emulator/beam/erl_bif_lists.c (ErtsSubtractContext.u), OTP-29.1.1.
#[repr(transparent)]
pub struct SubtractUnion<const N: usize, S>(UnsafeCell<SubtractUnionMembers<N, S>>);

#[repr(C)]
union SubtractUnionMembers<const N: usize, S> {
    elements: [MaybeUninit<Term>; N],
    rhs_set: ManuallyDrop<S>,
}

impl<const N: usize, S> SubtractUnion<N, S> {
    /// An uninitialized union.
    #[inline(always)]
    pub fn new() -> Self {
        Self(UnsafeCell::new(SubtractUnionMembers {
            elements: [const { MaybeUninit::uninit() }; N],
        }))
    }

    /// `u.elements[index]`.
    #[inline(always)]
    pub fn element(&self, index: usize) -> Term {
        debug_assert!(index < N);
        // SAFETY: the type's contract: an in-bounds element stored before.
        unsafe { self.0.get().cast::<Term>().wrapping_add(index).read() }
    }

    /// `u.elements[index] = term`.
    #[inline(always)]
    pub fn set_element(&self, index: usize, term: Term) {
        debug_assert!(index < N);
        // SAFETY: the type's contract: an in-bounds slot of the live elements member.
        unsafe { self.0.get().cast::<Term>().wrapping_add(index).write(term) }
    }

    /// `sys_memmove(&u.elements[index], &u.elements[index + 1], len * sizeof(Eterm))`.
    #[inline(always)]
    pub fn shift_elements_down(&self, index: usize, len: usize) {
        debug_assert!(index + len < N);
        let to = self.0.get().cast::<Term>().wrapping_add(index);
        // SAFETY: the type's contract: both ranges are stored elements of the live member;
        // `ptr::copy` permits overlap.
        unsafe { std::ptr::copy(to.wrapping_add(1), to, len) }
    }

    /// Make `rhs_set` the live member.
    #[inline(always)]
    pub fn enter_set(&self, set: S) {
        // SAFETY: the owner leaves the elements member, which needs no drop.
        unsafe { self.0.get().cast::<S>().write(set) }
    }

    /// Run `visit` on the live `rhs_set`.
    #[inline(always)]
    pub fn with_set<R>(&self, visit: impl FnOnce(&mut S) -> R) -> R {
        // SAFETY: the type's contract: the set is live and this is the only access to it.
        visit(unsafe { &mut *self.0.get().cast::<S>() })
    }

    /// Move the members out; the source must not use a live `rhs_set` again.
    pub fn take(&self) -> Self {
        // SAFETY: a bitwise move of the live member; the caller drops the source's claim on it.
        unsafe { std::ptr::read(self) }
    }
}

impl<const N: usize, S> Default for SubtractUnion<N, S> {
    fn default() -> Self {
        Self::new()
    }
}

/// Reads the word at `address`.
///
/// Contract: `address` is word-aligned and names an initialized word in a live allocation,
/// heap fragment or reserved destination that the caller owns or may read immutably.
#[inline(always)]
fn load(address: usize) -> u64 {
    load_at(address as *const u64)
}

#[inline(always)]
fn load_at(address: *const u64) -> u64 {
    // SAFETY: the contract above; the collector has exclusive access to the process heap.
    unsafe { *address }
}

/// Writes `value` to the word at `address`.
///
/// Contract: `address` is word-aligned and inside a live heap block, heap fragment or
/// destination range the calling collection owns exclusively, with no live Rust reference
/// to the word.
#[inline(always)]
fn store(address: usize, value: u64) {
    store_at(address as *mut u64, value);
}

#[inline(always)]
fn store_at(address: *mut u64, value: u64) {
    // SAFETY: the contract above.
    unsafe { *address = value }
}

/// Tag the address of a cons cell. A provisional link may only be traversed after its
/// two words have been initialized. The null address is reserved for the BeamAsm exit sentinel.
// Port of erts/emulator/beam/erl_term.h (make_list), OTP-29.1.1.
#[inline(always)]
pub fn make_list(hp: *mut u64) -> Term {
    Term::from_ptr(hp, 1)
}

/// The header word of a tuple of `arity` elements.
// Port of erts/emulator/beam/erl_term.h (make_arityval), OTP-29.1.1.
#[inline(always)]
pub const fn make_arityval(arity: usize) -> u64 {
    ((arity as u64) << 6) | crate::ARITY
}

/// Tag an initialized boxed object's address.
// Port of erts/emulator/beam/erl_term.h (make_boxed), OTP-29.1.1.
#[inline(always)]
pub fn make_boxed(hp: *mut u64) -> Term {
    Term::from_ptr(hp, 2)
}

// Port of erts/emulator/beam/erl_term.h (erts_write_heap_filler), OTP-29.1.1.
#[inline(always)]
pub(crate) fn write_heap_filler(start: *mut u64, words: usize) {
    store_at(start, ((words as u64 - 1) << 6) | crate::POS_BIG);
}

/// Write `CONS(hp, car, cdr)` to two words reserved by the caller.
// Port of erts/emulator/beam/erl_term.h:240-241 (CONS), OTP-29.1.1.
#[inline(always)]
pub(crate) fn cons_at(hp: *mut u64, car: Term, cdr: Term) -> Term {
    store(hp as usize, car.bits());
    store(hp.wrapping_add(1) as usize, cdr.bits());
    make_list(hp)
}

/// `bp->next` of a message-owned heap fragment.
#[inline(always)]
pub(crate) fn message_fragment_next(
    header: *mut crate::message::HeapFragment,
) -> *mut crate::message::HeapFragment {
    load(header as usize) as *mut crate::message::HeapFragment
}

/// `bp->off_heap.first` of a message-owned heap fragment.
#[inline(always)]
pub(crate) fn message_fragment_off_heap_first(header: *mut crate::message::HeapFragment) -> usize {
    let address = load(
        header as usize
            + std::mem::offset_of!(crate::message::HeapFragment, off_heap)
            + std::mem::offset_of!(crate::ErlOffHeap, first),
    );
    usize::try_from(address).unwrap()
}

/// Set `bp->next` of a message-owned heap fragment.
#[inline(always)]
pub(crate) fn message_fragment_set_next(
    header: *mut crate::message::HeapFragment,
    next: *mut crate::message::HeapFragment,
) {
    store(header as usize, next as u64);
}

/// `bp->mem` of a message-owned heap fragment.
#[inline(always)]
pub(crate) fn message_fragment_mem(header: *mut crate::message::HeapFragment) -> *mut u64 {
    header
        .cast::<u8>()
        .wrapping_add(std::mem::size_of::<crate::message::HeapFragment>())
        .cast()
}

/// `bp->alloc_size` of a message-owned heap fragment.
#[inline(always)]
pub(crate) fn message_fragment_alloc_size(header: *mut crate::message::HeapFragment) -> usize {
    let size =
        load(header as usize + std::mem::offset_of!(crate::message::HeapFragment, alloc_size));
    usize::try_from(size).unwrap()
}

/// `bp->used_size` of a message-owned heap fragment.
#[inline(always)]
pub(crate) fn message_fragment_used_size(header: *mut crate::message::HeapFragment) -> usize {
    let size =
        load(header as usize + std::mem::offset_of!(crate::message::HeapFragment, used_size));
    usize::try_from(size).unwrap()
}

/// Set `bp->used_size` of a message-owned heap fragment.
#[inline(always)]
pub(crate) fn message_fragment_set_used_size(
    header: *mut crate::message::HeapFragment,
    used: usize,
) {
    store(
        header as usize + std::mem::offset_of!(crate::message::HeapFragment, used_size),
        used as u64,
    );
}

/// Free one message-owned fragment after its successor has been detached by the caller.
#[inline]
pub(crate) fn free_message_fragment(
    header: NonNull<crate::message::HeapFragment>,
    memory: NonNull<u8>,
) {
    let fragment = heap_frag::HeapFrag::from_ptr(header.as_ptr()).expect("inline heap fragment");
    crate::gc::release_off_heap_chain(fragment.off_heap_first());
    arinsal_alloc::typed::msg_free(memory);
}

/// Free a message node allocated without an inline fragment (`message_ref_free` of an
/// `ErtsMessageRef` when `message_ref` is set, else `erts_free(ERTS_ALC_T_MSG, ...)`).
///
/// Contract: `node` is the live node of such an allocation, released exactly once.
#[inline]
pub(crate) fn free_ref_node(node: NonNull<u8>, message_ref: bool) {
    if message_ref {
        // SAFETY: the caller passes the payload `msg_ref_alloc` returned for this node.
        let block = unsafe { arinsal_alloc::typed::MessageRefBlock::from_node(node) };
        arinsal_alloc::typed::msg_ref_free(block);
    } else {
        arinsal_alloc::typed::msg_free(node);
    }
}

/// The initialized words of a message-owned heap fragment.
///
/// Contract: `header` is live and exclusively owned for the returned borrow.
#[inline]
pub(crate) fn message_fragment_words<'a>(header: *mut crate::message::HeapFragment) -> &'a [u64] {
    // SAFETY: the caller owns the live fragment for the returned borrow; `used_size` words were
    // initialized by the fragment's allocator.
    unsafe {
        std::slice::from_raw_parts(
            message_fragment_mem(header),
            message_fragment_used_size(header),
        )
    }
}

/// Sorts evaluated flatmap keys and their values in place, keeping the last duplicate.
///
/// The map and its key tuple must belong to the current exclusive heap allocation, as in
/// `matchMkFlatMap` immediately before OTP calls `erts_usort_flatmap`.
// Port of erts/emulator/beam/erl_map.c:3218-3252 (erts_usort_flatmap), OTP-29.1.1.
pub fn usort_flatmap_in_place(map: Term) {
    // SAFETY: the caller passes a newly allocated flatmap and its owned key tuple; the heap
    // remains exclusive while the match-spec instruction builds and normalizes the map.
    let map_ptr = unsafe { map.raw_ptr() }.cast_mut();
    let mut size = usize::try_from(load_at(map_ptr.wrapping_add(1))).unwrap();
    let keys_term = Term(load_at(map_ptr.wrapping_add(2)));
    // SAFETY: the map's key term points into the same exclusive allocation.
    let keys_ptr = unsafe { keys_term.raw_ptr() }.cast_mut();
    let keys = keys_ptr.wrapping_add(1);
    let values = map_ptr.wrapping_add(3);
    let mut ix = 1;
    while ix < size {
        let mut jx = ix;
        while jx > 0 {
            let key = keys.wrapping_add(jx);
            let previous_key = keys.wrapping_add(jx - 1);
            let ordering = crate::flat_key_cmp(Term(load_at(key)), Term(load_at(previous_key)));
            if ordering > 0 {
                break;
            }
            let value = values.wrapping_add(jx);
            let previous_value = values.wrapping_add(jx - 1);
            if ordering == 0 {
                // SAFETY: both possibly overlapping ranges lie in the exclusive key tuple.
                unsafe { std::ptr::copy(key, previous_key, size - ix) };
                // SAFETY: both possibly overlapping ranges lie in the exclusive values array.
                unsafe { std::ptr::copy(value, previous_value, size - ix) };
                size -= 1;
                ix -= 1;
                break;
            }
            // SAFETY: both indices are in the exclusive key tuple.
            unsafe { std::ptr::swap(key, previous_key) };
            // SAFETY: both indices are in the exclusive values array.
            unsafe { std::ptr::swap(value, previous_value) };
            jx -= 1;
        }
        ix += 1;
    }
    store_at(map_ptr.wrapping_add(1), size as u64);
    store_at(keys_ptr, ((size as u64) << 6) | ARITY);
}

/// Copies `words` words from `src` to `dst`.
///
/// Contract: both ranges are word-aligned, inside owned live blocks, readable respectively
/// writable for `words` words, and do not overlap.
#[inline(always)]
pub(crate) fn copy_words(src: usize, dst: usize, words: usize) {
    // SAFETY: the contract above.
    unsafe { std::ptr::copy_nonoverlapping(src as *const u64, dst as *mut u64, words) }
}

/// Words of the boxed object with header `header` at `address` (header word included).
///
/// Contract: `address` names a live boxed object of an owned heap block or fragment with
/// its complete payload initialized (see [`boxed_object_words`]).
#[inline(always)]
pub(crate) fn boxed_words(header: Header, address: usize) -> usize {
    // SAFETY: the contract above.
    unsafe { boxed_object_words(header, address as *const u64) }
}

// ---------------------------------------------------------------------------------------
// Signal node headers (`message::OwnedSignal::host_node`): the queue header of a signal node
// overlaid on another structure, and the reads of a signal node that has no value yet.

use crate::message::SignalNode;

/// The queue header of a node (`ErtsNonMsgSignal`): `next`, `specific.next`,
/// the tag word (`ERTS_PROC_SIG_MAKE_TAG`) and `mlenoffs`. A node that is the header of its host structure
/// carries nothing else; the host structure leaves these words free while queued.
#[repr(C)]
struct NodeHeader<T> {
    common: SignalNode<T>,
    mlenoffs: isize,
}

/// An allocated node: the `ErtsMessageRef` prefix (`next`, `data`/`specific`, `m[0]`/`tag`,
/// `m[1]`/`mlenoffs`, `m[2]` = `ERL_MESSAGE_FROM`), then the node's value.
// Port of erts/emulator/beam/erl_message.h (ERL_MESSAGE_REF_FIELDS__), OTP-29.1.1.
#[repr(C)]
pub(crate) struct AllocatedSignal<T> {
    header: NodeHeader<T>,
    from: Term,
    pub(crate) value: T,
}

/// Bytes of a node header, which a host structure has to leave free in transit.
pub(crate) const NODE_HEADER_BYTES: usize = std::mem::size_of::<NodeHeader<()>>();

const _: () = {
    assert!(std::mem::size_of::<SignalNode<()>>() == 24);
    assert!(std::mem::offset_of!(SignalNode<()>, next) == 0);
    assert!(std::mem::offset_of!(SignalNode<()>, specific) == 8);
    assert!(std::mem::offset_of!(SignalNode<()>, tag) == 16);
    assert!(std::mem::offset_of!(NodeHeader<()>, mlenoffs) == 24);
    assert!(std::mem::offset_of!(AllocatedSignal<()>, from) == 32);
    assert!(std::mem::offset_of!(AllocatedSignal<()>, value) == 40);
};

impl<T> NodeHeader<T> {
    fn new(tag: usize) -> Self {
        Self {
            common: SignalNode {
                next: None,
                specific: std::ptr::null_mut(),
                tag: Term(tag as u64),
                value_type: std::marker::PhantomData,
            },
            mlenoffs: 0,
        }
    }
}

/// Writes the header of a host-overlaid node at `header`.
///
/// Contract: `header` is word aligned and addresses [`NODE_HEADER_BYTES`] bytes that nothing
/// else uses until the node is taken out of its queue.
#[inline(always)]
pub(crate) fn node_header_write<T>(header: NonNull<u8>, tag: usize) {
    // SAFETY: the contract above.
    unsafe {
        header
            .cast::<NodeHeader<T>>()
            .as_ptr()
            .write(NodeHeader::new(tag));
    }
}

/// Initialize the `ErtsMessageRef` prefix of a freshly allocated node (`next`, words 1-3 for
/// `tag`, an empty `ERL_MESSAGE_FROM`) and, when `words` is not 0, the header of its inline
/// fragment at `ErtsMessage.hfrag`.
///
/// Contract: `node` owns an allocation of a node layout with a fragment of `words`.
#[inline(always)]
pub(crate) fn node_write_prefix<T>(node: NonNull<SignalNode<T>>, tag: usize, words: usize) {
    let prefix = node.cast::<NodeHeader<T>>().as_ptr();
    // SAFETY: the fresh allocation starts with a writable NodeHeader.
    unsafe { prefix.write(NodeHeader::new(tag)) };
    let bytes = node.cast::<u8>().as_ptr();
    let from = bytes
        .wrapping_add(std::mem::offset_of!(AllocatedSignal<()>, from))
        .cast::<Term>();
    // SAFETY: the allocation includes a writable slot for the sender word.
    unsafe { from.write(Term::NIL) };
    if words != 0 {
        let fragment = bytes
            .wrapping_add(crate::message::ErtsMessageRef::HFRAG_OFFSET)
            .cast::<crate::message::HeapFragment>();
        // SAFETY: this layout reserves a writable fragment header and payload at HFRAG_OFFSET.
        unsafe {
            fragment.write(crate::message::HeapFragment {
                next: std::ptr::null_mut(),
                off_heap: crate::ErlOffHeap::default(),
                alloc_size: words,
                used_size: 0,
                mem: [],
            });
        }
    }
}

/// The value of a signal node: right after the `ErtsMessageRef` prefix, or after the words
/// of its inline fragment, as erts keeps a signal's data after the heap words of its
/// combined message (erl_proc_sig_queue.c send_gen_exit_signal, `ErtsExitSignalData`).
///
/// Contract: `node` is a live value-carrying signal node whose prefix and fragment header are
/// written.
#[inline(always)]
fn node_value_ptr<T>(node: NonNull<SignalNode<T>>) -> *mut T {
    let tag = node_tag(node.cast());
    debug_assert!(
        crate::message::sigtag::has_value(tag),
        "only a non-host signal node other than a local ALTACT signal carries a value"
    );
    let base = node.as_ptr().cast::<u8>();
    if crate::message::sigtag::has_hfrag(tag) {
        let header = base
            .wrapping_add(crate::message::ErtsMessageRef::HFRAG_OFFSET)
            .cast::<crate::message::HeapFragment>();
        let alloc_size = message_fragment_alloc_size(header);
        base.wrapping_add(
            crate::message::ErtsMessageRef::HFRAG_OFFSET
                + std::mem::size_of::<crate::message::HeapFragment>()
                + alloc_size * std::mem::size_of::<u64>(),
        )
        .cast()
    } else {
        base.wrapping_add(std::mem::offset_of!(AllocatedSignal<()>, value))
            .cast()
    }
}

/// Write the value of a signal node whose prefix and fragment header are written.
///
/// Contract: as [`node_value_ptr`], the value slot not yet initialized.
#[inline(always)]
pub(crate) fn node_write_value<T>(node: NonNull<SignalNode<T>>, value: T) {
    // SAFETY: the contract above; the slot lies inside the node's allocation.
    unsafe { node_value_ptr(node).write(value) }
}

/// The tag word of a signal node (`ErtsSignalCommon.tag`).
///
/// Contract: `node` is a live signal node of an owned handle or a queue.
#[inline(always)]
pub(crate) fn node_tag(node: NonNull<u8>) -> usize {
    let tag = load(node.as_ptr() as usize + crate::message::ErtsMessageRef::TERM_OFFSET);
    usize::try_from(tag).unwrap()
}

/// Replaces the tag word of a node the caller owns.
///
/// Contract: as [`node_tag`], and the caller has exclusive use of the node.
#[inline(always)]
pub(crate) fn node_set_tag(node: NonNull<u8>, tag: usize) {
    // SAFETY: the contract above; the offset is that of `tag` in every node.
    unsafe {
        node.as_ptr()
            .wrapping_add(crate::message::ErtsMessageRef::TERM_OFFSET)
            .cast::<Term>()
            .write(Term(tag as u64));
    }
}

/// `specific.next` of a signal node.
///
/// Contract: as [`node_tag`].
#[inline(always)]
pub(crate) fn node_specific<T>(
    node: NonNull<SignalNode<T>>,
) -> *mut Option<NonNull<SignalNode<T>>> {
    let next = load(node.as_ptr() as usize + std::mem::offset_of!(SignalNode<()>, specific));
    next as *mut Option<NonNull<SignalNode<T>>>
}

/// Replaces `specific.next` of a node the caller's queue owns.
///
/// Contract: as [`node_tag`], and the caller has exclusive use of the node's header.
#[inline(always)]
pub(crate) fn node_set_specific<T>(
    node: NonNull<SignalNode<T>>,
    specific: *mut Option<NonNull<SignalNode<T>>>,
) {
    store(
        node.as_ptr() as usize + std::mem::offset_of!(SignalNode<()>, specific),
        specific as u64,
    );
}

/// `mlenoffs` of a signal node.
///
/// Contract: as [`node_tag`].
#[inline(always)]
pub(crate) fn node_mlenoffs<T>(node: NonNull<SignalNode<T>>) -> isize {
    let word = load(node.as_ptr() as usize + std::mem::offset_of!(NodeHeader<()>, mlenoffs));
    isize::from_ne_bytes(word.to_ne_bytes())
}

/// Replaces `mlenoffs` of a node the caller's queue owns.
///
/// Contract: as [`node_set_specific`].
#[inline(always)]
pub(crate) fn node_set_mlenoffs<T>(node: NonNull<SignalNode<T>>, mlenoffs: isize) {
    store(
        node.as_ptr() as usize + std::mem::offset_of!(NodeHeader<()>, mlenoffs),
        mlenoffs as u64,
    );
}

/// `ERL_MESSAGE_FROM` (`m[2]`) of an allocated node.
///
/// Contract: `node` is a live, non-host node.
#[inline(always)]
pub(crate) fn node_from<T>(node: NonNull<SignalNode<T>>) -> Term {
    Term(load(
        node.as_ptr() as usize + std::mem::offset_of!(AllocatedSignal<()>, from),
    ))
}

/// Replaces `ERL_MESSAGE_FROM` of an allocated node the caller has exclusive use of.
#[inline(always)]
pub(crate) fn node_set_from<T>(node: NonNull<SignalNode<T>>, from: Term) {
    store(
        node.as_ptr() as usize + std::mem::offset_of!(AllocatedSignal<()>, from),
        from.word(),
    );
}

/// [`node_from`], as a root slot the caller has exclusive use of.
#[inline(always)]
pub(crate) fn node_from_mut<'a, T>(node: NonNull<SignalNode<T>>) -> &'a mut Term {
    // SAFETY: the caller has exclusive use of the live allocated node.
    unsafe { &mut (*node.cast::<AllocatedSignal<T>>().as_ptr()).from }
}

/// `data`, `m[0]` and `m[1]` of a message node (words 1-3 of `ErtsMessageRef`).
///
/// Contract: `node` is a live message node (its word 2 is not a signal tag), not written
/// while the reference is in use.
#[inline(always)]
pub(crate) fn node_message_words<'a, T>(
    node: NonNull<SignalNode<T>>,
) -> &'a crate::message::MessageWords {
    // SAFETY: the contract above; words 1-3 of a message node are a `MessageWords`.
    unsafe {
        &*node
            .cast::<u8>()
            .as_ptr()
            .wrapping_add(crate::message::ErtsMessageRef::DATA_OFFSET)
            .cast::<crate::message::MessageWords>()
    }
}

/// [`node_message_words`], mutably; the caller has exclusive use of the node.
#[inline(always)]
pub(crate) fn node_message_words_mut<'a, T>(
    node: NonNull<SignalNode<T>>,
) -> &'a mut crate::message::MessageWords {
    // SAFETY: as in `node_message_words`, with exclusive use.
    unsafe {
        &mut *node
            .cast::<u8>()
            .as_ptr()
            .wrapping_add(crate::message::ErtsMessageRef::DATA_OFFSET)
            .cast::<crate::message::MessageWords>()
    }
}

/// Write `data`, `m[0]` and `m[1]` over words 1-3 of a node the caller has exclusive use
/// of, without dropping what those words held (the queue words of a signal).
#[inline(always)]
pub(crate) fn node_write_message_words<T>(
    node: NonNull<SignalNode<T>>,
    words: crate::message::MessageWords,
) {
    // SAFETY: words 1-3 of every allocated node are writable by its exclusive owner.
    unsafe {
        node.cast::<u8>()
            .as_ptr()
            .wrapping_add(crate::message::ErtsMessageRef::DATA_OFFSET)
            .cast::<crate::message::MessageWords>()
            .write(words);
    }
}

/// The value of a node that has one.
///
/// Contract: `node` is a live, non-host node, not written while the reference is in use.
#[inline(always)]
pub(crate) fn node_value<'a, T>(node: NonNull<SignalNode<T>>) -> &'a T {
    // SAFETY: the contract above.
    unsafe { &*node_value_ptr(node) }
}

/// [`node_value`], mutably; the caller has exclusive use of the node.
#[inline(always)]
pub(crate) fn node_value_mut<'a, T>(node: NonNull<SignalNode<T>>) -> &'a mut T {
    // SAFETY: the contract above.
    unsafe { &mut *node_value_ptr(node) }
}

/// Take the value from an allocated node exactly once.
pub(crate) fn node_take_value<T>(node: NonNull<SignalNode<T>>) -> T {
    // SAFETY: the caller holds the allocated node and gives up its initialized value.
    unsafe { node_value_ptr(node).read() }
}

/// Drop the value of an exclusively owned allocated node in place.
pub(crate) fn node_drop_value<T>(node: NonNull<SignalNode<T>>) {
    // SAFETY: the caller owns the initialized value and does not use it after this call.
    unsafe { node_value_ptr(node).drop_in_place() }
}

// ---------------------------------------------------------------------------------------
// View types for validated terms (plan step 7.A U4, "term kernel"). A view is constructed
// only by a checked test (`Cons::try_from(term)`, `Tuple::try_from(term)`, ...) and is then
// the proof that the term has that shape; its accessors read the heap with no further test,
// like the erts macros list_val/CAR/CDR/tuple_val/arityval. The tag is folded into the load
// offset (`ldur x, [term, #-1]`), so a list walk has no pointer-masking step in its
// dependent chain.
//
// Lifetime `'h` is the lifetime of the heap area the term lives in. A `TryFrom<Term>` cannot
// borrow, so `'h` is chosen by the caller (inferred); the callers' contract is the one every
// checked `Term` accessor already relies on: the term was produced by the runtime
// (`TermBuilder`, a heap reservation, the loader) and its heap area is live and neither moved
// nor freed (no GC, no heap fragment release) while a view is used.
// ---------------------------------------------------------------------------------------

/// Reads the word at byte distance `offset` from the tagged term word `word`.
///
/// Contract: `word + offset` is the address of an initialized word of a live heap object
/// (see the section comment).
#[inline(always)]
fn read_tagged(word: u64, offset: i64) -> u64 {
    // SAFETY: the contract above; the offset folds the primary tag, so the address is the
    // 8-aligned object address plus a whole number of words.
    unsafe { *(word.wrapping_add_signed(offset) as *const u64) }
}

fn write_tagged(word: u64, offset: i64, value: u64) {
    // SAFETY: the offset names an allocated word of an object the current process may mutate.
    unsafe { *(word.wrapping_add_signed(offset) as *mut u64) = value }
}

/// The checked test failed: the term does not have the requested shape.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WrongShape;

/// Sequential view of a possibly improper list.
// Port of erts/emulator/beam/erl_term.h (is_list, list_val, CAR, CDR), OTP-29.1.1.
pub struct ListIter {
    next: Term,
}

impl ListIter {
    /// Start at the given list term.
    ///
    /// # Safety
    /// Keep the source heap live and unmoved until iteration ends.
    pub unsafe fn new(term: Term) -> Self {
        Self { next: term }
    }

    /// Return the current tail.
    pub fn tail(&self) -> Term {
        self.next
    }
}

impl Iterator for ListIter {
    type Item = Term;

    fn next(&mut self) -> Option<Self::Item> {
        let (head, tail) = Cons::list_val(self.next)?.pair();
        self.next = tail;
        Some(head)
    }
}

/// A list cell: a pointer to two adjacent words, head then tail.
///
/// Port of erts/emulator/beam/erl_term.h (`is_list`, `list_val`, `CAR`, `CDR`), OTP-29.1.1.
#[derive(Clone, Copy)]
pub struct Cons<'h> {
    word: u64,
    heap: PhantomData<&'h ()>,
}

impl TryFrom<Term> for Cons<'_> {
    type Error = WrongShape;

    /// `is_list(term)`; `[]` is not a cell.
    #[inline(always)]
    fn try_from(term: Term) -> Result<Self, WrongShape> {
        if term.0 & 3 == 1 {
            Ok(Cons {
                word: term.0,
                heap: PhantomData,
            })
        } else {
            Err(WrongShape)
        }
    }
}

impl Cons<'_> {
    /// `list_val(term)` after the caller has tested the primary tag.
    // Port of erts/emulator/beam/erl_term.h (list_val), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn from_list(term: Term) -> Self {
        debug_assert_eq!(term.0 & 3, 1);
        Self {
            word: term.0,
            heap: PhantomData,
        }
    }

    /// `is_list(term)` then `list_val(term)`, with erts' one-bit test: a term is never a header
    /// word, so `is_not_list` is `x & (_TAG_PRIMARY_MASK - TAG_PRIMARY_LIST)`.
    ///
    /// Contract: `term` is an Erlang term, not a raw heap word that may be a header.
    // Port of erts/emulator/beam/erl_term.h (is_not_list, list_val), OTP-29.1.1.
    #[inline(always)]
    pub fn list_val(term: Term) -> Option<Self> {
        (term.0 & 2 == 0).then_some(Self {
            word: term.0,
            heap: PhantomData,
        })
    }

    /// The list term of this cell.
    #[inline(always)]
    pub fn term(self) -> Term {
        Term(self.word)
    }

    /// `CAR(list_val(term))`.
    #[inline(always)]
    pub fn head(self) -> Term {
        Term(read_tagged(self.word, -1))
    }

    /// `CDR(list_val(term))`.
    #[inline(always)]
    pub fn tail(self) -> Term {
        Term(read_tagged(self.word, 7))
    }

    /// `CDR(list_val(term)) = value`.
    // Port of erts/emulator/beam/bif.c:1683-1685 (`*tp = CONS`; `tp = &CDR`), OTP-29.1.1.
    #[inline(always)]
    pub fn set_tail(self, value: Term) {
        write_tagged(self.word, 7, value.bits());
    }

    /// Both words.
    #[inline(always)]
    pub fn pair(self) -> (Term, Term) {
        (self.head(), self.tail())
    }
}

/// Count a proper list, returning `-1` for any other tail.
// Port of erts/emulator/beam/utils.c:345-354 (erts_list_length), OTP-29.1.1.
#[inline(never)]
pub fn proper_list_len(mut current: Term) -> isize {
    let mut len = 0isize;
    while current.0 & 2 == 0 {
        len = len.wrapping_add(1);
        current = Term(read_tagged(current.0, 7));
    }
    if current == Term::NIL { len } else { -1 }
}

/// Copy a proper list of validated length into a tuple.
///
/// # Safety
///
/// The caller must pass the exact length of a proper list, within `MAX_ARITYVAL`.
/// The list's heap area must remain live through the allocation and copy.
// Port of erts/emulator/beam/bif.c:3789-3814 (list_to_tuple_1), OTP-29.1.1.
#[inline(always)]
pub unsafe fn list_to_tuple<H: HeapAlloc + ?Sized>(
    mut list: Term,
    len: usize,
    heap: &mut H,
) -> Term {
    if len == 0 {
        return crate::global_empty_tuple();
    }
    let start = heap.alloc_halloc(len + 1);
    let tuple = Term::from_ptr(start, 2);
    store(start as usize, (len as u64) << 6 | ARITY);
    let mut dst = start.wrapping_add(1) as usize;
    while let Some(cons) = Cons::list_val(list) {
        store(dst, cons.head().bits());
        dst = dst.wrapping_add(8);
        list = cons.tail();
    }
    tuple
}

/// A tuple: a boxed term whose header is an arity word.
///
/// Port of erts/emulator/beam/erl_term.h (`is_tuple`, `tuple_val`, `arityval`), OTP-29.1.1.
#[derive(Clone, Copy)]
pub struct Tuple<'h> {
    word: u64,
    arity: usize,
    heap: PhantomData<&'h ()>,
}

impl TryFrom<Term> for Tuple<'_> {
    type Error = WrongShape;

    /// `is_tuple(term)`. Reads the header once; the arity is cached in the view.
    #[inline(always)]
    fn try_from(term: Term) -> Result<Self, WrongShape> {
        if term.0 & 3 != 2 {
            return Err(WrongShape);
        }
        let header = read_tagged(term.0, -2);
        if header & 63 != ARITY {
            return Err(WrongShape);
        }
        Ok(Tuple::from_header(term, Header::from_bits(header)))
    }
}

impl Tuple<'_> {
    /// `tuple_val(term)` with the header already read by the caller.
    // Port of erts/emulator/beam/erl_term.h (tuple_val, arityval), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn from_header(term: Term, header: Header) -> Self {
        debug_assert_eq!(term.0 & 3, 2);
        debug_assert_eq!(header.thing_subtag(), ARITY);
        Self {
            word: term.0,
            arity: header.arityval(),
            heap: PhantomData,
        }
    }

    /// The element array following the arity word.
    #[inline(always)]
    pub(crate) fn words(&self) -> &[u64] {
        boxed_words_at(self.term(), 1, self.arity)
    }

    /// Element at an index already bounded by the arity.
    #[inline(always)]
    pub(crate) fn element(self, index: usize) -> Term {
        debug_assert!(index < self.arity);
        Term(boxed_word(self.term(), index + 1))
    }

    /// `arityval(*tuple_val(term))`.
    #[inline(always)]
    pub fn arity(self) -> usize {
        self.arity
    }

    /// The tuple term.
    #[inline(always)]
    pub fn term(self) -> Term {
        Term(self.word)
    }

    /// Convert the tuple to a list in one process-heap reservation.
    // Port of erts/emulator/beam/bif.c:3762-3786 (tuple_to_list_1), OTP-29.1.1.
    #[inline(always)]
    pub fn to_list(self, heap: &mut ProcessHeap) -> Term {
        let mut n = self.arity;
        let mut hp = heap.halloc(2 * n).into_ptr(2 * n);
        let tupleptr = self.word.wrapping_add(6) as *const u64;
        let mut list = Term::NIL;

        while n != 0 {
            n -= 1;
            list = cons_at(hp, Term(load_at(tupleptr.wrapping_add(n))), list);
            hp = hp.wrapping_add(2);
        }
        list
    }

    /// Copy a temporary tuple to `heap`, replace one element, and release it after the callback.
    // Port of erts/emulator/beam/erl_db_hash.c (db_lookup_dbterm_hash) and
    // erl_db_tree.c (db_lookup_dbterm_tree_common), OTP-29.1.1.
    pub fn with_element_on_heap<H: crate::HeapAlloc, R>(
        self,
        heap: &mut H,
        index: usize,
        value: Term,
        use_tuple: impl FnOnce(Term) -> R,
    ) -> R {
        assert!(index < self.arity);
        let words = self.arity + 1;
        let start = heap.alloc_halloc(words);
        copy_words(
            usize::try_from(self.word & !7).unwrap(),
            start as usize,
            words,
        );
        store(start.wrapping_add(index + 1) as usize, value.tagged_word());
        let result = use_tuple(Term::from_ptr(start, 2));
        heap.hrelease(start.wrapping_add(words), start);
        result
    }

    /// Element `index` (zero based), `None` past the arity.
    #[inline(always)]
    pub fn get(self, index: usize) -> Option<Term> {
        (index < self.arity).then(|| Term(read_tagged(self.word, 6 + 8 * index as i64)))
    }

    /// `*(tuple_val(term) + 1 + index) = value`: overwrite element `index` in place.
    ///
    /// Contract: the tuple lives on a heap the caller may mutate, and a boxed `value` is not
    /// younger than the tuple (erts' `new_seq_trace_token(p, 1)` first moves a token above
    /// `high_water` before it stores a boxed label).
    // Port of erts/emulator/beam/erl_process.h (SEQ_TRACE_TOKEN_FLAGS .. SEQ_TRACE_TOKEN_LASTCNT
    // as lvalues), OTP-29.1.1.
    #[inline(always)]
    pub fn set(self, index: usize, value: Term) {
        assert!(index < self.arity);
        write_tagged(self.word, 6 + 8 * index as i64, value.0);
    }

    /// Address of element `index` for a tuple array task.
    #[inline(always)]
    pub fn element_pointer(self, index: usize) -> Option<u64> {
        (index < self.arity).then(|| self.word.wrapping_add(6 + 8 * index as u64))
    }

    /// `tuple_val(term) + 1`, including the one-past-header address of an empty tuple.
    // Port of erts/emulator/beam/erl_nif.c (enif_get_tuple), OTP-29.1.1.
    #[inline(always)]
    pub fn elements_ptr(self) -> *const Term {
        self.word.wrapping_add(6) as *const Term
    }

    /// Borrow the original tuple's element words.
    // Port of erts/emulator/beam/erl_term.h (tuple_val), OTP-29.1.1.
    #[inline]
    pub fn elements_slice(&self) -> &[Term] {
        // SAFETY: this live tuple contains arity consecutive initialized Eterm words.
        unsafe { std::slice::from_raw_parts(self.elements_ptr(), self.arity) }
    }

    /// Elements in order: one cursor and one end address, no per-element index check.
    #[inline(always)]
    pub fn elements(self) -> TupleElements {
        let at = self.elements_ptr().expose_provenance();
        TupleElements {
            at,
            end: at.wrapping_add(size_of::<Term>() * self.arity),
        }
    }
}

/// A validated two-tuple whose pair can be loaded without another header or arity test.
///
/// Port of `tuple_val`/`arityval` followed by tuple element reads in
/// erts/emulator/beam/erl_map.c:367-472, OTP-29.1.1.
#[derive(Clone, Copy)]
pub struct Tuple2<'h> {
    word: u64,
    heap: PhantomData<&'h ()>,
}

impl TryFrom<Term> for Tuple2<'_> {
    type Error = WrongShape;

    /// Checks the boxed tuple header and arity once.
    #[inline(always)]
    fn try_from(term: Term) -> Result<Self, WrongShape> {
        // Port of `*tuple_val(res) != make_arityval(2)` in erl_map.c:341, OTP-29.1.1.
        if term.0 & 3 != 2 || read_tagged(term.0, -2) != ((2 << 6) | ARITY) {
            return Err(WrongShape);
        }
        Ok(Tuple2 {
            word: term.0,
            heap: PhantomData,
        })
    }
}

impl Tuple2<'_> {
    /// Loads the first two tuple elements without further tag, header, or arity checks.
    #[inline(always)]
    pub fn pair(self) -> (Term, Term) {
        (
            Term(read_tagged(self.word, 6)),
            Term(read_tagged(self.word, 14)),
        )
    }

    /// Creates a tuple view after the caller validated its exact arity.
    ///
    /// Port of the unchecked `tuple_val` reads in `maps_from_list_1_helper`,
    /// erts/emulator/beam/erl_map.c:321-366, OTP-29.1.1.
    ///
    /// # Safety
    /// `term` must still point to the same live two-tuple validated earlier, and its heap must
    /// not have moved since that validation.
    #[inline(always)]
    pub unsafe fn from_validated(term: Term) -> Self {
        Self {
            word: term.0,
            heap: PhantomData,
        }
    }
}

/// Reads a tuple element at an address produced by [`Tuple::element_pointer`].
///
/// The pointer must still refer to the same live tuple element. ETF encode walks retain
/// source terms and do not run GC while their WSTACK tasks are saved or restored.
#[inline(always)]
pub fn term_at_pointer(pointer: u64) -> Term {
    Term(load_at(pointer as *const u64))
}

/// Element cursor of a [`Tuple`].
#[derive(Clone, Copy)]
pub struct TupleElements {
    at: usize,
    end: usize,
}

impl Iterator for TupleElements {
    type Item = Term;

    #[inline(always)]
    fn next(&mut self) -> Option<Term> {
        if self.at == self.end {
            return None;
        }
        // SAFETY: `at` walks the element words of a tuple proven by `Tuple::try_from`, below
        // `end`; the view's heap contract keeps them live.
        let word = unsafe { *(self.at as *const u64) };
        self.at = self.at.wrapping_add(size_of::<Term>());
        Some(Term(word))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.len();
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for TupleElements {
    #[inline]
    fn len(&self) -> usize {
        self.end.wrapping_sub(self.at) / size_of::<Term>()
    }
}

const HEADER_SUB_BITS: u64 = (4 << 6) | SUB_BITS;
const HEADER_BIN_REF: u64 = (2 << 6) | BIN_REF;

/// A bit string (heap binary, refc binary reference or sub-binary) with its byte window.
///
/// Port of erts/emulator/beam/erl_bits.h (`ERTS_GET_BITSTRING_REF`), OTP-29.1.1.
#[derive(Clone, Copy)]
pub struct BinRef<'h> {
    base: usize,
    start_bit: usize,
    bit_len: usize,
    /// `ErlSubBits.orig`, or `THE_NON_VALUE` for HeapBits.
    original: Term,
    heap: PhantomData<&'h [u8]>,
}

impl TryFrom<Term> for BinRef<'_> {
    type Error = WrongShape;

    /// `is_bitstring(term)`.
    #[inline(always)]
    fn try_from(term: Term) -> Result<Self, WrongShape> {
        let header = boxed_header(term).ok_or(WrongShape)?;
        if header & crate::BITSTRING_TAG_MASK != HEAP_BITS {
            return Err(WrongShape);
        }
        Ok(BinRef::from_header(term, header))
    }
}

impl<'h> BinRef<'h> {
    /// `ERTS_GET_BITSTRING_REF` after the caller has dispatched on the bitstring header.
    // Port of erts/emulator/beam/erl_bits.h (ERTS_GET_BITSTRING_REF), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn from_header(term: Term, header: u64) -> Self {
        debug_assert_eq!(term.0 & 3, 2);
        debug_assert!(matches!(header & 63, HEAP_BITS | SUB_BITS));
        if header == HEADER_SUB_BITS {
            let original = Term(boxed_word(term, 4));
            let flags = boxed_word(term, 1);
            let base = if flags & crate::bits::SUB_BITS_VOLATILE == 0 {
                flags & !3
            } else {
                std::hint::cold_path();
                debug_assert_eq!(boxed_word(original, 0), HEADER_BIN_REF);
                let binary = boxed_word(original, 1);
                let base = binary + (crate::bits::BINARY_HEADER_WORDS * size_of::<u64>()) as u64;
                if read_tagged(binary, 0) & crate::bits::BINARY_FLAG_WRITABLE == 0 {
                    write_tagged(term.0, 8 - 2, base);
                }
                base
            };
            let start_bit = usize::try_from(boxed_word(term, 2)).unwrap();
            let end = usize::try_from(boxed_word(term, 3)).unwrap();
            Self {
                base: usize::try_from(base).unwrap(),
                start_bit,
                bit_len: end - start_bit,
                original,
                heap: PhantomData,
            }
        } else {
            Self {
                base: usize::try_from(term.0)
                    .unwrap()
                    .wrapping_add(2 * size_of::<u64>() - 2),
                start_bit: 0,
                bit_len: usize::try_from(boxed_word(term, 1)).unwrap(),
                original: Term::NON_VALUE,
                heap: PhantomData,
            }
        }
    }

    /// Resolve `Ref` only for callers of `ERTS_GET_BITSTRING_REF` that use it.
    #[inline(always)]
    fn bin_ref(self) -> *const u64 {
        if self.original.is_non_value() || boxed_word(self.original, 0) != HEADER_BIN_REF {
            std::ptr::null()
        } else {
            self.original.0.wrapping_sub(2) as *const u64
        }
    }

    /// Whether `ERTS_GET_BITSTRING_REF` returns a non-null `Ref`.
    #[inline(always)]
    pub fn is_off_heap(self) -> bool {
        !self.bin_ref().is_null()
    }

    /// `br->val` while the source term keeps the off-heap binary live.
    // Port of erts/emulator/beam/erl_nif.c (marshal_iovec_binary), OTP-29.1.1.
    #[inline(always)]
    pub fn binary_ptr(self) -> Option<NonNull<u64>> {
        let br = NonNull::new(self.bin_ref().cast_mut())?;
        NonNull::new(read_tagged(br.as_ptr() as u64, 8) as *mut u64)
    }

    /// The boxed `BinRef` named by `ErlSubBits.orig`, retaining its pointer tags.
    // Port of erts/emulator/beam/erl_bits.h (ERTS_GET_BITSTRING_REF), OTP-29.1.1.
    #[inline]
    pub(crate) fn original_bin_ref(self) -> Option<Term> {
        (!self.bin_ref().is_null()).then_some(self.original)
    }

    /// Size in bits.
    #[inline(always)]
    pub fn bit_len(self) -> usize {
        self.bit_len
    }

    /// The size `binary:referenced_byte_size/1` reports: the owner's `orig_size` for an off-heap
    /// binary, else `BYTE_SIZE` (floor) of the bit size.
    pub fn referenced_byte_size(self) -> usize {
        let br = self.bin_ref();
        if br.is_null() {
            self.bit_len / 8
        } else {
            erts_bin_ref_orig_size(br)
        }
    }

    /// Retain the `Binary` named by `br->val` for the caller.
    // Port of erts/emulator/beam/erl_nif.c (marshal_iovec_binary), OTP-29.1.1.
    #[inline]
    pub fn retain_owner(self) -> Option<crate::bits::BinaryOwner> {
        let binary = self.binary_ptr()?;
        // SAFETY: the source heap owns this BinRef and keeps its Binary live while taking a count.
        Some(unsafe { arinsal_alloc::raw::OwnedBinaryRef::inc_from_header(binary.as_ptr()) })
    }

    /// Borrow the magic Binary addressed by `br->val`, when it represents a NIF resource.
    // Port of erts/emulator/beam/erl_nif.c (enif_get_resource), OTP-29.1.1.
    #[inline]
    pub(crate) fn magic_binary(self) -> Option<&'h crate::MagicRef> {
        let br = self.bin_ref();
        if br.is_null() {
            return None;
        }
        let binary = read_tagged(br as u64, 8);
        if read_tagged(binary, 0) & arinsal_alloc::typed::BIN_FLAG_MAGIC == 0 {
            return None;
        }
        // SAFETY: the source heap owns the BinRef; the Binary's flag identifies its magic layout.
        Some(unsafe { &*(binary as *const crate::MagicRef) })
    }

    /// Offset of the first bit inside the backing bytes.
    #[inline(always)]
    pub fn start_bit(self) -> usize {
        self.start_bit
    }

    /// The whole backing byte window of the binary.
    #[inline(always)]
    pub fn window(self) -> &'h [u8] {
        // SAFETY: the live Binary or HeapBits owns every byte through the end bit. The
        // view keeps its live-storage contract and excludes append while borrowing bytes.
        unsafe {
            std::slice::from_raw_parts(
                self.base as *const u8,
                (self.start_bit + self.bit_len).div_ceil(8),
            )
        }
    }

    /// Byte window starting at `BYTE_OFFSET(start)` and the residual `BIT_OFFSET(start)`.
    #[inline(always)]
    pub(crate) fn byte_window(self) -> (&'h [u8], usize) {
        let bit_offset = self.start_bit % 8;
        let base = self.base.wrapping_add(self.start_bit / 8) as *const u8;
        // SAFETY: BYTE_OFFSET advances within the live storage through the bitstring end.
        let bytes =
            unsafe { std::slice::from_raw_parts(base, (bit_offset + self.bit_len).div_ceil(8)) };
        (bytes, bit_offset)
    }

    /// The payload bytes when the binary is byte aligned and a whole number of bytes.
    #[inline(always)]
    pub fn bytes(self) -> Option<&'h [u8]> {
        if !self.start_bit.is_multiple_of(8) || !self.bit_len.is_multiple_of(8) {
            return None;
        }
        Some(self.byte_window().0)
    }
}

/// Unaligned tail of `erts_bin_bytes_to_list` when `bitoffs != 0`.
// Port of erts/emulator/beam/binary.c:65-76 (`erts_bin_bytes_to_list`), OTP-29.1.1.
#[cold]
#[inline(never)]
fn erts_bin_bytes_to_list_unaligned(
    mut previous: Term,
    hp: usize,
    bytes: usize,
    mut size: usize,
    bitoffs: usize,
) -> Term {
    let mut hp = hp as *mut [u64; 2];
    let bytes = bytes as *const u8;
    // SAFETY: the unaligned source provides the extra byte at `bytes[size]`.
    let mut next = unsafe { *bytes.wrapping_add(size) };
    while size != 0 {
        let present = next;
        size -= 1;
        // SAFETY: `size` indexes the remaining readable bytes.
        next = unsafe { *bytes.wrapping_add(size) };
        let byte = ((u32::from(present) >> (8 - bitoffs)) | (u32::from(next) << bitoffs)) & 255;
        let car = u64::from((byte << 4) | 0x0f);
        // SAFETY: the caller reserved one writable cons per byte.
        unsafe { hp.write([car, previous.bits()]) };
        // `make_list(hp) = (Uint)hp + TAG_PRIMARY_LIST` (erl_term.h:219).
        previous = Term((hp as u64).wrapping_add(1));
        hp = hp.wrapping_add(1);
    }
    previous
}

/// Port of erts/emulator/beam/binary.c:58-77 (`erts_bin_bytes_to_list`), OTP-29.1.1.
///
/// `bytes` is the address of the first byte of the extracted range (`base` after
/// `BYTE_OFFSET`). When `bitoffs != 0` the caller must keep `bytes[size]` readable.
/// `hp` is the address of `2 * size` heap words.
#[inline(never)]
pub fn erts_bin_bytes_to_list(
    mut previous: Term,
    hp: usize,
    bytes: usize,
    mut size: usize,
    bitoffs: usize,
) -> Term {
    if bitoffs != 0 {
        return erts_bin_bytes_to_list_unaligned(previous, hp, bytes, size, bitoffs);
    }
    let mut hp = hp as *mut [u64; 2];
    let bytes = bytes as *const u8;
    while size != 0 {
        size -= 1;
        // SAFETY: `size` indexes the remaining readable bytes.
        let byte = unsafe { *bytes.wrapping_add(size) };
        let car = u64::from((u32::from(byte) << 4) | 0x0f);
        // SAFETY: the caller reserved one writable cons per byte.
        unsafe { hp.write([car, previous.bits()]) };
        // `make_list(hp) = (Uint)hp + TAG_PRIMARY_LIST` (erl_term.h:219).
        previous = Term((hp as u64).wrapping_add(1));
        hp = hp.wrapping_add(1);
    }
    previous
}

/// A flatmap's key tuple and parallel value array.
// Port of erts/emulator/beam/erl_map.h (flatmap_t, flatmap_get_keys, flatmap_get_values),
// OTP-29.1.1.
#[derive(Clone, Copy)]
pub struct MapRef<'h> {
    keys: &'h [u64],
    values: &'h [u64],
}

impl TryFrom<Term> for MapRef<'_> {
    type Error = WrongShape;

    /// `is_flatmap(term)`.
    #[inline(always)]
    fn try_from(term: Term) -> Result<Self, WrongShape> {
        let header = boxed_header(term).ok_or(WrongShape)?;
        if header != crate::MAP_HEADER_FLATMAP {
            return Err(WrongShape);
        }
        Ok(MapRef::from_flatmap(term))
    }
}

impl<'h> MapRef<'h> {
    /// Read the arrays of a map already dispatched as a flatmap.
    ///
    /// # Safety
    /// The caller must keep the flatmap and its key tuple live and unmoved for `'h`.
    // Port of erts/emulator/beam/erl_map.h (flatmap_val), OTP-29.1.1.
    #[inline(always)]
    pub unsafe fn flatmap_val(term: Term) -> Self {
        Self::from_flatmap(term)
    }

    /// `flatmap_val(term)` after dispatch has selected a flatmap.
    #[inline(always)]
    pub(crate) fn from_flatmap(term: Term) -> Self {
        debug_assert_eq!(boxed_header(term), Some(crate::MAP_HEADER_FLATMAP));
        let len = usize::try_from(boxed_word(term, 1)).unwrap();
        let keys = Term(boxed_word(term, 2));
        debug_assert_eq!(boxed_header(keys), Some((len as u64) << 6 | ARITY));
        Self {
            keys: boxed_words_at(keys, 1, len),
            values: boxed_words_at(term, 3, len),
        }
    }

    /// The key and value arrays.
    #[inline(always)]
    pub(crate) fn arrays(&self) -> (&'h [u64], &'h [u64]) {
        (self.keys, self.values)
    }

    /// The stored key and value arrays in map order.
    // Port of erts/emulator/beam/erl_map.h (flatmap_get_keys, flatmap_get_values), OTP-29.1.1.
    #[inline(always)]
    pub fn terms(&self) -> (&'h [Term], &'h [Term]) {
        // SAFETY: Term is transparent over u64 and the key tuple holds live Eterms.
        let keys =
            unsafe { std::slice::from_raw_parts(self.keys.as_ptr().cast(), self.keys.len()) };
        // SAFETY: Term is transparent over u64 and the value array holds live Eterms.
        let values =
            unsafe { std::slice::from_raw_parts(self.values.as_ptr().cast(), self.values.len()) };
        (keys, values)
    }

    /// `MAP_SZ`.
    #[inline(always)]
    pub fn len(self) -> usize {
        self.keys.len()
    }

    /// Whether the map has no pairs.
    #[inline(always)]
    pub fn is_empty(self) -> bool {
        self.keys.is_empty()
    }

    /// Pair `index` in stored key order.
    #[inline(always)]
    pub fn pair(self, index: usize) -> Option<(Term, Term)> {
        Some((Term(*self.keys.get(index)?), Term(*self.values.get(index)?)))
    }

    /// Find a value by exact Erlang key equality.
    // Port of erts/emulator/beam/erl_map.c:186-218 (erts_maps_get), OTP-29.1.1.
    #[inline]
    pub fn get(&self, key: Term) -> Option<Term> {
        let i = if key.is_immed() {
            self.keys.iter().position(|&k| k == key.0)
        } else {
            self.keys
                .iter()
                .position(|&k| crate::exact_eq(Term(k), key))
        }?;
        Some(Term(self.values[i]))
    }

    /// Iterate entries in stored key order.
    pub fn iter(&self) -> impl Iterator<Item = (Term, Term)> + '_ {
        self.keys
            .iter()
            .zip(self.values)
            .map(|(&key, &value)| (Term(key), Term(value)))
    }

    /// Iterate entries in reverse stored key order.
    pub fn iter_rev(&self) -> impl Iterator<Item = (Term, Term)> + '_ {
        self.keys
            .iter()
            .rev()
            .zip(self.values.iter().rev())
            .map(|(&key, &value)| (Term(key), Term(value)))
    }
}

/// The header word of a boxed term (`*boxed_val(term)`), `None` for other primary tags.
///
/// Port of erts/emulator/beam/erl_term.h (`is_boxed`, `boxed_val`), OTP-29.1.1.
#[inline(always)]
pub fn boxed_header(term: Term) -> Option<u64> {
    (term.0 & 3 == 2).then(|| read_tagged(term.0, -2))
}

/// Word at `word_index` of a live boxed object (`0` is the header word).
///
/// Contract: `term` is a live boxed term (`term.0 & 3 == 2`) with at least
/// `word_index + 1` initialized words.
// Port of erts/emulator/beam/erl_term.h (`boxed_val(term)[word_index]`), OTP-29.1.1.
#[inline(always)]
pub(crate) fn boxed_word(term: Term, word_index: usize) -> u64 {
    read_tagged(term.0, (word_index * size_of::<u64>()) as i64 - 2)
}

/// Words in a live boxed object. The layout determines the initialized range.
#[inline(always)]
pub(crate) fn boxed_words_at<'h>(term: Term, first: usize, len: usize) -> &'h [u64] {
    let address = term.0.wrapping_add((first * size_of::<u64>()) as u64) - 2;
    // SAFETY: callers derive the range from the live object's layout and keep its heap stable.
    unsafe { std::slice::from_raw_parts(address as *const u64, len) }
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (prio_queue_check_recv_marks), OTP-29.1.1.
pub(crate) fn heap_children(term: &Term) -> &[u64] {
    if let Ok(cell) = Cons::try_from(*term) {
        let address = cell.term().bits() - 1;
        // SAFETY: a live cons has exactly two initialized words kept live by the caller.
        return unsafe { std::slice::from_raw_parts(address as *const u64, 2) };
    }
    let Some(header) = boxed_header(*term).map(Header::from_bits) else {
        return &[];
    };
    if header.thing_subtag() == ARITY {
        return boxed_words_at(*term, 1, header.arityval());
    }
    let range = if header.thing_subtag() == crate::MAP
        && header.map_kind() != crate::MAP_HEADER_TAG_FLATMAP_HEAD
    {
        HashMapNode::from_header(*term, header).child_range()
    } else {
        // SAFETY: the header belongs to the live boxed object.
        let ptr = unsafe { term.raw_ptr() };
        // SAFETY: the decoded header gives the term range of that object.
        unsafe { boxed_term_range(header, ptr) }
    };
    boxed_words_at(*term, range.start, range.len())
}

impl Term {
    /// Expose the raw tagged word, which may contain a heap address.
    ///
    /// # Safety
    /// Pointer-bearing terms must not outlive their heap or be reused as an
    /// address without ensuring the heap stays alive and unmoved.
    // Port of erts/emulator/beam/erl_term.h (Eterm), OTP-29.1.1.
    #[inline]
    pub const unsafe fn raw_bits(self) -> u64 {
        self.0
    }

    /// Reconstruct a term from its raw 64-bit representation.
    ///
    /// # Safety
    /// Pointer-bearing terms must refer to live storage owned by the caller.
    // Port of erts/emulator/beam/erl_term.h (Eterm), OTP-29.1.1.
    #[inline]
    pub const unsafe fn from_raw_bits(bits: u64) -> Self {
        Self(bits)
    }

    /// Access the untagged heap pointer.
    ///
    /// # Safety
    /// Keep the heap live and prevent mutation or movement for the duration of access.
    // Port of erts/emulator/beam/erl_term.h (ptr_val), OTP-29.1.1.
    #[inline]
    pub unsafe fn raw_ptr(self) -> *const u64 {
        (self.0 & !7) as *const u64
    }
}

/// `erts_msgq_eq_recv_mark_id__`: the same word, or two boxed things (internal refs or
/// bignums) with the same header and data words.
// Port of erts/emulator/beam/erl_proc_sig_queue.h:2092-2120 (erts_msgq_eq_recv_mark_id__),
// OTP-29.1.1.
#[inline]
pub fn eq_recv_mark_id(term1: Term, term2: Term) -> bool {
    if term1 == term2 {
        return true;
    }
    let (Some(header1), Some(header2)) = (boxed_header(term1), boxed_header(term2)) else {
        return false;
    };
    if header1 != header2 {
        return false;
    }
    // Both are refs or bignums, whose `thing_arityval` is the header arity.
    let arity = (header1 >> 6) as i64;
    (1..=arity).all(|ix| read_tagged(term1.0, 8 * ix - 2) == read_tagged(term2.0, 8 * ix - 2))
}

/// Address of the first data word of a live tuple or record.
// Port of erts/emulator/beam/erl_term_hashing.c (make_hash, tuple and record), OTP-29.1.1.
#[inline(always)]
pub(crate) fn hash_boxed_array(term: Term) -> u64 {
    (term.0 & !7) + size_of::<u64>() as u64
}

/// Term at the array cursor saved by `make_hash`.
// Port of erts/emulator/beam/erl_term_hashing.c (MAKE_HASH_TERM_ARRAY_OP), OTP-29.1.1.
#[inline(always)]
pub(crate) fn hash_array_term(cursor: u64) -> Term {
    Term(read_tagged(cursor, 0))
}

/// Copy the raw words of a live boxed object into an erts match-program stream.
// Port of erts/emulator/beam/erl_db_util.c (dmc_one_term), OTP-29.1.1.
pub fn copy_boxed_object_words(term: Term, destination: &mut impl Extend<u64>) {
    // SAFETY: callers pass a live boxed term and keep its owning heap alive while DMC copies it.
    let pointer = unsafe { term.raw_ptr() };
    let words = crate::size_object(term);
    // SAFETY: callers pass a live boxed term and keep its owning heap alive while DMC copies it.
    destination.extend(
        unsafe { std::slice::from_raw_parts(pointer, words) }
            .iter()
            .copied(),
    );
}

/// Number of words in an inline reference or bignum object beginning with `header`.
#[inline(always)]
pub fn boxed_object_word_count(header: u64) -> Option<usize> {
    match header & 63 {
        crate::POS_BIG | crate::NEG_BIG | crate::REF | crate::EXTERNAL_REF => {
            Some(((header >> 6) as usize).wrapping_add(1))
        }
        _ => None,
    }
}

/// Compare a live boxed object with the inline words in a match-program instruction.
#[inline(always)]
pub fn boxed_object_words_equal(term: Term, words: &[u64]) -> bool {
    let Some(header) = boxed_header(term) else {
        return false;
    };
    let Some(count) = boxed_object_word_count(header) else {
        return false;
    };
    if words.len() < count {
        return false;
    }
    // SAFETY: `term` is the live boxed object validated above.
    let ptr = unsafe { term.raw_ptr() };
    // SAFETY: `count` is the validated boxed object's word count.
    let term_words = unsafe { std::slice::from_raw_parts(ptr, count) };
    term_words == &words[..count]
}

/// `(start_bit, bit_len)` of a bitstring term without resolving its owner: the start is the
/// absolute bit offset in the owner's address space, which equals the window offset modulo 8.
// Port of erts/emulator/beam/erl_bits.h (ERTS_GET_BITSTRING offset and size), OTP-29.1.1.
#[inline(always)]
pub fn bitstring_extent(term: Term) -> Option<(usize, usize)> {
    match boxed_header(term)? & 63 {
        crate::HEAP_BITS => Some((0, usize::try_from(read_tagged(term.0, 8 - 2)).unwrap())),
        crate::SUB_BITS => {
            let start = usize::try_from(read_tagged(term.0, 16 - 2)).unwrap();
            let end = usize::try_from(read_tagged(term.0, 24 - 2)).unwrap();
            Some((start, end - start))
        }
        _ => None,
    }
}

/// `is_bitstring(term)` followed by `ERTS_GET_BITSTRING(term, base, offset, size)`: the base
/// byte pointer of the bitstring's storage, its bit offset from `base` and its bit size.
/// A volatile base is followed through its `BinRef` and cached once the binary stops being
/// writable.
///
/// Contract: `term` is a live Erlang value; a volatile bitstring belongs to the running
/// process. The returned `base` stays valid while the term's heap and owner stay live and no
/// writable append runs on that owner.
// Port of erts/emulator/beam/erl_term.h (is_bitstring) and erl_bits.h:359-372
// (ERTS_GET_BITSTRING: ERTS_GET_BITSTRING_REF with unused ref outputs), OTP-29.1.1.
#[inline(always)]
pub fn erts_get_bitstring(term: Term) -> Option<(*const u8, usize, usize)> {
    let view = BinRef::try_from(term).ok()?;
    Some((view.base as *const u8, view.start_bit(), view.bit_len()))
}

/// The outputs of `ERTS_GET_BITSTRING_REF(Bin, RefFlags, Ref, Base, Offset, Size)`.
#[derive(Clone, Copy, Debug)]
pub struct BitstringRef {
    /// `RefFlags`: the primary-tag bits of `ErlSubBits.orig`, 0 for a heap bitstring.
    pub br_flags: u64,
    /// `Ref`: the `BinRef` object the bitstring refers to, null when it has none.
    pub br: *const u64,
    /// `Base`: the first byte of the storage `offset` counts from.
    pub base: *const u8,
    /// `Offset`: the bit offset of the bitstring from `base`.
    pub offset: usize,
    /// `Size`: the bit size.
    pub size: usize,
}

/// `is_bitstring(term)` followed by `ERTS_GET_BITSTRING_REF`: the storage of a bitstring and
/// the `BinRef` that owns it, if any.
///
/// Contract: as [`erts_get_bitstring`].
// Port of erts/emulator/beam/erl_term.h (is_bitstring) and erl_bits.h:376-410
// (ERTS_GET_BITSTRING_REF), OTP-29.1.1.
#[inline(always)]
pub fn erts_get_bitstring_ref(term: Term) -> Option<BitstringRef> {
    BinRef::try_from(term).ok().map(bitstring_ref)
}

/// Read ERTS_GET_BITSTRING_REF after the caller has checked the bitstring header.
///
/// # Safety
/// The term and its header must be a live bitstring, with the same ownership as
/// [erts_get_bitstring].
// Port of erts/emulator/beam/erl_bits.h:376-410 (ERTS_GET_BITSTRING_REF), OTP-29.1.1.
#[inline(always)]
pub unsafe fn erts_get_bitstring_ref_from_header(term: Term, header: u64) -> BitstringRef {
    bitstring_ref(BinRef::from_header(term, header))
}

#[inline(always)]
fn bitstring_ref(view: BinRef<'_>) -> BitstringRef {
    BitstringRef {
        br_flags: view.original.0 & 3,
        br: view.bin_ref(),
        base: view.base as *const u8,
        offset: view.start_bit(),
        size: view.bit_len(),
    }
}

/// `(br->val)->orig_size`: the allocated size of the `Binary` a `BinRef` from
/// [`erts_get_bitstring_ref`] refers to.
///
/// Contract: `br` is the non-null `br` of a live bitstring's [`BitstringRef`].
// Port of erts/emulator/beam/erl_bif_binary.c (binary_referenced_byte_size_1) and
// erl_binary.h (BinRef.val, Binary.orig_size), OTP-29.1.1.
pub fn erts_bin_ref_orig_size(br: *const u64) -> usize {
    let val = usize::try_from(load(br as usize + size_of::<u64>())).unwrap();
    usize::try_from(load(val + 3 * size_of::<u64>())).unwrap()
}

/// Header for a positive bignum with `arity` digits.
// Port of erts/emulator/beam/erl_term.h (make_pos_bignum_header), OTP-29.1.1.
#[inline(always)]
pub fn make_pos_bignum_header(arity: usize) -> u64 {
    ((arity as u64) << 6) | crate::POS_BIG
}

impl Uninit<'_> {
    /// Write a positive bignum, producing digits in most-significant-first order.
    // Port of erts/emulator/beam/erl_bif_binary.c (do_decode_unsigned), OTP-29.1.1.
    pub fn make_pos_bignum_at(self, num_parts: usize, mut next_digit: impl FnMut() -> u64) -> Term {
        let words = num_parts.checked_add(1).expect("bignum header and digits");
        let hp = self.into_ptr(words);
        store_at(hp, make_pos_bignum_header(num_parts));
        for index in (1..=num_parts).rev() {
            store_at(hp.wrapping_add(index), next_digit());
        }
        Term::from_ptr(hp, 2)
    }

    /// Write `HEAP_BITSTRING(hp, src, offset, size)` into this reservation.
    // Port of erts/emulator/beam/erl_bits.h (HEAP_BITSTRING), OTP-29.1.1.
    pub fn write_heap_bitstring(self, src: &[u8], offset: usize, size: usize) -> Term {
        assert!(size <= 64 * 8);
        assert!(
            offset
                .checked_add(size)
                .is_some_and(|end| end.div_ceil(8) <= src.len())
        );
        let hp = self.into_ptr(crate::heap_bits_size(size));
        // SAFETY: the reservation covers header and payload; the source is a disjoint live slice.
        unsafe { write_heap_bitstring(hp, src.as_ptr(), offset, size) }
    }

    /// Extract a bit range into this reservation, sharing a BinRef for non-heap results.
    // Port of erts/emulator/beam/erl_bits.c (erts_build_sub_bitstring), OTP-29.1.1.
    #[inline]
    pub fn build_sub_bitstring(self, source: BinRef<'_>, offset: usize, size: usize) -> Term {
        assert!(offset <= source.bit_len && size <= source.bit_len - offset);
        let mut hp = self.into_ptr(crate::erts_extracted_bitstring_size(size));
        // SAFETY: the reservation covers the result and the caller bounds the requested
        // range in the live BinRef. Ranges larger than a heap bitstring have a binary owner.
        unsafe {
            erts_build_sub_bitstring(
                &mut hp,
                source.original.0 & 3,
                source.bin_ref(),
                source.base as *const u8,
                source.start_bit + offset,
                size,
            )
        }
    }

    /// Initialize the mutable SubBits of an active writable binary.
    // Port of erts/emulator/beam/erl_bits.c (erts_bs_append_checked), OTP-29.1.1.
    #[inline]
    pub fn writable_sub_bitstring(self, owner: Term, base: usize, size: usize) -> Term {
        erl_sub_bits_init(
            self.into_ptr(5),
            crate::bits::SUB_BITS_MUTABLE | crate::bits::SUB_BITS_VOLATILE,
            owner,
            base,
            0,
            size,
        )
    }

    // Port of erts/emulator/beam/erl_bits.c (erts_new_bitstring_refc, erts_shrink_binary_term),
    // OTP-29.1.1. HAlloc's original size stays in the header when the payload is shortened.
    pub(crate) fn fill_heap_bits(
        self,
        size: usize,
        fill: impl FnOnce(&mut [u8]) -> Result<usize, TermError>,
    ) -> Result<Term, TermError> {
        let hp = self.into_ptr(crate::heap_bits_size(size));
        init_heap_bits(hp, size);
        let count = size.div_ceil(8);
        let payload = hp.wrapping_add(2).cast::<u8>();
        // SAFETY: the private HAlloc block reserves count writable payload bytes after the header.
        unsafe { payload.write_bytes(0, count) };
        // SAFETY: the payload is initialized and remains exclusive to this builder.
        let destination = unsafe { std::slice::from_raw_parts_mut(payload, count) };
        let written = fill(destination)?;
        if written > size {
            return Err(TermError::BadArg);
        }
        store_at(hp.wrapping_add(1), written as u64);
        if !written.is_multiple_of(8) {
            destination[written / 8] &= 0xff << (8 - written % 8);
        }
        Ok(Term::from_ptr(hp, 2))
    }

    // Port of erts/emulator/beam/erl_bits.c (erts_build_sub_bitstring), OTP-29.1.1.
    pub(crate) fn build_refc_sub_bitstring(
        self,
        bin_ref: Term,
        base: *const u8,
        offset: usize,
        size: usize,
    ) -> Term {
        let hp = self.into_ptr(5);
        let flags = if crate::bits::binary_owner_is_writable(bin_ref) {
            crate::bits::SUB_BITS_VOLATILE
        } else {
            0
        };
        erl_sub_bits_init(hp, flags, bin_ref, base as usize, offset, size)
    }
}

// Port of erts/emulator/beam/erl_bits.c (erts_new_bitstring_refc), OTP-29.1.1.
#[inline(always)]
pub(crate) fn init_heap_bits(hp: *mut u64, size: usize) {
    let words = crate::heap_bits_size(size);
    store_at(hp, (((words - 1) as u64) << 6) | HEAP_BITS);
    store_at(hp.wrapping_add(1), size as u64);
}

/// Write `HEAP_BITSTRING(hp, data, offset, size)` into the caller's reserved words.
///
/// # Safety
/// `hp` must hold `heap_bits_size(size)` writable words disjoint from the source.
/// The source must contain the selected bit range.
// Port of erts/emulator/beam/erl_bits.h (HEAP_BITSTRING), OTP-29.1.1.
#[inline(always)]
pub unsafe fn write_heap_bitstring(
    hp: *mut u64,
    src: *const u8,
    offset: usize,
    size: usize,
) -> Term {
    debug_assert!(size <= 64 * 8);
    init_heap_bits(hp, size);
    // SAFETY: the two header words precede the reserved payload and the source is disjoint.
    unsafe {
        erl_bits::copy_binary_to_buffer_inner::<true>(
            hp.wrapping_add(2).cast(),
            0,
            src,
            offset,
            size,
        )
    };
    Term::from_ptr(hp, 2)
}

/// Advance the JIT heap cursor by one extracted bitstring.
///
/// # Safety
/// The cursor must have room for the extracted bitstring. The base and tagged BinRef must be
/// the outputs of `ERTS_GET_BITSTRING_REF` and remain live through initialization.
// Port of erts/emulator/beam/erl_bits.c (erts_build_sub_bitstring), OTP-29.1.1.
#[inline(always)]
pub unsafe fn erts_build_sub_bitstring(
    hp: &mut *mut u64,
    br_flags: u64,
    br: *const u64,
    base: *const u8,
    offset: usize,
    size: usize,
) -> Term {
    debug_assert!(size <= 64 * 8 || (!br.is_null() && br_flags & 3 == 2));
    let start = *hp;
    if size <= 64 * 8 {
        // SAFETY: the caller provides a reserved HeapBits block and a disjoint source range.
        let result = unsafe { write_heap_bitstring(start, base, offset, size) };
        *hp = start.wrapping_add(crate::heap_bits_size(size));
        result
    } else {
        // SAFETY: ERTS_GET_BITSTRING_REF resolved the live BinRef; word 1 is val.
        let binary = unsafe { br.wrapping_add(1).read() } as *const u64;
        // SAFETY: the BinRef keeps the Binary and its intern.flags live.
        let flags = unsafe { binary.read() };
        let flags = if flags & crate::bits::BINARY_FLAG_WRITABLE != 0 {
            crate::bits::SUB_BITS_VOLATILE
        } else {
            0
        };
        let result = erl_sub_bits_init(
            start,
            flags,
            Term(br as u64 | br_flags),
            base as usize,
            offset,
            size,
        );
        *hp = start.wrapping_add(5);
        result
    }
}

/// Test an Erlang term for a bitstring and extract its offsets, refreshing a volatile base
/// once its binary stops being writable.
///
/// # Safety
/// `term` must be a live Erlang value, and any volatile bitstring must belong to this process.
// Port of erts/emulator/beam/erl_term.h (is_bitstring) and erl_bits.h (ERTS_GET_BITSTRING),
// OTP-29.1.1.
#[inline(always)]
pub unsafe fn get_bitstring(term: Term) -> Option<(*const u8, usize, usize)> {
    // A live term cannot have the header tag, so bit 0 distinguishes boxed terms.
    if term.0 & 1 != 0 {
        return None;
    }
    let header = boxed_word(term, 0);
    if header & crate::BITSTRING_TAG_MASK != HEAP_BITS {
        return None;
    }
    let view = BinRef::from_header(term, header);
    Some((view.base as *const u8, view.start_bit(), view.bit_len()))
}

/// `is_byte(x)`: a small integer from zero through 255, tested in the tagged word.
// Port of erts/emulator/beam/erl_term.h:274 (`is_byte`), OTP-29.1.1.
#[inline(always)]
pub fn is_byte(term: Term) -> bool {
    term.0 & !0x0ff0 == 0x0f
}

/// The tagged term for word `index` of `words` (a pointer into a reserved block).
///
/// `tag` is the primary tag: 1 list, 2 boxed. Panics when `index` is outside `words`, so the
/// returned pointer always names a word of the slice.
#[inline(always)]
pub fn term_at(words: &[u64], index: usize, tag: u64) -> Term {
    assert!(index < words.len() && tag < 4);
    Term((words.as_ptr() as u64).wrapping_add(8 * index as u64) | tag)
}

/// Copy bytes into a newly allocated heap bitstring or refc binary.
///
/// Contract: `dst..dst + src.len()` is private writable payload storage, disjoint from
/// `src`. The process does not publish the term until the payload is initialized.
// Port of erts/emulator/beam/erl_bits.c (erts_new_bitstring_from_data), OTP-29.1.1.
// Port of erts/emulator/beam/external.c (dec_term, B2TDecodeBinary), OTP-29.1.1.
#[inline(always)]
pub fn copy_to_binary_payload(dst: usize, src: &[u8]) {
    // SAFETY: the caller owns the disjoint payload range.
    unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), dst as *mut u8, src.len()) }
}

/// `erts_validate_and_sort_flatmap`: insertion sort of the keys (and values) of a flatmap that
/// its builder just filled; `false` on a duplicate key.
///
/// Contract: `map` is a flatmap of the builder's factory heap whose keys and values are all
/// written and whose key tuple is owned by the same build.
// Port of erts/emulator/beam/erl_map.c (erts_validate_and_sort_flatmap), OTP-29.1.1.
pub fn validate_and_sort_flatmap(map: Term) -> bool {
    // SAFETY: the flatmap is live and exclusive to its builder.
    let map_ptr = unsafe { map.raw_ptr() }.cast_mut();
    let size = usize::try_from(load_at(map_ptr.wrapping_add(1))).unwrap();
    let keys_term = Term(load_at(map_ptr.wrapping_add(2)));
    // SAFETY: the map's key tuple is live and exclusive to the same builder.
    let keys = unsafe { keys_term.raw_ptr() }.cast_mut().wrapping_add(1);
    let values = map_ptr.wrapping_add(3);
    for ix in 1..size {
        let mut jx = ix;
        while jx > 0 {
            let key = keys.wrapping_add(jx);
            let previous_key = keys.wrapping_add(jx - 1);
            let a = Term(load_at(key));
            let b = Term(load_at(previous_key));
            // Port of erl_utils.h (erts_cmp_flatmap_keys), OTP-29.1.1.
            let order = match (a.as_atom(), b.as_atom()) {
                (Some(a), Some(b)) => a.0.cmp(&b.0),
                _ => crate::cmp_exact(a, b).cmp(&0),
            };
            match order {
                std::cmp::Ordering::Greater => break,
                std::cmp::Ordering::Equal => return false,
                std::cmp::Ordering::Less => {
                    // SAFETY: both indices are in the exclusive key tuple.
                    unsafe { std::ptr::swap(key, previous_key) };
                    // SAFETY: both indices are in the exclusive values array.
                    unsafe { std::ptr::swap(values.wrapping_add(jx), values.wrapping_add(jx - 1)) };
                    jx -= 1;
                }
            }
        }
    }
    true
}

/// Value of a boxed float term (`GET_DOUBLE`).
///
/// Port of erts/emulator/beam/erl_term.h (`GET_DOUBLE`), OTP-29.1.1. Same view contract as
/// the other accessors of this section: the term's heap stays live.
#[inline(always)]
pub fn float_value(term: Term) -> Option<f64> {
    (boxed_header(term)? == (1 << 6) | crate::FLOAT).then(|| f64::from_bits(boxed_word(term, 1)))
}

/// `BIG_SIGN` and `BIG_DIGIT` of an already-dispatched bignum.
// Port of erts/emulator/beam/erl_term.h (big_val, BIG_ARITY, BIG_SIGN), OTP-29.1.1.
#[inline(always)]
pub(crate) fn bignum_from_header<'h>(term: Term, header: Header) -> crate::BigRef<'h> {
    debug_assert!(matches!(
        header.thing_subtag(),
        crate::POS_BIG | crate::NEG_BIG
    ));
    crate::BigRef {
        digits: boxed_words_at(term, 1, header.arityval()),
        negative: header.thing_subtag() == crate::NEG_BIG,
    }
}

/// Run `f` on a live bignum's little-endian digits and sign.
// Port of erts/emulator/beam/erl_term.h (big_val / big_v), OTP-29.1.1.
#[inline(always)]
pub fn with_bignum_digits<R>(term: Term, f: impl FnOnce(&[u64], bool) -> R) -> Option<R> {
    let header = Header::from_bits(boxed_header(term)?);
    if !matches!(header.thing_subtag(), crate::POS_BIG | crate::NEG_BIG) {
        return None;
    }
    let big = bignum_from_header(term, header);
    Some(f(big.digits(), big.is_negative()))
}

/// Update the freason word of the running process's saved stack trace.
// Port of erts/emulator/beam/beam_common.c (get_freason_ptr_from_exc, raw_raise), OTP-29.1.1.
pub fn set_stacktrace_freason(stack: Term, freason: u64) {
    if boxed_header(stack)
        .map(Header::from_bits)
        .is_some_and(|header| {
            matches!(header.thing_subtag(), crate::POS_BIG | crate::NEG_BIG)
                && header.arityval() > 0
        })
    {
        write_tagged(stack.0, 8 - 2, freason);
    }
}

/// Convert a boxed bignum to signed 128-bit form when it fits.
// Port of erts/emulator/beam/big.c (term_to_Sint128), OTP-29.1.1.
#[inline(always)]
pub fn bignum_to_i128(term: Term) -> Option<i128> {
    with_bignum_digits(term, |digits, negative| {
        if digits.len() > 2 {
            return None;
        }
        let magnitude = u128::from(digits[0]) | (u128::from(*digits.get(1).unwrap_or(&0)) << 64);
        if negative {
            if magnitude > (i128::MAX as u128) + 1 {
                None
            } else if magnitude == (i128::MAX as u128) + 1 {
                Some(i128::MIN)
            } else {
                Some(-(magnitude as i128))
            }
        } else {
            i128::try_from(magnitude).ok()
        }
    })?
}

/// Borrowed fun entry of a fun term (`fun_val`, `is_local_fun`).
///
/// The caller keeps the fun's heap and code-table entry live for the borrow.
// Port of erts/emulator/beam/erl_fun.h (ErlFunThing, is_local_fun), OTP-29.1.1.
#[inline(always)]
pub fn fun_view(term: &Term) -> Option<crate::FunRef<'_>> {
    let header = boxed_header(*term)?;
    (header & 63 == crate::FUN).then(|| crate::fun::fun_from_header(*term, header))
}

/// Flatmap keys and values for a borrow of a term on the live source heap.
// Port of erts/emulator/beam/erl_map.h (flatmap_get_keys, flatmap_get_values), OTP-29.1.1.
#[inline(always)]
pub(crate) fn flatmap_view(term: &Term) -> Option<MapRef<'_>> {
    MapRef::try_from(*term).ok()
}

impl Term {
    /// Return the key tuple of a flatmap, preserving its identity.
    // Port of erts/emulator/beam/erl_map.c (erts_internal_map_to_tuple_keys_1), OTP-29.1.1.
    pub fn flatmap_keys_tuple(self) -> Option<Term> {
        (boxed_header(self)? == crate::MAP_HEADER_FLATMAP).then(|| Term(boxed_word(self, 2)))
    }

    /// Adopt an equal literal key tuple for a process-owned flatmap during merge.
    // Port of erts/emulator/beam/erl_map.c (flatmap_merge), OTP-29.1.1.
    pub fn flatmap_replace_keys(self, keys: Term) {
        debug_assert!(
            self.flatmap_keys_tuple()
                .is_some_and(|old| crate::exact_eq(old, keys))
        );
        write_tagged(self.0, 16 - 2, keys.bits());
    }
}

/// Borrowed native record instance with its definition (`RECORD_INST_P`, `RECORD_DEF_P`).
///
/// The caller keeps the instance and its definition live for the borrow.
// Port of erts/emulator/beam/erl_record.h (RECORD_INST_P, RECORD_DEF_P), OTP-29.1.1.
#[inline(always)]
pub fn record_view(term: &Term) -> Option<crate::RecordRef<'_>> {
    let header = boxed_header(*term)?;
    (header & 63 == crate::RECORD).then(|| crate::record::record_from_header(*term, header))
}

/// The node table entry `np` points to: an `ExternalThing`'s `node`, `erts_this_node`, or an
/// entry `erts_node_table` stores.
///
/// Contract: `np` is a live `ErlNode`: either the caller holds a counted reference on it (a
/// `Node`, or a live external thing that names it), or it holds the node table lock under which
/// the entry is linked.
// Port of erts/emulator/beam/erl_node_tables.h (ErlNode *), OTP-29.1.1.
#[inline(always)]
pub(crate) fn node_entry<'a>(
    np: *const crate::node_table::ErlNode,
) -> &'a crate::node_table::ErlNode {
    // SAFETY: the contract above; entries are freed only by `try_delete_node` under the write
    // lock once no reference remains.
    unsafe { &*np }
}

/// `external_thing_ptr(term)->node`: the node table entry of a live external pid, port or
/// reference, which holds a reference on it.
// Port of erts/emulator/beam/erl_term.h (external_thing_ptr, ExternalThing.node), OTP-29.1.1.
#[inline(always)]
pub(crate) fn external_thing_node<'a>(term: Term) -> &'a crate::node_table::ErlNode {
    let field = term.0.wrapping_add(size_of::<u64>() as u64 - 2)
        as *const *const crate::node_table::ErlNode;
    // SAFETY: the caller holds a live external thing, whose word after the header is `node`.
    let node = unsafe { field.read() };
    // The thing's reference keeps the entry live (`node_entry`'s contract).
    node_entry(node)
}

/// The header, `ExternalThing.node` and first data word of an external pid or port.
pub(crate) fn external_thing_identity<'a>(
    term: Term,
) -> Option<(u64, &'a crate::node_table::ErlNode, [u64; 1])> {
    let header = term.header()?;
    if !matches!(header & 63, crate::EXTERNAL_PID | crate::EXTERNAL_PORT) {
        return None;
    }
    Some((
        header,
        external_thing_node(term),
        [external_thing_data(term)],
    ))
}

/// Packed first data word of a live external pid, port, or reference.
// Port of erts/emulator/beam/erl_node_container_utils.h (external_*_data), OTP-29.1.1.
#[inline(always)]
pub(crate) fn external_thing_data(term: Term) -> u64 {
    read_tagged(term.0, 3 * size_of::<u64>() as i64 - 2)
}

// Port of erts/emulator/beam/erl_term.h (ExternalThing.data.ui32), OTP-29.1.1.
#[inline(always)]
fn external_thing_data32(term: Term) -> *const u32 {
    term.0.wrapping_add(3 * size_of::<u64>() as u64 - 2) as *const u32
}

/// PID number stored in the `ExternalThing` data union before the serial.
// Port of erts/emulator/beam/erl_term.h (external_pid_number), OTP-29.1.1.
#[inline(always)]
pub(crate) fn external_pid_number(term: Term) -> u32 {
    // SAFETY: the caller holds a live external PID, whose payload starts with num.
    unsafe { *external_thing_data32(term) }
}

/// First number of a live external reference.
// Port of erts/emulator/beam/erl_node_container_utils.h (external_ref_numbers), OTP-29.1.1.
#[inline(always)]
pub(crate) fn external_ref_number(term: Term) -> u32 {
    // SAFETY: the caller holds a live external reference, with at least its first number.
    unsafe { *external_thing_data32(term).wrapping_add(1) }
}

/// First number of a live internal reference.
// Port of erts/emulator/beam/erl_node_container_utils.h (internal_ref_numbers), OTP-29.1.1.
#[inline(always)]
pub(crate) fn internal_ref_number(term: Term, header: u64) -> u32 {
    term.internal_ref_numbers_from_header(header)[0]
}

/// `external_dist_entry(term)`: the `DistEntry *` of a boxed external PID, port or reference.
// Port of erts/emulator/beam/erl_term.h (external_dist_entry), OTP-29.1.1.
pub fn external_dist_entry(term: Term) -> Option<NonNull<crate::DistEntryHead>> {
    let header = term.header()? & 63;
    if !matches!(
        header,
        crate::EXTERNAL_PID | crate::EXTERNAL_PORT | crate::EXTERNAL_REF
    ) {
        return None;
    }
    Some(external_thing_node(term).dist_entry())
}

/// The node name of a local or external PID (`pid_node_name`).
// Port of erts/emulator/beam/erl_node_container_utils.h (pid_node_name), OTP-29.1.1.
pub fn pid_node_name(term: Term) -> Option<crate::Atom> {
    if term.is_pid() {
        return Some(crate::node_table::this_node().0);
    }
    let (header, node, _) = external_thing_identity(term)?;
    (header & 63 == crate::EXTERNAL_PID).then(|| node.sysname())
}

/// An external PID copied into the inline heap of a link or distribution signal: an
/// `ExternalThing` whose `node` holds its own reference.
// Port of erts/emulator/beam/erl_monitor_link.c (erts_link_external_create, STORE_NC)
// and erl_proc_sig_queue.c (make_sig_dist_unlink_op); erl_term.h (ExternalThing), OTP-29.1.1.
#[repr(C)]
#[derive(Debug, Eq, PartialEq)]
pub struct InlineExternalPid {
    header: u64,
    /// `node`: dropping it is `erts_deref_node_entry`.
    node: crate::Node,
    next: u64,
    data: u64,
}

impl InlineExternalPid {
    /// The external node's name, used for receive tracing of distributed signals.
    pub fn node_name(&self) -> crate::Atom {
        self.node.sysname()
    }

    /// Copy the external PID and take its heap's reference to the node.
    pub fn copy_from(pid: Term) -> Self {
        let (header, node, [data]) = external_thing_identity(pid).expect("external PID");
        assert_eq!(header & 63, crate::EXTERNAL_PID);
        Self {
            header,
            // `erts_ref_node_entry(etp->node, 2, ..)` of copy_struct_x.
            node: crate::Node::ref_raw(node),
            next: 0,
            data,
        }
    }

    /// Borrow the boxed term for as long as the inline heap stays at this address.
    pub fn term(&self) -> Term {
        Term::from_ptr(std::ptr::from_ref(self).cast::<u64>().cast_mut(), 2)
    }
}

impl Clone for InlineExternalPid {
    fn clone(&self) -> Self {
        Self::copy_from(self.term())
    }
}

/// Compare boxed PID keys with `ml_cmp_keys`'s node ordering and data byte order.
// Port of erts/emulator/beam/erl_monitor_link.c (ml_cmp_keys), OTP-29.1.1.
pub fn compare_external_pid_keys(left: Term, right: Term) -> std::cmp::Ordering {
    let (_, left_node, [left_data]) = external_thing_identity(left).expect("external PID");
    let (_, right_node, [right_data]) = external_thing_identity(right).expect("external PID");
    if std::ptr::eq(left_node, right_node) {
        return left_data.to_ne_bytes().cmp(&right_data.to_ne_bytes());
    }
    left_node
        .sysname()
        .0
        .cmp(&right_node.sysname().0)
        .then_with(|| left_node.creation().cmp(&right_node.creation()))
}

/// Compare reference keys by their stored numbers and, for external refs, the node.
///
/// # Safety
///
/// Both terms must be live ordinary, PID, or external reference terms.
// Port of erts/emulator/beam/erl_monitor_link.c (ml_cmp_keys), OTP-29.1.1.
#[inline]
pub unsafe fn compare_monitor_ref_keys(left: Term, right: Term) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    let (left_term, right_term) = (left, right);
    // SAFETY: the caller holds a live boxed reference as the left key.
    let left = unsafe { left.raw_ptr() };
    // SAFETY: the caller holds a live boxed reference as the right key.
    let right = unsafe { right.raw_ptr() };
    let left_header = load_at(left);
    let right_header = load_at(right);
    let left_external = left_header & 63 == crate::EXTERNAL_REF;
    let right_external = right_header & 63 == crate::EXTERNAL_REF;
    match (left_external, right_external) {
        (false, false) => {
            let left = left.cast::<u32>().wrapping_add(3).cast::<[u8; 12]>();
            let right = right.cast::<u32>().wrapping_add(3).cast::<[u8; 12]>();
            // SAFETY: the left internal reference holds three numbers after the marker.
            let left = unsafe { &*left };
            // SAFETY: the right internal reference holds three numbers after the marker.
            let right = unsafe { &*right };
            left.cmp(right)
        }
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (true, true) => {
            std::hint::cold_path();
            let left_node = external_thing_node(left_term);
            let right_node = external_thing_node(right_term);
            if !std::ptr::eq(left_node, right_node) {
                let (left, right) = (left_node, right_node);
                return left
                    .sysname()
                    .0
                    .cmp(&right.sysname().0)
                    .then_with(|| left.creation().cmp(&right.creation()));
            }
            let data = |ptr: *const u64, header| {
                let words = Header::from_bits(header).arityval() - 2;
                let bytes = ptr.wrapping_add(3).cast::<u8>();
                // SAFETY: the header gives the initialized payload extent of this live ref.
                unsafe { std::slice::from_raw_parts(bytes, words * size_of::<u64>()) }
            };
            data(left, left_header).cmp(data(right, right_header))
        }
    }
}

/// The node pointer and normalized reference numbers of an external reference.
pub(crate) fn external_ref_identity(term: Term) -> Option<(usize, [u32; 5], usize)> {
    let header = term.header()?;
    if header & 63 != crate::EXTERNAL_REF {
        return None;
    }
    Some(external_ref_from_header(term))
}

// Port of erts/emulator/beam/erl_node_container_utils.h (external_thing_ref_numbers), OTP-29.1.1.
#[inline]
pub(crate) fn external_ref_from_header(term: Term) -> (usize, [u32; 5], usize) {
    debug_assert!(boxed_header(term).is_some_and(|header| header & 63 == crate::EXTERNAL_REF));
    let mut ids = [0; 5];
    let data = external_thing_data32(term);
    // SAFETY: the live ExternalThing starts its reference payload with a Uint32 count.
    let len = unsafe { *data } as usize;
    let numbers = &mut ids[..len];
    // SAFETY: the count delimits the initialized numbers after it in this live reference.
    let source = unsafe { std::slice::from_raw_parts(data.wrapping_add(1), len) };
    numbers.copy_from_slice(source);
    (usize::try_from(boxed_word(term, 1)).unwrap(), ids, len)
}

/// `DEF_WSTACK_SIZE` (global.h): the `DECLARE_WSTACK` default array length.
pub const DEF_WSTACK_SIZE: usize = 16;

/// `int eq(Eterm a, Eterm b)`: non-zero when the terms are exactly equal. BeamAsm calls this
/// symbol directly after its inline `is_same` / both-immediate tests, as erts' JIT calls utils.c.
// Port of erts/emulator/beam/utils.c:1125-1530 (eq), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn eq(a: Term, b: Term) -> i32 {
    i32::from(crate::ops::eq_walk(a, b))
}

/// Recovers the two unfinished arrays from `eq`'s WSTACK continuation.
// Port of erts/emulator/beam/utils.c:1511-1519 (eq, pop_next), OTP-29.1.1.
#[inline(always)]
pub(crate) fn eq_array_words<'a>(left: u64, right: u64, count: usize) -> (&'a [u64], &'a [u64]) {
    // SAFETY: eq saves the suffixes of two live term arrays of one length, which cannot move
    // during the walk.
    let suffix = |words: u64| unsafe { std::slice::from_raw_parts(words as *const u64, count) };
    (suffix(left), suffix(right))
}

/// `(half + other) * 5`, the end of `IHASH_MIX_ALPHA` and `IHASH_MIX_BETA`. Each mix waits for
/// `other`, the result of the one before, so the length of a hash is the time from `other` to the
/// result. The compiler would move the constant in `half` behind the multiplication, into that
/// path.
// Port of erts/emulator/beam/erl_term_hashing.c (IHASH_MIX_ALPHA, IHASH_MIX_BETA), OTP-29.1.1.
#[inline(always)]
pub(crate) fn ihash_mix_end(half: u64, other: u64) -> u64 {
    let mixed: u64;
    // SAFETY: two instructions on registers; no memory, stack or flags are assumed or kept.
    unsafe {
        core::arch::asm!(
            #[cfg(target_arch = "x86_64")]
            "add {mixed}, {other}",
            #[cfg(target_arch = "x86_64")]
            "lea {mixed}, [{mixed} + {mixed} * 4]",
            #[cfg(target_arch = "aarch64")]
            "add {mixed}, {mixed}, {other}",
            #[cfg(target_arch = "aarch64")]
            "add {mixed}, {mixed}, {mixed}, lsl #2",
            mixed = inlateout(reg) half => mixed,
            other = in(reg) other,
            options(pure, nomem, nostack),
        );
    }
    mixed
}

/// Selects the term array of two map objects after matching their headers and sizes.
// Port of erts/emulator/beam/utils.c:1446-1486 (eq, MAP_SUBTAG), OTP-29.1.1.
#[inline(always)]
pub(crate) fn eq_map_arrays<'h>(
    left: Term,
    right: Term,
    header: Header,
) -> Option<(&'h [u64], &'h [u64])> {
    if header.map_kind() == crate::MAP_HEADER_TAG_FLATMAP_HEAD {
        let size = usize::try_from(boxed_word(left, 1)).unwrap();
        if size != usize::try_from(boxed_word(right, 1)).unwrap() {
            return None;
        }
        let count = if size == 0 { 0 } else { size + 1 };
        Some((
            boxed_words_at(left, 2, count),
            boxed_words_at(right, 2, count),
        ))
    } else {
        let a = HashMapNode::from_header(left, header);
        let b = HashMapNode::from_header(right, header);
        if a.map_size() != b.map_size() {
            return None;
        }
        let range = a.child_range();
        Some((
            boxed_words_at(left, range.start, range.len()),
            boxed_words_at(right, range.start, range.len()),
        ))
    }
}

/// The `UWord WSTK_DEF_STACK(s)[DEF_WSTACK_SIZE]` array of `DECLARE_WSTACK`.
pub struct WStackDefault<const N: usize = DEF_WSTACK_SIZE> {
    slots: [MaybeUninit<u64>; N],
}

impl<const N: usize> WStackDefault<N> {
    /// Uninitialized default array; `DECLARE_WSTACK` does not clear it.
    #[inline(always)]
    pub const fn new() -> Self {
        Self {
            slots: [const { MaybeUninit::uninit() }; N],
        }
    }
}

impl<const N: usize> Default for WStackDefault<N> {
    fn default() -> Self {
        Self::new()
    }
}

/// Saved `ErtsWStack` fields that outlive the frame holding its default array.
// Port of WSTACK_SAVE / WSTACK_RESTORE / DESTROY_SAVED_WSTACK in
// erts/emulator/beam/global.h, OTP-29.1.1.
pub struct SavedWordStack {
    wstart: *mut u64,
    wsp: MaybeUninit<*mut u64>,
    wend: MaybeUninit<*mut u64>,
    wdefault: MaybeUninit<*mut u64>,
    alloc_type: MaybeUninit<ErtsAlcType>,
}

// SAFETY: trapping callers select SAVED_ESTACK, which can be freed on another scheduler.
// The saved block is exclusively owned and restore transfers that ownership.
unsafe impl Send for SavedWordStack {}
// SAFETY: shared access exposes no operation that dereferences or mutates the owned block.
unsafe impl Sync for SavedWordStack {}

impl SavedWordStack {
    /// `CLEAR_SAVED_WSTACK`: a null start marks the remaining fields unused.
    #[inline]
    pub const fn new() -> Self {
        Self {
            wstart: std::ptr::null_mut(),
            wsp: MaybeUninit::uninit(),
            wend: MaybeUninit::uninit(),
            wdefault: MaybeUninit::uninit(),
            alloc_type: MaybeUninit::uninit(),
        }
    }

    /// `wstack.wstart != NULL`: a stack was saved (`WSTACK_SAVE`) and not yet restored.
    #[inline(always)]
    pub fn is_saved(&self) -> bool {
        !self.wstart.is_null()
    }

    fn clear(&mut self) {
        if let Some(start) = NonNull::new(self.wstart.cast::<u8>()) {
            // SAFETY: WSTACK_SAVE initialized the allocation type with this non-null start.
            erts_free(unsafe { self.alloc_type.assume_init() }, start);
            self.wstart = std::ptr::null_mut();
        }
    }
}

impl Default for SavedWordStack {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for SavedWordStack {
    fn drop(&mut self) {
        self.clear();
    }
}

/// `ErtsWStack`: `wstart`/`wsp`/`wend`/`wdefault` into the `DECLARE_WSTACK` array, then an
/// block from its selected allocator after `erl_grow_wstack`.
// Port of ErtsWStack / DECLARE_WSTACK / WSTACK_PUSH / WSTACK_PUSH2 / WSTACK_POP /
// erl_grow_wstack in erts/emulator/beam/global.h and utils.c, OTP-29.1.1.
pub struct WordStack<'a, const N: usize = DEF_WSTACK_SIZE> {
    wstart: *mut u64,
    wsp: *mut u64,
    wend: *mut u64,
    wdefault: *mut u64,
    /// `ErtsWStack.alloc_type` (global.h): the allocator type of a grown stack.
    pub alloc_type: ErtsAlcType,
    _default: PhantomData<&'a mut WStackDefault<N>>,
}

impl<'a, const N: usize> WordStack<'a, N> {
    /// `DECLARE_WSTACK`: `wstart = wsp = default`, `wend = default + N`.
    #[inline(always)]
    pub fn declare(default: &'a mut WStackDefault<N>) -> Self {
        let wstart = default.slots.as_mut_ptr().cast::<u64>();
        Self {
            wstart,
            wsp: wstart,
            // SAFETY: `wstart` addresses `N` slots of `default`.
            wend: unsafe { wstart.add(N) },
            wdefault: wstart,
            alloc_type: ErtsAlcType::ESTACK,
            _default: PhantomData,
        }
    }

    /// Select the allocator while the stack still uses its declared default array.
    // Port of erts/emulator/beam/global.h (WSTACK_CHANGE_ALLOCATOR), OTP-29.1.1.
    #[inline(always)]
    pub fn change_allocator(&mut self, alloc_type: ErtsAlcType) {
        assert_eq!(
            self.wstart, self.wdefault,
            "trying to change allocator type of active wstack"
        );
        self.alloc_type = alloc_type;
    }

    /// `WSTACK_RESERVE(s, push_cnt)`.
    #[inline(always)]
    pub fn reserve(&mut self, push_cnt: usize) {
        // SAFETY: `wend` and `wsp` stay inside the active array of this stack.
        if unsafe { self.wend.offset_from(self.wsp) } < push_cnt as isize {
            self.grow(push_cnt);
        }
    }

    /// `WSTACK_PUSH`.
    #[inline(always)]
    pub fn push(&mut self, word: u64) {
        self.reserve(1);
        self.fast_push(word);
    }

    /// `WSTACK_PUSH2`.
    #[inline(always)]
    pub fn push2(&mut self, first: u64, second: u64) {
        self.reserve(2);
        let wsp = self.wsp;
        // SAFETY: reserve made the first slot writable in the active array.
        unsafe { wsp.write(first) };
        // SAFETY: reserve also made the next slot writable.
        unsafe { wsp.wrapping_add(1).write(second) };
        self.wsp = wsp.wrapping_add(2);
    }

    /// `WSTACK_PUSH3`.
    #[inline(always)]
    pub fn push3(&mut self, first: u64, second: u64, third: u64) {
        self.reserve(3);
        self.fast_push(first);
        self.fast_push(second);
        self.fast_push(third);
    }

    /// `WSTACK_PUSH4`.
    #[inline(always)]
    pub fn push4(&mut self, first: u64, second: u64, third: u64, fourth: u64) {
        self.reserve(4);
        self.fast_push(first);
        self.fast_push(second);
        self.fast_push(third);
        self.fast_push(fourth);
    }

    /// `WSTACK_FAST_PUSH` after `WSTACK_RESERVE`.
    #[inline(always)]
    pub fn fast_push(&mut self, word: u64) {
        debug_assert!(self.wsp != self.wend);
        // SAFETY: `reserve` left `wsp < wend`; the slot is in the active array.
        unsafe { self.wsp.write(word) };
        self.wsp = self.wsp.wrapping_add(1);
    }

    /// `WSTACK_POP` when the stack may be empty.
    #[inline(always)]
    pub fn pop(&mut self) -> Option<u64> {
        if self.wsp == self.wstart {
            return None;
        }
        Some(self.pop_word())
    }

    /// `WSTACK_POP` of a nonempty stack: `*(--wsp)`.
    #[inline(always)]
    pub fn pop_word(&mut self) -> u64 {
        debug_assert!(self.wsp != self.wstart);
        self.wsp = self.wsp.wrapping_sub(1);
        // SAFETY: the nonempty stack's previous slot was written by a push.
        unsafe { self.wsp.read() }
    }

    /// `WSTACK_ISEMPTY`.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.wsp == self.wstart
    }

    /// `WSTACK_COUNT`.
    #[inline(always)]
    pub fn len(&self) -> usize {
        // SAFETY: `wsp` is in `[wstart, wend]`.
        unsafe { self.wsp.offset_from(self.wstart) as usize }
    }

    /// `WSTACK_RESTORE`: take ownership of the saved stack block.
    #[inline(always)]
    pub fn restore(&mut self, saved: &mut SavedWordStack) {
        if !saved.wstart.is_null() {
            self.wstart = saved.wstart;
            // SAFETY: WSTACK_SAVE initialized the saved cursor before publishing wstart.
            self.wsp = unsafe { saved.wsp.assume_init() };
            // SAFETY: the non-null wstart marks the saved array limit as initialized.
            self.wend = unsafe { saved.wend.assume_init() };
            // SAFETY: WSTACK_SAVE recorded the default pointer, possibly null.
            self.wdefault = unsafe { saved.wdefault.assume_init() };
            // SAFETY: WSTACK_SAVE recorded the owning allocator for a non-null block.
            self.alloc_type = unsafe { saved.alloc_type.assume_init() };
            saved.wstart = std::ptr::null_mut();
        }
    }

    /// `WSTACK_SAVE`: copy a static stack or transfer ownership of a grown one.
    /// A stack that crosses schedulers must select SAVED_ESTACK before any allocation.
    pub fn save(mut self, saved: &mut SavedWordStack) {
        debug_assert!(saved.wstart.is_null());
        saved.alloc_type.write(self.alloc_type);
        if self.wstart == self.wdefault {
            let count = self.len();
            let bytes = N * std::mem::size_of::<u64>();
            let block = erts_alloc(self.alloc_type, bytes);
            let start = block.as_ptr().cast::<u64>();
            // SAFETY: the default array has count initialized words and the distinct block
            // has the same capacity.
            unsafe { std::ptr::copy_nonoverlapping(self.wstart, start, count) };
            saved.wsp.write(start.wrapping_add(count));
            saved.wend.write(start.wrapping_add(N));
            saved.wstart = start;
            saved.wdefault.write(std::ptr::null_mut());
        } else {
            saved.wstart = self.wstart;
            saved.wsp.write(self.wsp);
            saved.wend.write(self.wend);
            saved.wdefault.write(self.wdefault);
            // The saved stack now owns this block; leave nothing for `Drop` to free.
            self.wstart = self.wdefault;
        }
    }

    /// Port of `erl_grow_wstack` (utils.c): double, or more for a larger `need`.
    #[cold]
    #[inline(never)]
    fn grow(&mut self, need: usize) {
        // SAFETY: `wend`/`wsp`/`wstart` describe the active array.
        let old_size = unsafe { self.wend.offset_from(self.wstart) as usize }.max(1);
        // SAFETY: `wsp` is in `[wstart, wend]` of that same array.
        let sp_offs = unsafe { self.wsp.offset_from(self.wstart) as usize };
        let new_size = if need < old_size {
            2 * old_size
        } else {
            (need / old_size + 2) * old_size
        };
        let new_bytes = new_size
            .checked_mul(std::mem::size_of::<u64>())
            .expect("wstack size fits");
        let block = if self.wstart != self.wdefault {
            let start = NonNull::new(self.wstart.cast::<u8>()).expect("grown wstart");
            erts_realloc(self.alloc_type, start, new_bytes)
        } else {
            let block = erts_alloc(self.alloc_type, new_bytes);
            // SAFETY: the default array holds `old_size` words; the new block has room
            // for `new_size >= old_size` and does not overlap the default array.
            unsafe {
                std::ptr::copy_nonoverlapping(self.wstart, block.as_ptr().cast::<u64>(), old_size);
            }
            block
        };
        self.wstart = block.as_ptr().cast::<u64>();
        self.wsp = self.wstart.wrapping_add(sp_offs);
        self.wend = self.wstart.wrapping_add(new_size);
    }
}

impl<const N: usize> Drop for WordStack<'_, N> {
    /// `WSTACK_DESTROY`: free a grown block; the default array is the caller's frame.
    fn drop(&mut self) {
        if self.wstart != self.wdefault {
            let start = NonNull::new(self.wstart.cast::<u8>()).expect("grown wstart");
            erts_free(self.alloc_type, start);
        }
    }
}

/// `erts_atom_get_name`: the bytes of an atom's literal binary (`Atom.u.bin`), at most `len`.
///
/// `bin` is the global-literal binary of an atom, which is never freed or moved; `len` is the
/// atom's name length and is checked against the binary's own size, so a wrong length cannot
/// read outside it.
// Port of erts/emulator/beam/atom.c (erts_atom_get_name, ERTS_GET_BINARY_BYTES), OTP-29.1.1:
// a heap binary is read where it lies; a longer name sits in a refc binary.
#[inline(always)]
pub fn atom_literal_bytes(bin: Term, len: usize) -> &'static [u8] {
    if boxed_header(bin).is_some_and(|header| header & 63 == HEAP_BITS) {
        // Word one of a heap binary is its size in bits.
        let size = (read_tagged(bin.0, 6) / 8) as usize;
        debug_assert!(len <= size, "atom name longer than its literal");
        let len = len.min(size);
        // SAFETY: a heap binary holds `size` payload bytes from word two of the object (`bin`
        // is the object address plus tag two), and `len <= size`.
        return unsafe { std::slice::from_raw_parts(bin.0.wrapping_add(14) as *const u8, len) };
    }
    let bytes = BinRef::try_from(bin).ok().and_then(BinRef::bytes);
    debug_assert!(bytes.is_some_and(|bytes| bytes.len() == len));
    bytes.unwrap_or(&[])
}

/// The window `ERTS_PIN_BITSTRING` extracts from a bitstring term.
// Port of the output parameters of ERTS_PIN_BITSTRING in erts/emulator/beam/erl_bits.h,
// OTP-29.1.1.
#[derive(Clone, Copy)]
pub struct PinnedBitstring {
    /// `Base`: the address the bit offset counts from.
    pub base: u64,
    /// `Offset`: the first bit.
    pub offset: usize,
    /// `Size`: the number of bits.
    pub size: usize,
    /// `Ref | RefFlags` for an off-heap binary, or `THE_NON_VALUE`.
    pub(super) bin_ref: Term,
}

impl PinnedBitstring {
    /// Whether `ERTS_PIN_BITSTRING` found a `BinRef`.
    #[inline]
    pub fn is_off_heap(&self) -> bool {
        !self.bin_ref.is_non_value()
    }
}

/// `ERTS_PIN_BITSTRING(Bin, RefFlags, Ref, Base, Offset, Size)` of a live bitstring: extracts
/// the window and pins a writable binary in place.
// Port of erts/emulator/beam/erl_bits.h (ERTS_PIN_BITSTRING), OTP-29.1.1.
#[inline(always)]
pub fn erts_pin_bitstring(term: Term) -> PinnedBitstring {
    let header = read_tagged(term.0, -2);
    if header == HEADER_SUB_BITS {
        let original = Term(read_tagged(term.0, 32 - 2));
        let bin_ref = if read_tagged(original.0, -2) == HEADER_BIN_REF {
            let sub = term.0.wrapping_sub(2) as *mut u64;
            let bin_ref = original.0.wrapping_sub(2) as *mut u64;
            // SAFETY: SubBits and BinRef keep the Binary alive, under the current owner if writable.
            unsafe { erts_pin_writable_binary(sub, bin_ref) };
            original
        } else {
            Term::NON_VALUE
        };
        let start = usize::try_from(read_tagged(term.0, 16 - 2)).unwrap();
        PinnedBitstring {
            base: read_tagged(term.0, 8 - 2) & !3,
            offset: start,
            size: usize::try_from(read_tagged(term.0, 24 - 2)).unwrap() - start,
            bin_ref,
        }
    } else {
        debug_assert_eq!(header & 63, crate::HEAP_BITS);
        PinnedBitstring {
            base: term.0 + (16 - 2),
            offset: 0,
            size: usize::try_from(read_tagged(term.0, 8 - 2)).unwrap(),
            bin_ref: Term::NON_VALUE,
        }
    }
}

/// Retrieve the base and byte length of a binary being filled by a BIF.
///
/// # Safety
/// `term` must be the live heap or normal refc result from `erts_new_binary`.
// Port of erts/emulator/beam/erl_bits.h (ERTS_GET_BITSTRING), OTP-29.1.1.
#[inline]
pub unsafe fn binary_payload(term: Term) -> (usize, usize) {
    let header = read_tagged(term.0, -2);
    if header & 63 == HEAP_BITS {
        let size = read_tagged(term.0, 8 - 2);
        debug_assert_eq!(size & 7, 0);
        return (
            usize::try_from(term.0.wrapping_add(16 - 2)).unwrap(),
            usize::try_from(size / 8).unwrap(),
        );
    }
    debug_assert_eq!(header & 63, SUB_BITS);
    let base = read_tagged(term.0, 8 - 2);
    let start = read_tagged(term.0, 16 - 2);
    let end = read_tagged(term.0, 24 - 2);
    debug_assert_eq!(base & 3 | start | (end & 7), 0);
    (
        usize::try_from(base).unwrap(),
        usize::try_from(end / 8).unwrap(),
    )
}

/// Write a BinRef and SubBits with a null off-heap link in eight reserved words.
/// The caller links the BinRef or keeps the Binary live for the lifetime of the term.
// Port of erts/emulator/beam/erl_bits.c (erts_wrap_refc_bitstring), OTP-29.1.1.
impl Uninit<'_> {
    /// Write a BinRef and SubBits with a null off-heap link in eight reserved words.
    /// The caller keeps the Binary live for the lifetime of the term.
    pub fn wrap_refc_bitstring_at(
        self,
        binary: arinsal_alloc::raw::BinaryView<'_>,
        base: *const u8,
        offset: usize,
        size: usize,
    ) -> Term {
        let hp = self.into_ptr(8);
        // SAFETY: this reservation holds the eight words of the BinRef and SubBits.
        unsafe { wrap_refc_bitstring(hp, binary, base.addr(), offset, size) }
    }
}

/// Write `erts_wrap_refc_bitstring` into eight words produced by the caller's factory.
///
/// # Safety
/// `hp` is a private, live eight-word heap block. The caller must keep or transfer the
/// Binary reference for the lifetime of the resulting term.
// Port of erts/emulator/beam/erl_bits.c (erts_wrap_refc_bitstring), OTP-29.1.1.
#[inline]
pub unsafe fn wrap_refc_bitstring(
    hp: *mut u64,
    binary: arinsal_alloc::raw::BinaryView<'_>,
    base: usize,
    offset: usize,
    size: usize,
) -> Term {
    store_at(hp, HEADER_BIN_REF);
    store_at(hp.wrapping_add(1), binary.header_ptr() as u64);
    store_at(hp.wrapping_add(2), 0);
    let flags = if binary.has_flags(crate::bits::BINARY_FLAG_WRITABLE) {
        crate::bits::SUB_BITS_VOLATILE
    } else {
        0
    };
    erl_sub_bits_init(
        hp.wrapping_add(3),
        flags,
        Term::from_ptr(hp, 2),
        base,
        offset,
        size,
    )
}

// Port of erts/emulator/beam/erl_bits.h (erl_sub_bits_init), OTP-29.1.1.
#[inline]
fn erl_sub_bits_init(
    hp: *mut u64,
    flags: u64,
    bin_ref: Term,
    base: usize,
    offset: usize,
    size: usize,
) -> Term {
    let start = (base & 3) * 8 + offset;
    store_at(hp, HEADER_SUB_BITS);
    store_at(hp.wrapping_add(2), start as u64);
    store_at(hp.wrapping_add(3), (start + size) as u64);
    store_at(hp.wrapping_add(1), (base & !3) as u64 | flags);
    store_at(hp.wrapping_add(4), bin_ref.bits());
    Term::from_ptr(hp, 2)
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

impl<H: HeapAlloc + ?Sized> crate::TermBuilder<'_, H> {
    /// Build the `term_to_iovec` result list from the used slots in reverse order.
    ///
    /// The encoder supplies at most `count` slots and retains the source bitstrings.
    // Port of erts/emulator/beam/external.c (erts_term_to_binary_int, return_normal), OTP-29.1.1.
    pub fn iovec_list(
        &mut self,
        result_bin: crate::RefcBinary,
        segments: impl Iterator<Item = crate::IovecSegment>,
        count: usize,
    ) -> Term {
        const BIN_REF_SIZE: usize = 3;
        const SUB_BITS_SIZE: usize = 5;
        let words = (2 + SUB_BITS_SIZE) * count + BIN_REF_SIZE;
        let result_ref = self.heap.alloc_halloc(words);
        let hp_end = result_ref.wrapping_add(words);
        let base = result_bin.as_ptr() as usize;
        let overhead = (result_bin.len() / 8) as u64;
        let result_bin = result_bin.into_reference();

        // Link the speculative BinRef only if the list needs a slice of this Binary.
        store_at(result_ref, HEADER_BIN_REF);
        store_at(result_ref.wrapping_add(1), result_bin.header_ptr() as u64);
        let mut hp = result_ref.wrapping_add(BIN_REF_SIZE);
        let mut result = Term::NIL;
        let mut referenced_cbin = false;
        for segment in segments {
            let segment = match segment {
                crate::IovecSegment::Term { term, len } => {
                    debug_assert_eq!(boxed_header(term), Some(HEADER_SUB_BITS));
                    let start = boxed_word(term, 2);
                    let end = boxed_word(term, 3);
                    if (len * 8) as u64 != end - start {
                        // SAFETY: the encoder supplies a live ErlSubBits.
                        let source = unsafe { term.raw_ptr() };
                        // SAFETY: the disjoint HAlloc slot has room for a copy of that ErlSubBits.
                        unsafe { std::ptr::copy_nonoverlapping(source, hp, SUB_BITS_SIZE) };
                        store_at(hp.wrapping_add(3), start + (len * 8) as u64);
                        let term = Term::from_ptr(hp, 2);
                        hp = hp.wrapping_add(SUB_BITS_SIZE);
                        term
                    } else {
                        term
                    }
                }
                crate::IovecSegment::Own { offset, len } => {
                    let term = erl_sub_bits_init(
                        hp,
                        0,
                        Term::from_ptr(result_ref, 2),
                        base,
                        offset * 8,
                        len * 8,
                    );
                    hp = hp.wrapping_add(SUB_BITS_SIZE);
                    referenced_cbin = true;
                    term
                }
            };
            result = cons_at(hp, segment, result);
            hp = hp.wrapping_add(2);
        }
        assert!(hp <= hp_end);
        self.heap.hrelease(hp_end, hp);
        if referenced_cbin {
            self.heap
                .link_bin_ref(result_ref, false, overhead, Some(result_bin));
        }
        result
    }

    /// Retain the Binary through the next collection and return any trailing reserved words.
    // Port of erts/emulator/beam/erl_nif.c (enif_make_binary, fill_iovec_with_slice), OTP-29.1.1.
    pub fn dummy_bin_ref(&mut self, owner: crate::OwnedBinaryRef, extra_words: usize) -> *mut u64 {
        let overhead = (owner.capacity().expect("live Binary") / 8) as u64;
        let hp = self.heap.alloc_halloc(3 + extra_words);
        store_at(hp, HEADER_BIN_REF);
        store_at(hp.wrapping_add(1), owner.header_ptr() as u64);
        self.heap.link_bin_ref(hp, false, overhead, Some(owner));
        hp.wrapping_add(3)
    }

    /// Copy a small NIF binary to the heap and retain its original storage in a dummy BinRef.
    // Port of erts/emulator/beam/erl_nif.c (enif_make_binary), OTP-29.1.1.
    pub fn heap_bits_with_dummy_bin_ref(
        &mut self,
        owner: crate::OwnedBinaryRef,
        bytes: &[u8],
    ) -> Term {
        let size = bytes.len() * 8;
        let hp = self.dummy_bin_ref(owner, crate::heap_bits_size(size));
        // SAFETY: the allocation reserves the HeapBits after the BinRef, disjoint from bytes.
        unsafe { write_heap_bitstring(hp, bytes.as_ptr(), 0, size) }
    }

    /// Construct an external pid and transfer its node reference to the off-heap chain.
    // Port of erts/emulator/beam/external.c (dec_pid), OTP-29.1.1.
    pub fn external_pid(&mut self, node: crate::Node, index: u32, serial: u32) -> Term {
        let hp = self.heap.alloc_halloc(4);
        store_at(hp, (3 << 6) | crate::EXTERNAL_PID);
        store_at(
            hp.wrapping_add(3),
            u64::from(index) | (u64::from(serial) << 32),
        );
        self.heap.link_node(hp, node);
        Term::from_ptr(hp, 2)
    }

    /// Construct an external port and transfer its node reference to the off-heap chain.
    // Port of erts/emulator/beam/external.c (dec_term, V4_PORT_EXT), OTP-29.1.1.
    pub fn external_port(&mut self, node: crate::Node, id: u64) -> Term {
        let hp = self.heap.alloc_halloc(4);
        store_at(hp, (3 << 6) | crate::EXTERNAL_PORT);
        store_at(hp.wrapping_add(3), id);
        self.heap.link_node(hp, node);
        Term::from_ptr(hp, 2)
    }

    /// Construct an external reference with a 32-bit count followed by its reference numbers.
    // Port of erts/emulator/beam/external.c (dec_term, NEWER_REFERENCE_EXT), OTP-29.1.1.
    pub fn external_ref(&mut self, node: crate::Node, ids: &[u32]) -> Term {
        debug_assert!((1..=5).contains(&ids.len()));
        let words = 4 + ids.len() / 2;
        let hp = self.heap.alloc_halloc(words);
        store_at(hp, (((words - 1) as u64) << 6) | crate::EXTERNAL_REF);
        self.heap.link_node(hp, node);
        let count = u32::try_from(ids.len()).unwrap();
        let data = hp.wrapping_add(3).cast::<u32>();
        // SAFETY: the reserved payload starts with one Uint32 for the count.
        unsafe { data.write(count) };
        let numbers = data.wrapping_add(1);
        // SAFETY: the new payload has space for all ids, disjoint from the source.
        unsafe { std::ptr::copy_nonoverlapping(ids.as_ptr(), numbers, ids.len()) };
        if ids.len().is_multiple_of(2) {
            // SAFETY: with this count, heap word alignment leaves one trailing Uint32.
            unsafe { numbers.wrapping_add(ids.len()).write(0) };
        }
        Term::from_ptr(hp, 2)
    }
}

/// Reconstruct an ETS bitstring with an aligned SubBits and BinRef in the destination heap.
///
/// # Safety
/// The byte records must come from a live compressed ETS field, whose BinRef retains the
/// binary and, for a slice, keeps the SubBits base address valid.
// Port of erts/emulator/beam/external.c (dec_term, [BIT_]BINARY_INTERNAL_REF), OTP-29.1.1.
pub unsafe fn decode_ets_binary<H: crate::HeapAlloc + ?Sized>(
    heap: &mut H,
    sub_bits: Option<&[u8]>,
    bin_ref: &[u8],
) -> Term {
    let binary = u64::from_ne_bytes(bin_ref[8..16].try_into().unwrap()) as *const u64;
    // SAFETY: the encoded BinRef retains the Binary while we take a count for the copy.
    let owner = unsafe { arinsal_alloc::raw::OwnedBinaryRef::inc_from_header(binary) };
    let capacity = owner.capacity().expect("live Binary");
    let hp = heap.alloc_halloc(8);
    let br = hp.wrapping_add(5);
    let br_term = Term::from_ptr(br, 2);
    store_at(br, u64::from_ne_bytes(bin_ref[..8].try_into().unwrap()));
    store_at(br.wrapping_add(1), binary as u64);
    let result = if let Some(sub) = sub_bits {
        // SAFETY: sub holds the stored ErlSubBits and hp starts its disjoint, aligned copy.
        unsafe {
            std::ptr::copy_nonoverlapping(sub.as_ptr(), hp.cast::<u8>(), 5 * size_of::<u64>())
        };
        store_at(hp.wrapping_add(4), br_term.bits());
        Term::from_ptr(hp, 2)
    } else {
        erl_sub_bits_init(
            hp,
            0,
            br_term,
            owner.payload_ptr() as usize,
            0,
            capacity * 8,
        )
    };
    heap.link_bin_ref(br, false, (capacity / 8) as u64, Some(owner));
    result
}

/// Reconstruct an ETS magic reference on the destination off-heap chain.
///
/// # Safety
/// The byte record must come from a live compressed ETS field that owns its magic binary.
// Port of erts/emulator/beam/external.c (dec_term, MAGIC_REF_INTERNAL_REF), OTP-29.1.1.
pub unsafe fn decode_ets_magic_ref<H: crate::HeapAlloc + ?Sized>(
    heap: &mut H,
    thing: &[u8],
) -> Term {
    let binary = u64::from_ne_bytes(thing[8..16].try_into().unwrap());
    let owner = crate::MagicBin::thing_owner(binary, true);
    let hp = heap.alloc_halloc(3);
    store_at(hp, u64::from_ne_bytes(thing[..8].try_into().unwrap()));
    store_at(hp.wrapping_add(1), binary);
    heap.link_magic_ref(hp, owner);
    Term::from_ptr(hp, 2)
}

/// Publish the initialized interval of a common iovec copy buffer as a sub-bitstring.
///
/// # Safety
/// The BinRef must own the live copy buffer at `base`, and the interval must be initialized.
// Port of erts/emulator/beam/erl_iolist.c (generic_iolist_copy_vec_enqueue), OTP-29.1.1.
pub unsafe fn iolist_iovec_sub_bits(
    heap: &mut impl HeapAlloc,
    bin_ref: Term,
    base: usize,
    offset: usize,
    size: usize,
) -> Term {
    erl_sub_bits_init(heap.alloc_halloc(5), 0, bin_ref, base, offset, size)
}

/// Publish the initialized prefix of a binary built by a BIF.
///
/// # Safety
/// The caller must exclusively own the freshly built binary and have initialized the first
/// `size` bytes, which must fit the original allocation. No payload view may survive this call.
// Port of erts/emulator/beam/erl_bits.c:2881-2904 (erts_shrink_binary_term), OTP-29.1.1.
#[inline]
pub unsafe fn erts_shrink_binary_term(term: Term, size: usize) -> Term {
    let header = read_tagged(term.0, -2);
    if header & 63 == HEAP_BITS {
        debug_assert!(read_tagged(term.0, 8 - 2) >= (size * 8) as u64);
        write_tagged(term.0, 8 - 2, (size * 8) as u64);
    } else {
        // SAFETY: the other result from erts_new_binary is a normal refc binary.
        unsafe { shrink_refc_binary_term(term, size) };
    }
    term
}

#[cold]
unsafe fn shrink_refc_binary_term(term: Term, size: usize) {
    // SAFETY: the caller holds the fresh normal refc term, whose BinRef owns the Binary.
    let (_, original_size) = unsafe { binary_payload(term) };
    debug_assert!(size <= original_size);
    let bin_ref = Term(read_tagged(term.0, 32 - 2));
    let header = read_tagged(bin_ref.0, 8 - 2) as *mut u64;
    write_tagged(term.0, 24 - 2, (size * 8) as u64);

    // OTP 29.1.1 tests the end offset after assigning it, so it calls erts_bin_realloc.
    // SAFETY: this is the unique owner and the Binary header records its allocation size.
    let view = unsafe { arinsal_alloc::raw::BinaryView::from_header(header) };
    let mut allocation = arinsal_alloc::typed::BinaryBlock::borrow_from_view(view);
    allocation.realloc(size);
    allocation.set_apparent_size(size);
    let header = allocation.header_ptr();
    write_tagged(bin_ref.0, 8 - 2, header as u64);
    write_tagged(term.0, 8 - 2, header.wrapping_add(4) as u64);
}

/// Pin a writable binary after the caller resolved the `ErlSubBits` and its `BinRef`.
///
/// # Safety
///
/// Both pointers must address the live objects, and a volatile sub-bitstring must belong to
/// the current process and reference its writable binary allocation.
// Port of erts/emulator/beam/erl_bits.c:2051 (erts_pin_writable_binary), OTP-29.1.1.
pub unsafe fn erts_pin_writable_binary(sub: *mut u64, bin_ref: *mut u64) {
    let base_flags = sub.wrapping_add(1);
    if load_at(base_flags) & crate::bits::SUB_BITS_VOLATILE == 0 {
        return;
    }
    let value = bin_ref.wrapping_add(1);
    let binary = load_at(value) as *mut u64;
    let flags = load_at(binary);
    let mut pinned_header = binary.cast_const();
    let writable_flags = crate::bits::BINARY_FLAG_WRITABLE | crate::bits::BINARY_FLAG_ACTIVE_WRITER;
    if flags & writable_flags != 0 {
        let apparent_size = usize::try_from(load_at(binary.wrapping_add(1))).unwrap();
        let capacity = usize::try_from(load_at(binary.wrapping_add(3))).unwrap();
        debug_assert!(capacity >= apparent_size);
        debug_assert_eq!(flags & !writable_flags, 0);
        store_at(binary, 0);
        if capacity.wrapping_sub(apparent_size) >= 8 {
            // SAFETY: the live BinRef points to a non-null Binary.
            let binary = unsafe { NonNull::new_unchecked(binary) };
            // SAFETY: pinning owns the only reference. The BinRef and base are updated below.
            pinned_header =
                unsafe { arinsal_alloc::raw::erts_bin_realloc(binary, apparent_size) }.as_ptr();
            store_at(value, pinned_header as u64);
        }
    }
    store_at(base_flags, pinned_header.wrapping_add(4) as u64);
}

/// The final binary of the iolist and term-to-binary passes: a unique writer of `byte_len`
/// bytes that the pass fills in place and `finish_iolist_binary_output` then shares.
// Port of erts/emulator/beam/erl_bits.c (erts_bin_nrml_alloc + ProcBin of the result of
// erts_iolist_to_buf / erts_term_to_binary_int), OTP-29.1.1.
pub fn allocate_iolist_binary<H: HeapAlloc + ?Sized>(
    heap: &mut H,
    byte_len: usize,
) -> Result<Term, TermError> {
    if byte_len == 0 {
        return Ok(crate::TermBuilder::new(heap).binary(&[]));
    }
    // Size check that stays here, as iolist overflow / `IS_BINARY_SIZE_OK`: the bit length
    // must fit a word. `erts_bin_nrml_alloc` itself does not return system_limit.
    let bit_len = byte_len
        .checked_mul(8)
        .filter(|bits| *bits <= isize::MAX as usize)
        .ok_or(TermError::SystemLimit)?;
    let term = crate::TermBuilder::new(heap).writable_binary(&[], 0, byte_len);
    crate::writable_extend_private(term, bit_len)?;
    Ok(term)
}

/// Give the pass that allocated `term` with [`allocate_iolist_binary`] a mutable view of its
/// bytes for the duration of `f`; `None` when `term` is not an active writer.
///
/// The view cannot escape `f`, and the pass owns the writer, so nothing else reads the bytes.
pub fn with_iolist_binary_output<R>(
    term: Term,
    heap: &mut (impl HeapAlloc + ?Sized),
    f: impl FnOnce(&mut [u8]) -> R,
) -> Option<R> {
    // SAFETY: the writer was allocated by the running pass, which is the only user of its bytes
    // until `finish_iolist_binary_output`, and the view ends with `f`.
    let output = unsafe { crate::writable_bytes_mut(term, heap) }?;
    Some(f(output))
}

/// A newly allocated bitstring whose payload stays borrowed at the returned allocation address.
///
/// The heap borrow prevents collection or resize until the caller finishes filling the payload.
// Port of erts/emulator/beam/erl_bits.c (`erts_new_bitstring`), OTP-29.1.1.
pub struct UninitBitstringWithAddress<'heap> {
    term: Term,
    payload: &'heap mut [u8],
}

impl<'heap> UninitBitstringWithAddress<'heap> {
    /// Allocates the term and retains the payload pointer returned by `erts_new_bitstring`.
    pub fn allocate_bits<H: HeapAlloc + ?Sized>(heap: &'heap mut H, bit_len: usize) -> Self {
        let (term, address) = crate::TermBuilder::new(heap).bitstring_with_address(bit_len);
        let byte_len = bit_len.div_ceil(8);
        let pointer = NonNull::new(address as *mut u8).unwrap_or_else(NonNull::dangling);
        // SAFETY: `bitstring_with_address` returns a payload covering `byte_len`; the mutable
        // heap borrow prevents a collection or resize until this view is dropped. The term
        // retains the off-heap owner for the same interval.
        let payload = unsafe { std::slice::from_raw_parts_mut(pointer.as_ptr(), byte_len) };
        if !bit_len.is_multiple_of(8)
            && let Some(last) = payload.last_mut()
        {
            *last = 0;
        }
        Self { term, payload }
    }

    /// The allocated bitstring term.
    #[inline(always)]
    pub fn term(&self) -> Term {
        self.term
    }

    /// Fills the allocation through the address returned at allocation time.
    #[inline(always)]
    pub fn with_bytes_mut<R>(&mut self, body: impl FnOnce(&mut [u8]) -> R) -> R {
        body(self.payload)
    }
}

/// End the unique writer before the completed binary is shared with Erlang code.
pub fn finish_iolist_binary_output(term: Term) {
    crate::writable_finalize(term);
}

/// `static Export x_trap_export` / `Export bif_trap_exports__[i]`: an export struct that erts
/// fills in place once during `erl_init` (`erts_init_trap_export`, `init_emulator`) and reads
/// directly afterwards.
// Port of erts/emulator/beam/export.h (Export), bif.c (erts_init_trap_export) and
// erl_bif_table.c (bif_trap_exports__), OTP-29.1.1.
pub struct ExportStatic(UnsafeCell<MaybeUninit<crate::ExportEntry>>);

// SAFETY: `init` writes the storage once on the main thread during `erl_init` before any reader
// or scheduler thread starts; afterwards it is only read, and `ExportEntry` mutates through
// atomics.
unsafe impl Sync for ExportStatic {}

impl ExportStatic {
    /// Zero-state storage, as a C static.
    pub const fn new() -> Self {
        Self(UnsafeCell::new(MaybeUninit::uninit()))
    }

    /// Fill the struct in place.
    pub fn init(&self, export: crate::ExportEntry) {
        // SAFETY: the single init call precedes every reader (see the `Sync` impl).
        unsafe { self.0.get().write(MaybeUninit::new(export)) };
    }

    /// The initialized export.
    #[inline(always)]
    pub fn get(&self) -> &crate::ExportEntry {
        // SAFETY: `init` initialized the ExportEntry in place before any reader.
        unsafe { &*self.0.get().cast::<crate::ExportEntry>() }
    }
}

impl Default for ExportStatic {
    fn default() -> Self {
        Self::new()
    }
}
