//! Validated external-term reads corresponding to `dec_term`'s pointer cursor.
//!
//! Port of erts/emulator/beam/external.c (`dec_term`), OTP-29.1.1. The caller has completed
//! `decoded_size` over these bytes before constructing a `Reader`.

use super::super::external_dec_size::ValidatedBytes;
use arinsal_term::{Atom, ExportEntry, HeapFactory, Term, TermError};

/// Raw heap-word pointer (`Eterm *`) for `dec_term`'s `hp`, `objp` and `next` chain.
///
/// Zero represents `NULL`, matching erts' `Eterm *next = NULL` chain terminator. Pointer
/// arithmetic uses wrapping word offsets inside the preallocated factory block with no
/// per-write null or bounds checks; `decoded_size` fixed the exact block size before decode.
// Port of erts/emulator/beam/external.c (dec_term: `Eterm *hp`, `Eterm *objp`, `Eterm *next`),
// OTP-29.1.1.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(transparent)]
pub struct WordPtr(usize);

impl WordPtr {
    /// `NULL` terminator of the `next` chain.
    pub const NULL: Self = Self(0);

    /// Wrap a factory cursor or heap word pointer (`hp = factory->hp`).
    #[inline(always)]
    pub fn from_ptr(ptr: *mut u64) -> Self {
        Self(ptr as usize)
    }

    /// Wrap the caller's root result word (`&obj` / `&ctx->u.dc.res`).
    #[inline(always)]
    pub fn from_word(word: &mut u64) -> Self {
        Self(std::ptr::from_mut(word) as usize)
    }

    /// Recover the next `Eterm *` stored inside a work-list word (`next = (Eterm *)*objp`).
    #[inline(always)]
    pub fn from_word_bits(bits: u64) -> Self {
        Self(bits as usize)
    }

    /// Raw word pointer (`factory->hp = hp`).
    #[inline(always)]
    pub fn as_ptr(self) -> *mut u64 {
        self.0 as *mut u64
    }

    /// `next == NULL`.
    #[inline(always)]
    pub fn is_null(self) -> bool {
        self.0 == 0
    }

    /// Pointer value stored in a work-list slot (`(Eterm) next`).
    #[inline(always)]
    pub fn word(self) -> u64 {
        self.0 as u64
    }

    /// `make_list(p)`.
    // Port of erts/emulator/beam/erl_term.h (make_list), OTP-29.1.1.
    #[inline(always)]
    pub fn make_list(self) -> u64 {
        (self.0 as u64) | 1
    }

    /// `make_boxed(p)` / `make_tuple(p)` / `make_float(p)` / `make_flatmap(p)`.
    // Port of erts/emulator/beam/erl_term.h (make_boxed), OTP-29.1.1.
    #[inline(always)]
    pub fn make_boxed(self) -> u64 {
        (self.0 as u64) | 2
    }

    /// `p + words`.
    #[inline(always)]
    pub fn offset(self, words: usize) -> Self {
        Self(self.0.wrapping_add(words * std::mem::size_of::<u64>()))
    }

    /// `p - words`.
    #[inline(always)]
    pub fn back(self, words: usize) -> Self {
        Self(self.0.wrapping_sub(words * std::mem::size_of::<u64>()))
    }

    /// `let p = hp; hp += words; p` in the preallocated factory block.
    #[inline(always)]
    pub fn bump(&mut self, words: usize) -> Self {
        let allocated = *self;
        *self = allocated.offset(words);
        allocated
    }

    /// `*p = word` inside the preallocated decode block or root result slot.
    #[inline(always)]
    pub fn write(self, word: u64) {
        // SAFETY: `WordPtr` points into the preallocated decode block reserved from
        // `decoded_size` or the caller's live root result word; the decode owns it
        // exclusively until completion or factory undo.
        unsafe { (self.0 as *mut u64).write(word) };
    }

    /// `*p`: read the chained `next` pointer or filled key word.
    #[inline(always)]
    pub fn read(self) -> u64 {
        // SAFETY: `WordPtr` addresses an initialized word in the live decode block or root
        // result slot owned exclusively by this decode.
        unsafe { (self.0 as *const u64).read() }
    }
}

// `safe`: a call's only precondition is that the definition has this signature, which the
// `const _` checks below and at each definition make the compiler enforce.
unsafe extern "Rust" {
    safe fn erts_active_export_entry(mfa: (Atom, Atom, u32)) -> Option<&'static ExportEntry>;
}

/// Signature of `erts_active_export_entry`, checked against the same alias at its definition
/// so a mismatch fails the build instead of linking a wrong Rust ABI.
pub type ErtsActiveExportEntryFn = fn((Atom, Atom, u32)) -> Option<&'static ExportEntry>;

const _: ErtsActiveExportEntryFn = erts_active_export_entry;

// Port of erts/emulator/beam/external.c (dec_term, EXPORT_EXT), OTP-29.1.1.
pub(super) fn active_export_exists(mfa: (Atom, Atom, u32)) -> bool {
    erts_active_export_entry(mfa).is_some()
}

