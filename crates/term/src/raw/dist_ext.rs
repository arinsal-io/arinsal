//! The `ErtsDistExternal` a message heap buffer carries after its words.
//!
//! Port of erts/emulator/beam/external.h (`erts_get_dist_ext`: the descriptor at
//! `&hfrag->mem[hfrag->used_size]`) and external.c (`erts_dist_ext_size`,
//! `erts_make_dist_ext_copy` placement, `erts_dist_ext_frag`, `erts_free_dist_ext_copy`),
//! OTP-29.1.1. All `unsafe` for the descriptor in its buffer lives here.

use crate::dist_ext::{
    B2tValidation, ErtsAtomTranslationTable, ErtsDistExternal, ErtsDistExternalData,
};
use crate::message::{HeapFragment, MessageData, NodeFragment};
use crate::{Atom, DistEntryHead};
use std::mem::{ManuallyDrop, MaybeUninit, align_of, offset_of, size_of};
use std::ops::{Deref, DerefMut};
use std::ptr::{self, NonNull};

/// The descriptor with an empty translation table: the fixed prefix every copy shares.
type ExternalHeader0 = ExternalHeader<[MaybeUninit<Atom>; 0]>;

/// `offsetof(ErtsDistExternal, attab.atom)` within the in-buffer header.
const ATOMS_OFFSET: usize = offset_of!(ExternalHeader0, edep)
    + offset_of!(ErtsDistExternal<'static, [MaybeUninit<Atom>; 0]>, attab)
    + offset_of!(ErtsAtomTranslationTable<[MaybeUninit<Atom>; 0]>, atom);
const _: () = assert!(align_of::<ExternalHeader0>() <= align_of::<u64>());
const _: () = assert!(align_of::<ErtsDistExternalData<'static>>() <= align_of::<u64>());

// SAFETY: `extp..ext_endp` are read-only bytes of `binp` (counted) or of the borrowed input;
// the data is moved between threads only with its owner.
unsafe impl Send for ErtsDistExternalData<'_> {}

/// `extp..ext_endp` of an `ErtsDistExternalData`.
pub(crate) fn data_ext<'d>(extp: *const u8, ext_endp: *const u8) -> &'d [u8] {
    // SAFETY: `ErtsDistExternalData` keeps `extp <= ext_endp` within one allocation: the input
    // buffer its lifetime borrows, or the Binary its counted `binp` keeps; the caller ties the
    // result to a borrow of that data.
    unsafe { std::slice::from_raw_parts(extp, ext_endp.offset_from_unsigned(extp)) }
}

/// `edep->dep` of an `ErtsDistExternal`.
pub(crate) fn dep_head<'d>(dep: NonNull<DistEntryHead>) -> &'d DistEntryHead {
    // SAFETY: a stack `ErtsDistExternal` borrows the entry for its lifetime and a copy holds a
    // reference on it (`erts_make_dist_ext_copy`); the caller ties the result to a borrow of
    // the descriptor.
    unsafe { dep.as_ref() }
}

/// `attab.atom[0..attab.size]` of a table whose first `size` slots were written.
pub(crate) fn init_atoms(atoms: &[MaybeUninit<Atom>]) -> &[Atom] {
    // SAFETY: `ErtsAtomTranslationTable::push` and `ExternalHeader::place` initialize every
    // slot below `size` before `size` covers it; `MaybeUninit<Atom>` has `Atom`'s layout.
    unsafe { &*(ptr::from_ref(atoms) as *const [Atom]) }
}

/// The `erts_ref_dist_entry` reference a copy of `ErtsDistExternal` takes on its `dep`.
pub struct DistEntryRef(NonNull<DistEntryHead>);

// SAFETY: the reference is a count on a `DistEntry`, which every thread may hold.
unsafe impl Send for DistEntryRef {}

impl DistEntryRef {
    /// `erts_ref_dist_entry(dep)` for the copy.
    // Port of erts/emulator/beam/external.c (erts_make_dist_ext_copy), OTP-29.1.1.
    pub fn retain(dep: &DistEntryHead) -> Self {
        crate::raw::ref_dist_entry(std::ptr::from_ref(dep) as usize);
        Self(NonNull::from(dep))
    }

    /// The `DistEntry *` a copy keeps, its reference now owned by the descriptor.
    fn into_head(self) -> NonNull<DistEntryHead> {
        ManuallyDrop::new(self).0
    }
}

impl Drop for DistEntryRef {
    // Port of erts/emulator/beam/external.c (erts_free_dist_ext_copy), OTP-29.1.1.
    fn drop(&mut self) {
        crate::raw::deref_dist_entry(self.0.as_ptr() as usize);
    }
}

/// The continuation entries of `ErtsDistExternal.data`, reserved after its header.
/// Only the received entries own binaries.
struct DistFragments {
    data: NonNull<Option<ErtsDistExternalData<'static>>>,
    count: usize,
}

impl DistFragments {
    // Port of erts/emulator/beam/external.c (erts_dist_ext_frag), OTP-29.1.1.
    fn set(&mut self, frag_id: u64, data: ErtsDistExternalData<'_>) -> bool {
        let Some(index) = usize::try_from(frag_id)
            .ok()
            .and_then(|id| self.count.checked_sub(id))
            .filter(|&index| index < self.count)
        else {
            return false;
        };
        let data = data.into_frag();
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
    type Target = [Option<ErtsDistExternalData<'static>>];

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

/// What `erts_make_dist_ext_copy` writes into its destination: the fields of the copy, with
/// the counted `dep` and the data whose Binary the copy owns, and `attab` truncated to
/// `attab.size`.
pub struct DistExtCopy<'a> {
    pub dep: Option<DistEntryRef>,
    pub data: ErtsDistExternalData<'static>,
    pub flags: u32,
    pub connection_id: u32,
    pub heap_size: isize,
    pub validation: Option<B2tValidation>,
    pub attab: &'a [Atom],
}

/// `ErtsDistExternal` with its `data[]` continuations, as `erts_get_dist_ext` finds it in a
/// heap fragment: `attab` holds only `attab.size` atoms, the continuations follow them.
#[repr(C)]
pub struct ExternalHeader<A: ?Sized = [MaybeUninit<Atom>]> {
    fragments: DistFragments,
    edep: ErtsDistExternal<'static, A>,
}

impl<A: ?Sized> Drop for ExternalHeader<A> {
    /// `erts_free_dist_ext_copy`: `erts_deref_dist_entry(edep->dep)`; the data releases its
    /// `binp`.
    // Port of erts/emulator/beam/external.c (erts_free_dist_ext_copy), OTP-29.1.1.
    fn drop(&mut self) {
        if let Some(dep) = self.edep.dep {
            crate::raw::deref_dist_entry(dep.as_ptr() as usize);
        }
    }
}

impl ExternalHeader {
    /// `erts_make_dist_ext_copy(edep, destination)`: write the copy `copy` into the
    /// uninitialized area at `destination`, `attab` truncated to its size, followed by
    /// `continuations` empty `data[]` slots.
    ///
    /// # Safety
    /// `destination` is the aligned, uninitialized start of
    /// [`dist_ext_words`]`(copy.attab.len(), continuations)` words inside a heap fragment that
    /// then owns the descriptor.
    // Port of erts/emulator/beam/external.c (erts_make_dist_ext_copy, dist_ext_size),
    // OTP-29.1.1.
    pub unsafe fn place(
        destination: NonNull<u64>,
        continuations: usize,
        copy: DistExtCopy<'_>,
    ) -> NonNull<ExternalHeader> {
        let size = copy.attab.len();
        let tail = destination
            .as_ptr()
            .wrapping_byte_add(dist_ext_prefix_bytes(size))
            .cast::<Option<ErtsDistExternalData<'static>>>();
        let header = ptr::slice_from_raw_parts_mut(destination.as_ptr().cast::<Atom>(), size)
            as *mut ExternalHeader;
        // SAFETY: the caller guarantees the destination, sized for `size` atoms and the
        // reserved continuation slots; every field is written once before publication.
        unsafe {
            for index in 0..continuations {
                tail.add(index).write(None);
            }
            ptr::addr_of_mut!((*header).fragments).write(DistFragments {
                data: NonNull::new_unchecked(tail),
                count: continuations,
            });
            let edep = ptr::addr_of_mut!((*header).edep);
            ptr::addr_of_mut!((*edep).dep).write(copy.dep.map(DistEntryRef::into_head));
            ptr::addr_of_mut!((*edep).data).write(copy.data);
            ptr::addr_of_mut!((*edep).flags).write(copy.flags);
            ptr::addr_of_mut!((*edep).connection_id).write(copy.connection_id);
            ptr::addr_of_mut!((*edep).heap_size).write(copy.heap_size);
            ptr::addr_of_mut!((*edep).validation).write(copy.validation);
            let attab = ptr::addr_of_mut!((*edep).attab);
            ptr::addr_of_mut!((*attab).size).write(size as u32);
            ptr::addr_of_mut!((*attab).atom)
                .cast::<Atom>()
                .copy_from_nonoverlapping(copy.attab.as_ptr(), size);
            NonNull::new_unchecked(header)
        }
    }

    /// The initialized descriptor at `thin`, sized by its `attab.size`.
    ///
    /// # Safety
    /// `thin` points at a descriptor [`ExternalHeader::place`] wrote and that is not freed.
    pub unsafe fn at(thin: NonNull<u64>) -> NonNull<ExternalHeader> {
        // SAFETY: the caller's contract; `attab.size` sits in the prefix every copy shares.
        let size = unsafe { (*thin.as_ptr().cast::<ExternalHeader0>()).edep.attab.size() };
        let header = ptr::slice_from_raw_parts_mut(thin.as_ptr().cast::<Atom>(), size)
            as *mut ExternalHeader;
        NonNull::new(header).expect("derived from a non-null pointer")
    }

    /// `erts_dist_ext_frag`: store continuation `frag_id`; `false` for an id out of range.
    pub fn set_fragment(&mut self, frag_id: u64, data: ErtsDistExternalData<'_>) -> bool {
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
    type Target = ErtsDistExternal<'static>;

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
fn dist_ext_ptr(header: NonNull<HeapFragment>) -> NonNull<u64> {
    dist_ext_ptr_at(header, 0)
}

/// `&hfrag->mem[hfrag->used_size + skip]`: the descriptor of an exit signal follows its
/// `ErtsExitSignalData` (erl_proc_sig_queue.c get_external_non_msg_signal).
fn dist_ext_ptr_at(header: NonNull<HeapFragment>, skip: usize) -> NonNull<u64> {
    let header = header.as_ptr();
    let used = crate::raw::message_fragment_used_size(header);
    NonNull::new(
        crate::raw::message_fragment_mem(header)
            .wrapping_add(used + skip)
            .cast(),
    )
    .expect("fragment words")
}

/// `erts_make_dist_ext_copy(edep, erts_get_dist_ext(hfrag))`: write `copy` after the used
/// words of the fragment at `header`, which reserved [`dist_ext_words`]`(attab size, 0)`
/// words for it. The fragment's owner then owns the descriptor and frees it with
/// [`free_dist_ext_copy`].
// Port of erts/emulator/beam/external.c (erts_make_dist_ext_copy), OTP-29.1.1.
pub(crate) fn place_dist_ext(header: NonNull<HeapFragment>, copy: DistExtCopy<'_>) {
    place_dist_ext_at(header, 0, copy);
}

/// [`place_dist_ext`] `skip` words after the used words (`ErtsExitSignalData` of
/// erl_proc_sig_queue.c send_gen_exit_signal sits between).
pub(crate) fn place_dist_ext_at(header: NonNull<HeapFragment>, skip: usize, copy: DistExtCopy<'_>) {
    let raw = header.as_ptr();
    let free =
        crate::raw::message_fragment_alloc_size(raw) - crate::raw::message_fragment_used_size(raw);
    let words = dist_ext_words(copy.attab.len(), 0).expect("descriptor size");
    assert!(
        free >= skip + words,
        "the fragment reserves the descriptor's words"
    );
    // SAFETY: the reserved words after `used_size + skip` are uninitialized and inside the
    // fragment.
    unsafe { ExternalHeader::place(dist_ext_ptr_at(header, skip), 0, copy) };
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
    unsafe { ExternalHeader::at(dist_ext_ptr_at(header, skip)).as_mut() }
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
    unsafe {
        ExternalHeader::at(dist_ext_ptr_at(header, skip))
            .as_ptr()
            .drop_in_place()
    };
}

/// `dist_ext_size` plus the 8-byte alignment of `data[]`: the bytes before the continuations
/// of a copy whose `attab` holds `attab_size` atoms.
// Port of erts/emulator/beam/external.c (dist_ext_size), OTP-29.1.1.
fn dist_ext_prefix_bytes(attab_size: usize) -> usize {
    (ATOMS_OFFSET + attab_size * size_of::<Atom>()).next_multiple_of(align_of::<u64>())
}

/// `erts_dist_ext_size`: words of the descriptor whose `attab` holds `attab_size` atoms, with
/// `continuations` `data[]` slots.
// Port of erts/emulator/beam/external.c (erts_dist_ext_size), OTP-29.1.1.
pub fn dist_ext_words(attab_size: usize, continuations: usize) -> Option<usize> {
    if attab_size > crate::dist_ext::ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES {
        return None;
    }
    continuations
        .checked_mul(size_of::<Option<ErtsDistExternalData<'static>>>())
        .and_then(|size| size.checked_add(dist_ext_prefix_bytes(attab_size)))
        .map(|size| size.div_ceil(size_of::<u64>()))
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
        decode: impl FnOnce(
            &mut crate::message::MessageHeapBuilder<'_>,
            &mut ErtsDistExternal<'static>,
        ) -> R,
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
            this.edep.cast::<u64>(),
            "the descriptor follows the used words"
        );
        MessageData::heap_frag(fragment)
    }
}

impl Deref for DistExtFragment {
    type Target = ErtsDistExternal<'static>;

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
