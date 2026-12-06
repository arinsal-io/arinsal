//! The work stack of the iterative term walkers: the one place that touches its memory.
//!
//! Port of erts/emulator/beam/global.h (DECLARE_ESTACK / DECLARE_WSTACK, ESTACK_PUSH,
//! ESTACK_POP, ESTACK_COUNT, DESTROY_ESTACK) and erts/emulator/beam/utils.c
//! (erl_grow_estack, erl_grow_wstack), OTP-29.1.1. `ErtsEStack` borrows the caller's
//! default array and keeps `start/sp/end` pointers. `WStack` owns a movable default
//! array and keeps offsets. Both spill to a block of the stack's allocation type.

use arinsal_alloc::typed::{
    ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free, erts_realloc, erts_realloc_enomem,
};
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ptr::NonNull;

/// Load a live heap word selected by the `size_object_x` tag or header walk.
// Port of erts/emulator/beam/copy.c (size_object_x), OTP-29.1.1.
#[inline(always)]
pub(crate) fn read_size_word(ptr: *const u64) -> u64 {
    // SAFETY: each caller selects an initialized word of a live cons, boxed object, or its
    // underlying bitstring. The source heap stays live and stable for the whole walk.
    unsafe { ptr.read() }
}

/// Saved `ErtsEStack` pointers for a yielding traversal.
// Port of erts/emulator/beam/global.h (ErtsEStack / ESTACK_SAVE), OTP-29.1.1.
pub struct ErtsSavedEStack<T, const N: usize> {
    start: *mut T,
    sp: MaybeUninit<*mut T>,
    end: MaybeUninit<*mut T>,
    default: MaybeUninit<*mut T>,
    alloc_type: MaybeUninit<ErtsAlcType>,
}

impl<T, const N: usize> ErtsSavedEStack<T, N> {
    /// `CLEAR_SAVED_ESTACK`: a null start marks the remaining fields unused.
    #[inline(always)]
    pub const fn new() -> Self {
        Self {
            start: std::ptr::null_mut(),
            sp: MaybeUninit::uninit(),
            end: MaybeUninit::uninit(),
            default: MaybeUninit::uninit(),
            alloc_type: MaybeUninit::uninit(),
        }
    }

    /// Whether no `ESTACK_SAVE` block is parked.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.start.is_null()
    }
}

impl<T, const N: usize> Default for ErtsSavedEStack<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T, const N: usize> Drop for ErtsSavedEStack<T, N> {
    fn drop(&mut self) {
        if let Some(start) = NonNull::new(self.start.cast::<u8>()) {
            // SAFETY: ESTACK_SAVE initialized the allocation type with this non-null start.
            erts_free(unsafe { self.alloc_type.assume_init() }, start);
        }
    }
}

// SAFETY: trapping callers select SAVED_ESTACK, which can be freed on another scheduler.
// The saved block is exclusively owned and restore transfers that ownership.
unsafe impl<T: Send, const N: usize> Send for ErtsSavedEStack<T, N> {}
// SAFETY: shared access reads only the saved pointer triple; the block's entries are exposed
// only through exclusive restore/save operations.
unsafe impl<T: Sync, const N: usize> Sync for ErtsSavedEStack<T, N> {}

/// A stack whose live pointers address a local `DECLARE_ESTACK` array or its grown block.
// Port of erts/emulator/beam/global.h (DECLARE_ESTACK / ESTACK_PUSH / ESTACK_POP), OTP-29.1.1.
pub struct ErtsEStack<'a, T: Copy, const N: usize> {
    start: *mut T,
    sp: *mut T,
    end: *mut T,
    default: *mut T,
    alloc_type: ErtsAlcType,
    inline: PhantomData<&'a mut [MaybeUninit<T>; N]>,
}

impl<'a, T: Copy, const N: usize> ErtsEStack<'a, T, N> {
    const ALIGNED: () = assert!(
        std::mem::align_of::<T>() <= std::mem::align_of::<u64>() && std::mem::size_of::<T>() != 0,
        "saved estack entries are word aligned"
    );