/// Decode the first field from a trusted compressed ETS row into its heap factory.
///
/// Every pointer of the result, except those to the empty tuple, stays inside the factory's block,
/// and the block takes the words that `size_object` counts: `matchPushExpr` copies an expanded row
/// word by word. So an empty map, an external fun and the definition of a native record are
/// written to the block, where `binary_to_term/1` returns the literal the node shares.
///
/// erts returns the literal for the last two here as well, and its `ets:tab2list/1` of a compressed
/// table with `fun lists:map/2` in a row crashes the node.
///
/// # Safety
/// `bytes` must begin with a complete term written by `erts_encode_ext_ets`. The row and
/// all its off-heap references must remain live throughout this call.
// Port of erts/emulator/beam/external.c (erts_decode_ext_ets), OTP-29.1.1.
pub unsafe fn erts_decode_ext_ets(heap: &mut HeapFactory, bytes: &[u8]) -> Result<Term, TermError> {
    let mut result = 0;
    let mut flags = super::DecFlags {
        safe: false,
        internal_nc: true,
        attab: None,
        binp: None,
    };
    super::dec_term(
        heap,
        ValidatedBytes::ets(bytes),
        0,
        WordPtr::from_word(&mut result),
        &mut flags,
    )?;
    Ok(arinsal_term::raw::term_from_bits(result))
}

// Port of erts/emulator/beam/external.c (dec_term, [BIT_]BINARY_INTERNAL_REF), OTP-29.1.1.
pub(super) fn ets_binary(fac: &mut HeapFactory, sub_bits: Option<&[u8]>, bin_ref: &[u8]) -> Term {
    // SAFETY: the trusted ETS reader is the only source of internal binary records.
    unsafe { arinsal_term::raw::decode_ets_binary(fac, sub_bits, bin_ref) }
}

// Port of erts/emulator/beam/external.c (dec_term, MAGIC_REF_INTERNAL_REF), OTP-29.1.1.
pub(super) fn ets_magic_ref(fac: &mut HeapFactory, thing: &[u8]) -> Result<Term, TermError> {
    // SAFETY: the trusted ETS reader is the only source of internal magic records.
    Ok(unsafe { arinsal_term::raw::decode_ets_magic_ref(fac, thing) })
}

/// `dec_term`'s `ep`: a pointer into input that `decoded_size` validated, so a hot loop keeps
/// one register for the cursor as the C code does.
// Port of erts/emulator/beam/external.c (dec_term, `const byte *ep`), OTP-29.1.1.
#[derive(Clone, Copy)]
pub(super) struct Cursor<'a> {
    ptr: *const u8,
    _bytes: std::marker::PhantomData<&'a [u8]>,
}

impl<'a> Cursor<'a> {
    /// The cursor at offset `at` of validated input.
    #[inline(always)]
    pub(super) fn at(bytes: ValidatedBytes<'a>, at: usize) -> Self {
        let bytes = bytes.as_slice();
        debug_assert!(at <= bytes.len());
        // SAFETY: `at` is the offset of a term boundary inside the validated input (at most its
        // length), so the result stays in or one past the allocation.
        let ptr = unsafe { bytes.as_ptr().add(at) };
        Self {
            ptr,
            _bytes: std::marker::PhantomData,
        }
    }

    /// The offset of the cursor in `bytes`.
    #[inline(always)]
    pub(super) fn offset(self, bytes: ValidatedBytes<'a>) -> usize {
        (self.ptr as usize) - (bytes.as_slice().as_ptr() as usize)
    }

    #[inline(always)]
    pub(super) fn skip(&mut self, n: usize) {
        self.ptr = self.ptr.wrapping_add(n);
    }

    #[inline(always)]
    pub(super) fn peek(self) -> u8 {
        // SAFETY: the caller reads a byte `decoded_size` verified to be in the input.
        unsafe { self.ptr.read() }
    }

    #[inline(always)]
    pub(super) fn take(&mut self, len: usize) -> &'a [u8] {
        // SAFETY: `decoded_size` checked each encoded length before `dec_term` reads the input.
        let part = unsafe { std::slice::from_raw_parts(self.ptr, len) };
        self.ptr = self.ptr.wrapping_add(len);
        part
    }

    #[inline(always)]
    pub(super) fn u8(&mut self) -> u8 {
        // SAFETY: `decoded_size` verified the tag and its complete payload are in the input.
        let value = unsafe { self.ptr.read() };
        self.ptr = self.ptr.wrapping_add(1);
        value
    }

    #[inline(always)]
    pub(super) fn u16(&mut self) -> u16 {
        // SAFETY: `decoded_size` verified the length field and its payload are in the input.
        let value = u16::from_be(unsafe { self.ptr.cast::<u16>().read_unaligned() });
        self.ptr = self.ptr.wrapping_add(2);
        value
    }

    #[inline(always)]
    pub(super) fn u32(&mut self) -> u32 {
        // SAFETY: `decoded_size` verified the length field and its payload are in the input.
        let value = u32::from_be(unsafe { self.ptr.cast::<u32>().read_unaligned() });
        self.ptr = self.ptr.wrapping_add(4);
        value
    }

    #[inline(always)]
    pub(super) fn u64(&mut self) -> u64 {
        // SAFETY: `decoded_size` verified the length field and its payload are in the input.
        let value = u64::from_be(unsafe { self.ptr.cast::<u64>().read_unaligned() });
        self.ptr = self.ptr.wrapping_add(8);
        value
    }
}

#[inline(always)]
pub(super) fn copy_to_heap_payload(destination: WordPtr, source: &[u8]) {
    // SAFETY: `dec_term` reserved the heap-bits words for this payload. The input ETF bytes and
    // the newly reserved heap range are distinct, as for `sys_memcpy` in `dec_term`.
    unsafe {
        std::ptr::copy_nonoverlapping(
            source.as_ptr(),
            destination.as_ptr().cast::<u8>(),
            source.len(),
        )
    }
}
