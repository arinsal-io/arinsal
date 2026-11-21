//! Temporary `erts_alloc(ERTS_ALC_T_TMP)` buffers used like C scratch arrays.
//!
//! Port of `erts_alloc(ERTS_ALC_T_TMP, n * sizeof(T))` / `erts_free` in
//! erts/emulator/beam/beam_common.c (`build_stacktrace`) and
//! erts/emulator/beam/erl_bif_info.c (`erts_build_stacktrace`), OTP-29.1.1.

use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};
use std::marker::PhantomData;
use std::mem::{align_of, size_of};

/// Words of a live heap object borrowed as a C array, without holding a Rust
/// reference (so the rest of `Process` can be used until the next heap mutation).
pub(crate) struct BorrowedWords {
    ptr: *const u64,
    len: usize,
}

impl BorrowedWords {
    /// Pointer and length of `slice`, valid until the owning heap moves.
    pub(crate) fn from_slice(slice: &[u64]) -> Self {
        Self {
            ptr: slice.as_ptr(),
            len: slice.len(),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn get(&self, index: usize) -> u64 {
        debug_assert!(index < self.len);
        // SAFETY: `from_slice` took this address from a live bignum's digits; the caller
        // does not allocate on that heap until every `get` has finished, matching erts
        // reading `s->trace[i]` before `HAlloc` in `build_stacktrace`.
        unsafe { *self.ptr.add(index) }
    }
}

/// `erts_alloc(ERTS_ALC_T_TMP, cap * sizeof(T))`, freed on drop.
pub(crate) struct TmpBuf<T> {
    block: AllocBlock,
    len: usize,
    cap: usize,
    _marker: PhantomData<T>,
}

impl<T> TmpBuf<T> {
    pub(crate) fn with_capacity(cap: usize) -> Self {
        debug_assert!(align_of::<T>() <= align_of::<u64>());
        let bytes = cap.saturating_mul(size_of::<T>());
        let words = bytes.div_ceil(size_of::<u64>());
        Self {
            block: AllocBlock::new(ErtsAlcType::TMP, words).expect("erts_alloc ERTS_ALC_T_TMP"),
            len: 0,
            cap,
            _marker: PhantomData,
        }
    }

    pub(crate) fn filled(cap: usize, value: T) -> Self
    where
        T: Copy,
    {
        let mut buf = Self::with_capacity(cap);
        for _ in 0..cap {
            buf.push(value);
        }
        buf
    }

    fn ptr(&self) -> *mut T {
        self.block.as_ptr() as *mut T
    }

    pub(crate) fn push(&mut self, value: T) {
        debug_assert!(self.len < self.cap);
        // SAFETY: `len < cap` items fit in the TMP block; this slot is uninit until write.
        unsafe {
            self.ptr().add(self.len).write(value);
        }
        self.len += 1;
    }

    pub(crate) fn as_slice(&self) -> &[T] {
        // SAFETY: `push` initialized `len` values of `T` at the TMP payload.
        unsafe { std::slice::from_raw_parts(self.ptr(), self.len) }
    }

    pub(crate) fn as_mut_slice(&mut self) -> &mut [T] {
        // SAFETY: `push` / `filled` initialized `len` values of `T` at the TMP payload.
        unsafe { std::slice::from_raw_parts_mut(self.ptr(), self.len) }
    }
}

impl<T> Drop for TmpBuf<T> {
    fn drop(&mut self) {
        // SAFETY: the same `len` values `push` wrote; `AllocBlock` then `erts_free`s TMP.
        unsafe {
            for index in 0..self.len {
                std::ptr::drop_in_place(self.ptr().add(index));
            }
        }
    }
}