    /// `DECLARE_ESTACK`: initialize the pointer triple over its caller-owned array.
    #[inline(always)]
    pub fn new(default: &'a mut [MaybeUninit<T>; N]) -> Self {
        let () = Self::ALIGNED;
        let start = default.as_mut_ptr().cast::<T>();
        Self {
            start,
            sp: start,
            // SAFETY: the `N`-element array contains `N` aligned `MaybeUninit<T>` slots.
            end: unsafe { start.add(N) },
            default: start,
            alloc_type: ErtsAlcType::ESTACK,
            inline: PhantomData,
        }
    }

    /// Select the allocator while the stack still uses its declared default array.
    // Port of erts/emulator/beam/global.h (ESTACK_CHANGE_ALLOCATOR), OTP-29.1.1.
    #[inline(always)]
    pub fn change_allocator(&mut self, alloc_type: ErtsAlcType) {
        assert_eq!(
            self.start, self.default,
            "trying to change allocator type of active estack"
        );
        self.alloc_type = alloc_type;
    }

    /// `ESTACK_RESTORE`: take ownership of the saved heap array when present.
    #[inline(always)]
    pub fn restore(&mut self, saved: &mut ErtsSavedEStack<T, N>) {
        if !saved.start.is_null() {
            debug_assert_eq!(self.start, self.default);
            self.start = saved.start;
            // SAFETY: ESTACK_SAVE initialized the descriptor named by the non-null start.
            unsafe {
                self.sp = saved.sp.assume_init();
                self.end = saved.end.assume_init();
                self.default = saved.default.assume_init();
                self.alloc_type = saved.alloc_type.assume_init();
            }
            saved.start = std::ptr::null_mut();
        }
    }

