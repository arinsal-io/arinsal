//! Port of erts/emulator/beam/global.h (PSTACK) and utils.c (erl_grow_pstack), OTP-29.1.1.

use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_fnf, erts_free, erts_realloc};
use std::marker::PhantomData;
use std::mem::{MaybeUninit, align_of, size_of};
use std::ptr::NonNull;

/// Saved `ErtsPStack` fields owned by a continuation.
#[repr(C)]
pub struct SavedPStack<T: Copy> {
    pstart: *mut T,
    offs: MaybeUninit<isize>,
    size: MaybeUninit<usize>,
    alloc_type: MaybeUninit<ErtsAlcType>,
}

// SAFETY: trapping callers select SAVED_ESTACK, which can be freed on another scheduler.
// The saved block is exclusively owned and restore transfers that ownership.
unsafe impl<T: Copy + Send> Send for SavedPStack<T> {}
// SAFETY: shared access exposes no operation that dereferences or mutates the owned allocation.
unsafe impl<T: Copy + Sync> Sync for SavedPStack<T> {}

impl<T: Copy> Default for SavedPStack<T> {
    fn default() -> Self {
        Self {
            pstart: std::ptr::null_mut(),
            offs: MaybeUninit::uninit(),
            size: MaybeUninit::uninit(),
            alloc_type: MaybeUninit::uninit(),
        }
    }
}

impl<T: Copy> SavedPStack<T> {
    /// `PSTACK_DESTROY_SAVED`: free the saved allocation with its recorded allocator.
    pub fn clear(&mut self) {
        if let Some(start) = NonNull::new(self.pstart.cast::<u8>()) {
            // SAFETY: PSTACK_SAVE initialized the allocation type with this non-null start.
            erts_free(unsafe { self.alloc_type.assume_init() }, start);
            self.pstart = std::ptr::null_mut();
        }
    }
}

impl<T: Copy> Drop for SavedPStack<T> {
    fn drop(&mut self) {
        self.clear();
    }
}

/// `ErtsPStack` with byte offsets into its default array or allocated backing.
pub struct PStack<'a, T: Copy, const N: usize> {
    pstart: *mut T,
    offs: isize,
    size: usize,
    alloc_type: ErtsAlcType,
    pdefault: *mut T,
    _default: PhantomData<&'a mut [MaybeUninit<T>; N]>,
}

impl<'a, T: Copy, const N: usize> PStack<'a, T, N> {
    const ALIGNED: () = assert!(align_of::<T>() <= align_of::<u64>() && size_of::<T>() != 0);

    /// `PSTACK_DECLARE`: begin with the caller's local default array and ESTACK allocator.
    #[inline(always)]
    pub fn declare(default: &'a mut [MaybeUninit<T>; N]) -> Self {
        let () = Self::ALIGNED;
        let pdefault = default.as_mut_ptr().cast::<T>();
        Self {
            pstart: pdefault,
            offs: -(size_of::<T>() as isize),
            size: N * size_of::<T>(),
            alloc_type: ErtsAlcType::ESTACK,
            pdefault,
            _default: PhantomData,
        }
    }

    /// `PSTACK_CHANGE_ALLOCATOR`: select the allocator before leaving the default array.
    #[inline(always)]
    pub fn change_allocator(&mut self, alloc_type: ErtsAlcType) {
        assert_eq!(
            self.pstart, self.pdefault,
            "trying to change allocator type of active pstack"
        );
        self.alloc_type = alloc_type;
    }

    /// `PSTACK_TOP`, or `None` for an empty stack.
    #[inline(always)]
    pub fn top_mut(&mut self) -> Option<&mut T> {
        if self.offs < 0 {
            return None;
        }
        // SAFETY: `offs` points to an initialized entry and the stack is exclusively borrowed.
        Some(unsafe { &mut *self.pstart.cast::<u8>().offset(self.offs).cast::<T>() })
    }

    /// `PSTACK_PUSH`: grow at the byte limit, then initialize the new top.
    #[inline(always)]
    pub fn push(&mut self, value: T) -> &mut T {
        let entry_size = size_of::<T>();
        self.offs += entry_size as isize;
        if self.offs as usize == self.size {
            self.grow(entry_size);
        }
        // SAFETY: `PSTACK_PUSH` grew the stack when `offs == size`; the top slot is
        // exclusively borrowed and initialized before exposing it.
        unsafe {
            let top = self.pstart.cast::<u8>().offset(self.offs).cast::<T>();
            top.write(value);
            &mut *top
        }
    }

