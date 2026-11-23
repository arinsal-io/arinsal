//! Raw scratch arrays used by `process_info_bif`.
//!
//! Port of erts/emulator/beam/erl_bif_info.c (`pi_setup_grow`, `pi_setup_init_extra`),
//! OTP-29.1.1.

use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};
use arinsal_term::Term;
use std::marker::PhantomData;
use std::mem::size_of;

const INLINE: usize = 2;

/// The two caller-stack arrays and their optional `ERTS_ALC_T_TMP` expansions.
// Port of erts/emulator/beam/erl_bif_info.c (`process_info_bif`), OTP-29.1.1.
pub(crate) struct ProcessInfoSetup<'a> {
    def_items: *mut i32,
    items: *mut i32,
    def_extras: *mut Term,
    extras: *mut Term,
    items_block: AllocBlock,
    extras_block: AllocBlock,
    size: usize,
    len: usize,
    flags: i32,
    reserve_size: usize,
    _stack_arrays: PhantomData<(&'a mut [i32; INLINE], &'a mut [Term; INLINE])>,
}

impl<'a> ProcessInfoSetup<'a> {
    /// Starts with `def_arr[ERTS_PI_DEF_ARR_SZ]` and a null `item_extra`.
    pub(crate) fn new(
        def_items: &'a mut [i32; INLINE],
        def_extras: &'a mut [Term; INLINE],
    ) -> Self {
        let def_items = def_items.as_mut_ptr();
        let def_extras = def_extras.as_mut_ptr();
        Self {
            def_items,
            items: def_items,
            def_extras,
            extras: std::ptr::null_mut(),
            items_block: AllocBlock::new(ErtsAlcType::TMP, 0).expect("erts_alloc ERTS_ALC_T_TMP"),
            extras_block: AllocBlock::new(ErtsAlcType::TMP, 0).expect("erts_alloc ERTS_ALC_T_TMP"),
            size: INLINE,
            len: 0,
            flags: 0,
            reserve_size: 0,
            _stack_arrays: PhantomData,
        }
    }

    pub(crate) fn singleton(&mut self, index: i32, flags: i32, reserve_words: usize, extra: Term) {
        self.flags = flags;
        self.reserve_size = reserve_words + 3;
        self.len = 1;
        // SAFETY: `items` initially points at the live two-element stack array, and no grow is
        // needed for the singleton. `extras` is initialized below only for a tuple-key item.
        unsafe { self.items.write(index) };
        if self.flags & KEY_TUPLE2 != 0 {
            self.setup_extra(self.size);
            // SAFETY: `setup_extra` initialized the selected two-element stack array or TMP block.
            unsafe { self.extras.write(extra) };
        }
    }

    pub(crate) fn push(&mut self, index: i32, extra: Term, item_flags: i32, reserve_words: usize) {
        if self.len == self.size {
            self.grow();
        }
        // SAFETY: `grow` ensures `items` has room for `len`; spilled storage is owned by this
        // setup and inline storage is the caller's live stack array.
        unsafe { self.items.add(self.len).write(index) };
        if item_flags & KEY_TUPLE2 != 0 {
            assert_ne!(extra, Term::NON_VALUE);
            if self.extras.is_null() {
                self.setup_extra(self.size);
            }
            // SAFETY: `setup_extra` / `grow` kept an initialized slot for this index.
            unsafe { self.extras.add(self.len).write(extra) };
        }
        self.len += 1;
        self.flags |= item_flags;
        self.reserve_size += reserve_words + 3 + 2;
    }

    pub(crate) fn add_flags(&mut self, flags: i32) {
        self.flags |= flags;
    }

    fn grow(&mut self) {
        let new_size = self.len + 1 + INLINE;
        if self.items == self.def_items {
            let words = (new_size * size_of::<i32>()).div_ceil(size_of::<u64>());
            self.items_block
                .realloc(words)
                .expect("erts_realloc ERTS_ALC_T_TMP");
            // SAFETY: the source is the two-element stack array; the destination has `new_size`
            // integer slots in its TMP allocation and does not overlap.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.items,
                    self.items_block.as_mut_ptr().cast(),
                    self.len,
                );
            }
            self.items = self.items_block.as_mut_ptr().cast();
        } else {
            self.items_block
                .realloc((new_size * size_of::<i32>()).div_ceil(size_of::<u64>()))
                .expect("erts_realloc ERTS_ALC_T_TMP");
            self.items = self.items_block.as_mut_ptr().cast();
        }
        if !self.extras.is_null() {
            if self.extras == self.def_extras {
                self.extras_block
                    .realloc(new_size)
                    .expect("erts_alloc ERTS_ALC_T_TMP");
                // SAFETY: two initialized stack terms are copied to nonoverlapping TMP storage.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        self.extras,
                        self.extras_block.as_mut_ptr().cast(),
                        INLINE,
                    );
                }
                self.extras = self.extras_block.as_mut_ptr().cast();
            } else {
                self.extras_block
                    .realloc(new_size)
                    .expect("erts_realloc ERTS_ALC_T_TMP");
                self.extras = self.extras_block.as_mut_ptr().cast();
            }
            // SAFETY: `len..new_size` is newly added or unused extra storage.
            unsafe {
                for index in self.len..new_size {
                    self.extras.add(index).write(Term::NON_VALUE);
                }
            }
        }
        self.size = new_size;
    }

    fn setup_extra(&mut self, size: usize) {
        if size > INLINE {
            self.extras_block
                .realloc(size)
                .expect("erts_alloc ERTS_ALC_T_TMP");
            self.extras = self.extras_block.as_mut_ptr().cast();
        } else {
            self.extras = self.def_extras;
        }
        // SAFETY: `extras` addresses `size` initialized term slots in the stack array or TMP block.
        unsafe {
            for index in 0..size {
                self.extras.add(index).write(Term::NON_VALUE);
            }
        }
    }

    #[inline(always)]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    #[inline(always)]
    pub(crate) fn index(&self, index: usize) -> usize {
        debug_assert!(index < self.len);
        // SAFETY: the parser initializes each item before increasing `len`.
        unsafe { self.items.add(index).read() as usize }
    }

    #[inline(always)]
    pub(crate) fn extra(&self, index: usize) -> Term {
        if self.extras.is_null() {
            return Term::NON_VALUE;
        }
        debug_assert!(index < self.len);
        // SAFETY: `setup_extra` initializes every slot through `size` before its pointer is used.
        unsafe { self.extras.add(index).read() }
    }

    #[inline(always)]
    pub(crate) fn singleton_item(&self) -> bool {
        self.flags & 1 != 0
    }

    #[inline(always)]
    pub(crate) fn always_wrap(&self) -> bool {
        self.flags & (1 << 1) != 0
    }

    #[inline(always)]
    pub(crate) fn want_messages(&self) -> bool {
        self.flags & (1 << 2) != 0
    }

    #[inline(always)]
    pub(crate) fn all_remote_readable(&self) -> bool {
        self.flags & (1 << 4) == 0
    }

    #[inline(always)]
    pub(crate) fn reserve_size(&self) -> usize {
        self.reserve_size
    }
}

const KEY_TUPLE2: i32 = 1 << 6;