    /// `ESTACK_ISEMPTY`.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.sp == self.start
    }

    /// `ESTACK_COUNT`.
    #[inline(always)]
    pub fn len(&self) -> usize {
        (self.sp as usize - self.start as usize) / std::mem::size_of::<T>()
    }

    /// `ESTACK_PUSH`.
    #[inline(always)]
    pub fn push(&mut self, value: T) {
        if self.sp == self.end {
            self.grow(1);
        }
        let sp = self.sp;
        // SAFETY: `sp < end`, so advancing reaches a slot or the end of the allocation.
        self.sp = unsafe { sp.add(1) };
        // SAFETY: the old stack pointer addresses the slot reserved by ESTACK_PUSH.
        unsafe { sp.write(value) };
    }

    /// `ESTACK_PUSH2`: reserve both slots before writing either one.
    #[inline(always)]
    pub(crate) fn push2(&mut self, first: T, second: T) {
        if (self.end as usize - self.sp as usize) / size_of::<T>() < 2 {
            self.grow(2);
        }
        // SAFETY: the reserve leaves at least two writable entries above sp.
        unsafe {
            self.sp.write(first);
            self.sp.add(1).write(second);
            self.sp = self.sp.add(2);
        }
    }

    /// `ESTACK_PUSH4`: reserve four slots before writing them (`SHTABLE_PUSH`).
    #[inline(always)]
    pub(crate) fn push4(&mut self, first: T, second: T, third: T, fourth: T) {
        if (self.end as usize - self.sp as usize) / size_of::<T>() < 4 {
            self.grow(4);
        }
        // SAFETY: the reserve leaves at least four writable entries above sp.
        unsafe {
            self.sp.write(first);
            self.sp.add(1).write(second);
            self.sp.add(2).write(third);
            self.sp.add(3).write(fourth);
            self.sp = self.sp.add(4);
        }
    }

    /// The array the entries start at: the caller's default array or the grown block.
    #[inline(always)]
    pub(crate) fn start(&self) -> *mut T {
        self.start
    }

    /// Initialized entries that the caller can read before advancing the cursor.
    #[inline(always)]
    pub(crate) fn as_slice(&self) -> &[T] {
        // SAFETY: entries from start up to sp are initialized and the block is live.
        unsafe { std::slice::from_raw_parts(self.start, self.len()) }
    }

    /// Drop the entries already read by a batch of `ESTACK_POP` operations.
    #[inline(always)]
    pub(crate) fn truncate(&mut self, len: usize) {
        assert!(len <= self.len());
        // SAFETY: len is an offset in the existing initialized range.
        self.sp = unsafe { self.start.add(len) };
    }

    /// `ESTACK_POP`; callers ensure the stack is not empty.
    #[inline(always)]
    pub fn pop(&mut self) -> T {
        debug_assert!(!self.is_empty());
        // SAFETY: the caller's nonempty check leaves one initialized entry below `sp`.
        self.sp = unsafe { self.sp.sub(1) };
        // SAFETY: the slot below the old `sp` is initialized and is now popped.
        unsafe { self.sp.read() }
    }

    /// `ESTACK_SAVE`: make inline entries durable or transfer the grown block to the state.
    /// A stack that crosses schedulers must select SAVED_ESTACK before any allocation.
    pub fn save(mut self, saved: &mut ErtsSavedEStack<T, N>) {
        debug_assert!(saved.start.is_null());
        saved.alloc_type.write(self.alloc_type);
        if self.start == self.default {
            let used = (self.sp as usize - self.start as usize) / std::mem::size_of::<T>();
            let bytes = N * std::mem::size_of::<T>();
            let block = erts_alloc_fnf(self.alloc_type, bytes).unwrap_or_else(|_| {
                std::alloc::handle_alloc_error(
                    std::alloc::Layout::array::<T>(N).expect("estack size fits"),
                )
            });
            let start = block.as_ptr().cast::<T>();
            // SAFETY: the first `used` entries of the inline array are initialized and the
            // allocator returned a distinct block with room for all `N` entries.
            unsafe { std::ptr::copy_nonoverlapping(self.start, start, used) };
            saved.start = start;
            // SAFETY: `used <= N`, so this pointer stays within the new allocation.
            saved.sp.write(unsafe { start.add(used) });
            // SAFETY: the allocation contains exactly `N` entries.
            saved.end.write(unsafe { start.add(N) });
            saved.default.write(std::ptr::null_mut());
        } else {
            saved.start = self.start;
            saved.sp.write(self.sp);
            saved.end.write(self.end);
            saved.default.write(self.default);
            self.start = self.default;
        }
    }

    // Port of erts/emulator/beam/utils.c (erl_grow_estack), OTP-29.1.1.
    #[cold]
    #[inline(never)]
    fn grow(&mut self, need: usize) {
        let old_size = (self.end as usize - self.start as usize) / std::mem::size_of::<T>();
        let new_size = if need < old_size {
            2 * old_size
        } else {
            (need / old_size + 2) * old_size
        };
        let used = (self.sp as usize - self.start as usize) / std::mem::size_of::<T>();
        let old_bytes = old_size * std::mem::size_of::<T>();
        let new_bytes = new_size * std::mem::size_of::<T>();
        let start = if self.start != self.default {
            let old = NonNull::new(self.start.cast::<u8>()).expect("grown estack pointer");
            erts_realloc(self.alloc_type, old, old_bytes, new_bytes)
                .unwrap_or_else(|_| erts_realloc_enomem(self.alloc_type, new_bytes))
                .as_ptr()
                .cast::<T>()
        } else {
            let block = erts_alloc_fnf(self.alloc_type, new_bytes)
                .unwrap_or_else(|_| erts_alloc_enomem(self.alloc_type, new_bytes));
            let start = block.as_ptr().cast::<T>();
            // SAFETY: the C grow helper copies the complete default array, including unused
            // words. `MaybeUninit<T>` permits copying those bytes without reading `T` values.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.start.cast::<MaybeUninit<T>>(),
                    start.cast::<MaybeUninit<T>>(),
                    old_size,
                )
            };
            start
        };
        self.start = start;
        // SAFETY: the allocator returned `new_size` entries.
        self.end = unsafe { start.add(new_size) };
        // SAFETY: `used <= new_size`, and the allocator returned `new_size` entries.
        self.sp = unsafe { start.add(used) };
    }
}

impl<const N: usize> ErtsEStack<'_, u64, N> {
    /// Leave the entries for the second half of a shared copy: `info->X_start = s.start`.
    /// A stack still on its default array leaves them there.
    pub(crate) fn into_info(mut self, info: &mut InfoArray) {
        if self.start != self.default {
            info.keep(self.start, self.len(), self.alloc_type);
            self.start = self.default;
        }
    }
}

impl<T: Copy, const N: usize> Drop for ErtsEStack<'_, T, N> {
    #[inline(always)]
    fn drop(&mut self) {
        if self.start != self.default {
            free_grown_estack(self.alloc_type, self.start.cast());
        }
    }
}

