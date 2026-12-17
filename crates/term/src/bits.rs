//! Mutable sub-bitstring state and growable off-heap binary owners.
//! Port of erts/emulator/beam/erl_bits.c and erl_binary.h, OTP-29.1.1.
use crate::raw::BinRef;
use crate::raw::erl_bits::prepare_private_append;
use crate::{HeapAlloc, SUB_BITS, Term, TermBuilder, TermError};
use arinsal_alloc::raw::BinaryView;
use arinsal_alloc::typed::{BinaryBlock, binary_allocation_bytes};

pub use crate::raw::erl_bits::{
    BinarySpan, binary_span, is_writable_binary, set_match_position, writable_capacity,
    writable_finalize,
};
pub(crate) use crate::raw::erl_bits::{binary_owner_is_writable, writable_bin_ref_address};

/// The context cursor or active writer may modify this `SUB_BITS` object.
pub const SUB_BITS_MUTABLE: u64 = 1;
/// The binary data may have moved, so readers must resolve the BinRef.
pub const SUB_BITS_VOLATILE: u64 = 2;
pub(crate) const BINARY_HEADER_WORDS: usize = 4;
pub(crate) const BINARY_FLAG_WRITABLE: u64 = 1 << 2;
pub(crate) const BINARY_FLAG_ACTIVE_WRITER: u64 = 1 << 3;

/// Return live allocated bytes for erts' `BINARY` allocation type.
pub fn binary_memory_bytes() -> u64 {
    binary_allocation_bytes()
}

// Port of erts/emulator/beam/erl_bits.c:72 (GROW_PROC_BIN_SIZE), OTP-29.1.1.
// An oversize result is rejected by `erts_bin_nrml_alloc` (`IS_BINARY_SIZE_OK`), which ends
// the node, so the arithmetic saturates and the allocation reports it.
#[expect(
    clippy::cast_possible_truncation,
    reason = "erts erl_bits.c GROW_PROC_BIN_SIZE discards the fractional part at allocation"
)]
pub(crate) fn grow_proc_binary_size(size: usize) -> usize {
    if size <= 1 << 24 {
        size.saturating_mul(2)
    } else {
        (1.2 * size as f64) as usize
    }
}

/// A refcounted binary owner with the same allocation shape as an erts `Binary`. Cloning is
/// `erts_refc_inc` on the same Binary.
#[derive(Clone)]
pub struct RefcBinary {
    allocation: BinaryBlock,
}

impl RefcBinary {
    /// A binary of `size` bytes the caller fills before sharing it (`erts_bin_nrml_alloc`); the
    /// payload is not initialized. Out of memory ends the node.
    pub fn new_uninit(size: usize) -> Self {
        Self {
            allocation: BinaryBlock::new(size, 0, size),
        }
    }

    /// `erts_bin_nrml_alloc_fnf`: `None` when the size cannot be a bit length or the allocator
    /// cannot obtain the block (the NIF and driver `*_fnf` APIs).
    pub fn new_uninit_fnf(size: usize) -> Option<Self> {
        Some(Self {
            allocation: BinaryBlock::new_fnf(size, 0, size).ok()?,
        })
    }

    /// `erts_bin_drv_alloc_fnf`: a driver binary the caller may fail on, as `driver_alloc_binary`.
    pub fn drv_alloc_fnf(size: usize) -> Option<Self> {
        Some(Self {
            allocation: BinaryBlock::drv_alloc_fnf(size).ok()?,
        })
    }

    /// Resize a uniquely owned binary allocation while preserving its existing bytes
    /// (`erts_bin_realloc`). Out of memory ends the node.
    pub fn realloc(&mut self, size: usize) {
        self.allocation.realloc(size);
        self.allocation.set_apparent_size(size);
    }

    /// `erts_bin_realloc_fnf`: `false` when the size cannot be a bit length or the allocator
    /// cannot obtain the block.
    pub fn realloc_fnf(&mut self, size: usize) -> bool {
        if self.allocation.realloc_fnf(size).is_err() {
            return false;
        }
        self.allocation.set_apparent_size(size);
        true
    }

    /// The payload, writable while no other reference to the Binary exists.
    pub fn bytes_mut_unique(&mut self) -> Option<&mut [u8]> {
        self.allocation.bytes_mut_unique()
    }

    /// `orig_bytes` of a Binary this handle owns alone (erts `result_bin->orig_bytes`).
    #[inline(always)]
    pub fn orig_bytes(&mut self) -> *mut u8 {
        self.allocation.orig_bytes()
    }

    /// Pointer to the start of the payload bytes.
    pub fn as_ptr(&self) -> *const u8 {
        self.allocation.view().bytes_ptr()
    }

