use crate::heap::WordBlock;

/// View the cached heap words of `c_p` through the dirty shadow process.
// Port of erts/emulator/beam/erl_nfunc_sched.h (erts_cache_dirty_shadow_proc), OTP-29.1.1.
pub(crate) fn borrowed_words(block: &WordBlock) -> &[u64] {
    debug_assert!(block.borrowed);
    if block.ptr.is_null() {
        return &[];
    }
    let len = arinsal_alloc::typed::AllocBlock::heap_user_len(block.ptr);
    // SAFETY: `borrow` copies the pointer of the live process heap block. The real process
    // remains referenced until the dirty job returns, and its main lock is released while the
    // shadow owns heap access. The caller holds the borrowed block and uses only its address
    // until the lock is reacquired and the view is flushed.
    unsafe { std::slice::from_raw_parts(block.ptr.cast_const(), len) }
}

/// Mutable view of the cached heap words of `c_p` through the dirty shadow process.
// Port of erts/emulator/beam/erl_nfunc_sched.h (erts_cache_dirty_shadow_proc), OTP-29.1.1.
pub(crate) fn borrowed_words_mut(block: &mut WordBlock) -> &mut [u64] {
    debug_assert!(block.borrowed);
    if block.ptr.is_null() {
        return &mut [];
    }
    let len = arinsal_alloc::typed::AllocBlock::heap_user_len(block.ptr);
    // SAFETY: the dirty shadow process is the only process allowed to mutate this block while
    // the real process's main lock is released; `block` is the sole mutable view held here.
    unsafe { std::slice::from_raw_parts_mut(block.ptr, len) }
}