// Port of erts/emulator/beam/global.h (DESTROY_ESTACK), OTP-29.1.1.
#[cold]
#[inline(never)]
fn free_grown_estack(alloc_type: ErtsAlcType, start: *mut u8) {
    erts_free(
        alloc_type,
        NonNull::new(start).expect("grown estack pointer"),
    );
}

/// `DEF_EQUEUE_SIZE`.
pub const DEF_EQUEUE_SIZE: usize = 16;

/// A FIFO ring whose pointers address a local `DECLARE_EQUEUE` array or its grown block.
// Port of erts/emulator/beam/global.h:828-895 (ErtsEQueue, DECLARE_EQUEUE, EQUEUE_PUT,
// EQUEUE_ISEMPTY, EQUEUE_GET, DESTROY_EQUEUE), OTP-29.1.1.
pub struct ErtsEQueue<'a, const N: usize> {
    start: *mut u64,
    front: *mut u64,
    back: *mut u64,
    possibly_empty: bool,
    end: *mut u64,
    default_equeue: *mut u64,
    alloc_type: ErtsAlcType,
    /// Whether dropping the queue frees a grown block; a queue opened from saved info does not
    /// own it.
    owns_block: bool,
    inline: PhantomData<&'a mut [MaybeUninit<u64>; N]>,
}

/// A `*_start` field of `erts_shcopy_t` between the two halves of a shared copy: the block an
/// array grew into and its word count, or `None` while the array is the default one in the
/// info.
pub struct InfoArray {
    grown: Option<(NonNull<u64>, usize)>,
    alloc_type: ErtsAlcType,
}

impl InfoArray {
    /// `info.X_start = info.X_default` (INITIALIZE_SHCOPY).
    pub const fn new() -> Self {
        Self {
            grown: None,
            alloc_type: ErtsAlcType::ESTACK,
        }
    }

    /// `info->X_start`: the grown block, or `default`, the info's default array.
    #[inline(always)]
    pub fn start<const N: usize>(&self, default: &[MaybeUninit<u64>; N]) -> *const u64 {
        match self.grown {
            Some((start, _)) => start.as_ptr(),
            None => default.as_ptr().cast(),
        }
    }

    /// `info->X_start`, writable: the grown block, or `default`.
    #[inline(always)]
    pub fn start_mut<const N: usize>(&self, default: &mut [MaybeUninit<u64>; N]) -> *mut u64 {
        match self.grown {
            Some((start, _)) => start.as_ptr(),
            None => default.as_mut_ptr().cast(),
        }
    }

    /// Take the block of a grown array.
    fn keep(&mut self, start: *mut u64, words: usize, alloc_type: ErtsAlcType) {
        debug_assert!(self.grown.is_none());
        self.grown = NonNull::new(start).map(|start| (start, words));
        self.alloc_type = alloc_type;
    }
}

impl Default for InfoArray {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for InfoArray {
    /// `DESTROY_SHCOPY` for one array.
    fn drop(&mut self) {
        if let Some((start, _)) = self.grown {
            free_grown_estack(self.alloc_type, start.as_ptr().cast());
        }
    }
}

impl<'a, const N: usize> ErtsEQueue<'a, N> {
    /// `DECLARE_EQUEUE`: an empty ring over its caller-owned array.
    #[inline(always)]
    pub fn new(default: &'a mut [MaybeUninit<u64>; N]) -> Self {
        let range = default.as_mut_ptr_range();
        let start = range.start.cast::<u64>();
        Self {
            start,
            front: start,
            back: start,
            possibly_empty: true,
            end: range.end.cast::<u64>(),
            default_equeue: start,
            alloc_type: ErtsAlcType::ESTACK,
            owns_block: true,
            inline: PhantomData,
        }
    }

    /// `DECLARE_EQUEUE_FROM_INFO`: an empty ring over the array the first half of a shared
    /// copy left in `saved`, large enough for every [`Self::put_unchecked`] of the second half.
    /// `saved` keeps the block.
    #[inline(always)]
    pub fn from_saved(default: &'a mut [MaybeUninit<u64>; N], saved: &InfoArray) -> Self {
        let mut queue = Self::new(default);
        if let Some((start, words)) = saved.grown {
            queue.start = start.as_ptr();
            queue.front = queue.start;
            queue.back = queue.start;
            queue.end = queue.start.wrapping_add(words);
            queue.alloc_type = saved.alloc_type;
            queue.owns_block = false;
        }
        queue
    }

