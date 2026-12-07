//! The `ErtsDistExternal` a message heap buffer carries after its words.
//!
//! Port of erts/emulator/beam/external.h (`erts_get_dist_ext`: the descriptor at
//! `&hfrag->mem[hfrag->used_size]`) and external.c (`erts_dist_ext_size`,
//! `erts_make_dist_ext_copy` placement, `erts_dist_ext_frag`, `erts_free_dist_ext_copy`),
//! OTP-29.1.1. All `unsafe` for the descriptor in its buffer lives here.

use crate::dist_ext::{ErtsDistExternal, ErtsDistExternalData};
use crate::message::{HeapFragment, MessageData, NodeFragment};
use std::mem::{ManuallyDrop, align_of, size_of};
use std::num::NonZeroUsize;
use std::ops::{Deref, DerefMut};
use std::ptr::{self, NonNull};

const EXT_WORDS: usize = size_of::<ExternalHeader>().div_ceil(size_of::<u64>());
const _: () = assert!(align_of::<ExternalHeader>() <= align_of::<u64>());
const _: () = assert!(align_of::<ErtsDistExternalData>() <= align_of::<u64>());

/// The counted `DistEntry *dep` owned by a copy of `ErtsDistExternal`.
#[repr(transparent)]
pub struct DistEntryRef(NonZeroUsize);

impl DistEntryRef {
    /// Take the `erts_ref_dist_entry` reference for the copy.
    ///
    /// # Safety
    /// The caller must keep the distribution entry live while this takes the reference.
    // Port of erts/emulator/beam/external.c (erts_make_dist_ext_copy), OTP-29.1.1.
    pub unsafe fn retain(addr: NonZeroUsize) -> Self {
        crate::raw::ref_dist_entry(addr.get());
        Self(addr)
    }

    /// The address kept live by this reference.
    pub fn addr(&self) -> NonZeroUsize {
        self.0
    }
}

impl Drop for DistEntryRef {
    // Port of erts/emulator/beam/external.c (erts_free_dist_ext_copy), OTP-29.1.1.
    fn drop(&mut self) {
        crate::raw::deref_dist_entry(self.0.get());
    }
}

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

    /// Join and release the stored input binaries at the receiver's payload size pass.
    // Port of erts/emulator/beam/external.c (erts_decode_dist_ext_size, payload), OTP-29.1.1.
    pub fn join_payload_fragments(&mut self) {
        self.edep.join_payload_fragments(&self.fragments);
        self.fragments.clear();
    }
}

impl Deref for ExternalHeader {
    type Target = ErtsDistExternal;

    fn deref(&self) -> &Self::Target {
        &self.edep
    }
}

impl DerefMut for ExternalHeader {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.edep
    }
}

/// `erts_get_dist_ext(hfrag)`: `&hfrag->mem[hfrag->used_size]`.
fn dist_ext_ptr(header: NonNull<HeapFragment>) -> NonNull<ExternalHeader> {
    dist_ext_ptr_at(header, 0)
}

/// `&hfrag->mem[hfrag->used_size + skip]`: the descriptor of an exit signal follows its
/// `ErtsExitSignalData` (erl_proc_sig_queue.c get_external_non_msg_signal).
fn dist_ext_ptr_at(header: NonNull<HeapFragment>, skip: usize) -> NonNull<ExternalHeader> {
    let header = header.as_ptr();
    let used = crate::raw::message_fragment_used_size(header);
    NonNull::new(
        crate::raw::message_fragment_mem(header)
            .wrapping_add(used + skip)
            .cast(),
    )
    .expect("fragment words")
}

/// `erts_make_dist_ext_copy(edep, erts_get_dist_ext(hfrag))`: place `edep` after the used
/// words of the fragment at `header`, which reserved [`dist_ext_words`]`(0)` words for it.
/// The fragment's owner then owns the descriptor and frees it with
/// [`free_dist_ext_copy`].
// Port of erts/emulator/beam/external.c (erts_make_dist_ext_copy), OTP-29.1.1.
pub(crate) fn place_dist_ext(header: NonNull<HeapFragment>, edep: ErtsDistExternal) {
    place_dist_ext_at(header, 0, edep);
}

