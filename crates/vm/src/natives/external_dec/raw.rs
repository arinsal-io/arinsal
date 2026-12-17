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
    pub(super) fn new(base: *const u8, len: usize) -> Self {
        Self {
            base: base.expose_provenance(),
            len,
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

    // Port of erts/emulator/beam/erl_bits.h:606 (erts_get_aligned_binary_bytes_extra), OTP-29.1.1.
    pub(super) fn from_bitstring(base: *const u8, offset: usize, len: usize) -> Self {
        let mut bytes = Self::alloc(len);
        let dst = with_exposed_provenance_mut::<u8>(bytes.base);
        // SAFETY: decode_input supplies the base and offset of a live byte-sized bitstring.
        // The entire destination is overwritten and the new allocation cannot alias the source.
        unsafe { arinsal_term::raw::copy_binary_to_buffer_raw(dst, 0, base, offset, len * 8) };
        bytes.initialized = len;
        bytes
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
