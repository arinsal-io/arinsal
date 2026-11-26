//! Temporary `erts_alloc(ERTS_ALC_T_TMP)` buffers used like C scratch arrays.
//!
//! Port of `erts_alloc(ERTS_ALC_T_TMP, n * sizeof(T))` / `erts_free` in
//! erts/emulator/beam/beam_common.c (`build_stacktrace`) and
//! erts/emulator/beam/erl_bif_info.c (`erts_build_stacktrace`), OTP-29.1.1.

use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use std::mem::{MaybeUninit, align_of, size_of};
use std::ptr::NonNull;

use crate::beam_ranges::{FunctionInfo, erts_lookup_function_info};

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
    base: NonNull<T>,
    cap: usize,
}

impl<T> TmpBuf<T> {
    pub(crate) fn with_capacity(cap: usize) -> Self {
        debug_assert!(align_of::<T>() <= align_of::<u64>());
        let bytes = cap * size_of::<T>();
        let base = erts_alloc_fnf(ErtsAlcType::TMP, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::TMP, bytes));
        Self {
            base: base.cast(),
            cap,
        }
    }

    fn ptr(&self) -> *mut T {
        self.base.as_ptr()
    }

    /// Base of the raw TMP allocation, including capacity that has not been initialized as `T`.
    pub(crate) fn as_mut_ptr(&mut self) -> *mut T {
        self.ptr()
    }
}

impl<T> Drop for TmpBuf<T> {
    fn drop(&mut self) {
        erts_free(ErtsAlcType::TMP, self.base.cast());
    }
}

impl TmpBuf<FunctionInfo> {
    /// Resolve each PC directly into the next TMP slot and keep only found functions.
    // Port of erts/emulator/beam/beam_common.c (build_stacktrace) and erl_bif_info.c
    // (erts_build_stacktrace), OTP-29.1.1.
    pub(crate) fn lookup_stacktrace_functions(
        &mut self,
        mut pc_at: impl FnMut(usize) -> usize,
        heap_size: &mut usize,
    ) -> &[FunctionInfo] {
        let base = self.ptr();
        let mut found = 0;
        for index in 0..self.cap {
            // SAFETY: found <= index < cap. The slot may be uninitialized or hold the
            // last unsuccessful lookup, which is overwritten in place.
            let slot = unsafe { &mut *base.add(found).cast::<MaybeUninit<FunctionInfo>>() };
            let info = erts_lookup_function_info(slot, pc_at(index), true);
            if info.present() {
                *heap_size += info.needed + 2;
                found += 1;
            }
        }
        // SAFETY: only slots initialized by a successful lookup are in the prefix.
        unsafe { std::slice::from_raw_parts(base, found) }
    }
}
