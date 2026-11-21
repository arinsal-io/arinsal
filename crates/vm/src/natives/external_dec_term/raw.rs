//! Validated external-term reads corresponding to `dec_term`'s pointer cursor.
//!
//! Port of erts/emulator/beam/external.c (`dec_term`), OTP-29.1.1. The caller has completed
//! `decoded_size` over these bytes before constructing a `Reader`.

use super::super::external_dec_size::ValidatedBytes;
use arinsal_term::raw::HeapSlotPtr;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ptr::NonNull;

/// The default array of `PSTACK_DECLARE(map_array, 10)` in `dec_term`.
// Port of erts/emulator/beam/global.h (PSTACK_DECLARE), OTP-29.1.1.
pub(super) struct PStackDefault<T: Copy, const N: usize> {
    slots: [MaybeUninit<T>; N],
}

impl<T: Copy, const N: usize> PStackDefault<T, N> {
    #[inline(always)]
    pub(super) const fn new() -> Self {
        Self {
            slots: [const { MaybeUninit::uninit() }; N],
        }
    }
}

/// Saved `ErtsPStack` fields owned by a decoder continuation.
// Port of PSTACK_SAVE / PSTACK_RESTORE / PSTACK_DESTROY_SAVED in global.h, OTP-29.1.1.
pub(crate) struct SavedPStack<T: Copy, const N: usize> {
    pstart: *mut T,
    offs: isize,
    size: usize,
    _type: PhantomData<T>,
}

// SAFETY: the saved allocation is exclusively owned; access and destruction require `&mut self`.
unsafe impl<T: Copy + Send, const N: usize> Send for SavedPStack<T, N> {}
// SAFETY: shared access exposes no operation that dereferences or mutates the owned allocation.
unsafe impl<T: Copy + Sync, const N: usize> Sync for SavedPStack<T, N> {}

impl<T: Copy, const N: usize> SavedPStack<T, N> {
    #[inline]
    pub(super) const fn new() -> Self {
        Self {
            pstart: std::ptr::null_mut(),
            offs: -(std::mem::size_of::<T>() as isize),
            size: N * std::mem::size_of::<T>(),
            _type: PhantomData,
        }
    }

    pub(crate) fn clear(&mut self) {
        if let Some(start) = NonNull::new(self.pstart.cast::<u8>()) {
            arinsal_alloc::typed::estack_free(start, self.size);
            self.pstart = std::ptr::null_mut();
            self.offs = -(std::mem::size_of::<T>() as isize);
            self.size = N * std::mem::size_of::<T>();
        }
    }
}

impl<T: Copy, const N: usize> Default for SavedPStack<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Copy, const N: usize> Drop for SavedPStack<T, N> {
    fn drop(&mut self) {
        self.clear();
    }
}

/// `ErtsPStack` for the inline decoder map array, with byte offsets as in `global.h`.
// Port of PSTACK_PUSH / PSTACK_POP / PSTACK_TOP / erl_grow_pstack in global.h and utils.c,
// OTP-29.1.1.
pub(super) struct PStack<'a, T: Copy, const N: usize> {
    pstart: *mut T,
    offs: isize,
    size: usize,
    pdefault: *mut T,
    _default: PhantomData<&'a mut PStackDefault<T, N>>,
}

impl<'a, T: Copy, const N: usize> PStack<'a, T, N> {
    #[inline(always)]
    pub(super) fn declare(default: &'a mut PStackDefault<T, N>) -> Self {
        let pdefault = default.slots.as_mut_ptr().cast::<T>();
        Self {
            pstart: pdefault,
            offs: -(std::mem::size_of::<T>() as isize),
            size: N * std::mem::size_of::<T>(),
            pdefault,
            _default: PhantomData,
        }
    }

    #[inline(always)]
    pub(super) fn is_empty(&self) -> bool {
        self.offs < 0
    }

    #[inline(always)]
    pub(super) fn last(&self) -> Option<&T> {
        if self.is_empty() {
            return None;
        }
        // SAFETY: `offs` points to an initialized entry pushed into this live stack.
        Some(unsafe { &*self.pstart.cast::<u8>().offset(self.offs).cast::<T>() })
    }

    #[inline(always)]
    pub(super) fn push(&mut self, value: T) {
        let entry_size = std::mem::size_of::<T>();
        self.offs += entry_size as isize;
        if self.offs as usize == self.size {
            self.grow(entry_size);
        }
        // SAFETY: `PSTACK_PUSH` grew the stack when `offs == size`; this slot is writable.
        unsafe {
            self.pstart
                .cast::<u8>()
                .offset(self.offs)
                .cast::<T>()
                .write(value);
        }
    }

    #[inline(always)]
    pub(super) fn pop(&mut self) {
        debug_assert!(!self.is_empty());
        self.offs -= std::mem::size_of::<T>() as isize;
    }

