//! `WSTACK`: the word stack with its inline default array, the saved form that trapping BIFs keep, and the borrowed `WordStack`.
//!
//! Port of erts/emulator/beam/global.h (`DECLARE_WSTACK`, `WSTACK_PUSH`, `WSTACK_POP`, `DESTROY_WSTACK`), OTP-29.1.1.

use arinsal_alloc::typed::{ErtsAlcType, erts_alloc, erts_free, erts_realloc};
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ptr::NonNull;

/// `DEF_WSTACK_SIZE` (global.h): the `DECLARE_WSTACK` default array length.
pub const DEF_WSTACK_SIZE: usize = 16;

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