    /// `PSTACK_IS_EMPTY`.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.offs < 0
    }

    /// `PSTACK_TOP` of a stack that is not empty (`ASSERT(!PSTACK_IS_EMPTY(s))` in erts).
    ///
    /// # Safety
    /// The stack must hold at least one entry.
    #[inline(always)]
    pub unsafe fn top_unchecked(&mut self) -> &mut T {
        debug_assert!(!self.is_empty());
        // SAFETY: the caller guarantees `offs` addresses an initialized entry.
        unsafe { &mut *self.pstart.cast::<u8>().offset(self.offs).cast::<T>() }
    }

    /// `PSTACK_POP`: discard the top entry.
    #[inline(always)]
    pub fn pop(&mut self) {
        debug_assert!(!self.is_empty());
        self.offs -= size_of::<T>() as isize;
    }

    /// `PSTACK_SAVE`: copy the inline entries or transfer the grown allocation.
    /// A stack that crosses schedulers must select SAVED_ESTACK before any allocation.
    pub fn save(mut self, saved: &mut SavedPStack<T>) {
        debug_assert!(saved.pstart.is_null());
        saved.offs.write(self.offs);
        saved.size.write(self.size);
        saved.alloc_type.write(self.alloc_type);
        if self.pstart == self.pdefault {
            let block = erts_alloc_fnf(self.alloc_type, self.size).unwrap_or_else(|_| {
                std::alloc::handle_alloc_error(
                    std::alloc::Layout::array::<T>(N).expect("pstack layout fits"),
                )
            });
            saved.pstart = block.as_ptr().cast::<T>();
            let used = (self.offs + size_of::<T>() as isize) as usize;
            // SAFETY: the initialized prefix fits in both arrays and they do not overlap.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.pstart.cast::<u8>(),
                    saved.pstart.cast::<u8>(),
                    used,
                );
            }
        } else {
            saved.pstart = self.pstart;
            self.pstart = self.pdefault;
        }
    }

    /// `PSTACK_RESTORE`: take the saved allocation, returning whether one was present.
    #[inline(always)]
    pub fn restore(&mut self, saved: &mut SavedPStack<T>) -> bool {
        if saved.pstart.is_null() {
            return false;
        }
        debug_assert_eq!(self.pstart, self.pdefault);
        self.pstart = saved.pstart;
        // SAFETY: PSTACK_SAVE initialized the descriptor named by the non-null start.
        unsafe {
            self.offs = saved.offs.assume_init();
            self.size = saved.size.assume_init();
            self.alloc_type = saved.alloc_type.assume_init();
        }
        saved.pstart = std::ptr::null_mut();
        true
    }

    // Port of erts/emulator/beam/utils.c (erl_grow_pstack), OTP-29.1.1.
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
            erts_alloc_fnf(self.alloc_type, new_size).inspect(|block| {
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
            erts_realloc(self.alloc_type, start, old_size, new_size)
        };
        let Ok(block) = block else {
            std::alloc::handle_alloc_error(
                std::alloc::Layout::from_size_align(new_size, align_of::<T>())
                    .expect("pstack layout fits"),
            )
        };
        self.pstart = block.as_ptr().cast::<T>();
        self.size = new_size;
    }
}

impl<T: Copy, const N: usize> Drop for PStack<'_, T, N> {
    fn drop(&mut self) {
        if self.pstart != self.pdefault {
            let start = NonNull::new(self.pstart.cast::<u8>()).expect("grown pstack");
            erts_free(self.alloc_type, start);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pstack_uses_its_inline_array() {
        let mut default = [MaybeUninit::uninit(); 2];
        let mut stack = PStack::declare(&mut default);
        assert_eq!(stack.top_mut().copied(), None);
        stack.push(10);
        stack.push(20);
        assert_eq!(stack.top_mut().copied(), Some(20));
        stack.pop();
        assert_eq!(stack.top_mut().copied(), Some(10));
        stack.pop();
        assert!(stack.is_empty());
    }

    #[test]
    fn pstack_growth_preserves_the_stack_order() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut default = [MaybeUninit::uninit(); 2];
        let mut stack = PStack::declare(&mut default);
        for value in [10, 20, 30, 40] {
            stack.push(value);
        }
        for value in [40, 30, 20, 10] {
            assert_eq!(stack.top_mut().copied(), Some(value));
            stack.pop();
        }
        assert_eq!(stack.top_mut().copied(), None);
    }

    #[test]
    fn pstack_save_restore_copies_and_transfers() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut saved = SavedPStack::default();
        let mut default = [MaybeUninit::uninit(); 2];
        let mut stack = PStack::declare(&mut default);
        stack.change_allocator(ErtsAlcType::SAVED_ESTACK);
        stack.push(10);
        stack.save(&mut saved);

        let mut default = [MaybeUninit::uninit(); 2];
        let mut stack = PStack::declare(&mut default);
        assert!(stack.restore(&mut saved));
        assert_eq!(stack.alloc_type, ErtsAlcType::SAVED_ESTACK);
        assert_eq!(stack.top_mut().copied(), Some(10));
        stack.push(20);
        stack.push(30);
        let grown = stack.pstart;
        stack.save(&mut saved);
        assert_eq!(saved.pstart, grown);

        let mut default = [MaybeUninit::uninit(); 2];
        let mut stack = PStack::declare(&mut default);
        assert!(stack.restore(&mut saved));
        assert_eq!(stack.alloc_type, ErtsAlcType::SAVED_ESTACK);
        for value in [30, 20, 10] {
            assert_eq!(stack.top_mut().copied(), Some(value));
            stack.pop();
        }
        assert_eq!(stack.top_mut().copied(), None);
    }
}
