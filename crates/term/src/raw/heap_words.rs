// Port of erts/emulator/beam/erl_process.h (ERTS_HEAP_ALLOC, ERTS_HEAP_REALLOC,
// ERTS_HEAP_FREE) and erl_gc.c (copy_erlang_stack, resize_new_heap), OTP-29.1.1.
use arinsal_alloc::typed::{
    ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free, erts_realloc, erts_realloc_enomem,
};
use std::ptr::NonNull;

/// Allocate the process's uninitialized Eterms from the scheduler's typed allocator.
#[inline]
pub(crate) fn heap_alloc(allocation_type: ErtsAlcType, words: usize) -> *mut u64 {
    let bytes = words.checked_mul(size_of::<u64>()).expect("heap size fits");
    erts_alloc_fnf(allocation_type, bytes)
        .unwrap_or_else(|_| erts_alloc_enomem(allocation_type, bytes))
        .cast()
        .as_ptr()
}

/// Resize the live young heap, whose size comes from `p->heap_sz`.
#[inline]
pub(crate) fn heap_realloc(base: *mut u64, old_words: usize, new_words: usize) -> *mut u64 {
    let base = NonNull::new(base).expect("resize_new_heap has a heap");
    let old_bytes = old_words * size_of::<u64>();
    let new_bytes = new_words
        .checked_mul(size_of::<u64>())
        .expect("heap size fits");
    erts_realloc(ErtsAlcType::HEAP, base.cast(), old_bytes, new_bytes)
        .unwrap_or_else(|_| erts_realloc_enomem(ErtsAlcType::HEAP, new_bytes))
        .cast()
        .as_ptr()
}

/// Return an owned heap to its typed allocator.
#[inline]
pub(crate) fn heap_free(allocation_type: ErtsAlcType, base: *mut u64) {
    if let Some(base) = NonNull::new(base) {
        erts_free(allocation_type, base.cast());
    }
}

/// Slide the initialized stack within the heap allocation, allowing overlap.
pub(crate) fn move_stack(source: *const u64, dest: *mut u64, words: usize) {
    // SAFETY: resize_new_heap keeps the stack inside the heap both before and after the
    // move. The process owns the allocation exclusively and ptr::copy allows overlap.
    unsafe { std::ptr::copy(source, dest, words) }
}

/// The live stack `stop..hend` as a root area: `roots[n].v = p->stop; roots[n].sz =
/// STACK_START(p) - p->stop` of erts/emulator/beam/erl_gc.c (setup_rootset), OTP-29.1.1.
pub(crate) fn stack_terms_mut(abi: &mut crate::NativeAbi) -> &mut [crate::Term] {
    let words = (abi.hend as usize - abi.stop as usize) / size_of::<u64>();
    if words == 0 {
        return &mut [];
    }
    // SAFETY: stop..hend is the live, initialized stack of the process that owns `abi`, a
    // `Term` is one transparent word, and the exclusive borrow of `abi` covers its stack.
    unsafe { std::slice::from_raw_parts_mut(abi.stop.cast::<crate::Term>(), words) }
}

/// Return just the live stack suffix: the rest of the block can be uninitialized.
pub(crate) fn stack_words(heap: &crate::ProcessHeap) -> &[u64] {
    let words = heap.stack_words();
    if words == 0 {
        return &[];
    }
    // SAFETY: stop..hend is the live, initialized stack of the borrowed process heap.
    unsafe { std::slice::from_raw_parts(heap.abi.stop, words) }
}
