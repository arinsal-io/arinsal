//! Raw reads and writes of the header of a message heap fragment, and releasing a fragment.
//!
//! Port of erts/emulator/beam/erl_message.h (`ErlHeapFragment` fields), OTP-29.1.1.

use super::heap_frag;
use super::{load, store};
use std::ptr::NonNull;

/// `bp->next` of a message-owned heap fragment.
#[inline(always)]
pub(crate) fn message_fragment_next(
    header: *mut crate::message::HeapFragment,
) -> *mut crate::message::HeapFragment {
    load(header as usize) as *mut crate::message::HeapFragment
}

/// `bp->off_heap.first` of a message-owned heap fragment.
#[inline(always)]
pub(crate) fn message_fragment_off_heap_first(header: *mut crate::message::HeapFragment) -> usize {
    let address = load(
        header as usize
            + std::mem::offset_of!(crate::message::HeapFragment, off_heap)
            + std::mem::offset_of!(crate::ErlOffHeap, first),
    );
    usize::try_from(address).unwrap()
}

/// Set `bp->next` of a message-owned heap fragment.
#[inline(always)]
pub(crate) fn message_fragment_set_next(
    header: *mut crate::message::HeapFragment,
    next: *mut crate::message::HeapFragment,
) {
    store(header as usize, next as u64);
}

/// `bp->mem` of a message-owned heap fragment.
#[inline(always)]
pub(crate) fn message_fragment_mem(header: *mut crate::message::HeapFragment) -> *mut u64 {
    header
        .cast::<u8>()
        .wrapping_add(std::mem::size_of::<crate::message::HeapFragment>())
        .cast()
}

/// `bp->alloc_size` of a message-owned heap fragment.
#[inline(always)]
pub(crate) fn message_fragment_alloc_size(header: *mut crate::message::HeapFragment) -> usize {
    let size =
        load(header as usize + std::mem::offset_of!(crate::message::HeapFragment, alloc_size));
    usize::try_from(size).unwrap()
}

/// `bp->used_size` of a message-owned heap fragment.
#[inline(always)]
pub(crate) fn message_fragment_used_size(header: *mut crate::message::HeapFragment) -> usize {
    let size =
        load(header as usize + std::mem::offset_of!(crate::message::HeapFragment, used_size));
    usize::try_from(size).unwrap()
}

/// Set `bp->used_size` of a message-owned heap fragment.
#[inline(always)]
pub(crate) fn message_fragment_set_used_size(
    header: *mut crate::message::HeapFragment,
    used: usize,
) {
    store(
        header as usize + std::mem::offset_of!(crate::message::HeapFragment, used_size),
        used as u64,
    );
}

/// Free one message-owned fragment after its successor has been detached by the caller.
#[inline]
pub(crate) fn free_message_fragment(
    header: NonNull<crate::message::HeapFragment>,
    memory: NonNull<u8>,
) {
    let fragment = heap_frag::HeapFrag::from_ptr(header.as_ptr()).expect("inline heap fragment");
    crate::gc::release_off_heap_chain(fragment.off_heap_first());
    arinsal_alloc::typed::msg_free(memory);
}

/// Free a message node allocated without an inline fragment (`message_ref_free` of an
/// `ErtsMessageRef` when `message_ref` is set, else `erts_free(ERTS_ALC_T_MSG, ...)`).
///
/// Contract: `node` is the live node of such an allocation, released exactly once.
#[inline]
pub(crate) fn free_ref_node(node: NonNull<u8>, message_ref: bool) {
    if message_ref {
        // SAFETY: the caller passes the payload `msg_ref_alloc` returned for this node.
        let block = unsafe { arinsal_alloc::typed::MessageRefBlock::from_node(node) };
        arinsal_alloc::typed::msg_ref_free(block);
    } else {
        arinsal_alloc::typed::msg_free(node);
    }
}

/// The initialized words of a message-owned heap fragment.
///
/// Contract: `header` is live and exclusively owned for the returned borrow.
#[inline]
pub(crate) fn message_fragment_words<'a>(header: *mut crate::message::HeapFragment) -> &'a [u64] {
    // SAFETY: the caller owns the live fragment for the returned borrow; `used_size` words were
    // initialized by the fragment's allocator.
    unsafe {
        std::slice::from_raw_parts(
            message_fragment_mem(header),
            message_fragment_used_size(header),
        )
    }
}