    /// Length of the binary payload in bytes.
    pub fn len(&self) -> usize {
        self.allocation.size()
    }

    /// The payload bytes.
    pub fn bytes(&self) -> &[u8] {
        self.allocation
            .view()
            .bytes(self.allocation.size())
            .unwrap_or_default()
    }

    /// Borrow the Binary header from its live owner.
    // Port of erts/emulator/beam/erl_binary.h (Binary), OTP-29.1.1.
    pub fn view(&self) -> BinaryView<'_> {
        self.allocation.view()
    }

    /// Another reference to the Binary (`erts_refc_inc`), kept by a message term.
    pub fn share(&self) -> arinsal_alloc::raw::OwnedBinaryRef {
        arinsal_alloc::raw::OwnedBinaryRef::retain(self.allocation.view())
    }

    /// Consume this handle into an owned off-heap Binary reference (`BinRef` ownership).
    pub fn into_reference(self) -> arinsal_alloc::raw::OwnedBinaryRef {
        self.allocation.into_reference()
    }

    /// Whether the binary payload is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

// Port of erts/emulator/beam/erl_bits.c (build_writable_bitstring, erts_bs_append_checked),
// OTP-29.1.1.
fn new_writable_binary(
    prefix: &[u8],
    suffix: &[u8],
    len: usize,
    capacity: usize,
    apparent_size: usize,
) -> BinaryBlock {
    debug_assert!(prefix.len() + suffix.len() <= len);
    let mut allocation = BinaryBlock::new(
        capacity.max(len),
        BINARY_FLAG_WRITABLE | BINARY_FLAG_ACTIVE_WRITER,
        apparent_size,
    );
    let output = allocation
        .bytes_mut_unique()
        .expect("a fresh Binary has one reference");
    // Spare capacity stays uninitialized until the active writer fills it.
    output[..prefix.len()].copy_from_slice(prefix);
    output[prefix.len()..prefix.len() + suffix.len()].copy_from_slice(suffix);
    allocation
}

/// Read the two low flag bits from a live `SUB_BITS` term.
#[inline(always)]
pub fn sub_bits_flags(term: Term) -> u64 {
    if term.header().is_some_and(|h| h & 63 == SUB_BITS) {
        crate::raw::boxed_word(term, 1) & 3
    } else {
        0
    }
}

/// Whether the term is a mutable match context.
pub fn is_match_context(term: Term) -> bool {
    sub_bits_flags(term) == SUB_BITS_MUTABLE
}

/// Return the current absolute bit offset of a match context.
pub fn match_position(term: Term) -> Option<usize> {
    if !is_match_context(term) {
        return None;
    }
    // erl_bits.h: ErtsSubBits.start is one Uint in the heap object.
    Some(usize::try_from(crate::raw::boxed_word(term, 2)).expect("bit offset fits Uint"))
}

/// A retained reference to the owner of an off-heap binary (erts `Binary*` with its refc
/// raised): it keeps the bytes of the binary alive, whatever happens to the term. An ordinary,
/// writable or driver Binary, or the magic Binary of a NIF resource binary.
pub type BinaryOwner = arinsal_alloc::raw::OwnedBinaryRef;

/// The owner of an off-heap binary term, with its reference count raised; `None` for a heap
/// binary, which has no owner (erts: `br == NULL`).
// Port of erts/emulator/beam/erl_nif.c:4190-4197 (marshal_iovec_binary: `br->val`).
pub fn binary_owner(term: Term) -> Option<BinaryOwner> {
    BinRef::try_from(term).ok()?.retain_owner()
}

/// The magic Binary behind a bitstring's BinRef (`br->val` with `BIN_FLAG_MAGIC`), as
/// `enif_get_resource` finds a resource through a binary made by `enif_make_resource_binary`.
///
/// The term's heap and its off-heap owners must stay live for the borrow.
// Port of erts/emulator/beam/erl_nif.c (enif_get_resource: ERTS_GET_BITSTRING_REF, then
// `br->val->intern.flags & BIN_FLAG_MAGIC`), OTP-29.1.1.
pub fn bitstring_magic_binary<'a>(term: Term) -> Option<&'a crate::MagicRef> {
    BinRef::try_from(term).ok()?.magic_binary()
}

/// Extend an active private writer's bit length and reserve space geometrically.
pub fn writable_extend_private(term: Term, new_bits: usize) -> Result<bool, TermError> {
    prepare_private_append(term, new_bits, false)
}

/// Set an active private writer's visible byte length, shrinking or extending it.
// Port of erts/emulator/beam/erl_bits.c:2881-2904 (`erts_shrink_binary_term`), OTP-29.1.1.
pub fn writable_resize_private(term: Term, new_bits: usize) -> Result<bool, TermError> {
    prepare_private_append(term, new_bits, true)
}