/// [`place_dist_ext`] `skip` words after the used words (`ErtsExitSignalData` of
/// erl_proc_sig_queue.c send_gen_exit_signal sits between).
pub(crate) fn place_dist_ext_at(
    header: NonNull<HeapFragment>,
    skip: usize,
    edep: ErtsDistExternal,
) {
    let raw = header.as_ptr();
    let free =
        crate::raw::message_fragment_alloc_size(raw) - crate::raw::message_fragment_used_size(raw);
    assert!(
        free >= skip + EXT_WORDS,
        "the fragment reserves the descriptor's words"
    );
    // SAFETY: the reserved words after `used_size + skip` are uninitialized and inside the
    // fragment.
    unsafe { ExternalHeader::place(dist_ext_ptr_at(header, skip), 0, edep) };
}

/// `erts_get_dist_ext(hfrag)` of an undecoded message's data.
///
/// Contract: the fragment at `header` holds a descriptor at its used size (placed by
/// [`place_dist_ext`] or a [`DistExtFragment`] given to a message) that is not yet freed, and
/// the caller borrows it exclusively.
pub(crate) fn get_dist_ext<'a>(header: NonNull<HeapFragment>) -> &'a mut ExternalHeader {
    get_dist_ext_at(header, 0)
}

/// [`get_dist_ext`] of a descriptor placed by [`place_dist_ext_at`] with the same `skip`.
///
/// Contract: as [`get_dist_ext`], at `used_size + skip`.
pub(crate) fn get_dist_ext_at<'a>(
    header: NonNull<HeapFragment>,
    skip: usize,
) -> &'a mut ExternalHeader {
    // SAFETY: the contract above.
    unsafe { dist_ext_ptr_at(header, skip).as_mut() }
}

/// `erts_free_dist_ext_copy(erts_get_dist_ext(hfrag))`.
///
/// Contract: as [`get_dist_ext`]; the descriptor is not used again.
// Port of erts/emulator/beam/external.c (erts_free_dist_ext_copy), OTP-29.1.1.
pub(crate) fn free_dist_ext_copy(header: NonNull<HeapFragment>) {
    free_dist_ext_copy_at(header, 0);
}

/// [`free_dist_ext_copy`] of a descriptor placed by [`place_dist_ext_at`] with `skip`.
///
/// Contract: as [`get_dist_ext_at`]; the descriptor is not used again.
pub(crate) fn free_dist_ext_copy_at(header: NonNull<HeapFragment>, skip: usize) {
    // SAFETY: the contract above: drop the initialized descriptor exactly once.
    unsafe { dist_ext_ptr_at(header, skip).as_ptr().drop_in_place() };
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

    /// Decode the control message at the start of the sequence's buffer, emptied for it, with
    /// a `FACTORY_HEAP_FRAGS` factory over the buffer.
    // Port of erts/emulator/beam/dist.c (erts_net_message: erts_factory_heap_frag_init(&factory,
    // &seq->hfrag) and the control decode), OTP-29.1.1.
    pub fn decode_control<R>(
        &mut self,
        decode: impl FnOnce(&mut crate::message::MessageHeapBuilder<'_>, &mut ErtsDistExternal) -> R,
    ) -> R {
        self.fragment.set_head_used(0);
        // SAFETY: the control heap ends before the descriptor, so these borrows are disjoint.
        let edep = unsafe { &mut self.edep.as_mut().edep };
        self.fragment
            .unclosed_heap_frag_factory(|factory| decode(factory, edep))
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
        unsafe { self.edep.as_mut() }.join_payload_fragments();
    }

    /// `mp->data.heap_frag = hfrag` of `erts_queue_dist_message` for a fragmented message:
    /// the buffer becomes the message's data, which owns the descriptor at
    /// `erts_get_dist_ext(hfrag)` from now on.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_dist_message), OTP-29.1.1.
    pub fn into_message_data(self) -> MessageData {
        let mut this = ManuallyDrop::new(self);
        // SAFETY: this owner is suppressed; the buffer moves to the message data once.
        let fragment = unsafe { ManuallyDrop::take(&mut this.fragment) };
        assert_eq!(
            dist_ext_ptr(fragment.header_ptr()),
            this.edep,
            "the descriptor follows the used words"
        );
        MessageData::heap_frag(fragment)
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