    /// Store the queue's array in `saved` for the second half of a shared copy
    /// (`info->queue_start = s.start; info->queue_end = s.end`).
    pub fn save(mut self, saved: &mut InfoArray) {
        if self.owns_block && self.start != self.default_equeue {
            let words = (self.end as usize - self.start as usize) / 8;
            saved.keep(self.start, words, self.alloc_type);
            self.owns_block = false;
        }
    }

    /// `EQUEUE_PUT_UNCHECKED`: the ring has room, because [`Self::put`] grew it or the first
    /// half of a shared copy sized it.
    #[inline(always)]
    pub fn put_unchecked(&mut self, x: u64) {
        debug_assert!(
            self.back != self.front || self.possibly_empty,
            "equeue overflow"
        );
        self.possibly_empty = false;
        // SAFETY: `back` is a slot of the ring below `end`, and the ring has room.
        unsafe {
            self.back.write(x);
            self.back = self.back.add(1);
        }
        if self.back == self.end {
            self.back = self.start;
        }
    }

    /// `EQUEUE_ISEMPTY`.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.back == self.front && self.possibly_empty
    }

    /// `EQUEUE_PUT`.
    #[inline(always)]
    pub fn put(&mut self, x: u64) {
        if self.back == self.front && !self.possibly_empty {
            self.grow();
        }
        self.put_unchecked(x);
    }

    /// `EQUEUE_GET`; callers check [`Self::is_empty`] first.
    #[inline(always)]
    pub fn get(&mut self) -> u64 {
        debug_assert!(!self.is_empty());
        self.possibly_empty = true;
        // SAFETY: the ring is not empty, so `front` addresses a queued word below `end`, and
        // the slot after it is in the ring or its end.
        let x = unsafe {
            let x = self.front.read();
            self.front = self.front.add(1);
            x
        };
        if self.front == self.end {
            self.front = self.start;
        }
        x
    }

    // Port of erts/emulator/beam/utils.c:290-308 (erl_grow_equeue), OTP-29.1.1.
    #[cold]
    #[inline(never)]
    fn grow(&mut self) {
        let old_size = (self.end as usize - self.start as usize) / 8;
        let new_size = old_size * 2;
        let first_part = (self.end as usize - self.front as usize) / 8;
        let second_part = (self.back as usize - self.start as usize) / 8;
        let new_bytes = new_size * 8;
        let new_ptr = erts_alloc_fnf(self.alloc_type, new_bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(self.alloc_type, new_bytes))
            .as_ptr()
            .cast::<u64>();
        debug_assert!(self.back == self.front);
        // SAFETY: the full ring holds `first_part` words from `front` to `end` and
        // `second_part` from `start` to `back`; the new block has room for `new_size` words.
        unsafe {
            std::ptr::copy_nonoverlapping(self.front, new_ptr, first_part);
            std::ptr::copy_nonoverlapping(self.start, new_ptr.add(first_part), second_part);
            self.end = new_ptr.add(new_size);
            self.back = new_ptr.add(old_size);
        }
        if self.owns_block && self.start != self.default_equeue {
            free_grown_estack(self.alloc_type, self.start.cast());
        }
        self.owns_block = true;
        self.start = new_ptr;
        self.front = new_ptr;
    }
}

impl<const N: usize> Drop for ErtsEQueue<'_, N> {
    /// `DESTROY_EQUEUE`.
    #[inline(always)]
    fn drop(&mut self) {
        if self.owns_block && self.start != self.default_equeue {
            free_grown_estack(self.alloc_type, self.start.cast());
        }
    }
}

/// A work stack of `T` with a default array of `N` entries (DEF_ESTACK_SIZE for `N = 16`).
pub struct WStack<T, const N: usize> {
    /// `sp - start`: entries in use.
    sp: usize,
    /// `end - start`: entries the active array holds.
    end: usize,
    /// `start` once the stack left its default array; `None` while it uses `default`.
    grown: Option<NonNull<T>>,
    alloc_type: ErtsAlcType,
    /// The default array (`ESTK_DEF_STACK`).
    default: [MaybeUninit<T>; N],
}