impl<H: ?Sized + HeapAlloc> TermBuilder<'_, H> {
    /// Copy a nonwritable private-append Binary into its new heap-fragment writer.
    // Port of erts/emulator/beam/erl_bits.c:1994-2009 (`HeapFragOnlyAlloc` and `build_writable_bitstring`), OTP-29.1.1.
    pub fn writable_binary_copy_in_fragment_with_address(
        &mut self,
        prefix: &[u8],
        visible_bits: usize,
        capacity: usize,
    ) -> Result<(Term, usize), TermError> {
        if visible_bits > isize::MAX as usize || prefix.len() > capacity {
            return Err(TermError::BadArg);
        }
        let binary = new_writable_binary(
            prefix,
            &[],
            prefix.len(),
            capacity,
            visible_bits.div_ceil(8),
        );
        Ok(self.install_writable_binary(binary, visible_bits, visible_bits, true))
    }

    /// Build a writable off-heap bitstring with an initial capacity in bytes.
    pub fn writable_binary(&mut self, bytes: &[u8], bit_len: usize, capacity: usize) -> Term {
        self.writable_binary_with_allocation(
            bytes,
            bit_len,
            capacity,
            capacity.saturating_mul(8),
            false,
        )
    }

    /// Build a writable binary using its visible size for pre-GC overhead.
    // Port of erl_bits.c:1675-1698 (`build_writable_bitstring`), OTP-29.1.1.
    pub fn writable_binary_with_apparent_size(
        &mut self,
        bytes: &[u8],
        bit_len: usize,
        capacity: usize,
        apparent_size_bits: usize,
    ) -> Term {
        self.writable_binary_with_allocation(bytes, bit_len, capacity, apparent_size_bits, false)
    }

    /// Build a writable binary whose `BinRef` and `SUB_BITS` live in a heap fragment.
    // Port of erl_bits.c:1996 (`HeapFragOnlyAlloc` for private append), OTP-29.1.1.
    pub fn writable_binary_in_fragment(
        &mut self,
        bytes: &[u8],
        bit_len: usize,
        capacity: usize,
        apparent_size_bits: usize,
    ) -> Term {
        self.writable_binary_with_allocation(bytes, bit_len, capacity, apparent_size_bits, true)
    }

    /// Install a writable bitstring from bytes the caller already owns.
    ///
    /// The `Vec` is only the source of those bytes. Storage is an allocator block,
    /// same as [`TermBuilder::writable_binary`].
    pub fn writable_from_vec(&mut self, mut bytes: Vec<u8>, bit_len: usize) -> Term {
        let count = bit_len.div_ceil(8);
        debug_assert!(count <= bytes.len());
        bytes.truncate(count);
        let capacity = bytes.capacity().max(count);
        let apparent = capacity.saturating_mul(8).max(bit_len);
        self.writable_binary_with_allocation(&bytes, bit_len, capacity, apparent, false)
    }

    /// Build a writable binary by copying two byte ranges into its final allocation.
    ///
    /// The visible and apparent size equal the combined input length, while `capacity` reserves
    /// room for later appends. This mirrors the append emitter's destination allocation.
    // Port of erts/emulator/beam/erl_bits.c:1812-1917, OTP-29.1.1.
    pub fn writable_binary_from_parts(
        &mut self,
        prefix: &[u8],
        suffix: &[u8],
        capacity: usize,
    ) -> Result<Term, TermError> {
        self.writable_binary_from_parts_with_address(prefix, suffix, capacity)
            .map(|(term, _)| term)
    }

    /// Build an append destination and return its stable payload address for BeamAsm stores.
    // Port of erts/emulator/beam/erl_bits.c:1725-1917, OTP-29.1.1.
    pub fn writable_binary_from_parts_with_address(
        &mut self,
        prefix: &[u8],
        suffix: &[u8],
        capacity: usize,
    ) -> Result<(Term, usize), TermError> {
        let count = prefix
            .len()
            .checked_add(suffix.len())
            .ok_or(TermError::SystemLimit)?;
        let bit_len = count.checked_mul(8).ok_or(TermError::SystemLimit)?;
        if bit_len > isize::MAX as usize {
            return Err(TermError::SystemLimit);
        }
        let binary = new_writable_binary(prefix, suffix, count, capacity, count);
        Ok(self.install_writable_binary(binary, bit_len, bit_len, false))
    }

    /// Build an append destination with an uninitialized suffix reserved for emitted stores.
    // Port of erts/emulator/beam/erl_bits.c:1812-1917, OTP-29.1.1.
    pub fn writable_binary_with_prefix(
        &mut self,
        prefix: &[u8],
        visible_bits: usize,
        capacity: usize,
    ) -> Result<(Term, usize), TermError> {
        if !visible_bits.is_multiple_of(8)
            || prefix.len() > visible_bits / 8
            || visible_bits > isize::MAX as usize
        {
            return Err(TermError::BadArg);
        }
        let visible_bytes = visible_bits / 8;
        let binary = new_writable_binary(prefix, &[], visible_bytes, capacity, visible_bytes);
        Ok(self.install_writable_binary(binary, visible_bits, visible_bits, false))
    }

    /// Build an append destination from a byte-sized prefix that starts at any bit offset.
    ///
    /// The source range is copied into its final writable allocation without an intermediate
    /// buffer. `prefix_bits` must be byte aligned because the native append stores begin at the
    /// resulting cursor.
    // Port of erts/emulator/beam/erl_bits.c:1812-1917 (`erts_bs_append_checked`), OTP-29.1.1.
    pub fn writable_binary_from_bit_prefix_with_address(
        &mut self,
        source: &[u8],
        source_offset_bits: usize,
        prefix_bits: usize,
        visible_bits: usize,
        capacity: usize,
    ) -> Result<(Term, usize), TermError> {
        if !prefix_bits.is_multiple_of(8)
            || prefix_bits > visible_bits
            || visible_bits > isize::MAX as usize
            || source_offset_bits
                .checked_add(prefix_bits)
                .is_none_or(|end| end > source.len().saturating_mul(8))
        {
            return Err(TermError::BadArg);
        }
        let visible_bytes = visible_bits.div_ceil(8);
        let mut binary = new_writable_binary(&[], &[], visible_bytes, capacity, visible_bytes);
        if prefix_bits != 0 {
            let output = binary.bytes_mut_unique().ok_or(TermError::BadArg)?;
            let byte_offset = source_offset_bits / 8;
            let bit_offset = source_offset_bits % 8;
            let prefix_bytes = prefix_bits / 8;
            if bit_offset == 0 {
                output[..prefix_bytes]
                    .copy_from_slice(&source[byte_offset..byte_offset + prefix_bytes]);
            } else {
                for index in 0..prefix_bytes {
                    output[index] = (source[byte_offset + index] << bit_offset)
                        | (source[byte_offset + index + 1] >> (8 - bit_offset));
                }
            }
        }
        Ok(self.install_writable_binary(binary, visible_bits, visible_bits, false))
    }

    fn writable_binary_with_allocation(
        &mut self,
        bytes: &[u8],
        bit_len: usize,
        capacity: usize,
        apparent_size_bits: usize,
        fragment_only: bool,
    ) -> Term {
        let count = bit_len.div_ceil(8);
        debug_assert!(bit_len <= bytes.len().saturating_mul(8));
        debug_assert!(bit_len <= apparent_size_bits);
        debug_assert!(apparent_size_bits.div_ceil(8) <= capacity.max(count));
        let mut initial = bytes[..count].to_vec();
        if !bit_len.is_multiple_of(8) && count > 0 {
            initial[count - 1] &= 0xff << (8 - bit_len % 8);
        }
        let binary = new_writable_binary(
            &initial,
            &[],
            count,
            capacity,
            apparent_size_bits.div_ceil(8),
        );
        self.install_writable_binary(binary, bit_len, apparent_size_bits, fragment_only)
            .0
    }

    /// Create the next writable handle after a public append. The prior handle
    /// becomes VOLATILE and retains its prior length.
    pub fn writable_successor(
        &mut self,
        source: Term,
        new_bits: usize,
    ) -> Result<Option<Term>, TermError> {
        self.writable_successor_with_address(source, new_bits)
            .map(|successor| successor.map(|(term, _)| term))
    }

    /// Create the next writable handle and return its stable payload address.
    pub fn writable_successor_with_address(
        &mut self,
        source: Term,
        new_bits: usize,
    ) -> Result<Option<(Term, usize)>, TermError> {
        self.writable_successor_inner(source, Some(new_bits), 0, 0)
            .map(|successor| successor.map(|(term, address, _, _)| (term, address)))
    }

    /// Append to the current writer and return its previous end, payload address and growth bit.
    // Port of erts/emulator/beam/erl_bits.c:1725-1829, OTP-29.1.1.
    #[inline]
    pub fn writable_append_with_address(
        &mut self,
        source: Term,
        extra_bits: usize,
        unit: usize,
    ) -> Result<Option<(Term, usize, usize, bool)>, TermError> {
        self.writable_successor_inner(source, None, extra_bits, unit)
    }
}