    /// Copy the static array or transfer a grown stack into the continuation.
    pub(super) fn save(&mut self, saved: &mut SavedPStack<T, N>) {
        saved.clear();
        if self.pstart == self.pdefault {
            let block = allocate_stack(self.size, std::mem::align_of::<T>());
            let start = block.as_ptr().cast::<T>();
            let count = if self.offs < 0 {
                0
            } else {
                (self.offs as usize / std::mem::size_of::<T>()) + 1
            };
            // SAFETY: the initialized prefix fits in both the local and saved default arrays.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.pstart.cast::<u8>(),
                    start.cast::<u8>(),
                    count * std::mem::size_of::<T>(),
                );
            }
            saved.pstart = start;
            saved.offs = self.offs;
            saved.size = self.size;
        } else {
            saved.pstart = self.pstart;
            saved.offs = self.offs;
            saved.size = self.size;
        }
        self.pstart = self.pdefault;
        self.offs = -(std::mem::size_of::<T>() as isize);
        self.size = N * std::mem::size_of::<T>();
    }

    /// Restore a continuation stack, leaving the local default stack empty when none was saved.
    #[inline(always)]
    pub(super) fn restore(&mut self, saved: &mut SavedPStack<T, N>) {
        if !saved.pstart.is_null() {
            self.pstart = saved.pstart;
            self.offs = saved.offs;
            self.size = saved.size;
            saved.pstart = std::ptr::null_mut();
            saved.offs = -(std::mem::size_of::<T>() as isize);
            saved.size = N * std::mem::size_of::<T>();
        }
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self, need_bytes: usize) {
        let old_size = self.size;
        let new_size = if need_bytes < old_size {
            2 * old_size
        } else {
            (need_bytes / old_size + 2) * old_size
        };
        let block = if self.pstart == self.pdefault {
            Ok(allocate_stack(new_size, std::mem::align_of::<T>())).inspect(|block| {
                // SAFETY: PSTACK growth copies the old capacity, including uninitialized slots.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        self.pstart.cast::<u8>(),
                        block.as_ptr(),
                        old_size,
                    );
                }
            })
        } else {
            let start = NonNull::new(self.pstart.cast::<u8>()).expect("grown pstack");
            arinsal_alloc::typed::estack_realloc(start, old_size, new_size)
        };
        let Ok(block) = block else {
            std::alloc::handle_alloc_error(
                std::alloc::Layout::from_size_align(new_size, std::mem::align_of::<T>())
                    .expect("pstack layout fits"),
            )
        };
        self.pstart = block.as_ptr().cast::<T>();
        self.size = new_size;
    }
}

impl<T: Copy, const N: usize> Drop for PStack<'_, T, N> {
    fn drop(&mut self) {
        if self.pstart != self.pdefault
            && let Some(start) = NonNull::new(self.pstart.cast::<u8>())
        {
            arinsal_alloc::typed::estack_free(start, self.size);
        }
    }
}

fn allocate_stack(bytes: usize, align: usize) -> NonNull<u8> {
    arinsal_alloc::typed::estack_alloc(bytes).unwrap_or_else(|_| {
        std::alloc::handle_alloc_error(
            std::alloc::Layout::from_size_align(bytes, align).expect("pstack layout fits"),
        )
    })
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

    /// Move the cursor back over a tag byte it just passed.
    #[inline(always)]
    pub(super) fn back(&mut self, n: usize) {
        self.ptr = self.ptr.wrapping_sub(n);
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
pub(super) fn copy_to_heap_payload(destination: HeapSlotPtr, source: &[u8]) {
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

#[cfg(test)]
mod pstack_tests {
    use super::{PStack, PStackDefault, SavedPStack};
    use similar_asserts::assert_eq;

    #[test]
    fn pstack_uses_its_inline_array() {
        let mut default = PStackDefault::<usize, 2>::new();
        let mut stack = PStack::declare(&mut default);
        assert!(stack.is_empty());
        stack.push(10);
        stack.push(20);
        assert_eq!(stack.last(), Some(&20));
        stack.pop();
        assert_eq!(stack.last(), Some(&10));
        stack.pop();
        assert!(stack.is_empty());
    }

    #[test]
    fn pstack_growth_preserves_the_stack_order() {
        let mut default = PStackDefault::<usize, 2>::new();
        let mut stack = PStack::declare(&mut default);
        for value in [10, 20, 30, 40] {
            stack.push(value);
        }
        for value in [40, 30, 20, 10] {
            assert_eq!(stack.last(), Some(&value));
            stack.pop();
        }
        assert!(stack.is_empty());
    }

    #[test]
    fn pstack_save_restore_copies_and_transfers() {
        let mut default = PStackDefault::<usize, 2>::new();
        let mut stack = PStack::declare(&mut default);
        stack.push(10);
        let mut saved = SavedPStack::new();
        stack.save(&mut saved);
        assert!(stack.is_empty());
        stack.restore(&mut saved);
        assert_eq!(stack.last(), Some(&10));
        stack.push(20);
        stack.push(30);
        stack.save(&mut saved);
        stack.restore(&mut saved);
        for value in [30, 20, 10] {
            assert_eq!(stack.last(), Some(&value));
            stack.pop();
        }
        assert!(stack.is_empty());
    }
}
