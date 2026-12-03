//! The `ErtsDistExternal` a message heap buffer carries after its words.
//!
//! Port of erts/emulator/beam/external.h (`erts_get_dist_ext`: the descriptor at
//! `&hfrag->mem[hfrag->used_size]`) and external.c (`erts_dist_ext_size`,
//! `erts_make_dist_ext_copy` placement, `erts_dist_ext_frag`, `erts_free_dist_ext_copy`),
//! OTP-29.1.1. All `unsafe` for the descriptor in its buffer lives here.

use crate::dist_ext::{ErtsDistExternal, ErtsDistExternalData};
use crate::message::NodeFragment;
use std::mem::{ManuallyDrop, align_of, size_of};
use std::ops::{Deref, DerefMut};
use std::ptr::{self, NonNull};

const EXT_WORDS: usize = size_of::<ExternalHeader>().div_ceil(size_of::<u64>());
const _: () = assert!(align_of::<ExternalHeader>() <= align_of::<u64>());
const _: () = assert!(align_of::<ErtsDistExternalData>() <= align_of::<u64>());

/// The continuation entries of `ErtsDistExternal.data`, reserved after its header.
/// Only the received entries own binaries.
struct DistFragments {
    data: NonNull<Option<ErtsDistExternalData>>,
    count: usize,
}

impl DistFragments {
    // Port of erts/emulator/beam/external.c (erts_dist_ext_frag), OTP-29.1.1.
    fn set(&mut self, frag_id: u64, mut data: ErtsDistExternalData) -> bool {
        let Some(index) = usize::try_from(frag_id)
            .ok()
            .and_then(|id| self.count.checked_sub(id))
            .filter(|&index| index < self.count)
        else {
            return false;
        };
        data.retain_binary();
        // SAFETY: this is an initialized slot in the unique fragment tail.
        unsafe { *self.data.as_ptr().add(index) = Some(data) };
        true
    }

    fn clear(&mut self) {
        let count = std::mem::take(&mut self.count);
        // SAFETY: all count entries in the unique tail were initialized before publication.
        unsafe {
            ptr::drop_in_place(ptr::slice_from_raw_parts_mut(self.data.as_ptr(), count));
        }
    }
}

impl Deref for DistFragments {
    type Target = [Option<ErtsDistExternalData>];

    fn deref(&self) -> &Self::Target {
        // SAFETY: all entries are initialized, and the owner keeps them live.
        unsafe { std::slice::from_raw_parts(self.data.as_ptr(), self.count) }
    }
}

impl Drop for DistFragments {
    fn drop(&mut self) {
        self.clear();
    }
}

/// `ErtsDistExternal` with its `data[]` continuations, as `erts_get_dist_ext` finds it in a
/// heap fragment.
pub struct ExternalHeader {
    edep: ErtsDistExternal,
    fragments: DistFragments,
}

impl ExternalHeader {
    /// `erts_make_dist_ext_copy` into the uninitialized area at `destination`, with
    /// `continuations` empty `data[]` slots after it.
    ///
    /// # Safety
    /// `destination` is the aligned, uninitialized start of [`dist_ext_words`]`(continuations)`
    /// words inside a heap fragment that then owns the descriptor.
    // Port of erts/emulator/beam/external.c (erts_make_dist_ext_copy), OTP-29.1.1.
    pub unsafe fn place(
        destination: NonNull<ExternalHeader>,
        continuations: usize,
        edep: ErtsDistExternal,
    ) {
        let tail = destination
            .as_ptr()
            .wrapping_byte_add(EXT_WORDS * size_of::<u64>())
            .cast::<Option<ErtsDistExternalData>>();
        // SAFETY: the caller guarantees the destination and the reserved continuation slots.
        unsafe {
            for index in 0..continuations {
                tail.add(index).write(None);
            }
            destination.as_ptr().write(ExternalHeader {
                edep,
                fragments: DistFragments {
                    data: NonNull::new_unchecked(tail),
                    count: continuations,
                },
            });
        }
    }

    /// `erts_dist_ext_frag`: store continuation `frag_id`; `false` for an id out of range.
    pub fn set_fragment(&mut self, frag_id: u64, data: ErtsDistExternalData) -> bool {
        self.fragments.set(frag_id, data)
    }
}

/// `erts_dist_ext_size`: words of the descriptor with `continuations` `data[]` slots.
// Port of erts/emulator/beam/external.c (erts_dist_ext_size), OTP-29.1.1.
pub fn dist_ext_words(continuations: usize) -> Option<usize> {
    continuations
        .checked_mul(size_of::<Option<ErtsDistExternalData>>())
        .map(|size| size.div_ceil(size_of::<u64>()))
        .and_then(|words| words.checked_add(EXT_WORDS))
}

