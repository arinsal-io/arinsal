//! The scratch buffer a trapping `phash2` keeps across restarts.
//!
//! Port of erts/emulator/beam/erl_term_hashing.c (`ctx.buf`, `ERTS_ALC_T_PHASH2_TRAP`, `make_hash2_ctx_bin_dtor`), OTP-29.1.1.

use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use std::ptr::NonNull;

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