// SAFETY: the stack owns its entries like a `Vec<T>` does.
unsafe impl<T: Send, const N: usize> Send for WStack<T, N> {}
// SAFETY: shared access only reads entries, as for `Vec<T>`.
unsafe impl<T: Sync, const N: usize> Sync for WStack<T, N> {}

impl<T, const N: usize> Default for WStack<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T, const N: usize> WStack<T, N> {
    const ALIGNED: () = assert!(
        std::mem::align_of::<T>() <= std::mem::align_of::<u64>() && std::mem::size_of::<T>() != 0,
        "allocator blocks are word aligned"
    );

    /// An empty stack on its default array (DECLARE_ESTACK); allocates nothing.
    #[inline(always)]
    pub fn new() -> Self {
        Self {
            sp: 0,
            end: N,
            grown: None,
            alloc_type: ErtsAlcType::ESTACK,
            default: [const { MaybeUninit::uninit() }; N],
        }
    }

    /// `start`.
    #[inline(always)]
    fn start(&self) -> *const T {
        match self.grown {
            Some(start) => start.as_ptr(),
            None => self.default.as_ptr().cast(),
        }
    }

    /// `start`, writable.
    #[inline(always)]
    fn start_mut(&mut self) -> *mut T {
        match self.grown {
            Some(start) => start.as_ptr(),
            None => self.default.as_mut_ptr().cast(),
        }
    }

    /// ESTACK_PUSH: `ESTACK_RESERVE(s, 1); *sp++ = x`.
    #[inline(always)]
    pub fn push(&mut self, value: T) {
        let sp = self.sp;
        if sp == self.end {
            self.grow(1);
        }
        // SAFETY: `sp < end`, so the slot is inside the active array and not initialized.
        unsafe { self.start_mut().add(sp).write(value) };
        self.sp = sp + 1;
    }

    // Port of WSTACK_PUSH2/3/4 in erts/emulator/beam/global.h, OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn push_words<const WORDS: usize>(&mut self, values: [T; WORDS]) {
        let sp = self.sp;
        if self.end - sp < WORDS {
            self.grow(WORDS);
        }
        // SAFETY: the active array has WORDS free entries above the old stack pointer.
        unsafe {
            self.start_mut().add(sp).cast::<[T; WORDS]>().write(values);
        }
        self.sp = sp + WORDS;
    }

    /// The top entry pointer used by `PSTACK_TOP`; callers retain it while walking the stack.
    ///
    /// Port of erts/emulator/beam/global.h (`PSTACK_TOP`), OTP-29.1.1.
    #[inline(always)]
    pub fn cursor_at(&mut self, index: usize) -> WStackCursor<'_, T, N> {
        assert!(index < self.sp);
        let top = NonNull::new(self.start_mut().wrapping_add(index)).expect("stack pointer");
        WStackCursor {
            stack: self,
            top,
            index,
        }
    }

    /// ESTACK_POP: `*--sp`, `None` when empty.
    #[inline(always)]
    pub fn pop(&mut self) -> Option<T> {
        let sp = self.sp.checked_sub(1)?;
        self.sp = sp;
        // SAFETY: the slot below the old `sp` holds an entry, now given up by the stack.
        Some(unsafe { self.start_mut().add(sp).read() })
    }

    /// Port of utils.c (erl_grow_estack): double, or more for a larger `need`; the default
    /// array is copied into a new block, a grown block is reallocated.
    #[cold]
    #[inline(never)]
    fn grow(&mut self, need: usize) {
        let () = Self::ALIGNED;
        let old_size = self.end.max(1);
        let new_size = if need < old_size {
            2 * old_size
        } else {
            (need / old_size + 2) * old_size
        };
        let entry = std::mem::size_of::<T>();
        let new_bytes = new_size.checked_mul(entry).expect("estack size fits");
        let block = match self.grown {
            Some(start) => erts_realloc(self.alloc_type, start.cast(), self.end * entry, new_bytes),
            None => erts_alloc_fnf(self.alloc_type, new_bytes).inspect(|block| {
                // SAFETY: the first `sp` default entries are initialized; the new block has
                // room for `new_size >= sp` entries and does not overlap the default array.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        self.default.as_ptr().cast::<T>(),
                        block.as_ptr().cast::<T>(),
                        self.sp,
                    );
                }
            }),
        };
        let Ok(block) = block else {
            std::alloc::handle_alloc_error(
                std::alloc::Layout::array::<T>(new_size).expect("estack size fits"),
            )
        };
        self.grown = Some(block.cast());
        self.end = new_size;
    }

    /// ESTACK_COUNT.
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.sp
    }

    /// ESTACK_ISEMPTY.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.sp == 0
    }

    /// The entries from the bottom to the top.
    #[inline(always)]
    pub fn as_slice(&self) -> &[T] {
        // SAFETY: the first `sp` entries of the active array are initialized.
        unsafe { std::slice::from_raw_parts(self.start(), self.sp) }
    }

    /// The entries from the bottom to the top, writable.
    #[inline(always)]
    pub fn as_mut_slice(&mut self) -> &mut [T] {
        let sp = self.sp;
        // SAFETY: as in `as_slice`, borrowed exclusively.
        unsafe { std::slice::from_raw_parts_mut(self.start_mut(), sp) }
    }

    /// Roll back to `len` entries (WSTACK_ROLLBACK), dropping the ones above.
    #[inline(always)]
    pub fn truncate(&mut self, len: usize) {
        if len >= self.sp {
            return;
        }
        let old = self.sp;
        self.sp = len;
        // SAFETY: entries `len..old` were initialized and are no longer part of the stack.
        unsafe {
            std::ptr::drop_in_place(std::ptr::slice_from_raw_parts_mut(
                self.start_mut().add(len),
                old - len,
            ));
        }
    }
}