/// A heap fragment with an initialized trailing `ErtsDistExternal`.
pub struct DistExtFragment {
    fragment: ManuallyDrop<NodeFragment>,
    edep: NonNull<ExternalHeader>,
}

// SAFETY: both the heap fragment and its trailing descriptor have a single owner.
unsafe impl Send for DistExtFragment {}

impl DistExtFragment {
    /// Keep a copied external descriptor in a message heap buffer.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_dist_message), OTP-29.1.1.
    pub fn new(edep: ErtsDistExternal) -> Self {
        let fragment = NodeFragment::new_message_buffer(EXT_WORDS);
        let edep_ptr = NonNull::new(fragment.head_bounds().0.cast()).expect("message buffer");
        // SAFETY: the new buffer reserves exactly the descriptor's words at its start.
        unsafe { ExternalHeader::place(edep_ptr, 0, edep) };
        Self {
            fragment: ManuallyDrop::new(fragment),
            edep: edep_ptr,
        }
    }

    /// The owner of `fragment` and the descriptor placed in it at `edep`.
    ///
    /// # Safety
    /// `edep` was initialized by [`ExternalHeader::place`] inside `fragment`, and nothing else
    /// owns either.
    pub unsafe fn from_raw_parts(fragment: NodeFragment, edep: NonNull<ExternalHeader>) -> Self {
        Self {
            fragment: ManuallyDrop::new(fragment),
            edep,
        }
    }

    /// The control area at the start of the buffer, emptied for the control decode, and the
    /// descriptor to decode from.
    // Port of erts/emulator/beam/dist.c (erts_net_message, control decode), OTP-29.1.1.
    pub fn control_area(&mut self) -> (crate::message::FragmentMut<'_>, &mut ErtsDistExternal) {
        self.fragment.set_head_used(0);
        let target = self.fragment.fragment_mut();
        // SAFETY: the control heap ends before the descriptor, so these borrows are disjoint.
        let edep = unsafe { &mut self.edep.as_mut().edep };
        (target, edep)
    }

    /// Cover the control area up to `used` words with a heap filler after the decode.
    // Port of erts/emulator/beam/dist.c (erts_net_message, filler), OTP-29.1.1.
    pub fn close_control_area(&mut self, used: usize) {
        self.fragment.write_heap_filler(used);
    }

    /// Join and release the stored input binaries at the receiver's payload size pass.
    // Port of erts/emulator/beam/external.c (erts_decode_dist_ext_size, payload), OTP-29.1.1.
    pub fn join_payload_fragments(&mut self) {
        // SAFETY: the owner keeps the initialized external header and its tail live and unique.
        let header = unsafe { self.edep.as_mut() };
        header.edep.join_payload_fragments(&header.fragments);
        header.fragments.clear();
    }

    /// Words of decoded control retained by this fragment.
    pub fn heap_words(&self) -> usize {
        self.fragment.len()
    }

    /// `erts_free_dist_ext_copy`, then the buffer's control heap goes to the decoded message.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_decode_dist), OTP-29.1.1.
    pub fn into_control_fragment(self) -> NodeFragment {
        let mut this = ManuallyDrop::new(self);
        // SAFETY: this owner is suppressed, so release the descriptor before moving its buffer.
        unsafe {
            this.edep.as_ptr().drop_in_place();
            ManuallyDrop::take(&mut this.fragment)
        }
    }
}

impl Deref for DistExtFragment {
    type Target = ErtsDistExternal;

    fn deref(&self) -> &Self::Target {
        // SAFETY: the live buffer owns this initialized descriptor.
        unsafe { &self.edep.as_ref().edep }
    }
}

impl DerefMut for DistExtFragment {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: the exclusive buffer owner also owns the descriptor exclusively.
        unsafe { &mut self.edep.as_mut().edep }
    }
}

impl Drop for DistExtFragment {
    // Port of erts/emulator/beam/erl_message.c (erts_cleanup_messages: erts_free_dist_ext_copy
    // and free_message_buffer), OTP-29.1.1.
    fn drop(&mut self) {
        // SAFETY: drop the initialized descriptor exactly once, before releasing its storage.
        unsafe {
            self.edep.as_ptr().drop_in_place();
            ManuallyDrop::drop(&mut self.fragment);
        }
    }
}
