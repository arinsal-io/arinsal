//! Port of erts/emulator/beam/erl_bits.h (erts_get_aligned_binary_bytes_extra)
//! and external.c (ErtsBinary2TermState.extp), OTP-29.1.1.

use arinsal_alloc::alloc_util::AllocError;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use flate2::{Decompress, DecompressError, FlushDecompress, Status};
use std::mem::MaybeUninit;
use std::ptr::{NonNull, with_exposed_provenance, with_exposed_provenance_mut};

/// Aligned ETF bytes held live by the BIF's original binary argument.
pub(super) struct AlignedInput {
    base: usize,
    len: usize,
}

impl AlignedInput {
    /// The input must remain live and immutable until the decode finishes.
    pub(super) fn new(bytes: &[u8]) -> Self {
        Self {
            base: bytes.as_ptr().expose_provenance(),
            len: bytes.len(),
        }
    }

    pub(super) fn bytes(&self) -> &[u8] {
        // SAFETY: b2t retains the original BIF argument. It does not collect the process
        // heap or append to the input, and keeps GC disabled while the context is trapped.
        unsafe { std::slice::from_raw_parts(with_exposed_provenance(self.base), self.len) }
    }
}

/// `aligned_alloc` or `b2ts.extp` when `exttmp` is set.
pub(super) struct ExtTermData {
    base: usize,
    len: usize,
    initialized: usize,
}

impl ExtTermData {
    pub(super) fn try_alloc(len: usize) -> Result<Self, AllocError> {
        let allocation = erts_alloc_fnf(ErtsAlcType::EXT_TERM_DATA, len)?;
        Ok(Self {
            base: allocation.as_ptr().expose_provenance(),
            len,
            initialized: 0,
        })
    }

    pub(super) fn alloc(len: usize) -> Self {
        Self::try_alloc(len).unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::EXT_TERM_DATA, len))
    }

    pub(super) fn bytes(&self) -> &[u8] {
        // SAFETY: the copy or zlib initialized this prefix of the owned allocation.
        unsafe { std::slice::from_raw_parts(with_exposed_provenance(self.base), self.initialized) }
    }

    pub(super) fn zeroed_bytes_mut(&mut self) -> &mut [u8] {
        let ptr = with_exposed_provenance_mut::<u8>(self.base);
        self.initialized = self.len;
        // SAFETY: the allocation is uniquely owned. Initialize the bytes before borrowing them
        // for the bit-copy helper, whose general case preserves the destination boundary bits.
        unsafe {
            ptr.write_bytes(0, self.len);
            std::slice::from_raw_parts_mut(ptr, self.len)
        }
    }

    pub(super) fn len(&self) -> usize {
        self.len
    }

    // Port of erts/emulator/beam/erl_zlib.c (erl_zlib_inflate_chunk), OTP-29.1.1.
    pub(super) fn inflate_chunk(
        &mut self,
        stream: &mut Decompress,
        input: &[u8],
        budget: usize,
    ) -> Result<Status, DecompressError> {
        let start = self.initialized;
        let len = (self.len - start).min(budget);
        let ptr = with_exposed_provenance_mut::<MaybeUninit<u8>>(self.base).wrapping_add(start);
        // SAFETY: the selected window is in the uniquely owned allocation. zlib writes to it
        // without reading any uninitialized destination bytes.
        let output = unsafe { std::slice::from_raw_parts_mut(ptr, len) };
        let status = stream.decompress_uninit(input, output, FlushDecompress::None)?;
        self.initialized = stream.total_out() as usize;
        Ok(status)
    }
}

impl Drop for ExtTermData {
    fn drop(&mut self) {
        let allocation =
            NonNull::new(with_exposed_provenance_mut(self.base)).expect("EXT_TERM_DATA allocation");
        erts_free(ErtsAlcType::EXT_TERM_DATA, allocation);
    }
}