/// A pointer cursor over initialized work-stack entries.
///
/// Port of erts/emulator/beam/global.h (`PSTACK_TOP`, `PSTACK_PUSH`, `PSTACK_POP`), OTP-29.1.1.
pub struct WStackCursor<'a, T, const N: usize> {
    stack: &'a mut WStack<T, N>,
    top: NonNull<T>,
    index: usize,
}

impl<T, const N: usize> WStackCursor<'_, T, N> {
    /// The current top frame.
    #[inline(always)]
    pub fn top_mut(&mut self) -> &mut T {
        // SAFETY: cursor_at points inside the initialized prefix; advance, retreat, and push
        // preserve that invariant, and the cursor exclusively borrows the stack.
        unsafe { self.top.as_mut() }
    }

    /// Number of initialized stack entries.
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.stack.sp
    }

    /// Whether the work stack has no initialized entries.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.stack.sp == 0
    }

    /// Advance to the next already initialized frame.
    #[inline(always)]
    pub fn advance(&mut self) {
        assert!(self.index + 1 < self.stack.sp);
        self.index += 1;
        // SAFETY: the next index is within the initialized prefix.
        self.top = unsafe { NonNull::new_unchecked(self.top.as_ptr().add(1)) };
    }

    /// Return to the parent frame.
    #[inline(always)]
    pub fn retreat(&mut self) {
        assert!(self.index > 0);
        self.index -= 1;
        // SAFETY: index is still within the initialized prefix.
        self.top = unsafe { NonNull::new_unchecked(self.top.as_ptr().sub(1)) };
    }

    /// Push a new top frame and refresh the cursor if the stack grows.
    #[inline(always)]
    pub fn push(&mut self, value: T) {
        self.stack.push(value);
        self.index += 1;
        // `push` may grow and relocate the active array, so reacquire its start here.
        let top = self.stack.start_mut().wrapping_add(self.index);
        self.top = NonNull::new(top).expect("stack pointer");
    }
}

impl<T, const N: usize> Drop for WStack<T, N> {
    /// DESTROY_ESTACK: the entries are dropped and a grown block is freed.
    // Port of erts/emulator/beam/global.h:356 (DESTROY_ESTACK), OTP-29.1.1.
    #[inline(always)]
    fn drop(&mut self) {
        self.truncate(0);
        if let Some(start) = self.grown {
            erts_free(self.alloc_type, start.cast());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::WStack;

    #[test]
    fn cursor_tracks_frames_across_growth_and_parent_steps() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut stack = WStack::<usize, 1>::new();
        stack.push(10);
        let mut cursor = stack.cursor_at(0);
        cursor.push(20);
        assert_eq!(*cursor.top_mut(), 20);
        cursor.retreat();
        assert_eq!(*cursor.top_mut(), 10);
        cursor.advance();
        assert_eq!(*cursor.top_mut(), 20);
    }
}
